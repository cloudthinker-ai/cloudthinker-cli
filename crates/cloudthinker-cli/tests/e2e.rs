#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers live outside #[test] fns, where allow-*-in-tests does not reach"
)]

mod support;

#[cfg(windows)]
use anstyle_query as _;
use axoupdater as _;
#[cfg(unix)]
use axum as _;
use base64 as _;
#[cfg(unix)]
use cap_std as _;
#[cfg(not(unix))]
use chrono as _;
use clap as _;
use clap_complete as _;
use cloudthinker_client as _;
use console as _;
use dunce as _;
#[cfg(unix)]
use flate2 as _;
use fs2 as _;
#[cfg(unix)]
use globset as _;
#[cfg(unix)]
use hcl as _;
#[cfg(unix)]
use httparse as _;
use indicatif as _;
#[cfg(target_os = "linux")]
use landlock as _;
#[cfg(target_os = "linux")]
use libc as _;
use open as _;
use owo_colors as _;
use rand as _;
use regex as _;
#[cfg(not(unix))]
use reqwest as _;
#[cfg(unix)]
use rustix as _;
#[cfg(target_os = "linux")]
use seccompiler as _;
use serde as _;
use serde_yaml_ng as _;
use sha2 as _;
use strsim as _;
use supports_color as _;
#[cfg(unix)]
use tar as _;
use tempfile as _;
use tokio as _;
#[cfg(unix)]
use tokio_util as _;
use unicode_width as _;
use url as _;
use wiremock as _;

use std::collections::VecDeque;

use predicates::prelude::PredicateBooleanExt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use assert_cmd::Command;

const RUN_ID: &str = "11111111-1111-4111-8111-111111111111";
const CONV_ID: &str = "22222222-2222-4222-8222-222222222222";

fn read_request(socket: &mut TcpStream) -> Vec<u8> {
    socket.set_nonblocking(false).ok();
    socket.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let mut expected_len = None;
    loop {
        if expected_len.is_none() {
            expected_len = data
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|end| {
                    let headers = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                    let body_len = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    end + 4 + body_len
                });
        }
        if expected_len.is_some_and(|len| data.len() >= len) {
            return data;
        }
        match socket.read(&mut buf) {
            Ok(0) | Err(_) => return data,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
}

#[test]
fn ca_ad_11_unknown_command_keeps_clap_suggestions_and_usage_exit() {
    let output = Command::cargo_bin("cloudthinker")
        .unwrap()
        .arg("cht")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("chat"));
}

fn initialize_review_repo(root: &std::path::Path) -> String {
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "local-review@example.test"]);
    git(&["config", "user.name", "Local Review"]);
    std::fs::write(root.join("src.rs"), "fn value() { 1 }\n").unwrap();
    git(&["add", "src.rs"]);
    git(&["commit", "-qm", "initial"]);
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[cfg(unix)]
fn write_local_review_stub(
    name: &str,
    answer: &str,
    delay: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("ct-local-review-{}-{name}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("cloudthinker-agent");
    let args_file = dir.join("argv");
    let script_body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CT_REVIEW_ARGS\"\ncat > \"$CT_REVIEW_STDIN\"\npwd > \"$CT_REVIEW_CWD\"\nsleep {delay}\nprintf '%s\\n' '{}'\n",
        answer.replace('\'', "'\\''")
    );
    std::fs::write(&script, script_body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, args_file)
}

#[cfg(unix)]
fn run_local_review(
    root: &std::path::Path,
    api: &RecordingApi,
    script: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let mut command = cli(&api.base_url);
    command
        .current_dir(root)
        .env("CLOUDTHINKER_AGENT_BIN", script)
        .env("CT_REVIEW_ARGS", script.parent().unwrap().join("argv"))
        .env("CT_REVIEW_CWD", script.parent().unwrap().join("cwd"))
        .env("CT_REVIEW_STDIN", script.parent().unwrap().join("stdin"))
        .args(args);
    command.output().unwrap()
}

#[cfg(unix)]
#[test]
fn ca_lr_01_local_agent_reads_checkout_and_prints_findings_without_cloud_transcript() {
    let root = tempfile::tempdir().unwrap();
    let base = initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    std::fs::write(root.path().join("new.rs"), "fn added() { 3 }\n").unwrap();
    let index = std::fs::read(root.path().join(".git/index")).unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let answer = r#"{"findings":[{"severity":"high","file":"src.rs","line":1,"title":"Bad value","explanation":"The value violates the invariant.","suggested_fix":"Use the validated value."}]}"#;
    let (stub, args_file) = write_local_review_stub("findings", answer, "0");
    let output = run_local_review(root.path(), &api, &stub, &["review", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("local read-only agent"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "findings");
    assert_eq!(result["base_sha"], base);
    assert!(result.get("run_id").is_none());
    assert_eq!(result["findings"][0]["file"], "src.rs");
    let argv = std::fs::read_to_string(args_file).unwrap();
    assert!(argv.contains("--cloudthinker-local-review"));
    assert!(argv.contains("cloudthinker/*"));
    assert!(argv.contains("read,grep,find,ls"));
    assert!(argv.contains("--no-extensions"));
    assert!(argv.contains("--no-skills"));
    assert!(argv.contains("--no-context-files"));
    assert!(argv.contains("--print"));
    assert!(!argv.contains("fn value() { 2 }"));
    let prompt = std::fs::read_to_string(stub.parent().unwrap().join("stdin")).unwrap();
    assert!(prompt.contains("Review this checkout as a local coding agent"));
    assert!(prompt.contains("fn value() { 2 }"));
    let cwd = std::fs::read_to_string(stub.parent().unwrap().join("cwd")).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(root.path()).unwrap()
    );
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("GET /api/v1/cli/whoami "));
    assert!(!requests[0].contains("/chat/runs"));
    assert!(!requests[0].contains(root.path().to_str().unwrap()));
    assert_eq!(
        index,
        std::fs::read(root.path().join(".git/index")).unwrap()
    );
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_lr_02_reviews_against_base_and_preserves_the_worktree_and_index() {
    let root = tempfile::tempdir().unwrap();
    let base = initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["add", "src.rs"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["commit", "-qm", "branch change"])
        .status()
        .unwrap();
    std::fs::write(root.path().join("src.rs"), "fn value() { 3 }\n").unwrap();
    let before = std::fs::read(root.path().join("src.rs")).unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("base", r#"{"findings":[]}"#, "0");
    let output = run_local_review(
        root.path(),
        &api,
        &stub,
        &["review", "--base", &base, "--json"],
    );
    assert!(output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "clean");
    assert_ne!(result["base_sha"], result["head_sha"]);
    assert_eq!(before, std::fs::read(root.path().join("src.rs")).unwrap());
    assert!(!root.path().join(".git/index.lock").exists());
    assert_eq!(api.requests().len(), 1);
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_lr_03_invalid_local_agent_responses_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("invalid", "not json", "0");
    let output = run_local_review(root.path(), &api, &stub, &["review", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
    for response in [
        r#"{"findings":[{"severity":"urgent","file":"src.rs","line":1,"title":"t","explanation":"e"}]}"#,
        r#"{"findings":[{"severity":"high","file":"src.rs","line":9,"title":"t","explanation":"e"}]}"#,
    ] {
        let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
        let (stub, _) = write_local_review_stub("invalid", response, "0");
        let output = run_local_review(root.path(), &api, &stub, &["review", "--json"]);
        assert_eq!(output.status.code(), Some(0));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["findings"].as_array().map(Vec::len), Some(0));
        assert_eq!(result["dropped_findings"], 1);
        let _ = std::fs::remove_dir_all(stub.parent().unwrap());
    }
}

#[cfg(unix)]
#[test]
fn ca_lr_04_timeout_stops_the_local_agent_and_reports_rerun() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("timeout", r#"{"findings":[]}"#, "10");
    let output = run_local_review(
        root.path(),
        &api,
        &stub,
        &["review", "--timeout", "1", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rerun the review"));
    assert_eq!(api.requests().len(), 1);
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[test]
fn ca_lr_06_invalid_base_and_empty_scope_fail_before_agent_launch() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    let api = RecordingApi::start(vec![]);
    let invalid = cli(&api.base_url)
        .current_dir(root.path())
        .args(["review", "--base", "missing-base", "--json"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(api.requests().is_empty());
    let empty = cli(&api.base_url)
        .current_dir(root.path())
        .args(["review", "--json"])
        .output()
        .unwrap();
    assert_eq!(empty.status.code(), Some(2));
    assert!(api.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn ca_lr_07_human_output_displays_local_findings_and_clean_results() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub(
        "human",
        r#"{"findings":[{"severity":"high","file":"src.rs","line":1,"title":"Bad value","explanation":"The value violates the invariant.","suggested_fix":"Use the validated value."}]}"#,
        "0",
    );
    let output = run_local_review(root.path(), &api, &stub, &["review"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Bad value"));
    assert!(text.contains("src.rs:1"));
    assert!(text.contains("The value violates the invariant."));
    assert!(text.contains("Use the validated value."));
    assert!(!text.contains("Review run:"));
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[test]
fn ca_lr_08_git_operational_error_uses_job_failed_exit() {
    let root = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![]);
    let output = cli(&api.base_url)
        .current_dir(root.path())
        .args(["review", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(api.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn ca_lr_09_stale_worktree_preserves_findings_warns_and_skips_upload() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["remote", "add", "origin", "https://github.com/org/repo.git"])
        .status()
        .unwrap();
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let context_body =
        r#"{"repository_known":true,"instructions":"Check carefully.","context":""}"#;
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        ("200 OK", context_body.into()),
    ]);
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = stub_dir.path().join("cloudthinker-agent");
    let answer = r#"{"findings":[{"severity":"high","file":"src.rs","line":1,"title":"Bad value","explanation":"Still reported after file touch.","suggested_fix":"Fix it."}]}"#;
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf 'fn value() {{ 99 }}\\n' > src.rs\nprintf '%s\\n' '{}'\n",
            answer.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = cli(&api.base_url)
        .current_dir(root.path())
        .env("CLOUDTHINKER_AGENT_BIN", &stub)
        .args(["review", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("worktree changed"));
    assert!(stderr.contains("skipping upload"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "findings");
    assert_eq!(result["uploaded"], false);
    assert_eq!(result["findings"][0]["title"], "Bad value");
    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests
            .iter()
            .any(|req| req.contains("POST /api/v1/code-review/local-reviews "))
    );
}

#[cfg(unix)]
#[test]
fn ca_lr_10_skipped_files_are_reported_without_aborting_review() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    std::fs::write(root.path().join("logo.png"), [0_u8, 1, 2, 3]).unwrap();
    std::fs::write(root.path().join("lock.json"), vec![b'x'; 128 * 1024 + 1]).unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("skipped", r#"{"findings":[]}"#, "0");
    let output = run_local_review(root.path(), &api, &stub, &["review", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("skipped 2 file(s)"));
    assert!(stderr.contains("logo.png (binary)"));
    assert!(stderr.contains("lock.json (exceeds 128 KiB limit)"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "clean");
    assert_eq!(result["changed_files"], 1);
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_lr_11_detached_head_upload_warns_that_pr_credit_requires_a_branch() {
    let root = tempfile::tempdir().unwrap();
    let head = initialize_review_repo(root.path());
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["remote", "add", "origin", "https://github.com/org/repo.git"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["checkout", "-q", "--detach", &head])
        .status()
        .unwrap();
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let context_body =
        r#"{"repository_known":true,"instructions":"Check carefully.","context":""}"#;
    let stored_body = format!(
        r#"{{"id":"{}","repository_known":true}}"#,
        uuid::Uuid::new_v4()
    );
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        ("200 OK", context_body.into()),
        ("200 OK", stored_body),
    ]);
    let (stub, _) = write_local_review_stub("detached", r#"{"findings":[]}"#, "0");
    let output = run_local_review(root.path(), &api, &stub, &["review", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("detached HEAD"));
    assert!(stderr.contains("PR round-1 credit requires a branch"));
    assert!(!stderr.contains("the PR review will credit these findings"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["uploaded"], true);
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_lr_12_multi_chunk_timeout_exits_with_timeout_code() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    let body = format!("{}\n", "a".repeat(25 * 1024));
    std::fs::write(root.path().join("part1.txt"), &body).unwrap();
    std::fs::write(root.path().join("part2.txt"), &body).unwrap();
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("multi-timeout", r#"{"findings":[]}"#, "2");
    let output = run_local_review(
        root.path(),
        &api,
        &stub,
        &["review", "--timeout", "1", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("rerun the review"));
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

fn public_token_reply(request: &str) -> Option<String> {
    token_reply(request, false)
}

fn token_reply(request: &str, legacy: bool) -> Option<String> {
    request.starts_with("GET /api/public/v1/token ").then(|| {
        let access = if legacy {
            r#""scopes":["incidents:read"]"#
        } else {
            r#""role":"VIEWER""#
        };
        let body = format!(
            r#"{{"token_id":"{RUN_ID}","user_id":"{CONV_ID}","client":"cli",{access},"workspace_ids":["{RUN_ID}"],"expires_at":null}}"#
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    })
}

struct MockApi {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockApi {
    fn start(get_status_body: String) -> Self {
        Self::start_with_status("200 OK", get_status_body)
    }

    fn start_with_status(get_status_line: &str, get_status_body: String) -> Self {
        let get_status_line = get_status_line.to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();

        let submit_body = format!(
            r#"{{"id":"{RUN_ID}","conversation_id":"{CONV_ID}","status":"running","url":"https://app.example.com/c/{CONV_ID}"}}"#
        );

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let data = read_request(&mut socket);
                        let request = String::from_utf8_lossy(&data);
                        if let Some(reply) = public_token_reply(&request) {
                            let _ = socket.write_all(reply.as_bytes());
                            continue;
                        }
                        let first_line = request.lines().next().unwrap_or_default();
                        let (status, body) = if first_line.starts_with("POST") {
                            ("202 Accepted", submit_body.clone())
                        } else {
                            (get_status_line.as_str(), get_status_body.clone())
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                        let _ = socket.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct RecordingApi {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RecordingApi {
    fn start(responses: Vec<(&str, String)>) -> Self {
        Self::start_with_token_shape(responses, false)
    }

    fn start_with_token_shape(responses: Vec<(&str, String)>, legacy_token: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        Self::start_on(listener, responses, legacy_token)
    }

    fn start_on(listener: TcpListener, responses: Vec<(&str, String)>, legacy_token: bool) -> Self {
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = requests.clone();
        let mut responses: VecDeque<(String, String)> = responses
            .into_iter()
            .map(|(status, body)| (status.to_string(), body))
            .collect();

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let data = read_request(&mut socket);
                        let request = String::from_utf8_lossy(&data).into_owned();
                        if let Some(reply) = token_reply(&request, legacy_token) {
                            let _ = socket.write_all(reply.as_bytes());
                            continue;
                        }
                        requests_thread.lock().unwrap().push(request);
                        let (status, body) = responses
                            .pop_front()
                            .unwrap_or_else(|| ("500 Internal Server Error".into(), "{}".into()));
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                        let _ = socket.flush();
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for RecordingApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn submitted_body() -> String {
    format!(
        r#"{{"id":"{RUN_ID}","conversation_id":"{CONV_ID}","status":"pending","url":"https://app.example.com/c/{CONV_ID}"}}"#
    )
}

fn status_body(status: &str, answer: &str, failure_kind: &str) -> String {
    serde_json::json!({"id":RUN_ID,"conversation_id":CONV_ID,"status":status,"answer":if answer.is_empty() { None } else { Some(answer) },"message":if status == "failed" { Some("the run failed") } else { None },"failure_kind":if failure_kind.is_empty() { None } else { Some(failure_kind) },"url":format!("https://app.example.com/c/{CONV_ID}"),"created_at":"2026-07-20T00:00:00Z","started_at":null,"ended_at":null}).to_string()
}

fn cli(base_url: &str) -> Command {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", base_url)
        .env_remove("NO_COLOR")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .env_remove("CLOUDTHINKER_AGENT_BIN");
    cmd
}

fn trace_body() -> serde_json::Value {
    serde_json::json!({
        "conversation_id": CONV_ID,
        "workspace_id": RUN_ID,
        "captured_at": "2026-10-28T00:00:00Z",
        "snapshot": "persisted_best_effort",
        "messages": [{
            "id": RUN_ID, "role": "anna", "created_at": "2026-10-28T00:00:00Z",
            "text": "你好 🦀\nPersisted result", "text_truncated": false,
            "finish_reason": "error",
            "usage": {"records": 0, "token_records": 0, "tokens": null, "credits": null},
            "tools": [{
                "id": CONV_ID, "tool_call_id": null, "position": 1, "name": "bash",
                "runtime_seconds": null, "completed": true, "approval_status": null
            }],
            "tools_omitted": 0
        }],
        "summary": {
            "scope": "returned_messages", "messages": 1, "tool_calls": 1, "failed_messages": 1,
            "tokens": null, "credits": null, "messages_without_usage": 1,
            "messages_with_unknown_tokens": 1
        },
        "truncation": {
            "truncated": false, "has_older_messages": false, "messages_filtered": 0,
            "messages_omitted_for_bytes": 0, "tools_omitted": 0, "text_fields_truncated": 0,
            "message_limit": 100, "tool_limit": 200, "text_char_limit": 4096,
            "response_byte_limit": 262144
        }
    })
}

#[test]
fn ca_cli_trace_01_10_11_15_json_preserves_nulls_and_recorded_failure_exits_zero() {
    let body = trace_body();
    let api = RecordingApi::start(vec![("200 OK", body.to_string())]);
    let output = cli(&api.base_url)
        .args(["chat", "trace", CONV_ID, "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value, body);
    assert!(
        value["messages"][0]["usage"]
            .get("tokens")
            .unwrap()
            .is_null()
    );
    assert!(
        value["messages"][0]["tools"][0]
            .get("tool_call_id")
            .unwrap()
            .is_null()
    );
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with(&format!(
        "GET /api/v1/cli/conversations/{CONV_ID}/trace?limit=100 "
    )));
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer test-access-token")
    );
}

#[test]
fn ca_cli_trace_accepts_fields_added_by_a_newer_server() {
    let known = trace_body();
    let mut newer = known.clone();
    for place in [
        "",
        "/messages/0",
        "/messages/0/usage",
        "/messages/0/tools/0",
        "/summary",
        "/truncation",
    ] {
        newer.pointer_mut(place).unwrap()["added_later"] = serde_json::json!({"value": 1});
    }
    let api = RecordingApi::start(vec![("200 OK", newer.to_string())]);
    let output = cli(&api.base_url)
        .args(["chat", "trace", CONV_ID, "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        known
    );
}

#[test]
fn ca_cli_trace_01_09_11_human_output_is_safe_and_names_window_facts() {
    let mut body = trace_body();
    body["messages"][0]["text"] = "你好 🦀\ntext\u{1b}[31m\u{202e}".into();
    body["messages"][0]["tools"][0]["name"] = "ba\u{1b}[31msh".into();
    body["truncation"]["truncated"] = true.into();
    body["truncation"]["has_older_messages"] = true.into();
    body["truncation"]["messages_filtered"] = 2.into();
    body["truncation"]["message_limit"] = 1.into();
    let api = RecordingApi::start(vec![("200 OK", body.to_string())]);
    let output = cli(&api.base_url)
        .args(["chat", "trace", CONV_ID, "--limit", "1"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("你好 🦀\ntext"));
    assert!(text.contains("2026-10-28T07:00:00+07:00"));
    assert!(text.contains("2 source messages excluded"));
    assert!(text.contains("completed=true"));
    assert!(text.contains("finish=error"));
    assert!(text.contains("unknown tokens"));
    assert!(!text.contains('\u{1b}') && !text.contains('\u{202e}'));
    assert!(api.requests()[0].contains("?limit=1 "));
}

#[test]
fn ca_cli_trace_02_empty_and_filtered_windows_are_distinct_in_both_formats() {
    for filtered in [0, 3] {
        let mut body = trace_body();
        body["messages"] = serde_json::json!([]);
        body["summary"]["messages"] = 0.into();
        body["summary"]["tool_calls"] = 0.into();
        body["summary"]["failed_messages"] = 0.into();
        body["summary"]["messages_without_usage"] = 0.into();
        body["summary"]["messages_with_unknown_tokens"] = 0.into();
        body["truncation"]["messages_filtered"] = filtered.into();
        let api = RecordingApi::start(vec![
            ("200 OK", body.to_string()),
            ("200 OK", body.to_string()),
        ]);
        let text = cli(&api.base_url)
            .args(["chat", "trace", CONV_ID])
            .output()
            .unwrap();
        assert_eq!(text.status.code(), Some(0));
        assert!(
            String::from_utf8(text.stdout)
                .unwrap()
                .contains(&format!("{filtered} source messages excluded"))
        );
        let json = cli(&api.base_url)
            .args(["chat", "trace", CONV_ID, "--json"])
            .output()
            .unwrap();
        assert_eq!(json.status.code(), Some(0));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap(),
            body
        );
    }
}

#[test]
fn ca_cli_trace_03_invalid_arguments_fail_without_http() {
    let api = RecordingApi::start(vec![]);
    for args in [
        vec!["chat", "trace", "invalid"],
        vec!["chat", "trace", CONV_ID, "--limit", "0"],
        vec!["chat", "trace", CONV_ID, "--limit", "101"],
        vec!["chat", "-p", "prompt", "trace", CONV_ID],
    ] {
        let output = cli(&api.base_url).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
    assert!(api.requests().is_empty());
}

#[test]
fn ca_cli_trace_04_05_06_13_14_api_errors_keep_existing_exit_contract() {
    for (status, code, exit) in [
        ("404 Not Found", "CONVERSATION_TRACE_NOT_FOUND", 1),
        ("403 Forbidden", "FORBIDDEN", 7),
        ("401 Unauthorized", "UNAUTHORIZED", 3),
        (
            "422 Unprocessable Entity",
            "CONVERSATION_TRACE_UNSUPPORTED",
            2,
        ),
        (
            "413 Content Too Large",
            "CONVERSATION_TRACE_SOURCE_LIMIT",
            1,
        ),
        (
            "503 Service Unavailable",
            "CONVERSATION_TRACE_UNAVAILABLE",
            1,
        ),
    ] {
        let api = RecordingApi::start(vec![(
            status,
            serde_json::json!({"error": {"code": code, "message": "trace unavailable"}})
                .to_string(),
        )]);
        let output = cli(&api.base_url)
            .args(["chat", "trace", CONV_ID, "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert_eq!(api.requests().len(), 1);
    }
}

#[test]
fn review_setup_makes_a_relative_conversation_link_actionable() {
    let relative = format!("/chat?conversationId={CONV_ID}");
    let api = RecordingApi::start(vec![(
        "200 OK",
        serde_json::json!({
            "conversation_id": CONV_ID,
            "needs_initial_message": false,
            "web_url": relative,
        })
        .to_string(),
    )]);
    let output = cli(&api.base_url)
        .args(["review", "setup", "--worker", RUN_ID])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        (output.status.success() && stdout.contains("http") && stdout.contains(CONV_ID))
            || (!output.status.success()
                && stderr.contains("FRONTEND_HOST")
                && stderr.contains("install administrator")),
        "setup must provide an absolute link or explain how to configure one: {stdout} {stderr}"
    );
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /api/v1/code-review/setup/loupe-conversation "));
}

#[test]
fn review_setup_never_submits_the_first_message() {
    let conversation = serde_json::json!({
        "conversation_id": CONV_ID,
        "needs_initial_message": true,
        "web_url": format!("https://app.example.com/chat?conversationId={CONV_ID}"),
    })
    .to_string();
    let api = RecordingApi::start(vec![("200 OK", conversation)]);
    let output = cli(&api.base_url)
        .args(["review", "setup", "--worker", RUN_ID])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(stdout.contains(
        "Continue setup and answer any questions: https://app.example.com/chat?conversationId="
    ));
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /api/v1/code-review/setup/loupe-conversation "));
}

#[test]
fn review_setup_accepts_a_matching_explicit_workspace_with_an_environment_token() {
    let conversation = serde_json::json!({
        "conversation_id": CONV_ID,
        "needs_initial_message": false,
        "web_url": format!("https://app.example.com/chat?conversationId={CONV_ID}"),
    })
    .to_string();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        ("200 OK", conversation),
    ]);
    let output = cli(&api.base_url)
        .args([
            "--workspace",
            RUN_ID,
            "review",
            "setup",
            "--worker",
            CONV_ID,
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains(CONV_ID));
    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("GET /api/v1/cli/whoami "));
    assert!(requests[1].starts_with("POST /api/v1/code-review/setup/loupe-conversation "));
}

#[test]
fn review_setup_rejects_a_workspace_mismatch_before_creating_a_conversation() {
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let output = cli(&api.base_url)
        .args([
            "--workspace",
            CONV_ID,
            "review",
            "setup",
            "--worker",
            RUN_ID,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .to_lowercase()
            .contains("workspace")
    );
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /api/v1/cli/whoami "));
}

#[test]
fn cyber_probe_ingest_reports_missing_reason_before_authentication() {
    let config_home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("HOME", config_home.path())
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args([
            "--url",
            "http://127.0.0.1:1",
            "cyber",
            "probe",
            "ingest",
            RUN_ID,
            "wp-plan",
            "--row",
            "row-a",
            "--status",
            "candidate",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("--reason is required when --status candidate")
    );
}

const WHOAMI_BODY: &str = r#"{"user_id":"22222222-2222-4222-8222-222222222222","user_email":"duc@example.com","workspace_id":"11111111-1111-4111-8111-111111111111","workspace_name":"Production","organization_id":null}"#;

#[test]
fn login_token_accepts_a_server_that_sends_scopes_without_a_role() {
    let api = RecordingApi::start_with_token_shape(vec![], true);
    let config = tempfile::tempdir().unwrap();
    let token = format!("ct_pat_{}", "a".repeat(46));

    cli(&api.base_url)
        .env_remove("CLOUDTHINKER_TOKEN")
        .env("CLOUDTHINKER_CONFIG_DIR", config.path())
        .env("CLOUDTHINKER_CLI_NO_LOGIN", "1")
        .args(["login", "--token"])
        .write_stdin(token)
        .assert()
        .success()
        .stderr(predicates::str::contains("Scopes: incidents:read"));
}

#[test]
fn whoami_prints_one_live_identity_line() {
    let api = MockApi::start(WHOAMI_BODY.into());

    cli(&api.base_url)
        .arg("whoami")
        .assert()
        .success()
        .stdout(predicates::str::is_match(
            r"^host=http://127\.0\.0\.1:[0-9]+ email=duc@example\.com workspace=Production \(11111111-1111-4111-8111-111111111111\)\n$",
        ).unwrap());
}

#[test]
fn whoami_json_prints_the_desktop_identity_contract() {
    let api = MockApi::start(WHOAMI_BODY.into());

    let output = cli(&api.base_url)
        .args(["whoami", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "host": api.base_url,
            "user_id": "22222222-2222-4222-8222-222222222222",
            "user_email": "duc@example.com",
            "workspace_id": "11111111-1111-4111-8111-111111111111",
            "workspace_name": "Production",
        })
    );
}

#[test]
fn workspace_with_environment_token_is_usage_error_without_stdout() {
    let api = MockApi::start("{}".into());

    cli(&api.base_url)
        .args(["--workspace", "Production", "whoami"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains(
            "with CLOUDTHINKER_TOKEN, pass the workspace as a UUID, not 'Production'",
        ));
}

#[test]
fn whoami_with_revoked_credential_is_auth_error_without_stdout() {
    let api = MockApi::start_with_status(
        "401 Unauthorized",
        r#"{"error":{"code":"unauthorized","message":"expired","retryable":false},"detail":"expired"}"#.into(),
    );

    cli(&api.base_url)
        .arg("whoami")
        .assert()
        .code(3)
        .stdout("")
        .stderr(predicates::str::contains("not authenticated"));
}

#[test]
fn auth_token_prints_only_the_token_on_stdout() {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", "http://127.0.0.1:1")
        .env_remove("NO_COLOR")
        .args(["auth", "token"])
        .assert()
        .success()
        .stdout("test-access-token\n")
        .stderr("");
}

#[test]
fn a_workspace_access_403_names_the_workspace_and_does_not_ask_for_a_login() {
    let api = MockApi::start_with_status(
        "403 Forbidden",
        r#"{"error":{"code":"forbidden","message":"Unauthorized workspace access"}}"#.into(),
    );

    let output = cli(&api.base_url).arg("whoami").output().unwrap();

    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("You do not have access to this workspace"),
        "{stderr}"
    );
    assert!(
        stderr.contains("set CLOUDTHINKER_TOKEN to a token for that workspace"),
        "{stderr}"
    );
    assert!(!stderr.contains("--workspace"), "{stderr}");
    assert!(stderr.contains("[code: forbidden]"), "{stderr}");
    assert!(
        !stderr.contains("Unauthorized workspace access"),
        "{stderr}"
    );
    assert!(!stderr.contains("not authenticated"));
}

#[test]
fn stored_login_workspace_403_suggests_workspace_flag_not_env_token() {
    let api = MockApi::start_with_status(
        "403 Forbidden",
        r#"{"error":{"code":"forbidden","message":"Unauthorized workspace access"}}"#.into(),
    );
    let home = tempfile::tempdir().unwrap();
    seed_credentials(
        home.path(),
        &api.base_url,
        Some(RUN_ID),
        &[(RUN_ID, "Ops", "2099-01-01T00:00:00Z")],
    );

    let output = stored_login_cli(&api.base_url, home.path())
        .arg("whoami")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("You do not have access to this workspace"),
        "{stderr}"
    );
    assert!(stderr.contains("pick another with --workspace"), "{stderr}");
    assert!(!stderr.contains("CLOUDTHINKER_TOKEN"), "{stderr}");
}

#[test]
fn a_permission_403_prints_the_server_reason_not_the_workspace_line() {
    let api = MockApi::start_with_status(
        "403 Forbidden",
        r#"{"error":{"code":"insufficient_permissions","message":"You don't have permission to do that. Ask a workspace admin."}}"#.into(),
    );

    let output = cli(&api.base_url).arg("whoami").output().unwrap();

    assert_eq!(output.status.code(), Some(7));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "You don't have permission to do that. Ask a workspace admin. [code: insufficient_permissions]"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("access to this workspace"), "{stderr}");
    assert!(!stderr.contains("--workspace"), "{stderr}");
    assert!(!stderr.contains("not authenticated"));
}

fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn failure_line(cmd: &mut Command) -> String {
    let output = cmd.arg("whoami").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.trim().lines().count(), 1, "{stderr}");
    stderr
}

#[test]
fn a_refused_connection_names_the_host_and_the_firewall_fix() {
    let port = closed_port();

    let stderr = failure_line(&mut cli(&format!("http://127.0.0.1:{port}")));

    assert!(
        stderr.contains(&format!("Cannot reach 127.0.0.1:{port} (connection refused). Allow outbound HTTPS to 127.0.0.1:{port} or set HTTPS_PROXY.")),
        "{stderr}"
    );
}

#[test]
fn an_unresolvable_host_says_dns_failed_and_what_to_check() {
    let stderr = failure_line(&mut cli("https://nonexistent.invalid"));

    assert!(
        stderr.contains("Cannot find nonexistent.invalid (DNS lookup failed). Check the URL and this server's DNS settings, or set HTTPS_PROXY."),
        "{stderr}"
    );
}

#[test]
fn a_dead_proxy_is_named_instead_of_the_server() {
    let port = closed_port();

    let stderr = failure_line(cli("https://api.example.invalid").env(
        "HTTPS_PROXY",
        format!("http://user:secret@127.0.0.1:{port}"),
    ));

    assert!(
        stderr.contains(&format!(
            "Cannot reach the proxy 127.0.0.1:{port} (connection refused). Check HTTPS_PROXY"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("secret"), "{stderr}");
}

#[test]
fn doctor_reports_host_and_network_rows_with_proxy_credentials_hidden() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    let (_, report, stderr) = doctor_json(
        doctor_cli(&api.base_url, home.path())
            .env("HTTPS_PROXY", "http://user:secret@proxy.example:3128")
            .args(["doctor", "--json"]),
    );

    for id in ["os", "libc", "proxy", "dns", "tcp", "clock"] {
        top_check(&report, id);
    }
    let proxy = top_check(&report, "proxy")["summary"].as_str().unwrap();
    assert!(
        proxy.contains("HTTPS_PROXY=http://proxy.example:3128 (credentials hidden)"),
        "{proxy}"
    );
    assert!(!report.to_string().contains("secret"), "{stderr}");
    assert_eq!(top_check(&report, "tcp")["status"], "healthy");
}

#[test]
fn doctor_text_names_an_unreachable_server_and_the_firewall_fix() {
    let port = closed_port();
    let home = doctor_home();

    let output = doctor_cli(&format!("http://127.0.0.1:{port}"), home.path())
        .arg("doctor")
        .output()
        .unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!("Cannot reach 127.0.0.1:{port} (connection refused). Allow outbound HTTPS to 127.0.0.1:{port} or set HTTPS_PROXY.")),
        "{stdout}"
    );
}

fn fix_session_files(home: &std::path::Path) -> (String, String) {
    let root = home.join("config").join("doctor-fix");
    let sessions: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
    assert_eq!(sessions.len(), 1, "one session under {}", root.display());
    let session = sessions[0].path();
    (
        std::fs::read_to_string(session.join("playbook.md")).unwrap(),
        std::fs::read_to_string(session.join("context.md")).unwrap(),
    )
}

#[test]
fn doctor_fix_print_hands_over_the_playbook_and_redacted_facts() {
    let port = closed_port();
    let home = doctor_home();

    let output = doctor_cli(
        &format!("http://user:pw@127.0.0.1:{port}?key=query-secret"),
        home.path(),
    )
    .env("HTTPS_PROXY", "http://proxy-user:proxy-secret@127.0.0.1:1")
    .args(["doctor", "--fix", "--print"])
    .output()
    .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("# CloudThinker CLI fix playbook"),
        "{stdout}"
    );
    assert!(stdout.contains("# CloudThinker CLI context"), "{stdout}");
    assert!(
        stdout.contains(&format!("- Server: http://127.0.0.1:{port}")),
        "{stdout}"
    );
    assert!(
        stdout.contains("cloudthinker doctor --report --yes --message"),
        "{stdout}"
    );
    let (playbook, context) = fix_session_files(home.path());
    assert!(playbook.contains("context.md"), "{playbook}");
    assert!(context.contains("| Host | Connect | error |"), "{context}");
    for text in [&stdout, &context] {
        for secret in [
            "test-access-token",
            "proxy-secret",
            "query-secret",
            "pw@",
            &home.path().display().to_string(),
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }
}

#[test]
fn doctor_fix_without_a_terminal_writes_the_session_and_names_its_files() {
    let port = closed_port();
    let home = doctor_home();

    let output = doctor_cli(&format!("http://127.0.0.1:{port}"), home.path())
        .env("PATH", home.path())
        .args(["doctor", "--fix"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("needs a terminal"), "{stdout}");
    assert!(
        stdout.contains("playbook.md") && stdout.contains("context.md"),
        "{stdout}"
    );
    fix_session_files(home.path());
}

#[test]
fn a_failing_doctor_offers_the_fix_and_fix_flags_need_fix() {
    let port = closed_port();
    let home = doctor_home();

    let output = doctor_cli(&format!("http://127.0.0.1:{port}"), home.path())
        .arg("doctor")
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cloudthinker doctor --fix"), "{stderr}");

    for args in [
        &["doctor", "--agent", "claude"][..],
        &["doctor", "--print"],
        &["doctor", "--fix", "--json"],
        &["doctor", "--fix", "--report"],
    ] {
        let output = doctor_cli("http://127.0.0.1:9", home.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

fn report_body(request: &str) -> &str {
    request.split("\r\n\r\n").nth(1).unwrap_or_default()
}

#[test]
#[cfg(unix)]
fn an_interrupted_command_is_reported_once_after_the_process_stops() {
    for (signal, number) in [("-INT", 2), ("-ABRT", 6)] {
        check_interrupted_command(signal, number);
    }
}

#[cfg(unix)]
fn check_interrupted_command(signal: &str, number: i32) {
    use std::os::unix::process::ExitStatusExt;

    let home = doctor_home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut child = std::process::Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$@\"", "sh"])
        .arg(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .env("CLOUDTHINKER_URL", &base)
        .env("CLOUDTHINKER_CONFIG_DIR", home.path().join("config"))
        .env("HOME", home.path())
        .env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_NO_UPDATE_CHECK", "1")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .arg("whoami")
        .spawn()
        .unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let first_listener = listener.try_clone().unwrap();
    let wait_for_request = std::thread::spawn(move || {
        let (mut request, _) = first_listener.accept().unwrap();
        assert!(read_request(&mut request).starts_with(b"GET /api/v1/cli/whoami"));
        ready_tx.send(request).unwrap();
    });
    let ready = ready_rx.recv_timeout(Duration::from_secs(10));
    let run_config = || {
        doctor_cli(&base, home.path())
            .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
            .args(["config", "get", "reports.auto"])
            .output()
            .unwrap()
    };
    let api = RecordingApi::start_on(
        listener,
        vec![("200 OK", r#"{"reference":"cr_00000000000000aa"}"#.into())],
        false,
    );
    assert!(run_config().status.success());
    assert!(
        std::process::Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().signal(), Some(number));
    let _held_request = ready.unwrap();
    wait_for_request.join().unwrap();
    assert!(api.requests().is_empty(), "reported a running process");

    let recovered = run_config();
    assert!(recovered.status.success());
    let stderr = String::from_utf8_lossy(&recovered.stderr);
    assert!(!stderr.to_lowercase().contains("crash"), "{stderr}");
    assert!(run_config().status.success());
    let requests = api.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let body = report_body(&requests[0]);
    assert!(body.contains(r#""kind":"interrupted""#), "{body}");
    assert!(!body.contains(r#""kind":"crash""#), "{body}");
    assert!(body.contains(r#""command":"whoami""#), "{body}");
    assert!(body.contains("command started"), "{body}");
    assert!(!body.contains("test-access-token"), "{body}");

    let out = home.path().join("doctor-report.json");
    doctor_cli("http://127.0.0.1:9", home.path())
        .args(["doctor", "--report", "--out"])
        .arg(&out)
        .assert()
        .success();
    let bundle = std::fs::read_to_string(&out).unwrap();
    assert!(!bundle.contains("The previous CloudThinker command stopped"));
}

#[test]
fn a_crash_sends_its_report_by_default_and_prints_the_reference() {
    let home = doctor_home();
    let api = RecordingApi::start(vec![(
        "200 OK",
        r#"{"reference":"cr_00000000000000aa"}"#.into(),
    )]);

    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .env("CLOUDTHINKER_TEST_PANIC", "1")
        .env("PLANTED_SECRET", "planted-env-value-123")
        .args(["doctor", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(101));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Crash report sent: cr_00000000000000aa"),
        "{stderr}"
    );
    assert!(stderr.contains("Crash reports are on"), "{stderr}");
    let requests = api.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("POST /api/v1/client-events/cli-report"));
    assert!(!requests[0].to_ascii_lowercase().contains("authorization"));
    let body = report_body(&requests[0]);
    for field in [
        "\"kind\":\"crash\"",
        "\"command\":\"doctor\"",
        "\"flags\":[\"--json\"]",
        "\"exit_code\":101",
        "forced test crash",
        "\"server\":\"custom\"",
        "\"first_run_after_update\":true",
    ] {
        assert!(body.contains(field), "{field} missing from {body}");
    }
    for secret in [
        "planted-env-value-123",
        "test-access-token",
        &home.path().display().to_string(),
    ] {
        assert!(!body.contains(secret), "{secret} leaked into {body}");
    }
    let saved = std::fs::read_dir(home.path().join("config").join("reports"))
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("crash-"))
        .count();
    assert_eq!(saved, 1);
}

#[test]
fn the_crash_notice_prints_only_on_the_first_run() {
    let home = doctor_home();

    let run = || {
        doctor_cli("http://127.0.0.1:9", home.path())
            .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
            .args(["config", "get", "reports.auto"])
            .output()
            .unwrap()
    };
    let first = String::from_utf8(run().stderr).unwrap();
    let second = String::from_utf8(run().stderr).unwrap();

    assert!(
        first.contains("cloudthinker config set reports.auto false"),
        "{first}"
    );
    assert!(!second.contains("Crash reports are on"), "{second}");
}

#[test]
fn reports_auto_false_keeps_a_crash_on_this_machine() {
    let home = doctor_home();
    let api = RecordingApi::start(vec![]);

    doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["config", "set", "reports.auto", "false"])
        .assert()
        .code(0)
        .stdout(predicates::str::contains("Crash reports are off"));
    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .env("CLOUDTHINKER_TEST_PANIC", "1")
        .arg("doctor")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(101));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Send the crash report with: cloudthinker doctor --report"),
        "{stderr}"
    );
    assert!(api.requests().is_empty(), "{:?}", api.requests());
}

#[test]
fn no_reports_env_never_sends_even_when_asked() {
    let home = doctor_home();
    let api = RecordingApi::start(vec![]);

    let crash = doctor_cli(&api.base_url, home.path())
        .env("CLOUDTHINKER_TEST_PANIC", "1")
        .arg("doctor")
        .output()
        .unwrap();
    let stderr = String::from_utf8(crash.stderr).unwrap();
    assert!(stderr.contains("--out report.json"), "{stderr}");
    assert!(!stderr.contains("Crash reports are on"), "{stderr}");

    doctor_cli(&api.base_url, home.path())
        .args(["doctor", "--report", "--yes"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("CLOUDTHINKER_CLI_NO_REPORTS"));
    assert!(
        !api.requests()
            .iter()
            .any(|request| request.contains("cli-report")),
        "{:?}",
        api.requests()
    );
}

#[test]
fn doctor_report_out_saves_the_last_crash_without_personal_data() {
    let home = doctor_home();
    doctor_cli("http://127.0.0.1:9", home.path())
        .env("CLOUDTHINKER_TEST_PANIC", "1")
        .env("PLANTED_SECRET", "planted-env-value-123")
        .arg("doctor")
        .output()
        .unwrap();
    std::fs::write(
        home.path().join("config").join("cli.log"),
        "Authorization: Bearer opaque-secret-value\n",
    )
    .unwrap();
    let out = home.path().join("bundle.json");

    let output = doctor_cli("http://127.0.0.1:9", home.path())
        .env("PLANTED_SECRET", "planted-env-value-123")
        .args([
            "doctor",
            "--report",
            "--message",
            "token ct_pat_PLANTED99 from jane@example.com",
        ])
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Send it to your install administrator."),
        "{stdout}"
    );
    assert!(!stdout.contains("support@cloudthinker.io"), "{stdout}");
    let bundle = std::fs::read_to_string(&out).unwrap();
    for secret in [
        "ct_pat_PLANTED99",
        "jane@example.com",
        "planted-env-value-123",
        "opaque-secret-value",
        "test-access-token",
        &home.path().display().to_string(),
    ] {
        assert!(!bundle.contains(secret), "{secret} leaked into {bundle}");
    }
    for field in [
        "\"kind\": \"issue\"",
        "forced test crash",
        "\"CLOUDTHINKER_URL\"",
    ] {
        assert!(bundle.contains(field), "{field} missing from {bundle}");
    }
    assert!(!bundle.contains("\"log\""), "{bundle}");
}

#[test]
fn doctor_report_without_a_terminal_needs_yes_before_sending() {
    let home = doctor_home();

    doctor_cli("http://127.0.0.1:9", home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["doctor", "--report"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--yes"));
}

#[test]
fn every_api_call_names_the_cli_version_and_command() {
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);

    cli(&api.base_url).arg("whoami").output().unwrap();

    let requests = api.requests();
    let first = requests
        .first()
        .map(String::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        first.contains(&format!(
            "x-cloudthinker-cli-version: {}",
            env!("CARGO_PKG_VERSION")
        )),
        "{first}"
    );
    assert!(
        first.contains("x-cloudthinker-cli-command: whoami"),
        "{first}"
    );
}

#[test]
fn a_407_connect_proxy_prints_the_proxy_auth_line_without_leaking_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let stderr = failure_line(
        cli("https://api.example.invalid").env("HTTPS_PROXY", format!("http://127.0.0.1:{port}")),
    );
    handle.join().unwrap();

    assert!(
        stderr.contains(&format!(
            "The proxy 127.0.0.1:{port} needs a username and password. Put them in HTTPS_PROXY as http://user:pass@host:port."
        )),
        "{stderr}"
    );
}

#[test]
fn doctor_reports_clock_skew_from_a_stale_server_date_header() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let read = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..read]);
            let body = if req.contains("/api/v1/cli/whoami") {
                r#"{"user_id":"00000000-0000-4000-8000-000000000001","user_email":"u@example.com","workspace_id":"00000000-0000-4000-8000-000000000002","workspace_name":"WS","organization_id":null}"#
            } else {
                r#"{"status":"ok"}"#
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nDate: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let home = doctor_home();

    let (_, report, _stderr) = doctor_json(
        doctor_cli(&format!("http://127.0.0.1:{port}"), home.path())
            .env_remove("CLOUDTHINKER_TOKEN")
            .args(["doctor", "--json"]),
    );
    drop(handle);

    let clock = top_check(&report, "clock");
    assert_eq!(clock["status"], "error", "{clock}");
    assert!(
        clock["summary"]
            .as_str()
            .unwrap()
            .contains("clock is off by"),
        "{clock}"
    );
    assert!(
        clock["action"].as_str().unwrap().contains("Fix NTP"),
        "{clock}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_os_row_reports_wsl_when_wsl_env_is_set() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    let (_, report, _) = doctor_json(
        doctor_cli(&api.base_url, home.path())
            .env("WSL_DISTRO_NAME", "Ubuntu")
            .env("WSL_INTEROP", "/run/WSL/1_interop")
            .args(["doctor", "--json"]),
    );

    let os = top_check(&report, "os")["summary"].as_str().unwrap();
    assert!(os.contains("WSL 2"), "{os}");
}

#[test]
fn ipv4_only_localhost_succeeds_even_when_ipv6_loopback_is_unserved() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let port = api.base_url.rsplit(':').next().unwrap();
    let home = doctor_home();

    let (_, report, _) = doctor_json(
        doctor_cli(&format!("http://localhost:{port}"), home.path()).args(["doctor", "--json"]),
    );

    assert_eq!(top_check(&report, "tcp")["status"], "healthy");
    assert_eq!(top_check(&report, "api")["status"], "healthy");
}

#[test]
fn a_rejected_credential_names_the_host_in_the_login_hint() {
    let api = MockApi::start_with_status("401 Unauthorized", "{}".into());

    cli(&api.base_url)
        .arg("whoami")
        .assert()
        .code(3)
        .stderr(predicates::str::contains(format!(
            "Run `cloudthinker login --url {}`",
            api.base_url
        )));
}

fn credentials_path(home: &std::path::Path) -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    let home = home.join("Library/Application Support");
    home.join("cloudthinker/credentials.json")
}

fn seed_credentials(
    home: &std::path::Path,
    base_url: &str,
    active: Option<&str>,
    workspaces: &[(&str, &str, &str)],
) {
    let origin = base_url;
    let stored: serde_json::Map<String, serde_json::Value> = workspaces
        .iter()
        .map(|(id, name, expires_at)| {
            (
                (*id).to_string(),
                serde_json::json!({
                    "access_token": format!("access-{name}"),
                    "refresh_token": format!("refresh-{name}"),
                    "expires_at": expires_at,
                    "workspace_id": id,
                    "workspace_name": name,
                }),
            )
        })
        .collect();
    let path = credentials_path(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 2,
            "origins": {origin: {"active_workspace_id": active, "workspaces": stored}},
        })
        .to_string(),
    )
    .unwrap();
}

fn stored_login_cli(base_url: &str, home: &std::path::Path) -> Command {
    let mut command = cli(base_url);
    command
        .env_remove("CLOUDTHINKER_TOKEN")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .envs(
            cfg!(windows)
                .then(|| credentials_path(home).parent().map(|dir| dir.to_path_buf()))
                .flatten()
                .map(|dir| ("CLOUDTHINKER_CONFIG_DIR", dir)),
        )
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .timeout(Duration::from_secs(60));
    command
}

const DEV_WORKSPACE: &str = "33333333-3333-4333-8333-333333333333";
const PROD_WORKSPACE: &str = "44444444-4444-4444-8444-444444444444";
const FAR_FUTURE: &str = "2099-01-01T00:00:00Z";

#[test]
fn workspace_ls_with_an_unreadable_store_warns_and_still_lists() {
    let home = tempfile::tempdir().unwrap();
    let path = credentials_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{not json").unwrap();
    let workspaces = serde_json::json!({"data": [{
        "id": "11111111-1111-4111-8111-111111111111",
        "name": "Production",
        "current_user_role": "ADMIN",
        "organization_name": "Acme",
        "is_default": true
    }], "count": 1})
    .to_string();
    let empty = serde_json::json!({"data": [], "count": 0}).to_string();
    let api = RoutedApi::start(vec![
        (
            "GET /api/v1/cli/whoami".into(),
            "200 OK",
            WHOAMI_BODY.into(),
        ),
        (
            "GET /api/v1/workspaces/".into(),
            "200 OK",
            workspaces.clone(),
        ),
        ("GET /api/v1/workspaces/".into(), "200 OK", empty.clone()),
        ("GET /api/v1/workspaces/".into(), "200 OK", workspaces),
        ("GET /api/v1/workspaces/".into(), "200 OK", empty),
    ]);
    let run = |args: &[&str]| {
        cli(&api.base_url)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .timeout(Duration::from_secs(60))
            .args(args)
            .output()
            .unwrap()
    };

    let json = run(&["workspace", "ls", "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&json.stderr);
    assert!(
        stderr.contains("could not read the workspace logins saved on this machine"),
        "{stderr}"
    );
    assert!(stderr.contains("CLOUDTHINKER_TOKEN is set"), "{stderr}");
    let listed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        listed,
        serde_json::json!([{
            "id": "11111111-1111-4111-8111-111111111111",
            "name": "Production",
            "role": "admin",
            "organization_name": "Acme",
            "is_default": true,
            "selected": true,
            "saved_login": null
        }])
    );

    let text = run(&["workspace", "ls"]);
    assert_eq!(text.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("\tProduction\tadmin\tunknown\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("--workspace"), "{stdout}");
    assert_eq!(api.count("GET /api/v1/workspaces/"), 4);
}

#[test]
fn auth_status_lists_the_stored_logins_and_switch_moves_the_active_one() {
    let home = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9";
    seed_credentials(
        home.path(),
        base_url,
        Some(PROD_WORKSPACE),
        &[
            (DEV_WORKSPACE, "Development", FAR_FUTURE),
            (PROD_WORKSPACE, "Production", FAR_FUTURE),
        ],
    );

    let status = stored_login_cli(base_url, home.path())
        .args(["auth", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let listed: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(listed["host"], base_url);
    assert_eq!(listed["workspaces"].as_array().unwrap().len(), 2);
    assert!(!listed.to_string().contains("access-"));

    stored_login_cli(base_url, home.path())
        .args(["auth", "switch", "Development"])
        .assert()
        .success()
        .stderr(predicates::str::contains(format!(
            "Switched to Development ({DEV_WORKSPACE})."
        )));
    stored_login_cli(base_url, home.path())
        .args(["auth", "status"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "* Development ({DEV_WORKSPACE})"
        )))
        .stdout(predicates::str::contains(format!(
            "  Production ({PROD_WORKSPACE})"
        )));
    stored_login_cli(base_url, home.path())
        .args(["auth", "token"])
        .assert()
        .success()
        .stdout("access-Development\n");
}

#[test]
fn logout_without_an_active_workspace_names_the_stored_ones() {
    let home = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9";
    seed_credentials(
        home.path(),
        base_url,
        None,
        &[(DEV_WORKSPACE, "Development", FAR_FUTURE)],
    );

    stored_login_cli(base_url, home.path())
        .arg("logout")
        .assert()
        .success()
        .stderr(predicates::str::contains("No active workspace to log out"))
        .stderr(predicates::str::contains(format!(
            "Development ({DEV_WORKSPACE})"
        )));
    stored_login_cli(base_url, home.path())
        .arg("whoami")
        .assert()
        .code(3)
        .stderr(predicates::str::contains("auth switch"));
}

#[test]
fn logout_with_nothing_stored_says_so_and_warns_about_the_token_variable() {
    let home = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9";
    seed_credentials(home.path(), base_url, None, &[]);

    stored_login_cli(base_url, home.path())
        .env("CLOUDTHINKER_TOKEN", "still-here")
        .arg("logout")
        .assert()
        .success()
        .stderr(predicates::str::contains("nothing to log out"))
        .stderr(predicates::str::contains("CLOUDTHINKER_TOKEN is still set"));
}

#[test]
fn a_newer_credentials_file_is_left_untouched_by_logout() {
    let home = tempfile::tempdir().unwrap();
    let path = credentials_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let newer = r#"{"version":9,"origins":{}}"#;
    std::fs::write(&path, newer).unwrap();

    stored_login_cli("http://127.0.0.1:9", home.path())
        .arg("logout")
        .assert()
        .code(1)
        .stderr(predicates::str::contains("cloudthinker update"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
}

#[cfg(unix)]
struct SlowRefreshApi {
    base_url: String,
    refresh_arrived: std::sync::mpsc::Receiver<()>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl SlowRefreshApi {
    fn start(delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (arrived, refresh_arrived) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = String::from_utf8_lossy(&read_request(&mut socket)).into_owned();
            assert!(
                request.starts_with("POST /api/v1/login/refresh"),
                "{request}"
            );
            let _ = arrived.send(());
            std::thread::sleep(delay);
            let body = format!(
                r#"{{"access_token":"rotated-access","refresh_token":"rotated-refresh","token_type":"bearer","workspace_id":"{DEV_WORKSPACE}"}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        });
        Self {
            base_url,
            refresh_arrived,
            handle: Some(handle),
        }
    }
}

#[cfg(unix)]
impl Drop for SlowRefreshApi {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
#[test]
fn auth_token_finishes_a_refresh_it_started_when_it_is_asked_to_stop() {
    let home = tempfile::tempdir().unwrap();
    let api = SlowRefreshApi::start(Duration::from_millis(1500));
    seed_credentials(
        home.path(),
        &api.base_url,
        Some(DEV_WORKSPACE),
        &[(DEV_WORKSPACE, "Development", "2000-01-01T00:00:00Z")],
    );
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .args(["auth", "token"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    api.refresh_arrived
        .recv_timeout(Duration::from_secs(30))
        .expect("auth token never sent its refresh request");
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "rotated-access\n"
    );
    let stored = std::fs::read_to_string(credentials_path(home.path())).unwrap();
    assert!(stored.contains("rotated-refresh"));
    assert!(!stored.contains("refresh-Development"));
}

const MR_URL: &str = "https://gitlab.example.com/group/my-repo/-/merge_requests/42";

fn review_body(review_status: &str, verdict: &str, findings_count: i64) -> String {
    format!(
        r#"{{"id":"33333333-3333-4333-8333-333333333333","created_at":"2026-07-20T00:00:00Z","updated_at":"2026-07-20T00:00:00Z","mr_iid":42,"mr_state":"open","provider":"gitlab","repository_name":"my-repo","repository_path":"group/my-repo","review_status":"{review_status}","severity_counts":{{"critical":1,"high":0,"medium":0,"low":0}},"title":"Fix the bug","verdict":"{verdict}","findings_count":{findings_count},"url":"https://gitlab.example.com/group/my-repo/-/merge_requests/42","findings":[{{"id":"44444444-4444-4444-8444-444444444444","finding_index":0,"issue_title":"possible SQL injection","issue_description":"unsanitized input reaches the query","severity":"critical","severity_emoji":"🔴","provider":"gitlab","file_path":"app/db.py","line_number":10,"category":"security","resolved":false,"acknowledged":false,"withdrawn":false,"resolved_at":null,"resolved_by":null,"external_comment_id":null,"external_note_id":null,"side":null,"specialist":null,"suggested_fix":null,"comment_posted_at":null,"created_at":"2026-07-20T00:00:00Z","updated_at":"2026-07-20T00:00:00Z"}}]}}"#
    )
}

#[test]
fn ca_rv_1_status_prints_summary_and_exits_0() {
    let api = MockApi::start(review_body("review_complete", "changes_requested", 1));
    cli(&api.base_url)
        .args(["review", "status", MR_URL])
        .assert()
        .success()
        .stdout(predicates::str::contains("review complete"))
        .stdout(predicates::str::contains("changes requested"));
}

#[test]
fn review_status_reads_recent_attempts() {
    let mut body: serde_json::Value =
        serde_json::from_str(&review_body("failed", "failed", 0)).unwrap();
    body["attempt_history"] = serde_json::json!({
        "attempts": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "current": true,
            "created_at": "2026-07-20T00:00:00Z",
            "settled_at": "2026-07-20T00:04:00Z",
            "cause": "checkout_unavailable",
            "failure_code": "setup_timed_out",
            "disposition": "failed",
            "retry": {
                "operation": "remember",
                "recorded_at": "2026-07-20T00:04:00Z",
                "wake": "next_setup",
                "held": false
            }
        }, {
            "id": "22222222-2222-4222-8222-222222222222",
            "current": false,
            "created_at": "2026-07-19T23:00:00Z",
            "disposition": "future_disposition",
            "cause": "future_cause"
        }],
        "has_more": false
    });
    let api = RecordingApi::start(vec![("200 OK", body.to_string()); 2]);
    cli(&api.base_url)
        .args(["review", "status", MR_URL])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "Latest attempt: failed, setup timed out",
        ))
        .stdout(predicates::str::contains("retry booking recorded"))
        .stdout(predicates::str::contains("ended 07-20 07:04:00 (UTC+7)"))
        .stdout(predicates::str::contains(
            "Earlier attempt: future_disposition, future cause",
        ));

    let reply = cli(&api.base_url)
        .args(["review", "status", MR_URL, "--json"])
        .output()
        .unwrap();
    assert!(reply.status.success());
    let result: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(result["attempt_history"], body["attempt_history"]);
    assert!(
        api.requests()
            .iter()
            .all(|request| request.contains("include_attempt_history=true"))
    );
}

#[test]
fn ca_rv_2_findings_lists_findings_and_exits_0() {
    let api = MockApi::start(review_body("in_review", "in_review", 1));
    cli(&api.base_url)
        .args(["review", "findings", MR_URL])
        .assert()
        .success()
        .stdout(predicates::str::contains("possible SQL injection"));
}

#[test]
fn ca_rv_3_watch_terminal_review_complete_exits_0() {
    let api = MockApi::start(review_body("review_complete", "approved", 0));
    cli(&api.base_url)
        .args(["review", "watch", MR_URL])
        .assert()
        .success()
        .stdout(predicates::str::contains("approved"));
}

#[test]
fn ca_rv_3_watch_failed_review_status_exits_1() {
    let api = MockApi::start(review_body("failed", "failed", 0));
    cli(&api.base_url)
        .args(["review", "watch", MR_URL])
        .assert()
        .code(1);
}

#[test]
fn ca_rv_sp1_unparseable_url_is_usage_before_any_request() {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", "http://127.0.0.1:1")
        .args(["review", "status", "https://example.com/not-a-review-url"])
        .assert()
        .code(2);
}

#[test]
fn ca_rv_sp4_unknown_coordinates_prints_message_and_exits_1() {
    let api = MockApi::start_with_status(
        "404 Not Found",
        serde_json::json!({"detail": "Merge request not found"}).to_string(),
    );
    cli(&api.base_url)
        .args(["review", "status", MR_URL])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("no code review found"));
}

#[test]
fn ca_rv_sp6_watch_timeout_prints_resume_hint_and_exits_4() {
    let api = MockApi::start(review_body("in_review", "in_review", 0));
    cli(&api.base_url)
        .args(["review", "watch", MR_URL, "--timeout", "0"])
        .assert()
        .code(4)
        .stderr(predicates::str::contains("review status"));
}

#[test]
fn ca_cli_10_stdout_is_answer_only() {
    let api = MockApi::start(status_body("succeeded", "the final answer", ""));
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .success()
        .stdout("the final answer\n")
        .stderr(predicates::str::contains("Submitted"))
        .stderr(predicates::str::contains("workspace (cloud)"))
        .stderr(predicates::str::contains("cannot see your local files"))
        .stderr(predicates::str::contains(format!(
            "continue_with={CONV_ID} web_url=https://app.example.com/c/{CONV_ID}"
        )));
}

#[test]
fn json_envelope_has_api_field_names() {
    let api = MockApi::start(status_body("succeeded", "hi there", ""));
    let output = cli(&api.base_url)
        .args(["chat", "-p", "hello", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["run_id"], RUN_ID);
    assert_eq!(value["conversation_id"], CONV_ID);
    assert_eq!(value["status"], "succeeded");
    assert_eq!(value["answer"], "hi there");
    assert_eq!(
        value["web_url"],
        format!("https://app.example.com/c/{CONV_ID}")
    );
}

#[test]
fn ca_cli_11_failed_run_exits_1() {
    let api = MockApi::start(status_body("failed", "", "provider_error"));
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("provider_error"))
        .stderr(predicates::str::contains(format!(
            "continue_with={CONV_ID} web_url=https://app.example.com/c/{CONV_ID}"
        )));
}

#[test]
fn a_run_out_of_credits_says_so_and_names_billing() {
    let api = MockApi::start(status_body("failed", "", "quota_exceeded"));
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(
            "error: This workspace is out of credits. An organization owner can add credits in Billing, then try again.",
        ))
        .stderr(predicates::str::contains("quota_exceeded").not());
}

#[test]
fn a_failed_run_prints_the_servers_tailored_quota_message() {
    let server_msg = "This month's Pay-As-You-Go budget is used. Ask an organization owner or admin to raise it in Billing, then try again.";
    let body = serde_json::json!({
        "id": RUN_ID,
        "conversation_id": CONV_ID,
        "status": "failed",
        "answer": null,
        "message": server_msg,
        "failure_kind": "quota_exceeded",
        "url": format!("https://app.example.com/c/{CONV_ID}"),
        "created_at": "2026-07-20T00:00:00Z",
        "started_at": null,
        "ended_at": null,
    })
    .to_string();
    let api = MockApi::start(body);
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(format!("error: {server_msg}")))
        .stderr(predicates::str::contains("Add credits or turn on Pay-As-You-Go").not());
}

#[test]
fn a_context_length_failure_keeps_mapped_reason_over_generic_server_message() {
    let body = serde_json::json!({
        "id": RUN_ID,
        "conversation_id": CONV_ID,
        "status": "failed",
        "answer": null,
        "message": "Error in background stream task",
        "failure_kind": "context_length",
        "url": format!("https://app.example.com/c/{CONV_ID}"),
        "created_at": "2026-07-20T00:00:00Z",
        "started_at": null,
        "ended_at": null,
    })
    .to_string();
    let api = MockApi::start(body);
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(
            "error: The conversation is too long for the AI model. Start a new chat instead of continuing this one.",
        ))
        .stderr(predicates::str::contains("Error in background stream task").not());
}

#[test]
fn ca_cli_12_required_approval_exits_5() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", status_body("required_approval", "", "")),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .assert()
        .code(5)
        .stdout("")
        .stderr(predicates::str::contains("Open the run in your browser"))
        .stderr(predicates::str::contains(format!(
            "continue_with={CONV_ID} web_url=https://app.example.com/c/{CONV_ID}"
        )));
    assert_eq!(api.requests().len(), 2);
}

#[cfg(unix)]
fn chat_approval_body(tool_call_id: &str, decidable: bool) -> String {
    serde_json::json!({
        "run_id": RUN_ID,
        "status": "required_approval",
        "web_url": format!("https://app.example.com/c/{CONV_ID}"),
        "pending": {
            "tool_call_id": tool_call_id,
            "tool_name": "Update a note",
            "reason": "The run needs approval to edit your note.",
            "arguments": format!("Change {tool_call_id}"),
            "decidable": decidable,
        },
    })
    .to_string()
}

#[cfg(unix)]
fn chat_prompt_on_a_tty(api: &RecordingApi, answers: &[u8]) -> (u32, String) {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_cloudthinker"));
    cmd.args(["chat", "-p", "update a note", "--timeout", "12"]);
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token");
    cmd.env("CLOUDTHINKER_URL", &api.base_url);
    cmd.env("CLOUDTHINKER_NO_UPDATE_CHECK", "1");
    cmd.env_remove("CLOUDTHINKER_WORKSPACE");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut writer = pair.master.take_writer().unwrap();
    writer.write_all(answers).unwrap();

    let mut output = Vec::new();
    let reader = pair.master.try_clone_reader().unwrap();
    let _ = reader.take(MAX_PTY_OUTPUT).read_to_end(&mut output);
    let status = child.wait().unwrap();
    (
        status.exit_code(),
        String::from_utf8_lossy(&output).into_owned(),
    )
}

#[cfg(unix)]
#[test]
fn chat_terminal_records_each_decision_once_and_keeps_waiting() {
    let parked = || status_body("required_approval", "", "");
    let decision =
        |decision| serde_json::json!({"run_id": RUN_ID, "decision": decision}).to_string();
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", parked()),
        ("200 OK", chat_approval_body("first", true)),
        ("202 Accepted", decision("approve")),
        ("200 OK", parked()),
        ("200 OK", chat_approval_body("first", true)),
        ("200 OK", parked()),
        ("200 OK", chat_approval_body("second", true)),
        ("202 Accepted", decision("decline")),
        (
            "200 OK",
            status_body("succeeded", "One change applied.", ""),
        ),
    ]);
    let (status, output) = chat_prompt_on_a_tty(&api, b"y\nn\n");
    assert_eq!(status, 0, "{output}");
    assert_eq!(output.matches("Approve [y]").count(), 2);
    assert!(output.contains("Change first"));
    assert!(output.contains("Change second"));
    assert!(output.contains("One change applied."));
    let requests = api.requests();
    let decision_path = format!("POST /api/v1/agent-cli/runs/{RUN_ID}/decision ");
    let posted: Vec<_> = requests
        .iter()
        .filter(|request| request.starts_with(&decision_path))
        .map(|request| request.split("\r\n\r\n").nth(1).unwrap())
        .collect();
    assert_eq!(
        posted,
        [
            r#"{"tool_call_id":"first","decision":"approve"}"#,
            r#"{"tool_call_id":"second","decision":"decline"}"#,
        ],
    );
}

fn posted_decisions(api: &RecordingApi) -> Vec<String> {
    let decision_path = format!("POST /api/v1/agent-cli/runs/{RUN_ID}/decision ");
    api.requests()
        .iter()
        .filter(|request| request.starts_with(&decision_path))
        .map(|request| request.split("\r\n\r\n").nth(1).unwrap().to_owned())
        .collect()
}

#[cfg(unix)]
#[test]
fn chat_terminal_declines_and_tells_the_agent_what_to_do() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", status_body("required_approval", "", "")),
        ("200 OK", chat_approval_body("first", true)),
        (
            "202 Accepted",
            serde_json::json!({"run_id": RUN_ID, "decision": "decline"}).to_string(),
        ),
        ("200 OK", status_body("succeeded", "Used the database.", "")),
    ]);
    let (status, output) = chat_prompt_on_a_tty(&api, b"n Use the connected database.\n");
    assert_eq!(status, 0, "{output}");
    assert!(output.contains("Used the database."));
    assert_eq!(
        posted_decisions(&api),
        [
            r#"{"tool_call_id":"first","decision":"decline","message":"Use the connected database."}"#
        ],
    );
}

#[cfg(unix)]
#[test]
fn chat_terminal_says_why_a_message_was_refused_and_asks_again() {
    let refusal = "Detected credentials in your message. Redact them.";
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", status_body("required_approval", "", "")),
        ("200 OK", chat_approval_body("first", true)),
        (
            "422 Unprocessable Entity",
            serde_json::json!({"detail": refusal}).to_string(),
        ),
        ("200 OK", status_body("required_approval", "", "")),
        ("200 OK", chat_approval_body("first", true)),
        (
            "202 Accepted",
            serde_json::json!({"run_id": RUN_ID, "decision": "decline"}).to_string(),
        ),
        ("200 OK", status_body("succeeded", "Used the database.", "")),
    ]);
    let (status, output) =
        chat_prompt_on_a_tty(&api, b"n use token abc\nn use the connected database\n");
    assert_eq!(status, 0, "{output}");
    assert!(output.contains(refusal), "{output}");
    assert_eq!(
        posted_decisions(&api),
        [
            r#"{"tool_call_id":"first","decision":"decline","message":"use token abc"}"#,
            r#"{"tool_call_id":"first","decision":"decline","message":"use the connected database"}"#,
        ],
    );
}

#[cfg(unix)]
#[test]
fn chat_terminal_says_why_the_agent_cannot_take_a_message_now() {
    let refusal = "A shared agent is answering.";
    for (status_line, polls) in [("409 Conflict", 1), ("404 Not Found", 0)] {
        let mut responses = vec![
            ("202 Accepted", submitted_body()),
            ("200 OK", status_body("required_approval", "", "")),
            ("200 OK", chat_approval_body("first", true)),
            (
                status_line,
                serde_json::json!({"detail": refusal}).to_string(),
            ),
        ];
        for _ in 0..polls {
            responses.push(("200 OK", status_body("required_approval", "", "")));
            responses.push(("200 OK", chat_approval_body("first", true)));
        }
        let api = RecordingApi::start(responses);
        let (status, output) = chat_prompt_on_a_tty(&api, b"n use the replica\n");
        assert_eq!(status, 5, "{output}");
        assert!(output.contains(refusal), "{output}");
    }
}

#[test]
fn chat_decline_sends_the_reason_to_the_agent() {
    let api = RecordingApi::start(vec![
        ("200 OK", chat_approval_body("first", true)),
        (
            "202 Accepted",
            serde_json::json!({"run_id": RUN_ID, "decision": "decline"}).to_string(),
        ),
    ]);
    cli(&api.base_url)
        .args(["chat", "decline", RUN_ID])
        .args(["--reason", "Use the connected database."])
        .assert()
        .success()
        .stdout(predicates::str::contains("Declined."));
    assert_eq!(
        posted_decisions(&api),
        [
            r#"{"tool_call_id":"first","decision":"decline","message":"Use the connected database."}"#
        ],
    );
}

#[test]
fn chat_decline_leaves_a_run_alone_when_nothing_can_be_declined_here() {
    let idle = serde_json::json!({
        "run_id": RUN_ID,
        "status": "running",
        "web_url": null,
        "pending": null,
    });
    for (body, code, line) in [
        (idle.to_string(), 1, "is not waiting on an approval"),
        (
            chat_approval_body("browser-only", false),
            5,
            "can only be decided in the browser",
        ),
    ] {
        let api = RecordingApi::start(vec![("200 OK", body)]);
        cli(&api.base_url)
            .args(["chat", "decline", RUN_ID])
            .assert()
            .code(code)
            .stderr(predicates::str::contains(line));
        assert!(posted_decisions(&api).is_empty());
    }
}

#[cfg(unix)]
#[test]
fn chat_terminal_prints_the_server_line_when_approval_is_refused() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", status_body("required_approval", "", "")),
        ("200 OK", chat_approval_body("first", true)),
        (
            "403 Forbidden",
            serde_json::json!({
                "detail": "Only members of the Platform approvers group can decide this request."
            })
            .to_string(),
        ),
    ]);
    let (status, output) = chat_prompt_on_a_tty(&api, b"y\n");
    assert_eq!(status, 5, "{output}");
    assert!(
        output.contains("Only members of the Platform approvers group can decide this request.")
    );
    assert!(output.contains("Ask someone with approval access to open the run."));
}

#[cfg(unix)]
#[test]
fn chat_terminal_leaves_browser_only_requests_for_the_browser() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submitted_body()),
        ("200 OK", status_body("required_approval", "", "")),
        ("200 OK", chat_approval_body("browser-only", false)),
    ]);
    let (status, output) = chat_prompt_on_a_tty(&api, b"y\n");
    assert_eq!(status, 5, "{output}");
    assert!(output.contains("Open the run in your browser"));
    assert!(!output.contains("Approve [y]"));
    assert_eq!(api.requests().len(), 3);
}

#[test]
fn ca_cli_16_status_of_terminal_run_exits_0() {
    let api = MockApi::start(status_body("succeeded", "cached answer", ""));
    cli(&api.base_url)
        .args(["chat", "status", RUN_ID])
        .assert()
        .success()
        .stdout(predicates::str::contains("succeeded"))
        .stdout(predicates::str::contains("cached answer"));
}

#[test]
fn chat_uses_the_selected_saved_workspace_login_to_start_and_read_runs() {
    let home = tempfile::tempdir().unwrap();
    let run = serde_json::json!({
        "run_id": RUN_ID,
        "conversation_id": CONV_ID,
        "status": "succeeded",
        "answer": "workspace reply",
        "web_url": format!("https://app.example.com/c/{CONV_ID}"),
    });
    let api = RecordingApi::start(vec![
        ("202 Accepted", run.to_string()),
        ("200 OK", run.to_string()),
        ("200 OK", "[]".into()),
    ]);
    seed_credentials(
        home.path(),
        &api.base_url,
        Some(PROD_WORKSPACE),
        &[
            (DEV_WORKSPACE, "Dev", FAR_FUTURE),
            (PROD_WORKSPACE, "Prod", FAR_FUTURE),
        ],
    );

    stored_login_cli(&api.base_url, home.path())
        .args(["--workspace", "Dev", "chat", "-p", "Say hello"])
        .assert()
        .success()
        .stdout("workspace reply\n");
    stored_login_cli(&api.base_url, home.path())
        .args(["--workspace", "Dev", "chat", "ls", "--limit", "1", "--json"])
        .assert()
        .success();

    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].starts_with("POST /api/v1/cli/runs "));
    assert!(requests[1].starts_with(&format!("GET /api/v1/cli/runs/{RUN_ID} ")));
    assert!(requests[2].starts_with("GET /api/v1/cli/runs?limit=1 "));
    for request in &requests {
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer access-dev")
        );
    }
    let (_, body) = requests[0].split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(payload["prompt"], "Say hello");
    assert_eq!(payload["selection"]["option_id"], "mode:pro");
    assert!(uuid::Uuid::parse_str(payload["idempotency_key"].as_str().unwrap()).is_ok());
}

#[test]
fn chat_without_prompt_is_usage_error() {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token")
        .arg("chat")
        .assert()
        .code(2);
}

#[test]
fn ca_cont_12_continue_requires_a_value() {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token")
        .args(["chat", "-p", "hello", "--continue"])
        .assert()
        .code(2);
}

#[test]
fn continue_run_id_resolves_then_submits_same_conversation() {
    let api = RecordingApi::start(vec![
        ("200 OK", status_body("succeeded", "old answer", "")),
        ("202 Accepted", submitted_body()),
    ]);
    cli(&api.base_url)
        .args([
            "chat",
            "-p",
            "follow up",
            "--continue",
            RUN_ID,
            "--no-wait",
            "--json",
        ])
        .assert()
        .success();

    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with(&format!(
        "GET /api/public/v1/workspaces/{RUN_ID}/chat/runs/{RUN_ID} "
    )));
    assert!(requests[1].starts_with(&format!(
        "POST /api/public/v1/workspaces/{RUN_ID}/chat/runs "
    )));
    assert!(requests[1].contains(&format!(r#""conversation_id":"{CONV_ID}""#)));
}

#[test]
fn continue_conversation_id_falls_through_404_then_submits_it() {
    let api = RecordingApi::start(vec![
        (
            "404 Not Found",
            serde_json::json!({"detail": "Run not found"}).to_string(),
        ),
        ("202 Accepted", submitted_body()),
    ]);
    cli(&api.base_url)
        .args([
            "chat",
            "-p",
            "follow up",
            "--continue",
            CONV_ID,
            "--no-wait",
        ])
        .assert()
        .success();

    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with(&format!(
        "GET /api/public/v1/workspaces/{RUN_ID}/chat/runs/{CONV_ID} "
    )));
    assert!(requests[1].contains(&format!(r#""conversation_id":"{CONV_ID}""#)));
}

#[test]
fn a_busy_continue_follows_the_run_it_joined() {
    let api = RecordingApi::start(vec![
        (
            "404 Not Found",
            serde_json::json!({"detail": "Run not found"}).to_string(),
        ),
        (
            "201 Created",
            serde_json::json!({
                "id": RUN_ID,
                "conversation_id": CONV_ID,
                "status": "running",
                "url": format!("https://app.example.com/c/{CONV_ID}"),
                "delivered": "steer",
            })
            .to_string(),
        ),
        ("200 OK", status_body("succeeded", "redirected answer", "")),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "use staging", "--continue", CONV_ID])
        .assert()
        .success()
        .stdout("redirected answer\n")
        .stderr(predicates::str::contains(format!(
            "Delivered to run {RUN_ID}"
        )));
    let requests = api.requests();
    assert!(!requests[1].contains("when_busy"));
    assert!(requests[2].starts_with(&format!(
        "GET /api/public/v1/workspaces/{RUN_ID}/chat/runs/{RUN_ID} "
    )));
}

#[test]
fn a_busy_continue_that_must_fail_names_the_active_run() {
    let reason = format!(
        "A reply is still running in this conversation (run {RUN_ID}). Follow it with `cloudthinker chat status {RUN_ID} --wait`."
    );
    let api = RecordingApi::start(vec![
        (
            "404 Not Found",
            serde_json::json!({"detail": "Run not found"}).to_string(),
        ),
        (
            "409 Conflict",
            serde_json::json!({"error": {
                "code": "conversation_busy",
                "message": reason,
                "retryable": false,
            }})
            .to_string(),
        ),
    ]);
    cli(&api.base_url)
        .args([
            "chat",
            "-p",
            "use staging",
            "--continue",
            CONV_ID,
            "--when-busy",
            "fail",
        ])
        .assert()
        .code(1)
        .stdout("")
        .stderr(format!("error: {reason} [code: conversation_busy]\n"));
    let requests = api.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains(r#""when_busy":"fail""#));
}

#[test]
fn another_conflict_on_a_continue_keeps_its_own_code() {
    let api = RecordingApi::start(vec![
        (
            "404 Not Found",
            serde_json::json!({"detail": "Run not found"}).to_string(),
        ),
        (
            "409 Conflict",
            serde_json::json!({"error": {
                "code": "idempotency_running",
                "message": "The first request with this key is still running.",
                "retryable": false,
            }})
            .to_string(),
        ),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "use staging", "--continue", CONV_ID])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains("[code: idempotency_running]"))
        .stderr(predicates::str::contains("conversation_busy").not());
}

#[test]
fn a_busy_continue_into_a_browser_reply_points_to_the_browser() {
    let url = format!("https://app.example.com/c/{CONV_ID}");
    for (json, no_wait) in [(false, false), (true, false), (false, true), (true, true)] {
        let home = tempfile::tempdir().unwrap();
        let api = RecordingApi::start(vec![
            (
                "404 Not Found",
                serde_json::json!({"detail": "Run not found"}).to_string(),
            ),
            (
                "202 Accepted",
                serde_json::json!({
                    "run_id": null,
                    "conversation_id": CONV_ID,
                    "status": "running",
                    "web_url": url,
                    "delivered": "steer",
                })
                .to_string(),
            ),
        ]);
        seed_credentials(
            home.path(),
            &api.base_url,
            Some(PROD_WORKSPACE),
            &[(PROD_WORKSPACE, "Prod", FAR_FUTURE)],
        );
        let mut command = stored_login_cli(&api.base_url, home.path());
        command.args(["chat", "-p", "use staging", "--continue", CONV_ID]);
        if json {
            command.arg("--json");
        }
        if no_wait {
            command.arg("--no-wait");
        }
        let finished = command
            .assert()
            .code(8)
            .stderr(predicates::str::contains(url.as_str()));
        if json {
            finished
                .stdout(predicates::str::contains(r#""run_id": null"#))
                .stdout(predicates::str::contains(r#""delivered": "steer""#));
        } else {
            finished.stdout("");
        }
        let requests = api.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains(r#""when_busy":"steer""#));
    }
}

#[test]
fn continue_unknown_id_reports_conversation_or_run_not_found() {
    let api = RecordingApi::start(vec![
        (
            "404 Not Found",
            serde_json::json!({"detail": "Run not found"}).to_string(),
        ),
        (
            "404 Not Found",
            serde_json::json!({"detail": "Conversation not found"}).to_string(),
        ),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "follow up", "--continue", RUN_ID, "--no-wait"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains("conversation or run not found"))
        .stderr(predicates::str::contains("cloudthinker whoami"))
        .stderr(predicates::str::contains(
            "cloudthinker workspace use <workspace>",
        ));
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn chat_status_of_an_unknown_run_names_the_workspace_switch() {
    let api = RecordingApi::start(vec![(
        "404 Not Found",
        serde_json::json!({"detail": "Run not found"}).to_string(),
    )]);
    cli(&api.base_url)
        .args(["chat", "status", RUN_ID])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(format!(
            "run not found: {RUN_ID}"
        )))
        .stderr(predicates::str::contains(
            "cloudthinker workspace use <workspace>",
        ));
}

#[test]
fn ca_cont_8_no_wait_prints_submitted_envelope_without_polling() {
    let api = RecordingApi::start(vec![("202 Accepted", submitted_body())]);
    let output = cli(&api.base_url)
        .args(["chat", "-p", "fan out", "--no-wait", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["run_id"], RUN_ID);
    assert_eq!(value["conversation_id"], CONV_ID);
    assert_eq!(value["status"], "pending");
    assert_eq!(api.requests().len(), 1);
}

#[test]
fn ca_cli_submit_sends_the_public_run_body() {
    let api = RecordingApi::start(vec![("202 Accepted", submitted_body())]);
    cli(&api.base_url)
        .args(["chat", "-p", "hello", "--no-wait", "--json"])
        .assert()
        .success();
    let requests = api.requests();
    let (_, body) = requests[0].split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body, serde_json::json!({"prompt": "hello"}));
    assert!(requests[0].starts_with(&format!(
        "POST /api/public/v1/workspaces/{RUN_ID}/chat/runs "
    )));
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("idempotency-key: ")
    );
}

#[test]
fn ca_cont_9_status_wait_polls_until_terminal() {
    let api = RecordingApi::start(vec![
        ("200 OK", status_body("pending", "", "")),
        ("200 OK", status_body("succeeded", "collected answer", "")),
    ]);
    cli(&api.base_url)
        .args(["chat", "status", RUN_ID, "--wait"])
        .assert()
        .success()
        .stdout("collected answer\n");
    assert_eq!(api.requests().len(), 2);
}

fn list_body() -> String {
    format!(
        r#"{{"items":[{{"id":"{RUN_ID}","conversation_id":"{CONV_ID}","status":"succeeded","prompt_preview":"audit production","created_at":"2026-08-06T10:00:00Z","url":"https://app.example.com/c/{CONV_ID}"}}],"next_cursor":null}}"#
    )
}

#[test]
fn chat_ls_renders_table_and_filter_query() {
    let api = RecordingApi::start(vec![("200 OK", list_body())]);
    cli(&api.base_url)
        .args(["chat", "ls", "--conversation", CONV_ID, "--limit", "1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("audit production"))
        .stdout(predicates::str::contains(RUN_ID));
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains(&format!("conversation_id={CONV_ID}")));
    assert!(requests[0].contains("limit=1"));
}

#[test]
fn chat_ls_json_and_empty_list_exit_zero() {
    let populated = MockApi::start(list_body());
    let output = cli(&populated.base_url)
        .args(["chat", "ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value[0]["prompt_preview"], "audit production");

    let empty = MockApi::start(r#"{"items":[],"next_cursor":null}"#.into());
    cli(&empty.base_url)
        .args(["chat", "ls"])
        .assert()
        .success()
        .stdout("")
        .stderr(predicates::str::contains(
            "No headless runs yet. Start one with: cloudthinker chat -p",
        ));
}

const UPDATE_APP: &str = "cloudthinker-cli";
const INSTALLER: &str = if cfg!(windows) {
    "cloudthinker-cli-installer.ps1"
} else {
    "cloudthinker-cli-installer.sh"
};
const REINSTALL: &str = if cfg!(windows) {
    "powershell -ExecutionPolicy Bypass -c \"irm https://cloudthinker.io/install.ps1 | iex\""
} else {
    "curl -fsSL https://cloudthinker.io/install.sh | sh"
};

fn installer_path(tag: &str) -> String {
    format!("{PUBLIC_RELEASE_PATH}/download/{tag}/{INSTALLER}")
}

fn installer_signature(tag: &str, script: &str) -> String {
    support::release_signature::sign(
        script.as_bytes(),
        &format!("cloudthinker-release {tag} {INSTALLER}"),
    )
}

fn release_object(mock_base: &str, tag: &str, prerelease: bool) -> String {
    let installer = installer_path(tag);
    format!(
        r#"{{"tag_name":"{tag}","name":"{tag}","url":"{mock_base}/releases/{tag}","assets":[{{"name":"{INSTALLER}","url":"{mock_base}{installer}","browser_download_url":"{mock_base}{installer}"}},{{"name":"{INSTALLER}.minisig","url":"{mock_base}{installer}.minisig","browser_download_url":"{mock_base}{installer}.minisig"}}],"prerelease":{prerelease}}}"#
    )
}

fn release_body(mock_base: &str, tag: &str) -> String {
    release_object(mock_base, tag, false)
}

fn releases_list_body(mock_base: &str, releases: &[(&str, bool)]) -> String {
    let items: Vec<String> = releases
        .iter()
        .map(|(tag, prerelease)| release_object(mock_base, tag, *prerelease))
        .collect();
    format!("[{}]", items.join(","))
}

fn write_receipt(tag: &str, version: &str, install_prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ct-update-receipt-{}-{tag}-{}",
        std::process::id(),
        version.replace('.', "_")
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let install_prefix = install_prefix.replace('\\', "\\\\");
    let receipt = format!(
        r#"{{"binaries":["cloudthinker"],"install_prefix":"{install_prefix}","provider":{{"source":"cargo-dist","version":"0.32.0"}},"source":{{"release_type":"github","owner":"cloudthinker-ai","name":"{UPDATE_APP}","app_name":"{UPDATE_APP}"}},"version":"{version}"}}"#
    );
    std::fs::write(dir.join(format!("{UPDATE_APP}-receipt.json")), receipt).unwrap();
    dir
}

fn real_install_prefix() -> String {
    let bin = assert_cmd::cargo::cargo_bin("cloudthinker");
    bin.parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

struct MockReleases {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    listener: Option<TcpListener>,
}

struct ReleaseInstaller {
    tag: String,
    prerelease: bool,
    installer_path: String,
    signature_path: String,
    script: String,
    signature: Option<String>,
}

impl ReleaseInstaller {
    fn new(tag: &str, prerelease: bool, script: String, signature: Option<String>) -> Self {
        let installer_path = installer_path(tag);
        let signature_path = format!("{installer_path}.minisig");
        Self {
            tag: tag.to_owned(),
            prerelease,
            installer_path,
            signature_path,
            script,
            signature,
        }
    }

    fn signed(tag: &str, prerelease: bool, script: String) -> Self {
        let signature = installer_signature(tag, &script);
        Self::new(tag, prerelease, script, Some(signature))
    }
}

const ADVISORY_PATH: &str =
    "/cloudthinker-ai/cloudthinker-cli/releases/download/advisories/revoked.json";
const ADVISORY_SIGNATURE_PATH: &str =
    "/cloudthinker-ai/cloudthinker-cli/releases/download/advisories/revoked.json.minisig";
const ADVISORY_REASON: &str = "This release has a startup issue.";

struct SignedAdvisory {
    body: String,
    signature: String,
}

impl SignedAdvisory {
    fn new(issued_at: u64, withdrawn: Option<(&str, &str)>) -> Self {
        let versions = withdrawn.map_or_else(
            || "{}".into(),
            |(version, safe)| {
                format!(
                    r#"{{"{version}":{{"safe_version":"{safe}","reason":"{ADVISORY_REASON}"}}}}"#
                )
            },
        );
        let body = format!(r#"{{"issued_at":{issued_at},"versions":{versions}}}"#);
        let signature = support::release_signature::sign(
            body.as_bytes(),
            "cloudthinker-advisories revoked.json",
        );
        Self { body, signature }
    }
}

impl MockReleases {
    fn start(tag: &str, installer_script: String) -> Self {
        let assets = [ReleaseInstaller::signed(tag, false, installer_script)];
        Self::start_with_assets(assets, None)
    }

    fn start_two(stable_tag: &str, prerelease_tag: &str, installer_script: String) -> Self {
        let assets = [
            ReleaseInstaller::signed(stable_tag, false, installer_script.clone()),
            ReleaseInstaller::signed(prerelease_tag, true, installer_script),
        ];
        Self::start_with_assets(assets, None)
    }

    fn start_with_assets<const N: usize>(
        assets: [ReleaseInstaller; N],
        advisory: Option<SignedAdvisory>,
    ) -> Self {
        let mock = MockReleases::bind();
        let stable = assets.iter().find(|asset| !asset.prerelease).unwrap();
        let stable_body = release_body(&mock.base_url, &stable.tag);
        let tags = assets
            .each_ref()
            .map(|asset| (asset.tag.as_str(), asset.prerelease));
        let list_body = releases_list_body(&mock.base_url, &tags);
        let release_objects = assets.each_ref().map(|asset| {
            let route = format!("/releases/tags/{}", asset.tag);
            let body = release_object(&mock.base_url, &asset.tag, asset.prerelease);
            (route, body)
        });
        mock.serve(move |request| {
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            if path == ADVISORY_PATH
                && let Some(advisory) = &advisory
            {
                return ("200 OK".into(), advisory.body.clone(), "application/json");
            }
            if path == ADVISORY_SIGNATURE_PATH
                && let Some(advisory) = &advisory
            {
                return ("200 OK".into(), advisory.signature.clone(), "text/plain");
            }
            if path.starts_with("/api/v3/repos/") {
                if path.ends_with("/releases/latest") {
                    return ("200 OK".into(), stable_body.clone(), "application/json");
                }
                if let Some((_, body)) = release_objects
                    .iter()
                    .find(|(route, _)| path.ends_with(route))
                {
                    return ("200 OK".into(), body.clone(), "application/json");
                }
                if path.ends_with("/releases") {
                    return ("200 OK".into(), list_body.clone(), "application/json");
                }
            }
            for asset in &assets {
                if path == asset.installer_path {
                    return ("200 OK".into(), asset.script.clone(), "text/plain");
                }
                if path == asset.signature_path
                    && let Some(signature) = &asset.signature
                {
                    return ("200 OK".into(), signature.clone(), "text/plain");
                }
            }
            ("404 Not Found".into(), String::new(), "text/plain")
        })
    }

    fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            base_url: format!("http://{addr}"),
            stop: Arc::new(AtomicBool::new(false)),
            handle: None,
            listener: Some(listener),
        }
    }

    fn serve(
        mut self,
        route: impl Fn(&str) -> (String, String, &'static str) + Send + 'static,
    ) -> Self {
        let listener = self.listener.take().unwrap();
        let stop_thread = self.stop.clone();
        self.handle = Some(std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let data = read_request(&mut socket);
                        let request = String::from_utf8_lossy(&data);
                        let first_line = request.lines().next().unwrap_or_default();
                        let (status, body, content_type) = route(first_line.trim());
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                        let _ = socket.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        }));
        self
    }
}

impl Drop for MockReleases {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn update_cli(receipt_dir: &std::path::Path, releases: &MockReleases, marker: &str) -> Command {
    update_cli_at(receipt_dir, &releases.base_url, marker)
}

fn update_cli_at(receipt_dir: &std::path::Path, release_base: &str, marker: &str) -> Command {
    let mut cmd = Command::cargo_bin("cloudthinker").unwrap();
    cmd.env("AXOUPDATER_CONFIG_PATH", receipt_dir)
        .env("CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL", release_base)
        .env("CT_UPDATE_TEST_MARKER", marker)
        .env("CLOUDTHINKER_CLI_NO_REPORTS", "1")
        .env("HOME", fresh_home("update"))
        .env_remove("CLOUDTHINKER_URL")
        .env_remove("NO_COLOR");
    cmd
}

const INSTALLER_NOISE: &str = "installing to /home/dev/.local/bin";

fn marker_installer_script() -> String {
    format!(
        "#!/bin/sh\ntouch \"$CT_UPDATE_TEST_MARKER\"\necho '{INSTALLER_NOISE}'\necho '{INSTALLER_NOISE}' >&2\n"
    )
}

fn marker_path(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("ct-update-marker-{}-{name}", std::process::id()))
        .to_str()
        .unwrap()
        .to_string()
}

const PUBLIC_RELEASE_PATH: &str = "/cloudthinker-ai/cloudthinker-cli/releases";

async fn limit_release_api(server: &wiremock::MockServer, status: u16, requests: u64) {
    wiremock::Mock::given(wiremock::matchers::path_regex("^/api/v3/repos/"))
        .respond_with(wiremock::ResponseTemplate::new(status))
        .expect(requests)
        .mount(server)
        .await;
}

#[cfg(unix)]
async fn mount_signed_installer(server: &wiremock::MockServer, tag: &str) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let asset = ReleaseInstaller::signed(tag, false, marker_installer_script());
    Mock::given(method("GET"))
        .and(path(asset.installer_path))
        .respond_with(ResponseTemplate::new(200).set_body_string(asset.script))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(asset.signature_path))
        .respond_with(ResponseTemplate::new(200).set_body_string(asset.signature.unwrap()))
        .expect(1)
        .mount(server)
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn ca_up_19_the_installer_link_works_when_the_release_api_is_limited() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    limit_release_api(&server, 403, 0).await;
    let installer = format!("{PUBLIC_RELEASE_PATH}/download/v0.13.10/{INSTALLER}");
    Mock::given(method("HEAD"))
        .and(path(format!(
            "{PUBLIC_RELEASE_PATH}/latest/download/{INSTALLER}"
        )))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", installer.as_str()))
        .expect(1)
        .mount(&server)
        .await;
    mount_signed_installer(&server, "v0.13.10").await;

    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("installed");
    let receipt_dir = write_receipt("up19", "0.13.9", &real_install_prefix());
    update_cli_at(&receipt_dir, &server.uri(), marker.to_str().unwrap())
        .env("GITHUB_TOKEN", "fixture-token")
        .args(["update", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("0.13.10"));
    assert!(marker.is_file());
    for request in server.received_requests().await.unwrap() {
        assert!(!request.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn ca_up_20_rate_limits_show_one_recovery_command() {
    for status in [403, 429] {
        let server = wiremock::MockServer::start().await;
        limit_release_api(&server, status, 2).await;
        let receipt_dir = write_receipt("up20", "0.13.9", &real_install_prefix());
        let result = update_cli_at(&receipt_dir, &server.uri(), "")
            .args(["update", "--json"])
            .assert()
            .code(1)
            .stdout("");
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| !line.contains("environment variable"))
            .collect();
        assert_eq!(
            lines,
            [format!(
                "error: GitHub is limiting update checks from your network. Run: {REINSTALL}"
            )]
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ca_up_21_startup_and_update_find_the_same_prerelease_without_the_api() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockApi::start(WHOAMI_BODY.into());
    let server = MockServer::start().await;
    limit_release_api(&server, 403, 0).await;
    let tag = newer_tag();
    let version = format!("{}-dev.1", tag.trim_start_matches('v'));
    let feed = format!(
        "<feed xmlns=\"http://www.w3.org/2005/Atom\"><entry><id>tag:github.com,2008:Repository/1/v{version}</id></entry><entry><id>tag:github.com,2008:Repository/1/v{RUNNING_VERSION}</id></entry></feed>"
    );
    Mock::given(method("GET"))
        .and(path(format!("{PUBLIC_RELEASE_PATH}.atom")))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .expect(2)
        .mount(&server)
        .await;
    let installer = format!("{PUBLIC_RELEASE_PATH}/download/v{version}/{INSTALLER}");
    Mock::given(method("HEAD"))
        .and(path(installer.as_str()))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    mount_signed_installer(&server, &format!("v{version}")).await;

    let receipt_dir = write_receipt("up21", RUNNING_VERSION, &real_install_prefix());
    let home = tempfile::tempdir().unwrap();
    let output = binary_on_a_tty(
        &assert_cmd::cargo::cargo_bin("cloudthinker"),
        &["agent"],
        b"n\n",
        &api,
        &server.uri(),
        &receipt_dir,
        home.path(),
    );
    assert!(output.contains("argv: "));
    assert_eq!(read_cache(home.path())["latest_version"], version.as_str());

    let marker = home.path().join("installed");
    update_cli_at(&receipt_dir, &server.uri(), marker.to_str().unwrap())
        .env("CLOUDTHINKER_URL", &api.base_url)
        .arg("update")
        .assert()
        .success()
        .stdout(format!(
            "Updated cloudthinker from {RUNNING_VERSION} to {version}\n"
        ));
    assert!(marker.is_file());
}

#[test]
fn ca_up_22_invalid_signatures_refuse_without_running_the_installer() {
    let tag = newer_tag();
    let script = marker_installer_script();
    let valid_signature = installer_signature(&tag, &script);
    let other_key = support::release_signature::sign_with_other_key(
        script.as_bytes(),
        &format!("cloudthinker-release {tag} {INSTALLER}"),
    );
    let other_version = installer_signature(&format!("{tag}-dev.1"), &script);
    let cases = [
        ("missing", script.clone(), None),
        ("malformed", script.clone(), Some("not a signature".into())),
        ("wrong-key", script.clone(), Some(other_key)),
        ("wrong-version", script.clone(), Some(other_version)),
        (
            "tampered",
            format!("{script}echo tampered\n"),
            Some(valid_signature),
        ),
    ];

    for (case, script, signature) in cases {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("installed");
        let asset = ReleaseInstaller::new(&tag, false, script, signature);
        let releases = MockReleases::start_with_assets([asset], None);
        let receipt = write_receipt(case, RUNNING_VERSION, &real_install_prefix());
        let result = update_cli(&receipt, &releases, marker.to_str().unwrap())
            .args(["update", "--json"])
            .assert()
            .code(1)
            .stdout("");
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        let visible_errors: Vec<_> = stderr
            .lines()
            .filter(|line| !line.contains("environment variable"))
            .collect();
        assert_eq!(
            visible_errors,
            [
                "error: Could not verify this CloudThinker installer. Try again or pick a signed release."
            ],
            "{case}",
        );
        assert!(!marker.exists(), "{case}");
    }
}

#[test]
fn ca_up_23_only_an_explicit_version_can_install_an_unsigned_legacy_release() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("installed");
    let marker = marker.to_str().unwrap();
    let asset = ReleaseInstaller::new("v0.13.8", false, marker_installer_script(), None);
    let releases = MockReleases::start_with_assets([asset], None);
    let receipt = write_receipt("legacy", "0.13.7", &real_install_prefix());

    update_cli(&receipt, &releases, marker)
        .args(["update", "--json"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(
            "Could not verify this CloudThinker installer.",
        ));
    assert!(!std::path::Path::new(marker).exists());

    let result = update_cli(&receipt, &releases, marker)
        .args(["update", "--version", "0.13.8", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains(r#""new_version": "0.13.8""#));
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    let visible_warnings: Vec<_> = stderr
        .lines()
        .filter(|line| !line.contains("environment variable"))
        .collect();
    assert_eq!(visible_warnings.len(), 1, "{stderr}");
    assert!(visible_warnings[0].contains("This older CloudThinker release is unsigned."));
    assert!(std::path::Path::new(marker).is_file());
}

#[cfg(unix)]
#[test]
fn ca_up_24_a_withdrawn_release_is_reported_and_update_installs_the_safe_downgrade() {
    let safe = "0.13.8";
    let notice = withdrawal_notice(safe);
    let safe_asset =
        ReleaseInstaller::signed(&format!("v{safe}"), false, marker_installer_script());
    let advisory = SignedAdvisory::new(now_unix(), Some((RUNNING_VERSION, safe)));
    let releases = MockReleases::start_with_assets([safe_asset], Some(advisory));
    let receipt = write_receipt("withdrawn", RUNNING_VERSION, &real_install_prefix());
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("installed");
    let api = MockApi::start(WHOAMI_BODY.into());

    let first = agent_on_a_tty(&api, &releases, &receipt, home.path());
    let second = agent_on_a_tty(&api, &releases, &receipt, home.path());
    assert!(first.contains("argv: "), "{first}");
    assert!(second.contains("argv: "), "{second}");
    assert_eq!(second.matches(&notice).count(), 1, "{second}");

    update_cli(&receipt, &releases, marker.to_str().unwrap())
        .env("HOME", home.path())
        .arg("update")
        .assert()
        .success()
        .stdout(format!(
            "Updated cloudthinker from {RUNNING_VERSION} to {safe}\n"
        ));
    assert!(marker.is_file());
}

fn withdrawal_notice(safe: &str) -> String {
    format!(
        "CloudThinker {RUNNING_VERSION} was withdrawn. {ADVISORY_REASON} Run cloudthinker update to install {safe}."
    )
}

#[tokio::test]
async fn ca_up_25_doctor_keeps_the_signed_advisory_after_a_replay_or_tampering() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let safe = "0.13.8";
    let issued_at = 4_102_444_800;
    let current = SignedAdvisory::new(issued_at, Some((RUNNING_VERSION, safe)));
    let stale = SignedAdvisory::new(issued_at - 1, None);
    let tampered = SignedAdvisory {
        body: format!(r#"{{"issued_at":{},"versions":{{}}}}"#, issued_at + 1),
        signature: stale.signature.clone(),
    };
    let current_server = MockServer::start().await;
    let stale_server = MockServer::start().await;
    let tampered_server = MockServer::start().await;
    let receipt = write_receipt("stale-advisory", RUNNING_VERSION, &real_install_prefix());
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    for (server, advisory, requests) in [
        (&current_server, current, 2),
        (&stale_server, stale, 1),
        (&tampered_server, tampered, 1),
    ] {
        for (asset_path, body) in [
            (ADVISORY_PATH, advisory.body),
            (ADVISORY_SIGNATURE_PATH, advisory.signature),
        ] {
            Mock::given(method("GET"))
                .and(path(asset_path))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(requests)
                .mount(server)
                .await;
        }
        if requests == 2 {
            update_cli_at(&receipt, &server.uri(), "")
                .env("HOME", home.path())
                .arg("update")
                .assert()
                .failure()
                .stderr(predicates::str::contains(withdrawal_notice(safe)));
        }
        let (_, report, _) = doctor_json(
            doctor_cli(&api.base_url, home.path())
                .env("AXOUPDATER_CONFIG_PATH", &receipt)
                .env("CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL", server.uri())
                .args(["doctor", "--json"]),
        );
        let release = top_check(&report, "release");
        assert_eq!(release["status"], "warn", "{release}");
        assert_eq!(release["summary"], withdrawal_notice(safe), "{release}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ca_up_26_an_unresponsive_advisory_server_does_not_hold_the_agent_start() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ADVISORY_PATH))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(12)))
        .expect(1)
        .mount(&server)
        .await;
    let receipt = write_receipt("advisory-offline", RUNNING_VERSION, &real_install_prefix());
    let api = MockApi::start(WHOAMI_BODY.into());
    let started = std::time::Instant::now();
    assert_silent_advisory_start("timeout", &api, &server.uri(), &receipt);
    assert!(started.elapsed() < Duration::from_secs(6));
}

#[cfg(unix)]
#[test]
fn ca_up_27_the_startup_offer_refuses_an_unsigned_installer() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let tag = newer_tag();
    let (binary, receipt) = installed_copy("up27");
    let installer = ReleaseInstaller::new(&tag, false, replacing_installer_script(&binary), None);
    let releases = MockReleases::start_with_assets([installer], None);
    let home = tempfile::tempdir().unwrap();
    seed_cache(home.path(), tag.trim_start_matches('v'), now_unix());

    let output = binary_on_a_tty(
        &binary,
        &["agent", "--", "--resume"],
        b"y\n",
        &api,
        &releases.base_url,
        &receipt,
        home.path(),
    );

    assert_eq!(
        output
            .matches("Could not verify this CloudThinker installer.")
            .count(),
        1,
        "{output}",
    );
    assert!(output.contains("argv: --resume"), "{output}");
    assert!(!output.contains("reexec argv:"), "{output}");
    std::fs::remove_dir_all(binary.parent().unwrap()).unwrap();
}

#[test]
fn ca_up_28_an_explicit_version_cannot_install_a_modern_unsigned_prerelease() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("installed");
    let stable = ReleaseInstaller::signed("v0.13.9", false, marker_installer_script());
    let unsigned = ReleaseInstaller::new("v0.13.9-dev.1", true, marker_installer_script(), None);
    let releases = MockReleases::start_with_assets([stable, unsigned], None);
    let receipt = write_receipt("modern-prerelease", "0.13.8", &real_install_prefix());

    update_cli(&receipt, &releases, marker.to_str().unwrap())
        .args(["update", "--version", "0.13.9-dev.1", "--json"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(
            "Could not verify this CloudThinker installer.",
        ));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn ca_up_29_unavailable_or_invalid_advisories_are_silent_at_startup() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockApi::start(WHOAMI_BODY.into());
    let receipt = write_receipt("invalid-advisory", RUNNING_VERSION, &real_install_prefix());
    let signed = SignedAdvisory::new(now_unix(), Some((RUNNING_VERSION, "0.13.8")));
    let invalid_json = format!("{} invalid", signed.body);
    let scenarios = [
        (
            "blocked",
            ResponseTemplate::new(403),
            ResponseTemplate::new(403),
        ),
        (
            "not found",
            ResponseTemplate::new(404),
            ResponseTemplate::new(404),
        ),
        (
            "corrupt JSON",
            ResponseTemplate::new(200).set_body_string(&invalid_json),
            ResponseTemplate::new(200).set_body_string(support::release_signature::sign(
                invalid_json.as_bytes(),
                "cloudthinker-advisories revoked.json",
            )),
        ),
        (
            "wrong key",
            ResponseTemplate::new(200).set_body_string(&signed.body),
            ResponseTemplate::new(200).set_body_string(
                support::release_signature::sign_with_other_key(
                    signed.body.as_bytes(),
                    "cloudthinker-advisories revoked.json",
                ),
            ),
        ),
        (
            "bad signature",
            ResponseTemplate::new(200).set_body_string(&signed.body),
            ResponseTemplate::new(200).set_body_string("broken signature"),
        ),
    ];
    for (scenario, body, signature) in scenarios {
        let server = MockServer::start().await;
        for (asset, response) in [(ADVISORY_PATH, body), (ADVISORY_SIGNATURE_PATH, signature)] {
            Mock::given(method("GET"))
                .and(path(asset))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        assert_silent_advisory_start(scenario, &api, &server.uri(), &receipt);
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let unavailable = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert_silent_advisory_start("connection refused", &api, &unavailable, &receipt);
}

#[cfg(unix)]
fn assert_silent_advisory_start(
    scenario: &str,
    api: &MockApi,
    release_base: &str,
    receipt: &std::path::Path,
) {
    let home = tempfile::tempdir().unwrap();
    let output = binary_on_a_tty(
        &assert_cmd::cargo::cargo_bin("cloudthinker"),
        &["agent"],
        b"n\n",
        api,
        release_base,
        receipt,
        home.path(),
    );
    assert!(output.contains("argv: "), "{scenario}: {output}");
    assert!(!output.contains("was withdrawn"), "{scenario}: {output}");
    assert!(
        !output.to_ascii_lowercase().contains("advisory"),
        "{scenario}: {output}",
    );
}

#[test]
fn ca_up_30_the_release_verifier_accepts_both_keys_and_all_asset_names() {
    let version = "0.13.9";
    let home = tempfile::tempdir().unwrap();
    let contents = b"release asset\n";
    for name in [
        "cloudthinker-cli-installer.sh",
        "cloudthinker-cli-installer.ps1",
        "cloudthinker-agent-sha256.sum",
    ] {
        let asset = home.path().join(name);
        let signature = home.path().join(format!("{name}.minisig"));
        std::fs::write(&asset, contents).unwrap();
        let comment = format!("cloudthinker-release v{version} {name}");

        verify_release_fixture(version, &asset).failure();
        std::fs::write(
            &signature,
            support::release_signature::sign_with_other_key(contents, &comment),
        )
        .unwrap();
        verify_release_fixture(version, &asset).failure();
        std::fs::write(
            &signature,
            support::release_signature::sign(contents, &comment),
        )
        .unwrap();
        verify_release_fixture(version, &asset).success();
        verify_release_fixture("0.13.10", &asset).failure();
        std::fs::write(
            &signature,
            support::release_signature::sign_with_next_key(contents, &comment),
        )
        .unwrap();
        verify_release_fixture(version, &asset).success();
        std::fs::write(&asset, b"changed release asset\n").unwrap();
        verify_release_fixture(version, &asset).failure();
    }
}

fn verify_release_fixture(version: &str, asset: &std::path::Path) -> assert_cmd::assert::Assert {
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("HOME", asset.parent().unwrap())
        .args(["update", "verify", "--version", version])
        .arg(asset)
        .assert()
}

#[test]
fn ca_up_1_update_available_installs_and_exits_0() {
    let marker = marker_path("up1");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up1", "0.13.9", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .arg("update")
        .assert()
        .success()
        .stdout("Updated cloudthinker from 0.13.9 to 0.13.10\n")
        .stderr(predicates::str::contains(INSTALLER_NOISE).not());
    assert!(
        std::path::Path::new(&marker).exists(),
        "installer must have run"
    );
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_15_a_failed_install_shows_the_installer_output() {
    let marker = marker_path("up15");
    let releases = MockReleases::start(
        "v0.13.10",
        "#!/bin/sh\necho 'disk is full' >&2\nexit 1\n".to_string(),
    );
    let receipt_dir = write_receipt("up15", "0.13.9", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .arg("update")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains("update failed"))
        .stderr(predicates::str::contains("disk is full"));
}

#[test]
fn ca_up_2_already_up_to_date_exits_0() {
    let marker = marker_path("up2");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up2", "0.13.10", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .arg("update")
        .assert()
        .success()
        .stdout("cloudthinker is already up to date\n");
    assert!(
        !std::path::Path::new(&marker).exists(),
        "installer must NOT run when up to date"
    );
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_3_missing_receipt_refuses_without_stdout() {
    let marker = marker_path("up3");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let empty_dir =
        std::env::temp_dir().join(format!("ct-update-receipt-{}-empty", std::process::id()));
    std::fs::create_dir_all(&empty_dir).unwrap();

    update_cli(&empty_dir, &releases, &marker)
        .arg("update")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(
            "cannot self-update this installation",
        ))
        .stderr(predicates::str::contains(REINSTALL));
    assert!(!std::path::Path::new(&marker).exists());
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_4_json_update_available_emits_envelope() {
    let marker = marker_path("up4");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up4", "0.13.9", &real_install_prefix());

    let assert = update_cli(&receipt_dir, &releases, &marker)
        .args(["update", "--json"])
        .assert()
        .success();
    let stdout = assert.get_output().stdout.clone();
    let envelope: serde_json::Value =
        serde_json::from_slice(&stdout).expect("stdout must be one JSON envelope");
    assert_eq!(envelope["updated"], true);
    assert_eq!(envelope["old_version"], "0.13.9");
    assert_eq!(envelope["new_version"], "0.13.10");
    assert!(
        std::path::Path::new(&marker).exists(),
        "installer must have run"
    );
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_5_json_up_to_date_emits_envelope() {
    let marker = marker_path("up5");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up5", "0.13.10", &real_install_prefix());

    let assert = update_cli(&receipt_dir, &releases, &marker)
        .args(["update", "--json"])
        .assert()
        .success();
    let stdout = assert.get_output().stdout.clone();
    let envelope: serde_json::Value =
        serde_json::from_slice(&stdout).expect("stdout must be one JSON envelope");
    assert_eq!(envelope["updated"], false);
    assert_eq!(envelope["old_version"], serde_json::Value::Null);
    assert_eq!(envelope["new_version"], serde_json::Value::Null);
    assert!(!std::path::Path::new(&marker).exists());
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_6_force_reinstalls_when_up_to_date() {
    let marker = marker_path("up6");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up6", "0.13.10", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .args(["update", "--force"])
        .assert()
        .success()
        .stdout("Updated cloudthinker from 0.13.10 to 0.13.10\n");
    assert!(
        std::path::Path::new(&marker).exists(),
        "installer must have run"
    );
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_7_exe_mismatch_refuses() {
    let marker = marker_path("up7");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up7", "0.13.9", "/nonexistent/install/prefix");

    update_cli(&receipt_dir, &releases, &marker)
        .arg("update")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(
            "the running binary does not match the install receipt",
        ));
    assert!(!std::path::Path::new(&marker).exists());
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_8_env_overrides_warn_on_stderr() {
    let marker = marker_path("up8");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start("v0.13.10", marker_installer_script());
    let receipt_dir = write_receipt("up8", "0.13.10", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .arg("update")
        .assert()
        .success()
        .stdout("cloudthinker is already up to date\n")
        .stderr(predicates::str::contains("AXOUPDATER_CONFIG_PATH"))
        .stderr(predicates::str::contains(
            "CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL",
        ));
    let _ = std::fs::remove_file(&marker);
}

#[cfg(unix)]
fn write_agent_stub(name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("ct-agent-stub-{}-{name}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("cloudthinker-agent");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         echo \"argv: $*\"\n\
         echo \"url: $CLOUDTHINKER_URL\"\n\
         echo \"bin: $CLOUDTHINKER_BIN\"\n\
         if [ -n \"$CLOUDTHINKER_WORKSPACE\" ]; then echo 'workspace: present'; else echo 'workspace: absent'; fi\n\
         if [ -n \"$CLOUDTHINKER_TOKEN\" ]; then echo 'token: present'; else echo 'token: absent'; fi\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn agent_with_revoked_credential_is_auth_error_without_stdout() {
    let api = MockApi::start_with_status(
        "401 Unauthorized",
        r#"{"error":{"code":"unauthorized","message":"expired","retryable":false},"detail":"expired"}"#.into(),
    );

    cli(&api.base_url)
        .arg("agent")
        .assert()
        .code(3)
        .stdout("")
        .stderr(predicates::str::contains("not authenticated"))
        .stderr(predicates::str::contains(format!(
            "The credential in CLOUDTHINKER_TOKEN is rejected. Replace it, or unset it and run `cloudthinker login --url {}`.",
            api.base_url
        )));
}

#[cfg(unix)]
#[test]
fn agent_execs_the_override_binary_with_the_argument_and_env_contract() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let stub = write_agent_stub("exec");

    let output = cli(&api.base_url)
        .env("CLOUDTHINKER_AGENT_BIN", &stub)
        .env("CLOUDTHINKER_BIN", "/elsewhere/cloudthinker")
        .args(["agent", "-p", "hello", "--model", "cloudthinker/pro"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("argv: -p hello --model cloudthinker/pro"));
    assert!(stdout.contains(&format!("url: {}\n", api.base_url)));
    assert!(stdout.contains("workspace: present"));
    assert!(stdout.contains("token: absent"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("CLOUDTHINKER_AGENT_BIN"));
    let child_bin = stdout
        .lines()
        .find_map(|line| line.strip_prefix("bin: "))
        .unwrap();
    assert_eq!(
        std::fs::canonicalize(child_bin).unwrap(),
        std::fs::canonicalize(assert_cmd::cargo::cargo_bin("cloudthinker")).unwrap()
    );

    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_ad_7_wrapper_timing_is_opt_in_and_stays_off_stdout() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let stub = write_agent_stub("timing");
    for enabled in [false, true] {
        let mut command = cli(&api.base_url);
        command.env("CLOUDTHINKER_AGENT_BIN", &stub).arg("agent");
        if enabled {
            command.env("CLOUDTHINKER_TIMING", "1");
        } else {
            command.env_remove("CLOUDTHINKER_TIMING");
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stdout.contains("[cloudthinker timing]"));
        assert_eq!(stderr.contains("wrapper.install_check"), enabled);
        assert!(!stderr.contains("test-access-token"));
    }
    std::fs::remove_dir_all(stub.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn agent_reports_a_missing_override_binary_without_stdout() {
    let api = MockApi::start(WHOAMI_BODY.into());

    cli(&api.base_url)
        .env("CLOUDTHINKER_AGENT_BIN", "/nonexistent/cloudthinker-agent")
        .arg("agent")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(
            "could not run /nonexistent/cloudthinker-agent",
        ));
}

#[test]
fn workspace_from_the_environment_still_conflicts_with_the_token_variable() {
    let api = MockApi::start(WHOAMI_BODY.into());

    cli(&api.base_url)
        .env("CLOUDTHINKER_WORKSPACE", "Production")
        .arg("whoami")
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains(
            "with CLOUDTHINKER_TOKEN, pass the workspace as a UUID, not 'Production'",
        ));
}

#[test]
fn a_blank_workspace_variable_counts_as_unset() {
    let api = MockApi::start(WHOAMI_BODY.into());

    cli(&api.base_url)
        .env("CLOUDTHINKER_WORKSPACE", "")
        .arg("whoami")
        .assert()
        .success();
}

#[test]
fn a_blank_workspace_flag_is_refused_by_name() {
    let api = MockApi::start(WHOAMI_BODY.into());

    cli(&api.base_url)
        .args(["--workspace", "", "whoami"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains(
            "`workspace` needs a non-blank value",
        ));
}

const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_PTY_OUTPUT: u64 = 64 * 1024;

fn newer_tag() -> String {
    let major: u64 = RUNNING_VERSION
        .split('.')
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap()
        + 1;
    format!("v{major}.0.0")
}

#[cfg(unix)]
fn agent_on_a_tty(
    api: &MockApi,
    releases: &MockReleases,
    receipt_dir: &std::path::Path,
    home: &std::path::Path,
) -> String {
    agent_on_a_tty_answering(api, releases, receipt_dir, home, b"n\n")
}

#[cfg(unix)]
fn agent_on_a_tty_answering(
    api: &MockApi,
    releases: &MockReleases,
    receipt_dir: &std::path::Path,
    home: &std::path::Path,
    answer: &[u8],
) -> String {
    binary_on_a_tty(
        &assert_cmd::cargo::cargo_bin("cloudthinker"),
        &["agent"],
        answer,
        api,
        &releases.base_url,
        receipt_dir,
        home,
    )
}

fn fresh_home(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ct-home-{}-{name}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cache_file(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".cloudthinker").join("update-check.json")
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn seed_cache(home: &std::path::Path, latest: &str, checked_at_unix: u64) {
    let path = cache_file(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        serde_json::json!({
            "channel": "dev",
            "latest_version": latest,
            "checked_at_unix": checked_at_unix,
        })
        .to_string(),
    )
    .unwrap();
}

fn read_cache(home: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(cache_file(home)).unwrap()).unwrap()
}

#[cfg(unix)]
fn binary_on_a_tty(
    binary: &std::path::Path,
    args: &[&str],
    answer: &[u8],
    api: &MockApi,
    release_base: &str,
    receipt_dir: &std::path::Path,
    home: &std::path::Path,
) -> String {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let stub = write_agent_stub("tty");
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(binary);
    cmd.env("TERM", "xterm-256color");
    cmd.args(args);
    cmd.env("CLOUDTHINKER_TOKEN", "test-access-token");
    cmd.env("CLOUDTHINKER_URL", &api.base_url);
    cmd.env("CLOUDTHINKER_AGENT_BIN", &stub);
    cmd.env("AXOUPDATER_CONFIG_PATH", receipt_dir);
    cmd.env("CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL", release_base);
    cmd.env("NO_COLOR", "1");
    cmd.env("HOME", home);
    cmd.env_remove("CLOUDTHINKER_NO_UPDATE_CHECK");
    cmd.env_remove("CLOUDTHINKER_WORKSPACE");
    cmd.env_remove("SSH_CONNECTION");
    cmd.env_remove("SSH_CLIENT");
    cmd.env_remove("SSH_TTY");

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut writer = pair.master.take_writer().unwrap();
    writer.write_all(answer).unwrap();
    drop(writer);

    let mut killer = child.clone_killer();
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog_flag = finished.clone();
    let watchdog = std::thread::spawn(move || {
        for _ in 0..300 {
            if watchdog_flag.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = killer.kill();
    });

    let reader = pair.master.try_clone_reader().unwrap();
    drop(pair.master);
    let mut output = Vec::new();
    let _ = reader.take(MAX_PTY_OUTPUT).read_to_end(&mut output);
    let _ = child.wait();
    finished.store(true, Ordering::SeqCst);
    watchdog.join().unwrap();

    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
    assert!(
        (output.len() as u64) < MAX_PTY_OUTPUT,
        "the pty run wrote at least {MAX_PTY_OUTPUT} bytes without finishing"
    );
    String::from_utf8_lossy(&output).replace("\r\n", "\n")
}

#[cfg(unix)]
#[test]
fn ca_up_9_a_newer_release_is_offered_and_declining_still_starts_the_agent() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let tag = newer_tag();
    let releases = MockReleases::start(&tag, marker_installer_script());
    let receipt_dir = write_receipt("up6", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("up9");
    seed_cache(&home, tag.trim_start_matches('v'), now_unix());

    let output = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        output.contains(&format!(
            "cloudthinker {} is available on the dev channel (you have {RUNNING_VERSION})",
            tag.trim_start_matches('v')
        )),
        "expected the offer, got:\n{output}"
    );
    assert!(
        output.contains("Install it now? [y/N]"),
        "expected the prompt, got:\n{output}"
    );
    assert!(
        output.contains("argv: "),
        "declining must still start the agent, got:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn agent_help_prints_without_a_release_offer_or_the_agent() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let releases = MockReleases::start(&newer_tag(), marker_installer_script());
    let receipt_dir = write_receipt("help", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("help");
    seed_cache(&home, newer_tag().trim_start_matches('v'), now_unix());

    let output = binary_on_a_tty(
        &assert_cmd::cargo::cargo_bin("cloudthinker"),
        &["agent", "--help"],
        b"n\n",
        &api,
        &releases.base_url,
        &receipt_dir,
        &home,
    );

    assert!(
        !output.contains("Install it now?"),
        "a help request must not offer a release, got:\n{output}"
    );
    assert!(
        output.contains("cloudthinker agent - CloudThinker Agent in your terminal"),
        "expected the agent's help, got:\n{output}"
    );
    assert!(
        !output.contains("argv:"),
        "help must not start or install the agent, got:\n{output}"
    );
}

#[cfg(unix)]
fn installed_copy(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ct-installed-copy-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let binary = dir.join("cloudthinker");
    let copied = std::process::Command::new("cp")
        .arg(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .arg(&binary)
        .status()
        .unwrap();
    assert!(copied.success(), "cp of the built binary failed: {copied}");
    let receipt_dir = write_receipt(tag, RUNNING_VERSION, dir.to_str().unwrap());
    (binary, receipt_dir)
}

#[cfg(unix)]
fn replacing_installer_script(binary: &std::path::Path) -> String {
    let path = binary.to_str().unwrap();
    format!(
        "#!/bin/sh\n\
         cat > \"{path}.new\" <<'STUB'\n\
         #!/bin/sh\n\
         echo \"reexec argv: $*\"\n\
         echo \"reexec update check: ${{CLOUDTHINKER_NO_UPDATE_CHECK:-unset}}\"\n\
         STUB\n\
         echo '{INSTALLER_NOISE}'\n\
         chmod +x \"{path}.new\"\n\
         mv \"{path}.new\" \"{path}\"\n"
    )
}

#[cfg(unix)]
#[test]
fn ca_up_11_an_accepted_offer_continues_in_the_installed_binary() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let tag = newer_tag();
    let (binary, receipt_dir) = installed_copy("up11");
    let releases = MockReleases::start(&tag, replacing_installer_script(&binary));
    let home = fresh_home("up11");
    seed_cache(&home, tag.trim_start_matches('v'), now_unix());

    let output = binary_on_a_tty(
        &binary,
        &["agent", "--", "--resume"],
        b"y\n",
        &api,
        &releases.base_url,
        &receipt_dir,
        &home,
    );

    assert!(
        !output.contains(INSTALLER_NOISE),
        "the installer output must stay hidden, got:\n{output}"
    );
    assert!(
        output.contains(&format!(
            "Updated cloudthinker from {RUNNING_VERSION} to {}",
            tag.trim_start_matches('v')
        )),
        "expected the finished update before the restart, got:\n{output}"
    );
    assert!(
        output.contains("reexec argv: agent -- --resume"),
        "the installed binary must continue this start with the same arguments, got:\n{output}"
    );
    assert!(
        output.contains("reexec update check: 1"),
        "the installed binary must not offer again, got:\n{output}"
    );
    assert!(
        !output.contains("argv: --resume"),
        "the old process must not start the agent, got:\n{output}"
    );
    let _ = std::fs::remove_dir_all(binary.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn ca_up_10_the_running_release_is_never_offered_back() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let releases = MockReleases::start(&format!("v{RUNNING_VERSION}"), marker_installer_script());
    let receipt_dir = write_receipt("up7", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("up10");
    seed_cache(&home, RUNNING_VERSION, now_unix());

    let output = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        !output.contains("is available"),
        "the running version must not be offered, got:\n{output}"
    );
    assert!(
        !output.contains("Install it now?"),
        "no prompt is due, got:\n{output}"
    );
    assert!(
        output.contains("argv: "),
        "the agent must start, got:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn ca_up_16_a_fresh_cache_offers_without_asking_the_release_host() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let releases = MockReleases::start(&format!("v{RUNNING_VERSION}"), marker_installer_script());
    let receipt_dir = write_receipt("up16", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("up16");
    let newer = newer_tag().trim_start_matches('v').to_string();
    let checked_at = now_unix() - 60;
    seed_cache(&home, &newer, checked_at);

    let output = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        output.contains(&format!("cloudthinker {newer} is available")),
        "the cached release must be offered, got:\n{output}"
    );
    assert_eq!(
        read_cache(&home)["checked_at_unix"],
        checked_at,
        "a fresh cache must not be refreshed"
    );
    assert_eq!(read_cache(&home)["latest_version"], newer.as_str());
}

#[cfg(unix)]
#[test]
fn ca_up_17_an_empty_cache_is_filled_in_the_background_and_offered_next_start() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let tag = newer_tag();
    let newer = tag.trim_start_matches('v');
    let releases = MockReleases::start(&tag, marker_installer_script());
    let receipt_dir = write_receipt("up17", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("up17");

    let first = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        !first.contains("is available") && first.contains("argv: "),
        "the first start must not wait for an offer, got:\n{first}"
    );
    assert_eq!(read_cache(&home)["latest_version"], newer);
    assert_eq!(read_cache(&home)["channel"], "dev");

    let second = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        second.contains(&format!("cloudthinker {newer} is available")),
        "the next start must offer what the refresh found, got:\n{second}"
    );
}

#[cfg(unix)]
#[test]
fn ca_up_18_a_skipped_version_stays_quiet_until_a_newer_one_ships() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let tag = newer_tag();
    let skipped = tag.trim_start_matches('v').to_string();
    let releases = MockReleases::start(&tag, marker_installer_script());
    let receipt_dir = write_receipt("up18", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("up18");
    seed_cache(&home, &skipped, now_unix());

    let skipping = agent_on_a_tty_answering(&api, &releases, &receipt_dir, &home, b"s\n");

    assert!(
        skipping.contains("(s skips this version)") && skipping.contains("argv: "),
        "skipping must still start the agent, got:\n{skipping}"
    );
    assert_eq!(read_cache(&home)["dismissed_version"], skipped.as_str());

    let quiet = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        !quiet.contains("is available"),
        "a skipped version must not be offered again, got:\n{quiet}"
    );

    let major: u64 = skipped.split('.').next().unwrap().parse().unwrap();
    let newer = format!("{}.0.0", major + 1);
    seed_cache(&home, &newer, now_unix());
    let mut cache = read_cache(&home);
    cache["dismissed_version"] = serde_json::Value::String(skipped);
    std::fs::write(cache_file(&home), cache.to_string()).unwrap();

    let offered = agent_on_a_tty(&api, &releases, &receipt_dir, &home);

    assert!(
        offered.contains(&format!("cloudthinker {newer} is available")),
        "a release newer than the skipped one must be offered, got:\n{offered}"
    );
}

#[test]
fn ca_up_12_prod_origin_skips_a_newer_prerelease() {
    let marker = marker_path("up12");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start_two("v0.13.10", "v0.13.11-dev.1", marker_installer_script());
    let receipt_dir = write_receipt("up12", "0.13.9", &real_install_prefix());

    for url in [
        "https://app.cloudthinker.io",
        "https://cloudthinker.example.com",
    ] {
        update_cli(&receipt_dir, &releases, &marker)
            .env("CLOUDTHINKER_URL", url)
            .arg("update")
            .assert()
            .success()
            .stdout("Updated cloudthinker from 0.13.9 to 0.13.10\n");
    }
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_13_dev_origin_follows_the_prerelease() {
    let marker = marker_path("up13");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start_two("v0.13.10", "v0.13.11-dev.1", marker_installer_script());
    let receipt_dir = write_receipt("up13", "0.13.9", &real_install_prefix());

    for url in [
        "https://dev.cloudthinker.io",
        "https://staging.cloudthinker.io",
        "http://localhost:8080",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
    ] {
        update_cli(&receipt_dir, &releases, &marker)
            .env("CLOUDTHINKER_URL", url)
            .arg("update")
            .assert()
            .success()
            .stdout("Updated cloudthinker from 0.13.9 to 0.13.11-dev.1\n");
    }
    assert!(
        std::path::Path::new(&marker).exists(),
        "the dev-channel installer must have run"
    );
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_up_14_promotion_pulls_a_dev_user_up_to_stable() {
    let marker = marker_path("up14");
    let _ = std::fs::remove_file(&marker);
    let releases = MockReleases::start_two("v0.13.11", "v0.13.11-dev.1", marker_installer_script());
    let receipt_dir = write_receipt("up14", "0.13.11-dev.1", &real_install_prefix());

    update_cli(&receipt_dir, &releases, &marker)
        .env("CLOUDTHINKER_URL", "https://dev.cloudthinker.io")
        .arg("update")
        .assert()
        .success()
        .stdout("Updated cloudthinker from 0.13.11-dev.1 to 0.13.11\n");
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn ca_cli_skill_exports_bundled_modules_offline() {
    for (topic, file) in [
        ("index", "SKILL.md"),
        ("auth", "auth.md"),
        ("chat", "chat.md"),
        ("cloud", "cloud.md"),
        ("connections", "connections.md"),
        ("review", "review.md"),
        ("cyber", "cyber.md"),
        ("cyber-scan", "cyber-scan.md"),
        ("cyber-verify", "cyber-verify.md"),
        ("cyber-report", "cyber-report.md"),
        ("worker", "worker.md"),
        ("remote", "remote.md"),
    ] {
        let skills =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/cloudthinker-cli");
        let read = |name: &str| std::fs::read_to_string(skills.join(name)).unwrap();
        let expected = match topic {
            "cyber" => format!("{}\n{}", read(file), read("cyber-methodology.md")),
            "cyber-scan" | "cyber-verify" => {
                format!("{}\n{}", read("cyber-methodology.md"), read(file))
            }
            _ => read(file),
        };
        let mut command = Command::cargo_bin("cloudthinker").unwrap();
        command
            .env("CLOUDTHINKER_URL", "http://127.0.0.1:1")
            .env_remove("CLOUDTHINKER_TOKEN")
            .env_remove("CLOUDTHINKER_WORKSPACE")
            .timeout(Duration::from_secs(5))
            .arg("--skill");
        if topic != "index" {
            command.arg(topic);
        }
        command.assert().success().stdout(expected).stderr("");
    }
}

#[test]
fn ca_cli_skill_rejects_unknown_topics_and_execution() {
    for args in [
        vec!["--skill", "missing"],
        vec!["--skill=index", "whoami"],
        vec!["--skill=chat", "chat", "-p", "do not submit"],
    ] {
        Command::cargo_bin("cloudthinker")
            .unwrap()
            .env("CLOUDTHINKER_URL", "http://127.0.0.1:1")
            .args(args)
            .timeout(Duration::from_secs(5))
            .assert()
            .code(2)
            .stdout("");
    }
}

const OUTPOST_ID: &str = "33333333-3333-4333-8333-333333333333";

fn outpost_json(name: &str, target_id: Option<&str>) -> String {
    let target = target_id.map_or_else(|| "null".to_string(), |id| format!("\"{id}\""));
    format!(
        r#"{{"availability":"available","capabilities":["shell"],"kind":"outpost","name":"{name}","scope":"personal","target_id":{target}}}"#
    )
}

fn worker_state_dir(config_home: &std::path::Path, origin: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    #[cfg(target_os = "macos")]
    let config_home = config_home.join("Library/Application Support");
    config_home
        .join("cloudthinker/worker-state")
        .join(format!("{:x}", Sha256::digest(origin.as_bytes())))
}

fn worker_cli(base_url: &str, config_home: &std::path::Path) -> Command {
    let mut command = cli(base_url);
    command
        .env("HOME", config_home)
        .env("XDG_CONFIG_HOME", config_home)
        .env_remove("CLOUDTHINKER_OUTPOST_ID")
        .env_remove("CLOUDTHINKER_WORKER_TOKEN")
        .timeout(Duration::from_secs(20));
    command
}

#[test]
fn ca_wo_01_outpost_create_stores_the_exchanged_credential_and_prints_the_start_command() {
    let home = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "201 Created",
            format!(
                r#"{{"registration":{{"expires_at":"2026-09-14T00:00:00Z","reference":"one-time-ref"}},"target":{}}}"#,
                outpost_json("build", Some(OUTPOST_ID))
            ),
        ),
        (
            "200 OK",
            format!(
                r#"{{"credential":"worker-token","credential_generation":1,"expires_at":"2026-09-14T00:00:00Z","target_id":"{OUTPOST_ID}"}}"#
            ),
        ),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "create", "build"])
        .assert()
        .success()
        .stdout(format!(
            "Created outpost build; start it with cloudthinker worker start --outpost {OUTPOST_ID} --workdir <directory>\n"
        ));

    let requests = api.requests();
    assert!(
        requests[1].contains("POST /api/v1/workspaces/")
            && requests[1].contains("executor-targets"),
        "{requests:?}"
    );
    assert!(
        requests[2].contains("POST /api/v1/executor-workers/exchange"),
        "{requests:?}"
    );
    let stored = std::fs::read_to_string(
        worker_state_dir(home.path(), &api.base_url).join(format!("{OUTPOST_ID}.json")),
    )
    .unwrap();
    assert!(stored.contains("worker-token"), "{stored}");
}

#[test]
fn ca_wo_21_outpost_ls_hides_managed_execution_and_sanitizes_the_name() {
    let home = tempfile::tempdir().unwrap();
    let hostile = concat!("deploy", "\\u001b", "]0;owned", "\\u0007");
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!(
                "[{},{},{}]",
                outpost_json("managed", None),
                outpost_json("build", Some(OUTPOST_ID)),
                outpost_json(hostile, Some("44444444-4444-4444-8444-444444444444")),
            ),
        ),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "ls"])
        .assert()
        .success()
        .stdout("build  available\ndeploy]0;owned  available\n");
}

#[test]
fn ca_wo_21_outpost_ls_json_emits_only_the_selectable_outposts() {
    let home = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!(
                "[{},{}]",
                outpost_json("managed", None),
                outpost_json("build", Some(OUTPOST_ID))
            ),
        ),
    ]);

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "ls", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let entries = value.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["target_id"], OUTPOST_ID);
}

#[test]
fn ca_wo_22_outpost_archive_resolves_the_name_then_archives_that_target() {
    let home = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("204 No Content", String::new()),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .assert()
        .success()
        .stdout("Archived outpost build\n");

    let requests = api.requests();
    assert!(
        requests[2].contains(&format!("/executor-targets/{OUTPOST_ID}")),
        "{requests:?}"
    );
}

#[test]
fn ca_wo_22_outpost_archive_of_an_unknown_name_is_a_usage_error() {
    let home = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "release"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains(
            "outpost not found. List self-hosted sandboxes with `cloudthinker worker outpost ls`.",
        ));
}

#[test]
fn ca_wo_21_worker_status_reports_one_outpost_availability() {
    let home = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "status", "--outpost", OUTPOST_ID])
        .assert()
        .success()
        .stdout("build: available\n");
}

#[test]
fn worker_status_shows_the_cli_version_badge_with_the_update_fix() {
    let home = tempfile::tempdir().unwrap();
    let outpost = outpost_json("build", Some(OUTPOST_ID)).replace(
        r#""kind""#,
        r#""cli_version":"0.8.0","cli_version_status":"update_available","kind""#,
    );
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        ("200 OK", format!("[{outpost}]")),
    ]);

    worker_cli(&api.base_url, home.path())
        .args(["worker", "status", "--outpost", OUTPOST_ID])
        .assert()
        .success()
        .stdout("build: available; Update available (CLI 0.8.0). Run `cloudthinker update`.\n");
}

const SERVICE_ORIGIN: &str = "https://app.example.com:443";

#[cfg(unix)]
fn private_dir(path: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o700)).unwrap();
    path.to_path_buf()
}

#[cfg(unix)]
fn store_worker_credential(config_home: &std::path::Path, target_id: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = private_dir(&worker_state_dir(config_home, SERVICE_ORIGIN));
    let path = dir.join(format!("{target_id}.json"));
    std::fs::write(
        &path,
        format!(r#"{{"target_id":"{target_id}","name":"build","token":"worker-token"}}"#),
    )
    .unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
fn fake_service_manager(root: &std::path::Path, log: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = private_dir(&root.join("bin"));
    let manager = bin.join("systemctl");
    std::fs::write(
        &manager,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&manager, PermissionsExt::from_mode(0o700)).unwrap();
    bin
}

#[cfg(unix)]
fn service_cli(config_home: &std::path::Path, bin: &std::path::Path) -> Command {
    let mut command = Command::cargo_bin("cloudthinker").unwrap();
    command
        .env("HOME", config_home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .env_remove("CLOUDTHINKER_OUTPOST_ID")
        .timeout(Duration::from_secs(20))
        .args(["--url", "https://app.example.com", "worker", "service"]);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn ca_wo_41_repeating_one_service_install_is_unchanged_and_a_different_one_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let home = private_dir(&root.path().join("home"));
    let workdir = private_dir(&root.path().join("work"));
    let log = root.path().join("manager.log");
    let bin = fake_service_manager(root.path(), &log);
    private_dir(&home.join("systemd/user"));
    store_worker_credential(&home, OUTPOST_ID);
    let workdir = workdir.to_string_lossy().into_owned();

    service_cli(&home, &bin)
        .args([
            "install",
            "--outpost",
            OUTPOST_ID,
            "--workdir",
            &workdir,
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"state\": \"installed\""));

    service_cli(&home, &bin)
        .args([
            "install",
            "--outpost",
            OUTPOST_ID,
            "--workdir",
            &workdir,
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"state\": \"unchanged\""));

    service_cli(&home, &bin)
        .args([
            "install",
            "--outpost",
            OUTPOST_ID,
            "--workdir",
            &workdir,
            "--concurrency",
            "8",
        ])
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains(
            "a worker service already exists with different settings",
        ));

    let unit = std::fs::read_dir(home.join("systemd/user"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|suffix| suffix == "service"))
        .expect("one installed unit");
    let descriptor = std::fs::read_to_string(unit).unwrap();
    assert!(descriptor.contains("--concurrency\" \"4\""), "{descriptor}");
    assert!(!descriptor.contains("worker-token"), "{descriptor}");
    let log = std::fs::read_to_string(&log).unwrap();
    assert_eq!(log.matches("--user enable").count(), 2, "{log}");
}

#[cfg(unix)]
#[test]
fn ca_wo_42_worker_service_status_is_absent_before_any_install() {
    let root = tempfile::tempdir().unwrap();
    let home = private_dir(&root.path().join("home"));
    let workdir = private_dir(&root.path().join("work"));
    let bin = fake_service_manager(root.path(), &root.path().join("manager.log"));
    store_worker_credential(&home, OUTPOST_ID);

    service_cli(&home, &bin)
        .args([
            "status",
            "--outpost",
            OUTPOST_ID,
            "--workdir",
            &workdir.to_string_lossy(),
        ])
        .assert()
        .success()
        .stdout("Worker service is not installed\n");
}

#[cfg(unix)]
#[test]
fn ca_bg_07_the_shim_escalates_to_sigkill_when_the_child_ignores_term() {
    let task_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        task_dir.path().join("cmd.sh"),
        "trap '' TERM\nsleep 300 &\nwait\n",
    )
    .unwrap();

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .args(["worker", "bg-shim", "--task-dir"])
        .arg(task_dir.path())
        .args(["--timeout-secs", "1"])
        .stdin(std::process::Stdio::from(
            std::fs::File::open(task_dir.path()).unwrap(),
        ))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let exit_file = task_dir.path().join("exit");
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while !exit_file.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let recorded = std::fs::read_to_string(&exit_file).expect("the shim records an exit code");
    assert_eq!(recorded, "137");

    let _ = child.wait();
    assert!(
        !std::path::Path::new(&format!("/proc/{}", child.id())).exists(),
        "the supervisor process group survived the escalation"
    );
}

fn submit_body() -> String {
    format!(
        r#"{{"id":"{RUN_ID}","conversation_id":"{CONV_ID}","status":"running","url":"https://app.example.com/c/{CONV_ID}"}}"#
    )
}

#[test]
fn chat_stream_preserves_cli_events_across_wire_formats() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submit_body()),
        (
            "200 OK",
            concat!(
                "data: {\"type\":\"CUSTOM\",\"name\":\"ct.run.pending\",\"value\":{}}\n\n",
                "data: {\"type\":\"TEXT_MESSAGE_CHUNK\",\"role\":\"user\",\"delta\":\"User question\"}\n\n",
                "data: {\"type\":\"TOOL_CALL_START\",\"toolCallId\":\"call-1\",\"toolCallName\":\"read_logs\"}\n\n",
                "data: {\"type\":\"TOOL_CALL_END\",\"toolCallId\":\"call-1\"}\n\n",
                "data: {\"type\":\"CUSTOM\",\"name\":\"ct.tool.updated\",\"value\":{\"id\":\"call-1\"}}\n\n",
                "data: {\"type\":\"text\",\"content\":\"Xin \"}\n\n",
                "data: {\"type\":\"TEXT_MESSAGE_CHUNK\",\"delta\":\"chào\",\"messageId\":\"m\"}\n\n",
                "data: {\"type\":\"CUSTOM\",\"name\":\"ct.run.stopped\",\"value\":{\"stopped_by_user_id\":\"u\",\"stopped_at\":\"2026-12-22T03:00:00Z\"}}\n\n",
                "data: {\"type\":\"RUN_FINISHED\",\"threadId\":\"t\",\"runId\":\"r\",\"outcome\":{\"type\":\"cancelled\"}}\n\n",
            )
            .into(),
        ),
        ("200 OK", status_body("cancelled", "Xin chào", "")),
    ]);
    let output = cli(&api.base_url)
        .args(["chat", "-p", "hello", "--stream", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let lines: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(
        lines[0],
        serde_json::json!({"type":"tool_start","name":"read_logs"})
    );
    assert_eq!(lines[1]["content"], "Xin ");
    assert_eq!(lines[2]["content"], "chào");
    assert_eq!(lines[3]["type"], "complete");
    assert_eq!(lines[4]["status"], "cancelled");
    assert_eq!(api.requests().len(), 3);
}

#[test]
fn chat_stream_settles_an_ag_ui_error_from_the_run_without_reconnecting() {
    let stream = concat!(
        "id: 12-0\ndata: {\"type\":\"TEXT_MESSAGE_CHUNK\",\"messageId\":\"m\",\"delta\":\"Partial reply\"}\n\n",
        "id: 12-1\ndata: {\"type\":\"RUN_ERROR\",\"message\":\"Agent stopped early\"}\n\n",
    );
    for (status, failure_kind, exit, reasons) in [
        ("failed", "", 1, 0),
        ("failed", "provider_error", 1, 1),
        ("succeeded", "", 0, 0),
        ("cancelled", "", 1, 0),
    ] {
        let responses = || {
            vec![
                ("202 Accepted", submit_body()),
                ("200 OK", stream.to_string()),
                ("200 OK", status_body(status, "Partial reply", failure_kind)),
            ]
        };

        let api = RecordingApi::start(responses());
        let output = cli(&api.base_url)
            .args(["chat", "-p", "hello", "--stream"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit), "{status} {failure_kind}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "Partial reply\n");
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(errors.matches("Agent stopped early").count(), 1, "{errors}");
        assert_eq!(
            errors.matches("the run failed").count(),
            reasons,
            "{errors}"
        );
        assert_eq!(api.requests().len(), 3, "{status} {failure_kind}");

        let api = RecordingApi::start(responses());
        let output = cli(&api.base_url)
            .args(["chat", "-p", "hello", "--stream", "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit), "{status} {failure_kind}");
        let lines: Vec<serde_json::Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0]["content"], "Partial reply");
        assert_eq!(
            lines[1],
            serde_json::json!({"type":"error","message":"Agent stopped early"})
        );
        assert_eq!(lines[2]["status"], status);
        assert_eq!(api.requests().len(), 3, "{status} {failure_kind}");
    }
}

#[test]
fn chat_json_names_why_a_run_failed() {
    let api = MockApi::start(status_body("failed", "", "provider_error"));
    let output = cli(&api.base_url)
        .args(["chat", "-p", "hello", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "failed");
    assert_eq!(value["message"], "the run failed");
    assert_eq!(value["failure_kind"], "provider_error");
}

#[test]
fn chat_adds_piped_stdin_to_the_prompt() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submit_body()),
        (
            "200 OK",
            status_body("succeeded", "it ran out of memory", ""),
        ),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "why did it crash?"])
        .write_stdin("pod api-1: OOMKilled\n")
        .assert()
        .success()
        .stdout("it ran out of memory\n");
    let requests = api.requests();
    assert!(
        requests[0]
            .contains(r#""prompt":"why did it crash?\n\n<stdin>\npod api-1: OOMKilled\n</stdin>""#),
        "{}",
        requests[0]
    );
}

#[test]
fn chat_reads_the_whole_prompt_from_stdin_with_a_dash() {
    let api = RecordingApi::start(vec![
        ("202 Accepted", submit_body()),
        ("200 OK", status_body("succeeded", "done", "")),
    ]);
    cli(&api.base_url)
        .args(["chat", "-p", "-"])
        .write_stdin("  summarize the incident  \n")
        .assert()
        .success();
    assert!(api.requests()[0].contains(r#""prompt":"summarize the incident""#));
}

#[test]
fn chat_refuses_piped_input_over_the_prompt_limit_before_submitting() {
    let api = RecordingApi::start(vec![]);
    cli(&api.base_url)
        .args(["chat", "-p", "why?"])
        .write_stdin("x".repeat(50_001))
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains("the limit is 50000"));
    assert!(api.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn ctrl_c_stops_the_chat_wait_and_prints_the_resume_command() {
    use std::io::BufRead;
    use std::process::Stdio;

    let api = MockApi::start(status_body("running", "", ""));
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args(["chat", "-p", "hello"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Submitted run") {
        line.clear();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "no submission line"
        );
    }
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::INT,
    )
    .unwrap();
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();

    assert_eq!(status.code(), Some(130), "{rest}");
    assert!(stdout.is_empty());
    assert!(
        rest.contains(&format!("cloudthinker chat status {RUN_ID} --wait")),
        "{rest}"
    );
}

#[test]
fn completion_prints_a_shell_script() {
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .args(["completion", "bash"])
        .assert()
        .success()
        .stdout(predicates::str::contains("_cloudthinker()"));
}

#[cfg(unix)]
#[test]
fn review_fail_on_exits_6_only_when_a_finding_reaches_the_threshold() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let answer = r#"{"findings":[{"severity":"high","file":"src.rs","line":1,"title":"Bad value","explanation":"The value violates the invariant.","suggested_fix":"Use the validated value."}]}"#;
    for (threshold, expected) in [("high", Some(6)), ("critical", Some(0))] {
        let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
        let (stub, _) = write_local_review_stub("fail-on", answer, "0");
        let output = run_local_review(
            root.path(),
            &api,
            &stub,
            &["review", "--json", "--fail-on", threshold],
        );
        assert_eq!(output.status.code(), expected, "--fail-on {threshold}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["findings"][0]["severity"], "high");
        let _ = std::fs::remove_dir_all(stub.parent().unwrap());
    }
}

#[test]
fn review_watch_fail_on_exits_6_for_a_finished_review_with_a_worse_finding() {
    let api = MockApi::start(review_body("review_complete", "changes_requested", 1));
    cli(&api.base_url)
        .args(["review", "watch", MR_URL, "--fail-on", "high"])
        .assert()
        .code(6)
        .stderr(predicates::str::contains(
            "1 finding(s) at high severity or worse",
        ));

    let failed = MockApi::start(review_body("failed", "failed", 1));
    cli(&failed.base_url)
        .args(["review", "watch", MR_URL, "--fail-on", "low"])
        .assert()
        .code(1);
}

#[test]
fn review_status_format_json_and_list_default_format() {
    let api = RecordingApi::start(vec![
        (
            "200 OK",
            review_body("review_complete", "changes_requested", 1)
        );
        4
    ]);
    let output = cli(&api.base_url)
        .args(["review", "status", MR_URL, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["status"], "review_complete");
    assert_eq!(parsed["findings_count"], 1);

    for default_format in ["json", "table", "csv"] {
        let home = fresh_home(&format!("review-default-{default_format}"));
        let config = home.join(".cloudthinker").join("config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            serde_json::json!({ "default_format": default_format }).to_string(),
        )
        .unwrap();
        cli(&api.base_url)
            .env("HOME", &home)
            .args(["review", "status", MR_URL])
            .assert()
            .success()
            .stdout(predicates::str::contains("review complete"))
            .stdout(predicates::str::contains("changes requested"));
    }
}

#[test]
fn review_findings_url_honors_format_json_and_plain_text() {
    let api = RecordingApi::start(vec![
        (
            "200 OK",
            review_body("review_complete", "changes_requested", 1)
        );
        2
    ]);
    cli(&api.base_url)
        .args(["review", "findings", MR_URL])
        .assert()
        .success()
        .stdout(predicates::str::contains("possible SQL injection"));

    let output = cli(&api.base_url)
        .args(["review", "findings", MR_URL, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["findings_count"], 1);
    assert_eq!(
        parsed["findings"][0]["issue_title"],
        "possible SQL injection"
    );
}

#[test]
fn review_findings_uuid_honors_format_json_and_rejects_unsupported() {
    let ws = RUN_ID;
    let finding_id = "44444444-4444-4444-8444-444444444444";
    let token_body = serde_json::json!({
        "token_id": RUN_ID,
        "user_id": CONV_ID,
        "client": "cli",
        "workspace_ids": [ws],
        "scopes": ["review:read"]
    })
    .to_string();
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/review/findings/{finding_id}": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}},
                    {"name": "finding_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "get": {
                    "operationId": "review.findings.get",
                    "summary": "Get review finding",
                    "x-permission": "review:read",
                    "x-audience": "public",
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();
    let finding_body = serde_json::json!({
        "id": finding_id,
        "issue_title": "possible SQL injection"
    })
    .to_string();

    for extra_args in [vec![], vec!["--json"], vec!["--format", "json"]] {
        let api = RoutedApi::start(vec![
            (
                "GET /api/public/v1/openapi.json".into(),
                "200 OK",
                spec_body.clone(),
            ),
            (
                "GET /api/public/v1/token".into(),
                "200 OK",
                token_body.clone(),
            ),
            (
                format!("GET /api/public/v1/workspaces/{ws}/review/findings/{finding_id}"),
                "200 OK",
                finding_body.clone(),
            ),
        ]);
        let mut args = vec!["review", "findings", finding_id];
        args.extend(extra_args.iter().copied());
        let output = cli(&api.base_url).args(&args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(parsed["id"], finding_id);
        assert_eq!(parsed["issue_title"], "possible SQL injection");
    }
}

#[test]
fn review_watch_format_json_emits_valid_json_without_progress() {
    let api = MockApi::start(review_body("review_complete", "changes_requested", 1));
    let output = cli(&api.base_url)
        .args(["review", "watch", MR_URL, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Watching review for"), "{stderr}");
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["status"], "review_complete");
    assert_eq!(parsed["findings_count"], 1);
}

#[test]
fn review_doctor_format_json_emits_valid_json_report() {
    let api = RoutedApi::start(vec![(
        LOUPE_CHECK.into(),
        "200 OK",
        loupe_readiness("ready", Some(loupe_observation())),
    )]);
    let home = doctor_home();
    let (code, report, stderr) = doctor_json(
        doctor_cli(&api.base_url, home.path()).args(["review", "doctor", "--format", "json"]),
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_review_doctor_contract(&report);
    assert_eq!(report["loupe_readiness"], "full");
}

#[cfg(unix)]
#[test]
fn review_local_format_json_emits_valid_json() {
    let root = tempfile::tempdir().unwrap();
    initialize_review_repo(root.path());
    std::fs::write(root.path().join("src.rs"), "fn value() { 2 }\n").unwrap();
    let answer = r#"{"findings":[{"severity":"high","file":"src.rs","line":1,"title":"Bad value","explanation":"The value violates the invariant.","suggested_fix":"Use the validated value."}]}"#;
    let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
    let (stub, _) = write_local_review_stub("format-json", answer, "0");
    let output = run_local_review(root.path(), &api, &stub, &["review", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["findings"][0]["severity"], "high");
    let _ = std::fs::remove_dir_all(stub.parent().unwrap());
}

#[test]
fn review_commands_reject_unsupported_formats_and_quiet_before_request() {
    let finding_id = "44444444-4444-4444-8444-444444444444";
    let bases = [
        vec!["review"],
        vec!["review", "doctor"],
        vec!["review", "status", MR_URL],
        vec!["review", "findings", MR_URL],
        vec!["review", "findings", finding_id],
        vec!["review", "watch", MR_URL],
    ];
    let bad_flags = [
        vec!["--format", "table"],
        vec!["--format", "tsv"],
        vec!["--format", "csv"],
        vec!["--format", "toon"],
        vec!["--format", "id"],
        vec!["--quiet"],
        vec!["--format", "csv", "--json"],
    ];
    for base in bases {
        for flag in &bad_flags {
            let api = RecordingApi::start(vec![]);
            let mut args = base.clone();
            args.extend(flag.iter().copied());
            cli(&api.base_url)
                .args(&args)
                .assert()
                .code(2)
                .stdout(predicates::str::is_empty());
            assert!(api.requests().is_empty(), "unexpected request for {args:?}");
        }
    }
}

#[test]
fn a_saved_address_is_used_until_a_url_is_passed() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let home = fresh_home("saved-url");
    let config = home.join(".cloudthinker").join("config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        serde_json::json!({ "default_url": api.base_url }).to_string(),
    )
    .unwrap();
    let saved = || {
        let mut command = Command::cargo_bin("cloudthinker").unwrap();
        command
            .env("CLOUDTHINKER_TOKEN", "test-access-token")
            .env("HOME", &home)
            .env_remove("CLOUDTHINKER_URL")
            .env_remove("CLOUDTHINKER_WORKSPACE");
        command
    };

    saved()
        .arg("whoami")
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("host={}", api.base_url)));
    saved()
        .args(["--url", "http://127.0.0.1:1", "whoami"])
        .assert()
        .code(1);
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn a_command_on_a_terminal_names_a_newer_release_after_its_output() {
    let api = MockApi::start(WHOAMI_BODY.into());
    let releases = MockReleases::start(&format!("v{RUNNING_VERSION}"), marker_installer_script());
    let receipt_dir = write_receipt("notice", RUNNING_VERSION, &real_install_prefix());
    let home = fresh_home("notice");
    let newer = newer_tag().trim_start_matches('v').to_string();
    seed_cache(&home, &newer, now_unix() - 60);

    let output = binary_on_a_tty(
        &assert_cmd::cargo::cargo_bin("cloudthinker"),
        &["whoami"],
        b"",
        &api,
        &releases.base_url,
        &receipt_dir,
        &home,
    );

    let identity = output.find("email=duc@example.com").expect(&output);
    let notice = output
        .find(&format!(
            "cloudthinker {newer} is available on the dev channel (you have {RUNNING_VERSION}). Run `cloudthinker update` to install it."
        ))
        .expect(&output);
    assert!(identity < notice, "{output}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn login_hints_and_logout_follow_the_remembered_address() {
    let rejected = r#"{"error":{"code":"unauthorized","message":"expired","retryable":false},"detail":"expired"}"#;
    let api = RecordingApi::start(vec![
        ("401 Unauthorized", rejected.into()),
        ("401 Unauthorized", rejected.into()),
        ("200 OK", r#"{"message":"logged out"}"#.into()),
    ]);
    let home = tempfile::tempdir().unwrap();
    seed_credentials(
        home.path(),
        &api.base_url,
        Some(PROD_WORKSPACE),
        &[(PROD_WORKSPACE, "Production", FAR_FUTURE)],
    );
    let config = home.path().join(".cloudthinker").join("config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        serde_json::json!({ "default_url": api.base_url }).to_string(),
    )
    .unwrap();
    let remembered = || {
        let mut command = stored_login_cli(&api.base_url, home.path());
        command.env_remove("CLOUDTHINKER_URL");
        command
    };

    let whoami = remembered().arg("whoami").output().unwrap();
    assert_eq!(
        whoami.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&whoami.stderr)
    );
    let stderr = String::from_utf8_lossy(&whoami.stderr);
    assert!(stderr.contains("cloudthinker login"), "{stderr}");
    assert!(!stderr.contains("--url"), "{stderr}");

    remembered()
        .args(["logout", "--all"])
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "Commands now use https://app.cloudthinker.io by default.",
        ));
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(saved["default_url"], serde_json::Value::Null);
}

#[test]
fn cloud_exec_preserves_result_and_maps_script_failure() {
    let api = RecordingApi::start(vec![(
        "200 OK",
        r#"{"status":"completed","return_code":7,"stdout":"observed","stderr":"script failed"}"#
            .into(),
    )]);
    let output = cli(&api.base_url)
        .args([
            "cloud",
            "exec",
            "--session",
            CONV_ID,
            "--command",
            "exit 7",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["conversation_id"], CONV_ID);
    assert_eq!(body["return_code"], 7);
    assert_eq!(body["stdout"], "observed");
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /api/v1/agent-cli/executions "));
    assert!(requests[0].contains(CONV_ID));
}

#[test]
fn cloud_status_retains_task_id_and_output_cursor() {
    let api = RecordingApi::start(vec![("200 OK", r#"{"status":"running","output":"partial","next_cursor":17,"truncated":true,"exit_code":null,"termination_reason":null}"#.into())]);
    let output = cli(&api.base_url)
        .args([
            "cloud",
            "status",
            "--session",
            CONV_ID,
            "--task",
            "task-1",
            "--since",
            "10",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["task_id"], "task-1");
    assert_eq!(body["next_cursor"], 17);
    assert_eq!(body["truncated"], true);
    assert!(api.requests()[0].starts_with("GET /api/v1/agent-cli/executions/task-1?"));
    assert!(api.requests()[0].contains("since=10"));
    assert!(api.requests()[0].contains(&format!("conversation_id={CONV_ID}")));
}

#[test]
fn cloud_exec_rejects_overrides_when_resuming_stored_write() {
    for overrides in [
        vec!["--command", "echo replacement"],
        vec!["--connection", "aws"],
        vec!["--mode", "write"],
    ] {
        let api = RecordingApi::start(vec![]);
        let output = cli(&api.base_url)
            .args(["cloud", "exec", "--session", CONV_ID, "--write", RUN_ID])
            .args(overrides)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(api.requests().is_empty());
    }
}

#[test]
fn cloud_reference_read_uses_empty_connection_scope() {
    let api = RecordingApi::start(vec![(
        "200 OK",
        r#"{"status":"completed","return_code":0,"stdout":"reference","stderr":""}"#.into(),
    )]);
    let output = cli(&api.base_url)
        .args([
            "cloud",
            "exec",
            "--session",
            CONV_ID,
            "--command",
            "cat /home/user/_skills/reference.md",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let request = &api.requests()[0];
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert!(
        body.get("connection_list")
            .is_none_or(|scope| scope.as_array().unwrap().is_empty())
    );
}

const INCIDENT_ID: &str = "33333333-3333-4333-8333-333333333333";

fn incident_json(status: &str, resolved_at: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": INCIDENT_ID,
        "workspace_id": RUN_ID,
        "title": "checkout latency alarm",
        "severity": "high",
        "status": status,
        "source": "webhook",
        "affected_services": [],
        "metadata": {},
        "created_at": "2026-07-20T00:00:00Z",
        "updated_at": "2026-07-20T00:05:00Z",
        "occurred_at": "2026-07-20T00:00:00Z",
        "resolved_at": resolved_at,
        "is_child": false,
        "is_deleted": false
    })
}

fn incident_page(incidents: Vec<serde_json::Value>) -> String {
    serde_json::json!({"items": incidents, "next_cursor": null}).to_string()
}

#[test]
fn incident_ls_renders_table_json_and_status_filter() {
    let api = RecordingApi::start(vec![
        (
            "200 OK",
            incident_page(vec![incident_json("INVESTIGATING", None)]),
        ),
        (
            "200 OK",
            incident_page(vec![incident_json("INVESTIGATING", None)]),
        ),
        ("200 OK", incident_page(vec![])),
    ]);
    cli(&api.base_url)
        .args([
            "incident",
            "ls",
            "--status",
            "investigating",
            "--limit",
            "5",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains(INCIDENT_ID))
        .stdout(predicates::str::contains("checkout latency alarm"))
        .stdout(predicates::str::contains("investigating"));

    let output = cli(&api.base_url)
        .args(["incident", "ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value[0]["id"], INCIDENT_ID);
    assert_eq!(value[0]["status"], "INVESTIGATING");
    assert_eq!(value[0]["terminal"], false);

    cli(&api.base_url)
        .args(["incident", "ls"])
        .assert()
        .success()
        .stdout("")
        .stderr(predicates::str::contains("No incidents match."));

    let requests = api.requests();
    assert!(requests[0].contains("status=INVESTIGATING"));
    assert!(requests[0].contains("limit=5"));
}

#[test]
fn incident_status_wait_polls_until_a_terminal_status_and_exits_zero() {
    let api = RecordingApi::start(vec![
        ("200 OK", incident_json("INVESTIGATING", None).to_string()),
        (
            "200 OK",
            incident_json("RESOLVED", Some("2026-07-20T00:30:00Z")).to_string(),
        ),
    ]);
    let output = cli(&api.base_url)
        .args(["incident", "status", INCIDENT_ID, "--wait", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["status"], "RESOLVED");
    assert_eq!(value["terminal"], true);
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn incident_status_reads_one_snapshot_times_out_and_reports_unknown_ids() {
    let open = MockApi::start(incident_json("IDENTIFIED", None).to_string());
    cli(&open.base_url)
        .args(["incident", "status", INCIDENT_ID])
        .assert()
        .success()
        .stdout(predicates::str::contains("status:   identified"));
    cli(&open.base_url)
        .args([
            "incident",
            "status",
            INCIDENT_ID,
            "--wait",
            "--timeout",
            "0",
        ])
        .assert()
        .code(4)
        .stderr(predicates::str::contains("incident status"));

    let missing = MockApi::start_with_status(
        "404 Not Found",
        serde_json::json!({"detail": "Incident not found"}).to_string(),
    );
    cli(&missing.base_url)
        .args(["incident", "status", INCIDENT_ID])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("incident not found"));
}

const APPROVAL_ID: &str = "55555555-5555-4555-8555-555555555555";

fn approval_json(status: &str, decider: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": APPROVAL_ID,
        "kind": "agent_cli_write",
        "status": status,
        "title": "Scale payments-api to 6 replicas",
        "action": {"tool": "bash", "summary": "kubectl scale deploy/payments-api --replicas 6"},
        "conversation_id": CONV_ID,
        "incident_id": null,
        "requested_by_user_id": RUN_ID,
        "requester": "Steve Tran",
        "reason": "Rule: Ask first",
        "two_person": true,
        "decider": decider,
        "decided_at": decider.map(|_| "2026-11-07T02:26:05Z"),
        "created_at": "2026-11-07T02:25:02Z",
        "expires_at": "2026-11-07T03:25:02Z",
        "url": "https://app.example.com/chat?conversationId=c"
    })
}

fn approval_page(items: Vec<serde_json::Value>, next_cursor: Option<&str>) -> String {
    serde_json::json!({"items": items, "next_cursor": next_cursor}).to_string()
}

fn json_lines(stdout: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn approvals_list_renders_table_json_filters_and_next_page_hint() {
    let api = RecordingApi::start(vec![
        (
            "200 OK",
            approval_page(vec![approval_json("pending", None)], Some("page-2")),
        ),
        (
            "200 OK",
            approval_page(vec![approval_json("pending", None)], None),
        ),
        ("200 OK", approval_page(vec![], None)),
    ]);
    cli(&api.base_url)
        .args([
            "approvals",
            "list",
            "--kind",
            "subagent",
            "--kind",
            "agent-cli-write",
            "--limit",
            "5",
            "--cursor",
            "page-1",
        ])
        .assert()
        .success()
        .stdout(predicates::str::starts_with(
            "REQUEST ID\tKIND\tASKED AT\tEXPIRES AT\tREQUESTER\tTITLE\n",
        ))
        .stdout(predicates::str::contains(APPROVAL_ID))
        .stdout(predicates::str::contains("agent CLI write"))
        .stdout(predicates::str::contains(
            "Scale payments-api to 6 replicas",
        ))
        .stderr(predicates::str::contains("--cursor page-2"));

    let output = cli(&api.base_url)
        .args(["approvals", "ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["next_cursor"], serde_json::Value::Null);
    let item = &value["items"][0];
    assert_eq!(item["request_id"], APPROVAL_ID);
    assert_eq!(item["state"], "pending");
    assert_eq!(item["source_status"], "pending");
    assert_eq!(item["object"]["ref"], CONV_ID);
    assert_eq!(item["object"]["incident"], false);
    assert_eq!(item["requester"]["name"], "Steve Tran");
    for absent in [
        "id",
        "approver",
        "routing",
        "escalate_at",
        "plan_revision",
        "terraform_plan_sha256",
        "scope",
        "decided_by",
        "decided_surface",
        "decided_at",
        "decision",
        "deliveries",
        "advisor",
    ] {
        assert!(
            item.get(absent).is_some_and(serde_json::Value::is_null),
            "{absent} must be an explicit null"
        );
    }

    cli(&api.base_url)
        .args(["approvals", "list"])
        .assert()
        .success()
        .stdout("")
        .stderr(predicates::str::contains(
            "No approval requests wait for you.",
        ));

    let requests = api.requests();
    assert!(requests[0].starts_with("GET /api/public/v1/workspaces/"));
    assert!(requests[0].contains("/approvals/requests?"));
    assert!(requests[0].contains("limit=5"));
    assert!(requests[0].contains("cursor=page-1"));
    assert!(requests[0].contains("kind=agent_cli_write&kind=subagent"));
    assert!(requests[1].contains("limit=20"));
}

#[test]
fn approvals_list_rejects_bad_arguments_without_http() {
    let api = RecordingApi::start(vec![]);
    for args in [
        vec!["approvals", "list", "--limit", "0"],
        vec!["approvals", "list", "--limit", "101"],
        vec!["approvals", "list", "--kind", "pr"],
        vec!["approvals", "list", "--cursor", ""],
        vec!["approvals", "watch", "not-a-uuid"],
        vec!["approvals", "watch", APPROVAL_ID, "--interval", "0"],
    ] {
        cli(&api.base_url).args(&args).assert().code(2);
    }
    assert!(api.requests().is_empty());
}

#[test]
fn approvals_keep_the_public_api_resource_and_errors_keep_the_exit_contract() {
    let unauthorized = MockApi::start_with_status(
        "401 Unauthorized",
        serde_json::json!({"detail": "expired"}).to_string(),
    );
    cli(&unauthorized.base_url)
        .args(["approvals", "list"])
        .assert()
        .code(3);
    let forbidden = MockApi::start_with_status(
        "403 Forbidden",
        serde_json::json!({"detail": "missing scope"}).to_string(),
    );
    cli(&forbidden.base_url)
        .args(["approvals", "watch", APPROVAL_ID])
        .assert()
        .code(7);
    let broken = MockApi::start("{\"items\": 7}".into());
    cli(&broken.base_url)
        .args(["approvals", "list"])
        .assert()
        .code(1);

    cli("http://127.0.0.1:9")
        .args(["approvals", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("list"))
        .stdout(predicates::str::contains("watch"));
}

fn public_get(operation_id: &str) -> serde_json::Value {
    serde_json::json!({
        "parameters": [{"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string"}}],
        "get": {
            "operationId": operation_id,
            "summary": "s",
            "x-permission": "agent_policy:view",
            "x-audience": "public",
            "responses": {"200": {"description": "ok"}}
        }
    })
}

#[test]
fn api_check_reads_a_spec_that_names_the_permission_x_scope() {
    let root = tempfile::tempdir().unwrap();
    let mut operation = public_get("chat.runs.list");
    let permission = operation["get"]
        .as_object_mut()
        .unwrap()
        .remove("x-permission");
    operation["get"]["x-scope"] = permission.unwrap();
    let spec = root.path().join("production.json");
    std::fs::write(
        &spec,
        serde_json::json!({"paths": {
            "/v1/workspaces/{workspace_id}/chat/runs": operation,
        }})
        .to_string(),
    )
    .unwrap();
    cli("http://127.0.0.1:9")
        .args(["api", "--check"])
        .arg(&spec)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "1 public operations, no command collisions",
        ));
}

#[test]
fn api_check_lets_approvals_carry_public_resources_and_still_reports_collisions() {
    let root = tempfile::tempdir().unwrap();
    let clean = root.path().join("clean.json");
    std::fs::write(
        &clean,
        serde_json::json!({"paths": {
            "/v1/workspaces/{workspace_id}/approvals/requests": public_get("approvals.requests.list"),
            "/v1/workspaces/{workspace_id}/chat/runs": public_get("chat.runs.list"),
        }})
        .to_string(),
    )
    .unwrap();
    cli("http://127.0.0.1:9")
        .args(["api", "--check"])
        .arg(&clean)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "2 public operations, no command collisions",
        ));

    let colliding = root.path().join("colliding.json");
    std::fs::write(
        &colliding,
        serde_json::json!({"paths": {
            "/v1/workspaces/{workspace_id}/approvals/list": public_get("approvals.list.get"),
            "/v1/workspaces/{workspace_id}/incident/things": public_get("incident.things.list"),
        }})
        .to_string(),
    )
    .unwrap();
    cli("http://127.0.0.1:9")
        .args(["api", "--check"])
        .arg(&colliding)
        .assert()
        .code(1)
        .stderr(predicates::str::contains(
            "`cloudthinker approvals list` is already a hand-made command",
        ))
        .stderr(predicates::str::contains(
            "`cloudthinker incident` is a hand-made command that does not take public API resources",
        ));
}

#[test]
fn api_check_lets_connections_carry_public_resources_and_still_reports_collisions() {
    let root = tempfile::tempdir().unwrap();
    let post_op = |id: &str, with_exec_id: bool| {
        let mut params = vec![
            serde_json::json!({"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string"}}),
        ];
        if with_exec_id {
            params.push(serde_json::json!({"name": "execution_id", "in": "path", "required": true, "schema": {"type": "string"}}));
        }
        serde_json::json!({
            "parameters": params,
            "post": {
                "operationId": id,
                "summary": "s",
                "x-permission": "connections:read",
                "x-audience": "public",
                "responses": {"202": {"description": "accepted"}}
            }
        })
    };
    let clean = root.path().join("connections-clean.json");
    std::fs::write(
        &clean,
        serde_json::json!({"paths": {
            "/v1/workspaces/{workspace_id}/connections/targets": public_get("connections.targets.list"),
            "/v1/workspaces/{workspace_id}/connections/reads": post_op("connections.reads.create", false),
            "/v1/workspaces/{workspace_id}/connections/executions/{execution_id}": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "execution_id", "in": "path", "required": true, "schema": {"type": "string"}}
                ],
                "get": {
                    "operationId": "connections.executions.get",
                    "summary": "get execution",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "responses": {"200": {"description": "ok"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/executions/{execution_id}/cancel": post_op("connections.executions.cancel", true),
            "/v1/workspaces/{workspace_id}/connections/writes": post_op("connections.writes.create", false),
            "/v1/workspaces/{workspace_id}/connections/writes/{execution_id}/resume": post_op("connections.writes.resume", true),
        }})
        .to_string(),
    )
    .unwrap();
    cli("http://127.0.0.1:9")
        .args(["api", "--check"])
        .arg(&clean)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "6 public operations, no command collisions",
        ));

    let colliding = root.path().join("connections-colliding.json");
    std::fs::write(
        &colliding,
        serde_json::json!({"paths": {
            "/v1/workspaces/{workspace_id}/connections/list": public_get("connections.list.get"),
        }})
        .to_string(),
    )
    .unwrap();
    cli("http://127.0.0.1:9")
        .args(["api", "--check"])
        .arg(&colliding)
        .assert()
        .code(1)
        .stderr(predicates::str::contains(
            "`cloudthinker connections list` is already a hand-made command",
        ));
}

#[test]
fn connections_public_commands_and_generic_wait_poll_executions_until_terminal() {
    let ws = "00000000-0000-0000-0000-000000000001";
    let token_body = serde_json::json!({
        "token_id": "00000000-0000-0000-0000-000000000002",
        "user_id": "00000000-0000-0000-0000-000000000003",
        "client": "cli",
        "workspace_ids": [ws],
        "scopes": ["connections:read", "connections:write"]
    })
    .to_string();
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/connections/reads": {
                "parameters": [{"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}],
                "post": {
                    "operationId": "connections.reads.create",
                    "summary": "Run read operation",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}},
                    "responses": {"202": {"description": "accepted"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/writes": {
                "parameters": [{"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}],
                "post": {
                    "operationId": "connections.writes.create",
                    "summary": "Run write operation",
                    "x-permission": "connections:write",
                    "x-audience": "public",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}},
                    "responses": {"202": {"description": "accepted"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/executions/{execution_id}": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}},
                    {"name": "execution_id", "in": "path", "required": true, "schema": {"type": "string"}}
                ],
                "get": {
                    "operationId": "connections.executions.get",
                    "summary": "Get execution",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();

    let api = RoutedApi::start(vec![
        (
            "GET /api/public/v1/openapi.json".into(),
            "200 OK",
            spec_body,
        ),
        ("GET /api/public/v1/token".into(), "200 OK", token_body),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/reads"),
            "202 Accepted",
            serde_json::json!({"id": "exec-ok", "status": "queued"}).to_string(),
        ),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/reads"),
            "202 Accepted",
            serde_json::json!({"id": "exec-fail", "status": "failed", "error": "boom"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-ok"),
            "200 OK",
            serde_json::json!({"id": "exec-ok", "status": "running"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-ok"),
            "200 OK",
            serde_json::json!({"id": "exec-ok", "status": "succeeded", "result": {"ok": true}})
                .to_string(),
        ),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/writes"),
            "202 Accepted",
            serde_json::json!({"id": "exec-apv", "status": "running"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-apv"),
            "200 OK",
            serde_json::json!({"id": "exec-apv", "status": "awaiting_approval"}).to_string(),
        ),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/writes"),
            "202 Accepted",
            serde_json::json!({"id": "exec-approved", "status": "approved"}).to_string(),
        ),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/reads"),
            "202 Accepted",
            serde_json::json!({"id": "exec-mystery", "status": "mystery_state"}).to_string(),
        ),
    ]);
    let config_dir = tempfile::tempdir().unwrap();

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "reads",
            "create",
            "--body",
            "{}",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"status\": \"succeeded\""));

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "reads",
            "create",
            "--body",
            "{}",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .code(1)
        .stdout(predicates::str::contains("\"status\": \"failed\""));

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "writes",
            "create",
            "--body",
            "{}",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .code(5)
        .stdout(predicates::str::contains(
            "\"status\": \"awaiting_approval\"",
        ));

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "writes",
            "create",
            "--body",
            "{}",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"status\": \"approved\""));

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "reads",
            "create",
            "--body",
            "{}",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .code(1)
        .stdout(predicates::str::contains("\"status\": \"mystery_state\""));
}

#[test]
fn approvals_handles_connection_exec_write_unknown_kinds_and_tty_confirm() {
    let mut conn_write = approval_json("pending", None);
    conn_write["kind"] = serde_json::json!("connection_exec_write");
    let mut future_kind = approval_json("pending", None);
    future_kind["id"] = serde_json::json!("66666666-6666-4666-8666-666666666666");
    future_kind["kind"] = serde_json::json!("future_server_kind");
    let mut approved_conn = approval_json("approved", Some("Hao Lam"));
    approved_conn["kind"] = serde_json::json!("connection_exec_write");

    let api = RecordingApi::start(vec![
        ("200 OK", approval_page(vec![conn_write.clone(), future_kind], None)),
        ("200 OK", approval_page(vec![conn_write], None)),
        ("200 OK", approved_conn.to_string()),
    ]);

    cli(&api.base_url)
        .args(["approvals", "list", "--kind", "connection_exec_write"])
        .assert()
        .success()
        .stdout(predicates::str::contains("connection write"))
        .stdout(predicates::str::contains("future_server_kind"));

    cli(&api.base_url)
        .args(["approvals", "list", "--kind", "connection-exec-write", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"connection_exec_write\""));

    cli(&api.base_url)
        .args(["approvals", "approve", APPROVAL_ID, "--yes", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"kind\":\"connection_exec_write\""));

    // Non-TTY without --yes must refuse with exit 2 and send no HTTP call
    cli(&api.base_url)
        .args(["approvals", "approve", APPROVAL_ID])
        .assert()
        .code(2)
        .stderr(predicates::str::contains(
            "Pass --yes to approve an approval request without a terminal.",
        ));

    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains("kind=connection_exec_write"));
    assert!(requests[1].contains("kind=connection_exec_write"));
    assert!(requests[2].contains(&format!("/approvals/requests/{APPROVAL_ID}/decision")));
}

#[test]
fn connections_wait_preserves_and_advances_since_and_stops_on_approved() {
    let ws = "00000000-0000-0000-0000-000000000001";
    let token_body = serde_json::json!({
        "token_id": "00000000-0000-0000-0000-000000000002",
        "user_id": "00000000-0000-0000-0000-000000000003",
        "client": "cli",
        "workspace_ids": [ws],
        "scopes": ["connections:read", "connections:write"]
    })
    .to_string();
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/connections/executions/{execution_id}": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}},
                    {"name": "execution_id", "in": "path", "required": true, "schema": {"type": "string"}}
                ],
                "get": {
                    "operationId": "connections.executions.get",
                    "summary": "Get execution",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "parameters": [
                        {"name": "since", "in": "query", "required": false, "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();

    let api = RoutedApi::start(vec![
        ("GET /api/public/v1/openapi.json".into(), "200 OK", spec_body),
        ("GET /api/public/v1/token".into(), "200 OK", token_body),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-since"),
            "200 OK",
            serde_json::json!({"id": "exec-since", "status": "running", "next_cursor": "25"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-since"),
            "200 OK",
            serde_json::json!({"id": "exec-since", "status": "running"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-since"),
            "200 OK",
            serde_json::json!({"id": "exec-since", "status": "approved"}).to_string(),
        ),
    ]);
    let config_dir = tempfile::tempdir().unwrap();

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "executions",
            "get",
            "exec-since",
            "--since",
            "10",
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "10",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"status\": \"approved\""));

    let exec_requests: Vec<String> = api
        .raw_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.contains("/connections/executions/exec-since"))
        .cloned()
        .collect();
    assert_eq!(exec_requests.len(), 3, "got {exec_requests:?}");
    assert!(exec_requests[0].contains("since=10"), "{}", exec_requests[0]);
    assert!(exec_requests[1].contains("since=25"), "{}", exec_requests[1]);
    assert!(exec_requests[2].contains("since=25"), "{}", exec_requests[2]);
}

#[test]
fn connections_wait_accumulates_incremental_output_and_ignores_regressing_cursor() {
    let ws = "00000000-0000-0000-0000-000000000001";
    let token_body = serde_json::json!({
        "token_id": "00000000-0000-0000-0000-000000000002",
        "user_id": "00000000-0000-0000-0000-000000000003",
        "client": "cli",
        "workspace_ids": [ws],
        "scopes": ["connections:read", "connections:write"]
    })
    .to_string();
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/connections/reads": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "post": {
                    "operationId": "connections.reads.create",
                    "summary": "Run read",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}},
                    "responses": {"200": {"description": "ok"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/executions/{execution_id}": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}},
                    {"name": "execution_id", "in": "path", "required": true, "schema": {"type": "string"}}
                ],
                "get": {
                    "operationId": "connections.executions.get",
                    "summary": "Get execution",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "parameters": [
                        {"name": "since", "in": "query", "required": false, "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();

    let api = RoutedApi::start(vec![
        ("GET /api/public/v1/openapi.json".into(), "200 OK", spec_body),
        ("GET /api/public/v1/token".into(), "200 OK", token_body.clone()),
        ("GET /api/public/v1/token".into(), "200 OK", token_body),
        // Case 1: "hello\n" (cursor 5) -> regressing cursor 2 (ignored) -> "world\n" (succeeded)
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/reads"),
            "200 OK",
            serde_json::json!({"id": "exec-two-chunks", "status": "queued"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-two-chunks"),
            "200 OK",
            serde_json::json!({"id": "exec-two-chunks", "status": "running", "output": "hello\n", "next_cursor": 5}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-two-chunks"),
            "200 OK",
            serde_json::json!({"id": "exec-two-chunks", "status": "running", "output": "stale\n", "next_cursor": 2}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-two-chunks"),
            "200 OK",
            serde_json::json!({"id": "exec-two-chunks", "status": "succeeded", "output": "world\n", "next_cursor": 11}).to_string(),
        ),
        // Case 2: "hello\n" (cursor 1) -> "" (succeeded) preserves "hello\n"
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/reads"),
            "200 OK",
            serde_json::json!({"id": "exec-empty-final", "status": "running"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-empty-final"),
            "200 OK",
            serde_json::json!({"id": "exec-empty-final", "status": "running", "output": "hello\n", "next_cursor": 1}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/executions/exec-empty-final"),
            "200 OK",
            serde_json::json!({"id": "exec-empty-final", "status": "succeeded", "output": "", "next_cursor": 1}).to_string(),
        ),
    ]);
    let config_dir = tempfile::tempdir().unwrap();

    let out1 = cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "reads",
            "create",
            "--body",
            r#"{"run_in_background":true}"#,
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "15",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let body1: serde_json::Value = serde_json::from_slice(&out1).unwrap();
    assert_eq!(body1["status"], "succeeded");
    assert_eq!(body1["output"], "hello\nworld\n");

    let out2 = cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "connections",
            "reads",
            "create",
            "--body",
            r#"{"run_in_background":true}"#,
            "--wait",
            "--poll-interval",
            "1",
            "--wait-timeout",
            "15",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let body2: serde_json::Value = serde_json::from_slice(&out2).unwrap();
    assert_eq!(body2["status"], "succeeded");
    assert_eq!(body2["output"], "hello\n");

    let two_chunk_reqs: Vec<String> = api
        .raw_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.contains("/connections/executions/exec-two-chunks"))
        .cloned()
        .collect();
    assert_eq!(two_chunk_reqs.len(), 3, "got {two_chunk_reqs:?}");
    assert!(!two_chunk_reqs[0].contains("since="), "{}", two_chunk_reqs[0]);
    assert!(two_chunk_reqs[1].contains("since=5"), "{}", two_chunk_reqs[1]);
    // Regressing next_cursor=2 must NOT regress since below 5
    assert!(two_chunk_reqs[2].contains("since=5"), "{}", two_chunk_reqs[2]);
}

#[test]
fn public_api_preserves_flag_values_looking_like_globals_and_rejects_unsupported_formats() {
    let ws = "00000000-0000-0000-0000-000000000001";
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/connections/targets": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "get": {
                    "operationId": "connections.targets.list",
                    "summary": "List targets",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "parameters": [
                        {"name": "cursor", "in": "query", "required": false, "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "ok"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/writes": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "post": {
                    "operationId": "connections.writes.create",
                    "summary": "Run write",
                    "x-permission": "connections:write",
                    "x-audience": "public",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}},
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();

    let api = RoutedApi::start(vec![
        ("GET /api/public/v1/openapi.json".into(), "200 OK", spec_body),
        (
            format!("POST /api/public/v1/workspaces/{ws}/connections/writes"),
            "200 OK",
            serde_json::json!({"id": "w-1", "status": "succeeded"}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws}/connections/targets"),
            "200 OK",
            serde_json::json!({"items": [{"id": "t-cur"}]}).to_string(),
        ),
    ]);
    let config_dir = tempfile::tempdir().unwrap();

    // --key -q must keep -q as Idempotency-Key and not steal it as --quiet
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "--workspace",
            ws,
            "connections",
            "writes",
            "create",
            "--body",
            "{}",
            "--key",
            "-q",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("w-1"));

    // --cursor --json must keep --json as cursor query param and not steal it as --json
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "--workspace",
            ws,
            "connections",
            "targets",
            "list",
            "--cursor",
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("t-cur"));

    // Unsupported --format tsv and --no-header fail cleanly with exit code 2
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "--workspace",
            ws,
            "connections",
            "targets",
            "list",
            "--format",
            "tsv",
        ])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--format tsv"));

    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "--workspace",
            ws,
            "connections",
            "targets",
            "list",
            "--no-header",
        ])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--no-header"));

    let requests = api.raw_requests.lock().unwrap().clone();
    assert!(
        requests.iter().any(|req| {
            req.contains(&format!("POST /api/public/v1/workspaces/{ws}/connections/writes"))
                && req.to_ascii_lowercase().contains("idempotency-key: -q")
        }),
        "expected Idempotency-Key: -q in {requests:?}"
    );
    assert!(
        requests.iter().any(|req| {
            req.contains(&format!(
                "GET /api/public/v1/workspaces/{ws}/connections/targets?cursor=--json"
            ))
        }),
        "expected cursor=--json in {requests:?}"
    );
}

#[test]
fn public_api_accepts_json_trailing_globals_surface_header_and_env_token_workspace_uuid() {
    let ws1 = "00000000-0000-0000-0000-000000000001";
    let ws2 = "00000000-0000-0000-0000-000000000002";
    let spec_body = serde_json::json!({
        "openapi": "3.1.0",
        "servers": [{"url": "/api/public"}],
        "paths": {
            "/v1/workspaces/{workspace_id}/connections/targets": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "get": {
                    "operationId": "connections.targets.list",
                    "summary": "List targets",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "responses": {"200": {"description": "ok"}}
                }
            },
            "/v1/workspaces/{workspace_id}/connections/reads": {
                "parameters": [
                    {"name": "workspace_id", "in": "path", "required": true, "schema": {"type": "string", "format": "uuid"}}
                ],
                "post": {
                    "operationId": "connections.reads.create",
                    "summary": "Run read",
                    "x-permission": "connections:read",
                    "x-audience": "public",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object"}}}},
                    "responses": {"200": {"description": "ok"}}
                }
            }
        }
    })
    .to_string();

    let api = RoutedApi::start(vec![
        ("GET /api/public/v1/openapi.json".into(), "200 OK", spec_body),
        (
            format!("GET /api/public/v1/workspaces/{ws2}/connections/targets"),
            "200 OK",
            serde_json::json!({"items": [{"id": "t-1"}]}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws2}/connections/targets"),
            "200 OK",
            serde_json::json!({"items": [{"id": "t-2"}]}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws2}/connections/targets"),
            "200 OK",
            serde_json::json!({"items": [{"id": "t-3"}]}).to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws2}/connections/targets"),
            "200 OK",
            serde_json::json!({"items": [{"id": "t-staging"}]}).to_string(),
        ),
        (
            format!("POST /api/public/v1/workspaces/{ws2}/connections/reads"),
            "422 Unprocessable Entity",
            serde_json::json!({
                "error": {
                    "code": "validation_error",
                    "message": "Invalid read request",
                    "action": "fix_input",
                    "action_target": "/docs/direct-exec",
                    "field_errors": [
                        {"path": ["timeout"], "code": "le", "message": "must be <= 600"}
                    ]
                },
                "request_id": "req-direct-422"
            })
            .to_string(),
        ),
        (
            format!("GET /api/public/v1/workspaces/{ws2}/approvals/requests"),
            "200 OK",
            approval_page(vec![], None),
        ),
    ]);
    let config_dir = tempfile::tempdir().unwrap();

    // Trailing --url, --json, --format, --quiet, --verbose + --workspace <uuid> with CLOUDTHINKER_TOKEN
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_TOKEN", "test-multi-ws-token")
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .env_remove("CLOUDTHINKER_URL")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args([
            "connections",
            "targets",
            "list",
            "--workspace",
            ws2,
            "--url",
            &api.base_url,
            "--json",
            "--format",
            "json",
            "--quiet",
            "--verbose",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("t-1"));

    // Leading --workspace <uuid> with CLOUDTHINKER_TOKEN and trailing --json on `api <op>`
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_TOKEN", "test-multi-ws-token")
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .env_remove("CLOUDTHINKER_URL")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args([
            "--workspace",
            ws2,
            "api",
            "connections.targets.list",
            "--url",
            &api.base_url,
            "--json",
            "--format",
            "json",
            "--quiet",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("t-2"));

    // `api --json <op>` also works
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args(["--workspace", ws2, "api", "--json", "connections.targets.list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("t-3"));

    // Bug 6: 422 renders field_errors, action/action_target, and JSON body request_id
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args([
            "--workspace",
            ws2,
            "connections",
            "reads",
            "create",
            "--body",
            r#"{"timeout":999}"#,
        ])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("timeout: must be <= 600"))
        .stderr(predicates::str::contains("Next: fix input (/docs/direct-exec)."))
        .stderr(predicates::str::contains("(request id: req-direct-422)"));

    // CLOUDTHINKER_TOKEN + --workspace <uuid> works for approvals too
    cli(&api.base_url)
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .args(["--workspace", ws2, "approvals", "list", "--json"])
        .assert()
        .success();

    // Bug 5: X-CloudThinker-Surface: cli header sent on Public API requests
    let target_reqs: Vec<String> = api
        .raw_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.contains(&format!("/workspaces/{ws2}/connections/targets")))
        .cloned()
        .collect();
    assert_eq!(target_reqs.len(), 3);
    for req in &target_reqs {
        assert!(
            req.to_ascii_lowercase()
                .contains("x-cloudthinker-surface: cli"),
            "missing surface header in {req}"
        );
    }

    // Bug 8: annotate_help honors --url from CLI args (even when CLOUDTHINKER_URL is unset)
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .env_remove("CLOUDTHINKER_URL")
        .args(["--url", &api.base_url, "connections", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Public API resources:"))
        .stdout(predicates::str::contains("targets"));

    // Bug 8: skill docs cover direct Connection execution
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .args(["--skill", "connections"])
        .assert()
        .success()
        .stdout(predicates::str::contains("connections targets list"))
        .stdout(predicates::str::contains("connections reads create"))
        .stdout(predicates::str::contains("connections writes create"))
        .stdout(predicates::str::contains("connections writes resume"))
        .stdout(predicates::str::contains("connections executions get"))
        .stdout(predicates::str::contains("connections executions cancel"));

    // Bug 3: stored login with typo in trailing --workspace must fail exit 2, NOT fall back to active workspace (ws1)
    let creds = serde_json::json!({
        "version": 2,
        "origins": {
            api.base_url.clone(): {
                "active_workspace_id": ws1,
                "workspaces": {
                    ws1: {
                        "access_token": "prod-tok",
                        "refresh_token": "prod-ref",
                        "workspace_id": ws1,
                        "workspace_name": "Production"
                    },
                    ws2: {
                        "access_token": "staging-tok",
                        "refresh_token": "staging-ref",
                        "workspace_id": ws2,
                        "workspace_name": "Staging"
                    }
                }
            }
        }
    });
    std::fs::write(config_dir.path().join("credentials.json"), creds.to_string()).unwrap();

    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args(["connections", "targets", "list", "--workspace", "staging-typo"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("not a valid workspace UUID"));

    // Valid stored workspace name placed after subcommand uses Staging's token and workspace UUID
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_CONFIG_DIR", config_dir.path())
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args(["connections", "targets", "list", "--workspace", "Staging"])
        .assert()
        .success()
        .stdout(predicates::str::contains("t-staging"));

    let all_requests = api.raw_requests.lock().unwrap().clone();
    assert!(
        !all_requests
            .iter()
            .any(|req| req.contains(&format!("/workspaces/{ws1}/"))),
        "typo must never fall back to active workspace {ws1}"
    );
    assert!(
        all_requests.iter().any(|req| {
            req.contains(&format!("/workspaces/{ws2}/connections/targets"))
                && req.to_ascii_lowercase().contains("authorization: bearer staging-tok")
        }),
        "expected Staging call to use staging-tok"
    );
}

#[test]
fn approvals_watch_polls_until_approved_and_prints_one_json_line_per_state() {
    let api = RecordingApi::start(vec![
        ("200 OK", approval_json("pending", None).to_string()),
        ("200 OK", approval_json("pending", None).to_string()),
        (
            "200 OK",
            approval_json("executed", Some("Linh Tran")).to_string(),
        ),
    ]);
    let output = cli(&api.base_url)
        .args([
            "approvals",
            "watch",
            APPROVAL_ID,
            "--json",
            "--interval",
            "1",
        ])
        .assert()
        .success()
        .get_output()
        .clone();
    let lines = json_lines(&output.stdout);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["state"], "pending");
    assert_eq!(lines[1]["state"], "approved");
    assert_eq!(lines[1]["source_status"], "executed");
    assert_eq!(lines[1]["decided_by"]["name"], "Linh Tran");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Waiting for a decision"));
    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains(&format!("/approvals/requests/{APPROVAL_ID} ")));
}

#[test]
fn approvals_watch_exits_one_when_declined_and_reads_a_decided_request_once() {
    let api = RecordingApi::start(vec![
        ("200 OK", approval_json("pending", None).to_string()),
        (
            "200 OK",
            approval_json("denied", Some("Linh Tran")).to_string(),
        ),
    ]);
    cli(&api.base_url)
        .args(["approvals", "watch", APPROVAL_ID, "--interval", "1"])
        .assert()
        .code(1)
        .stdout(predicates::str::contains(
            "state:     pending, no decision yet",
        ))
        .stdout(predicates::str::contains(
            "state:     declined by Linh Tran at 2026-11-07T02:26:05+00:00",
        ))
        .stderr(predicates::str::contains(
            "Not approved: the request was declined.",
        ));

    for (status, code, state) in [
        ("approved", 0, "approved"),
        ("expired", 1, "expired"),
        ("stale", 1, "superseded"),
    ] {
        let decided = RecordingApi::start(vec![(
            "200 OK",
            approval_json(status, Some("Linh Tran")).to_string(),
        )]);
        let output = cli(&decided.base_url)
            .args(["approvals", "watch", APPROVAL_ID, "--json"])
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        let lines = json_lines(&output);
        assert_eq!(lines.len(), 1, "{status}");
        assert_eq!(lines[0]["state"], state);
        assert_eq!(decided.requests().len(), 1);
    }
}

#[test]
fn approvals_watch_times_out_and_reports_unknown_ids() {
    let pending = MockApi::start(approval_json("pending", None).to_string());
    cli(&pending.base_url)
        .args(["approvals", "watch", APPROVAL_ID, "--timeout", "0"])
        .assert()
        .code(4)
        .stderr(predicates::str::contains(format!(
            "cloudthinker approvals watch {APPROVAL_ID}"
        )));

    let missing = MockApi::start_with_status(
        "404 Not Found",
        serde_json::json!({"detail": "approval_not_found"}).to_string(),
    );
    cli(&missing.base_url)
        .args(["approvals", "watch", APPROVAL_ID])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(format!(
            "approval request not found: {APPROVAL_ID}"
        )));
}

#[cfg(unix)]
#[test]
fn ctrl_c_stops_the_approval_watch_and_leaves_the_request_open() {
    use std::io::BufRead;
    use std::process::Stdio;

    let api = MockApi::start(approval_json("pending", None).to_string());
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args(["approvals", "watch", APPROVAL_ID, "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Waiting for a decision") {
        line.clear();
        assert!(stderr.read_line(&mut line).unwrap() > 0, "no waiting line");
    }
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::INT,
    )
    .unwrap();
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();

    assert_eq!(status.code(), Some(130), "{rest}");
    assert_eq!(json_lines(stdout.as_bytes())[0]["state"], "pending");
    assert!(rest.contains("the request stays open"), "{rest}");
}

#[test]
fn recommendations_ls_renders_savings_json_and_status_filter() {
    let recommendation = serde_json::json!({
        "id": RUN_ID,
        "type": "Cost Optimization - Rightsizing",
        "title": "Downsize the idle batch instance",
        "description": "The instance averages 3 percent CPU.",
        "potential_savings": 120.5,
        "effort": "low",
        "risk": "low",
        "status": "pending",
        "resource_name": "batch-worker",
        "created_by": CONV_ID,
        "created_at": "2026-07-20T00:00:00Z",
        "discussion_count": 0,
        "position": 0,
        "number": 7,
        "is_stale": false
    });
    let page = serde_json::json!({"data": [recommendation]}).to_string();
    let api = RecordingApi::start(vec![
        ("200 OK", page.clone()),
        ("200 OK", page),
        ("200 OK", r#"{"data":[]}"#.into()),
    ]);
    cli(&api.base_url)
        .args([
            "recommendations",
            "ls",
            "--status",
            "in-progress",
            "--limit",
            "3",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("$120.50"))
        .stdout(predicates::str::contains(
            "Downsize the idle batch instance",
        ))
        .stdout(predicates::str::contains("batch-worker"));

    let output = cli(&api.base_url)
        .args(["recommendations", "ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value[0]["potential_savings"], 120.5);
    assert_eq!(value[0]["status"], "pending");

    cli(&api.base_url)
        .args(["recommendations", "ls"])
        .assert()
        .success()
        .stdout("")
        .stderr(predicates::str::contains("No recommendations match."));

    let requests = api.requests();
    assert!(requests[0].contains("status=in_progress"));
    assert!(requests[0].contains("limit=3"));
}

#[cfg(unix)]
mod remote {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

    const WAIT: Duration = Duration::from_secs(20);
    const DETACH_KEY: &[u8] = b"\x1a";

    struct Fixture {
        dir: PathBuf,
        api: MockApi,
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let dir = PathBuf::from(format!("/tmp/ctr-{}", &id[..10]));
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            let dir = std::fs::canonicalize(dir).unwrap();
            std::os::unix::fs::symlink(
                assert_cmd::cargo::cargo_bin("cloudthinker"),
                dir.join("bin").join("cloudthinker"),
            )
            .unwrap();
            write_script(
                &dir.join("ssh"),
                "#!/bin/sh\n\
                 if [ -e \"$PWD/.link-down\" ]; then echo 'ssh: connect to host box port 22: Connection refused' >&2; exit 255; fi\n\
                 echo \"$1\" >> \"$HOME/ssh-targets\"\nexec sh -c \"$2\"\n",
            );
            write_script(
                &dir.join("cloudthinker-agent"),
                "#!/bin/bash\n\
                 announce_session() {\n\
                   if [ -f \"$HOME/agent-session-id\" ]; then\n\
                     printf '\\033]6973;'\n\
                     sleep 0.05\n\
                     printf '%s\\007' \"$(cat \"$HOME/agent-session-id\")\"\n\
                   fi\n\
                 }\n\
                 trap 'announce_session; echo REDRAW' USR2\n\
                 trap 'exit 130' TERM\n\
                 trap 'echo \"SIZE $(stty size)\"' WINCH\n\
                 echo \"$$\" > \"$CLOUDTHINKER_REMOTE_READY\"\n\
                 announce_session\n\
                 echo \"started remote=$CLOUDTHINKER_REMOTE update=$CLOUDTHINKER_NO_UPDATE_CHECK term=$TERM_PROGRAM\"\n\
                 echo \"host=$CLOUDTHINKER_REMOTE_HOST_PID\"\n\
                 echo \"cwd=$(pwd)\"\n\
                 echo \"args=$*\"\n\
                 while true; do\n\
                   if IFS= read -r -t 1 line; then\n\
                     case \"$line\" in quit) exit 7;; *) echo \"echo:$line\";; esac\n\
                   fi\n\
                 done\n",
            );
            Self {
                dir,
                api: MockApi::start(WHOAMI_BODY.into()),
            }
        }

        fn home(&self) -> &Path {
            &self.dir
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.dir.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            folder
        }

        fn state(&self) -> PathBuf {
            self.dir.join("state")
        }

        fn remote_bin(&self) -> PathBuf {
            self.dir.join("bin").join("cloudthinker")
        }

        fn open(&self, cwd: &Path) -> Client {
            self.client(&["remote", "box"], cwd, None)
        }

        fn client(&self, args: &[&str], cwd: &Path, remote_bin: Option<&Path>) -> Client {
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 30,
                    cols: 100,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut cmd = CommandBuilder::new(assert_cmd::cargo::cargo_bin("cloudthinker"));
            cmd.args(args);
            cmd.cwd(cwd);
            cmd.env("TERM", "xterm-256color");
            cmd.env("TERM_PROGRAM", "ghostty");
            cmd.env("HOME", self.dir.as_os_str());
            cmd.env("CLOUDTHINKER_REMOTE_DIR", self.state().as_os_str());
            cmd.env("CLOUDTHINKER_REMOTE_SSH", self.dir.join("ssh").as_os_str());
            cmd.env(
                "CLOUDTHINKER_REMOTE_BIN",
                remote_bin
                    .map_or_else(|| self.remote_bin(), Path::to_path_buf)
                    .as_os_str(),
            );
            cmd.env(
                "CLOUDTHINKER_AGENT_BIN",
                self.dir.join("cloudthinker-agent").as_os_str(),
            );
            cmd.env("CLOUDTHINKER_TOKEN", "test-access-token");
            cmd.env("CLOUDTHINKER_URL", &self.api.base_url);
            cmd.env("CLOUDTHINKER_NO_UPDATE_CHECK", "1");
            cmd.env_remove("CLOUDTHINKER_WORKSPACE");
            cmd.env_remove("CLOUDTHINKER_CODING_AGENT_DIR");
            cmd.env_remove("CLOUDTHINKER_CODING_AGENT_SESSION_DIR");
            cmd.env_remove("SSH_AUTH_SOCK");
            let child = pair.slave.spawn_command(cmd).unwrap();
            drop(pair.slave);
            let output = Arc::new(Mutex::new(Vec::new()));
            let mut reader = pair.master.try_clone_reader().unwrap();
            let sink = output.clone();
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                while let Ok(read) = reader.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buffer[..read]);
                }
            });
            let writer = pair.master.take_writer().unwrap();
            Client {
                child,
                master: pair.master,
                writer,
                output,
            }
        }

        fn link(&self, cwd: &Path, up: bool) {
            let marker = cwd.join(".link-down");
            if up {
                std::fs::remove_file(marker).unwrap();
            } else {
                std::fs::write(marker, b"").unwrap();
            }
        }

        fn drop_links(&self) {
            for pid in self.bridge_pids() {
                std::process::Command::new("kill")
                    .args(["-9", &pid])
                    .status()
                    .unwrap();
            }
        }

        fn bridge_pids(&self) -> Vec<String> {
            let out = std::process::Command::new("pgrep")
                .args([
                    "-f",
                    &format!("^{} remote-bridge", self.remote_bin().display()),
                ])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect()
        }

        fn agent_pids(&self) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(self.state()) else {
                return Vec::new();
            };
            let mut pids: Vec<String> = entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".ready"))
                .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
                .map(|pid| pid.trim().to_string())
                .filter(|pid| !pid.is_empty())
                .collect();
            pids.sort();
            pids
        }

        fn wait_agents(&self, count: usize) -> Vec<String> {
            let deadline = std::time::Instant::now() + WAIT;
            while std::time::Instant::now() < deadline {
                let pids = self.agent_pids();
                if pids.len() == count {
                    return pids;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!(
                "expected {count} running agents, found {:?}",
                self.agent_pids()
            );
        }

        fn write_session(&self, cwd: &Path, first_message: &str) -> PathBuf {
            let folder = self.dir.join(".cloudthinker/agent/sessions").join(format!(
                "--{}--",
                cwd.file_name().unwrap().to_string_lossy()
            ));
            std::fs::create_dir_all(&folder).unwrap();
            let file = folder.join("2026-10-18T12-00-00-000Z_a.jsonl");
            std::fs::write(
                &file,
                format!(
                    "{{\"type\":\"session\",\"version\":3,\"id\":\"a\",\"timestamp\":\"2026-10-18T12:00:00.000Z\",\"cwd\":\"{}\"}}\n\
                     {{\"type\":\"message\",\"id\":\"b\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"{first_message}\"}}],\"timestamp\":1}}}}\n",
                    cwd.display()
                ),
            )
            .unwrap();
            file
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for pid in self.agent_pids() {
                let _ = std::process::Command::new("kill").arg(&pid).status();
            }
            let _ = std::process::Command::new("pkill")
                .args(["-f", &format!("^{} ", self.remote_bin().display())])
                .status();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct Client {
        child: Box<dyn Child + Send + Sync>,
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        output: Arc<Mutex<Vec<u8>>>,
    }

    impl Client {
        fn send(&mut self, bytes: &[u8]) {
            self.writer.write_all(bytes).unwrap();
            self.writer.flush().unwrap();
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
        }

        fn mark(&self) -> usize {
            self.output.lock().unwrap().len()
        }

        fn find_after(&self, from: usize, needle: &str) -> Option<usize> {
            let output = self.output.lock().unwrap();
            output
                .get(from..)?
                .windows(needle.len())
                .position(|window| window == needle.as_bytes())
                .map(|at| from + at)
        }

        fn wait_after(&self, from: usize, needle: &str) -> usize {
            let deadline = std::time::Instant::now() + WAIT;
            while std::time::Instant::now() < deadline {
                if let Some(at) = self.find_after(from, needle) {
                    return at;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!(
                "timed out waiting for {needle:?}; screen so far:\n{}",
                self.text()
            );
        }

        fn wait_for(&self, needle: &str) {
            self.wait_after(0, needle);
        }

        fn value(&self, key: &str) -> String {
            let at = self.wait_after(0, key) + key.len();
            self.wait_after(at, "\n");
            let text = String::from_utf8_lossy(&self.output.lock().unwrap()[at..]).into_owned();
            text.lines().next().unwrap_or_default().trim().to_string()
        }

        fn exit_code(&mut self) -> u32 {
            let deadline = std::time::Instant::now() + WAIT;
            while std::time::Instant::now() < deadline {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status.exit_code();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("client did not exit; screen:\n{}", self.text());
        }

        fn resize(&self, rows: u16, cols: u16) {
            self.master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
        }
    }

    impl Drop for Client {
        fn drop(&mut self) {
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.kill();
            }
        }
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn pid_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn detach_in(fixture: &Fixture, cwd: &Path) {
        let mut client = fixture.open(cwd);
        client.wait_for("started remote=1");
        client.send(DETACH_KEY);
        assert_eq!(client.exit_code(), 0, "{}", client.text());
    }

    #[test]
    fn ca_cli_remote_agent_survives_a_closed_client_or_a_detach_and_reattaches_with_a_redraw() {
        let fixture = Fixture::new();
        let mut first = fixture.open(fixture.home());
        first.wait_for("started remote=1 update=1 term=ghostty");
        first.send(b"hello\r");
        first.wait_for("echo:hello");
        first.child.kill().unwrap();
        let _ = first.child.wait();

        let agent = fixture.wait_agents(1).remove(0);
        std::thread::sleep(Duration::from_millis(500));
        assert!(pid_alive(&agent), "the agent died with the client");

        let mut second = fixture.open(fixture.home());
        second.wait_for("REDRAW");
        second.send(b"again\r");
        second.wait_for("echo:again");
        second.send(DETACH_KEY);
        assert_eq!(second.exit_code(), 0);
        assert!(
            second
                .text()
                .contains("Detached · the agent in ~ keeps running"),
            "{}",
            second.text()
        );
        assert!(second.text().contains(tty_reset()));
        assert!(pid_alive(&agent), "the agent died on detach");

        let mut third = fixture.open(fixture.home());
        third.wait_for("REDRAW");
        third.send(b"last\r");
        third.wait_for("echo:last");
        assert!(
            !third.text().contains("started remote"),
            "a second agent started"
        );
        third.send(b"quit\r");
        assert_eq!(third.exit_code(), 1);
        assert!(third.text().contains(tty_reset()));
        std::thread::sleep(Duration::from_millis(300));
        let sockets = std::fs::read_dir(fixture.state())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".sock"))
            .count();
        assert_eq!(sockets, 0);
    }

    #[test]
    fn ca_cli_remote_remembers_the_machine_for_the_next_run() {
        let fixture = Fixture::new();
        let mut first = fixture.open(fixture.home());
        first.wait_for("Connecting to box…");
        first.wait_for("Starting a new agent in ~");
        first.wait_for("started remote=1");
        first.send(DETACH_KEY);
        assert_eq!(first.exit_code(), 0);
        let targets = std::fs::read_to_string(fixture.state().join("targets")).unwrap();
        assert_eq!(targets.lines().next(), Some("box"));

        let mut second = fixture.client(&["remote"], fixture.home(), None);
        second.wait_for("Back to your agent in ~");
        second.wait_for("REDRAW");
        assert!(!second.text().contains("started remote"));
        let shim_targets = std::fs::read_to_string(fixture.dir.join("ssh-targets")).unwrap();
        assert!(
            shim_targets.lines().all(|target| target == "box"),
            "{shim_targets}"
        );
        second.send(b"quit\r");
        assert_eq!(second.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_starts_in_the_same_folder_under_home_without_a_picker() {
        let fixture = Fixture::new();
        let app = fixture.folder("app");
        let mut client = fixture.open(&app);
        client.wait_for("Starting a new agent in ~/app");
        assert_eq!(client.value("cwd="), app.display().to_string());
        assert!(!client.text().contains("Recent folders"));
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_attaches_to_the_only_running_agent_from_another_folder() {
        let fixture = Fixture::new();
        let app = fixture.folder("app");
        detach_in(&fixture, &app);
        let agent = fixture.wait_agents(1).remove(0);

        let mut client = fixture.open(fixture.home());
        client.wait_for("Back to your agent in ~/app");
        client.wait_for("REDRAW");
        assert!(!client.text().contains("started remote"));
        assert_eq!(fixture.wait_agents(1), [agent]);
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_starts_in_home_and_reports_the_end_after_quit() {
        let fixture = Fixture::new();
        let mut client = fixture.open(fixture.home());
        client.wait_for("Starting a new agent in ~");
        assert!(!client.text().contains("Starting a new agent in ~/"));
        assert_eq!(client.value("cwd="), fixture.home().display().to_string());
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
        client.wait_for("The agent in ~ ended");
        assert!(client.text().contains(tty_reset()));
    }

    #[test]
    fn ca_cli_remote_picker_lists_running_agents_and_esc_starts_nothing() {
        let fixture = Fixture::new();
        detach_in(&fixture, &fixture.folder("app"));
        detach_in(&fixture, &fixture.folder("api"));
        let agents = fixture.wait_agents(2);

        let mut client = fixture.open(fixture.home());
        client.wait_for("cloudthinker remote · box");
        client.wait_for("Running");
        client.wait_for("~/app");
        client.wait_for("~/api");
        client.send(b"\x1b");
        assert_eq!(client.exit_code(), 0, "{}", client.text());
        assert!(!client.text().contains("Starting a new agent"));
        assert!(!client.text().contains("started remote"));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(fixture.agent_pids(), agents);
    }

    #[test]
    fn ca_cli_remote_continues_the_last_session_of_a_recent_folder() {
        let fixture = Fixture::new();
        let project = fixture.folder("proj");
        let session = fixture.write_session(&project, "fix login bug");

        let mut client = fixture.open(fixture.home());
        client.wait_for("Recent folders");
        client.wait_for("fix login bug");
        client.send(b"\r");
        let args = client.value("args=");
        assert!(
            args.contains(&format!("--session {}", session.display())),
            "{args}"
        );
        assert_eq!(client.value("cwd="), project.display().to_string());
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_ctrl_z_or_the_agent_detaches_and_the_agent_keeps_running() {
        let fixture = Fixture::new();
        let mut client = fixture.open(fixture.home());
        client.wait_for("started remote=1");
        let agent = fixture.wait_agents(1).remove(0);
        client.send(DETACH_KEY);
        assert_eq!(client.exit_code(), 0);
        assert!(
            client.text().contains(
                "Detached · the agent in ~ keeps running · cloudthinker remote returns to it"
            ),
            "{}",
            client.text()
        );
        std::thread::sleep(Duration::from_millis(300));
        assert!(pid_alive(&agent), "the agent died on Ctrl+Z");

        let mut again = fixture.open(fixture.home());
        again.wait_for("REDRAW");
        let host = client.value("host=");
        assert!(pid_alive(&host), "no host pid in the agent env: {host:?}");
        std::process::Command::new("kill")
            .args(["-USR1", &host])
            .status()
            .unwrap();
        assert_eq!(again.exit_code(), 0);
        assert!(
            again
                .text()
                .contains("Detached · the agent in ~ keeps running"),
            "{}",
            again.text()
        );
        std::thread::sleep(Duration::from_millis(300));
        assert!(pid_alive(&agent), "the agent died on an agent detach");
        assert!(pid_alive(&host), "the host died on an agent detach");
    }

    #[test]
    fn ca_cli_remote_shows_the_session_id_after_detach_disconnect_and_exit() {
        const INITIAL_ID: &str = "01935987-f4a3-7000-8000-000000000001";
        const NEXT_ID: &str = "01935987-f4a3-7000-8000-000000000002";
        let fixture = Fixture::new();
        let app = fixture.folder("app");
        let id_path = fixture.home().join("agent-session-id");
        std::fs::write(&id_path, INITIAL_ID).unwrap();

        let mut client = fixture.open(&app);
        client.wait_for("started remote=1");
        client.send(DETACH_KEY);
        assert_eq!(client.exit_code(), 0);
        let hint =
            format!("Session {INITIAL_ID} is still running. Return with cloudthinker remote");
        client.wait_for(&hint);
        let output = client.text();
        assert_eq!(output.matches(&hint).count(), 1);
        assert!(output.find(tty_reset()).unwrap() < output.find(&hint).unwrap());

        std::fs::write(&id_path, NEXT_ID).unwrap();
        let mut reattached = fixture.open(&app);
        reattached.wait_for("REDRAW");
        let mark = reattached.mark();
        fixture.link(&app, false);
        fixture.drop_links();
        reattached.wait_after(mark, "Connection lost");
        reattached.send(b"\x03");
        assert_eq!(reattached.exit_code(), 0);
        reattached.wait_for(&format!(
            "Left session {NEXT_ID}. Return with cloudthinker remote"
        ));

        fixture.link(&app, true);
        let mut reattached = fixture.open(&app);
        reattached.wait_for("REDRAW");
        reattached.send(b"quit\r");
        assert_eq!(reattached.exit_code(), 1);
        reattached.wait_for(&format!(
            "Session {NEXT_ID} ended. Resume with cloudthinker remote"
        ));
        assert!(
            reattached
                .text()
                .contains(&format!("-- --session {NEXT_ID}"))
        );
    }

    #[test]
    fn ca_cli_remote_reconnects_by_itself_after_the_link_drops() {
        let fixture = Fixture::new();
        let mut client = fixture.open(&fixture.folder("app"));
        client.wait_for("started remote=1");
        let bridges = fixture.bridge_pids();
        assert!(!bridges.is_empty(), "no bridge process found");
        let mark = client.mark();
        for pid in &bridges {
            std::process::Command::new("kill")
                .args(["-9", pid])
                .status()
                .unwrap();
        }
        client.wait_after(mark, "Connection lost · reconnecting");
        let redraw = client.wait_after(mark, "REDRAW");
        let between =
            String::from_utf8_lossy(&client.output.lock().unwrap()[mark..redraw]).into_owned();
        assert!(
            !between.contains(tty_reset()),
            "the screen was reset before the reattach"
        );
        client.resize(40, 140);
        client.wait_for("SIZE 40 140");
        client.send(b"after\r");
        client.wait_for("echo:after");
        let after = String::from_utf8_lossy(&client.output.lock().unwrap()[mark..]).into_owned();
        assert!(
            !after.contains("already running"),
            "a reconnect printed the start notice: {after}"
        );
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_new_attach_takes_over_and_the_old_client_exits_cleanly() {
        let fixture = Fixture::new();
        let mut first = fixture.open(fixture.home());
        first.wait_for("started remote=1");
        let mut second = fixture.open(fixture.home());
        second.wait_for("REDRAW");
        first.wait_for("Attached from another terminal");
        assert_eq!(first.exit_code(), 0);
        second.send(b"quit\r");
        assert_eq!(second.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_agent_that_ends_while_the_link_is_down_is_reported_and_not_restarted() {
        let fixture = Fixture::new();
        let app = fixture.folder("app");
        let mut client = fixture.open(&app);
        client.wait_for("started remote=1");
        let agent = fixture.wait_agents(1).remove(0);
        fixture.link(&app, false);
        let mark = client.mark();
        fixture.drop_links();
        client.wait_after(mark, "Connection lost");
        std::process::Command::new("kill")
            .arg(&agent)
            .status()
            .unwrap();
        fixture.wait_agents(0);
        std::thread::sleep(Duration::from_millis(300));
        fixture.link(&app, true);
        client.wait_after(mark, "The agent in ~/app ended");
        assert_eq!(client.exit_code(), 130);
        let after = String::from_utf8_lossy(&client.output.lock().unwrap()[mark..]).into_owned();
        assert!(
            !after.contains("started remote"),
            "a new agent started: {after}"
        );
        assert!(fixture.agent_pids().is_empty());
    }

    #[test]
    fn ca_cli_remote_window_replaced_while_away_does_not_take_the_agent_back() {
        let fixture = Fixture::new();
        let (first_cwd, second_cwd) = (fixture.folder("a"), fixture.folder("b"));
        let args = ["remote", "box", "--name", "shared"];
        let mut first = fixture.client(&args, &first_cwd, None);
        first.wait_for("started remote=1");
        fixture.link(&first_cwd, false);
        let mark = first.mark();
        fixture.drop_links();
        first.wait_after(mark, "Connection lost");
        let mut second = fixture.client(&args, &second_cwd, None);
        second.wait_for("REDRAW");
        fixture.link(&first_cwd, true);
        first.wait_for("Attached from another terminal");
        assert_eq!(first.exit_code(), 0);
        second.send(b"still\r");
        second.wait_for("echo:still");
        assert!(!second.text().contains("Attached from another terminal"));
        second.send(b"quit\r");
        assert_eq!(second.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_dropped_file_is_copied_and_pasted_as_a_remote_path() {
        let fixture = Fixture::new();
        let local = fixture.dir.join("notes from laptop.txt");
        std::fs::write(&local, b"laptop bytes").unwrap();
        let mut client = fixture.open(fixture.home());
        client.wait_for("started remote=1");
        let escaped = local.display().to_string().replace(' ', "\\ ");
        client.send(format!("\x1b[200~{escaped}\x1b[201~\r").as_bytes());
        client.wait_for("pastes/");
        let screen = client.text();
        let start = screen
            .find(&*fixture.state().join("pastes").display().to_string())
            .unwrap();
        let path: String = screen[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || "/._-".contains(*c))
            .collect();
        assert_eq!(std::fs::read(&path).unwrap(), b"laptop bytes");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(
            !screen.contains(&escaped),
            "the laptop path reached the agent"
        );
        client.send(b"quit\r");
        assert_eq!(client.exit_code(), 1);
    }

    #[test]
    fn ca_cli_remote_setup_failures_print_one_next_step_and_never_loop() {
        let fixture = Fixture::new();
        let too_old = fixture.dir.join("old-cloudthinker");
        write_script(
            &too_old,
            "#!/bin/sh\necho \"error: unrecognized subcommand 'remote-bridge'\" >&2\nexit 2\n",
        );
        let cases: [(PathBuf, &str); 2] = [
            (fixture.dir.join("missing"), "is not installed on box"),
            (too_old, "too old for remote"),
        ];
        for (bin, message) in cases {
            let mut client =
                fixture.client(&["remote", "box"], fixture.home(), Some(bin.as_path()));
            client.wait_for(message);
            if client.text().contains("[Y/n]") {
                client.send(b"n\r");
            }
            assert_eq!(client.exit_code(), 1, "{}", client.text());
            assert!(client.text().contains(message), "{}", client.text());
            assert!(!client.text().contains("reconnecting"));
            assert!(!client.text().contains("unrecognized subcommand"));
            assert!(!client.text().contains("not found"));
        }
        write_script(
            &fixture.dir.join("ssh"),
            "#!/bin/sh\necho 'ssh: connect to host box port 22: Connection refused' >&2\nexit 255\n",
        );
        let mut client = fixture.open(fixture.home());
        assert_eq!(client.exit_code(), 1);
        assert!(client.text().contains("ssh could not connect to box"));
        assert!(!client.text().contains("reconnecting"));
    }

    fn tty_reset() -> &'static str {
        "\x1b[?1000l"
    }
}

type Route = (String, &'static str, String);

struct RoutedApi {
    operation_results: std::sync::mpsc::Receiver<serde_json::Value>,
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    raw_requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RoutedApi {
    fn start(routes: Vec<Route>) -> Self {
        Self::start_with(routes, |_, _| None)
    }

    fn start_with(
        routes: Vec<Route>,
        reply: impl Fn(&str, &[String]) -> Option<(String, String)> + Send + 'static,
    ) -> Self {
        let (results, operation_results) = std::sync::mpsc::channel();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = requests.clone();
        let raw_requests = Arc::new(Mutex::new(Vec::new()));
        let raw_requests_thread = raw_requests.clone();
        let mut queues: std::collections::HashMap<String, VecDeque<(String, String)>> =
            std::collections::HashMap::new();
        for (route, status, body) in routes {
            queues
                .entry(route)
                .or_default()
                .push_back((status.to_string(), body));
        }
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let data = read_request(&mut socket);
                        let request = String::from_utf8_lossy(&data).into_owned();
                        let mut words = request.lines().next().unwrap_or_default().split(' ');
                        let method = words.next().unwrap_or_default();
                        let path = words
                            .next()
                            .unwrap_or_default()
                            .split('?')
                            .next()
                            .unwrap_or_default();
                        let route = format!("{method} {path}");
                        if method == "POST"
                            && path.ends_with("/result")
                            && let Some((_, body)) = request.split_once("\r\n\r\n")
                            && let Ok(value) = serde_json::from_str(body)
                        {
                            let _ = results.send(value);
                        }
                        let special = {
                            raw_requests_thread.lock().unwrap().push(request.clone());
                            let mut seen = requests_thread.lock().unwrap();
                            let special = reply(&route, &seen);
                            seen.push(route.clone());
                            special
                        };
                        let (status, body) = match (special, queues.get_mut(&route)) {
                            (Some(special), _) => special,
                            (None, Some(queue)) if queue.len() > 1 => queue.pop_front().unwrap(),
                            (None, Some(queue)) => queue.front().cloned().unwrap(),
                            (None, None) => ("500 Internal Server Error".into(), "{}".into()),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                        let _ = socket.flush();
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            operation_results,
            base_url: format!("http://{addr}"),
            requests,
            raw_requests,
            stop,
            handle: Some(handle),
        }
    }

    fn count(&self, route: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.as_str() == route)
            .count()
    }

    fn methods(&self, method: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.starts_with(&format!("{method} ")))
            .count()
    }
}

impl Drop for RoutedApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

const AWS_ID: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const AWS_SECOND_ID: &str = "aaaaaaaa-0000-4000-8000-000000000002";
const GITHUB_ID: &str = "aaaaaaaa-0000-4000-8000-000000000003";
const MCP_ID: &str = "bbbbbbbb-0000-4000-8000-000000000001";
const TEMPLATE_ID: &str = "cccccccc-0000-4000-8000-000000000001";
const BUILTIN_LIST: &str = "GET /api/v1/builtin-connection";
const MCP_LIST: &str = "GET /api/v1/mcp-connection";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";

fn builtin_row(id: &str, prefix: &str, alias: Option<&str>, installed: bool) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": format!("{prefix} account"),
        "prefix": prefix,
        "alias": alias,
        "aliases": [],
        "builtin_connection_type": "cloud",
        "env": [{"key": "AWS_SECRET_ACCESS_KEY", "value": "****wxyz", "type": "string"}],
        "tools": [{"name": "ec2_describe", "is_enabled": true}],
        "config": {"role_arn": "arn:aws:iam::123456789012:role/ct"},
        "is_connected": installed,
        "is_sandbox_supported": true,
        "connection_env_type": "production",
        "status": "connected",
        "catalog_status": if installed { "connected" } else { "not_connected" },
        "status_message": "",
        "auth_type": "STATIC",
        "can_retry": true,
        "updated_at": "2026-10-24T00:00:00Z"
    })
}

fn oauth_row(id: &str, prefix: &str) -> serde_json::Value {
    let mut row = builtin_row(id, prefix, None, true);
    row["auth_type"] = "OAUTH".into();
    row["can_retry"] = false.into();
    row
}

fn mcp_row(status: &str, message: &str) -> serde_json::Value {
    serde_json::json!({
        "id": MCP_ID,
        "name": "Docs MCP",
        "prefix": "docs",
        "mcp_transport_type": "streamable_http",
        "config": {"url": "https://mcp.example.com/mcp", "headers": {"Authorization": {"configured": true, "last4": "9f3c"}}},
        "tools": [{"name": "search", "is_enabled": true}],
        "status": status,
        "status_message": message,
        "description": null
    })
}

fn builtin_list(rows: &[serde_json::Value]) -> String {
    serde_json::json!({"data": rows, "connected_count": rows.len(), "popular_prefixes": []})
        .to_string()
}

fn mcp_list(rows: &[serde_json::Value]) -> String {
    serde_json::json!({"data": rows, "count": rows.len(), "connected_count": rows.len()})
        .to_string()
}

fn test_status(phase: &str, last_error: Option<&str>) -> String {
    serde_json::json!({"phase": phase, "started_at": "2026-10-24T00:00:00Z", "elapsed_ms": 1500, "last_error": last_error}).to_string()
}

fn builtin_test_route(id: &str) -> String {
    format!("GET /api/v1/builtin-connection/{id}/test-status")
}

fn workspace_routes(builtin: &[serde_json::Value], mcp: &[serde_json::Value]) -> Vec<Route> {
    vec![
        (BUILTIN_LIST.into(), "200 OK", builtin_list(builtin)),
        (MCP_LIST.into(), "200 OK", mcp_list(mcp)),
    ]
}

fn standard_workspace() -> Vec<Route> {
    workspace_routes(
        &[
            builtin_row(AWS_ID, "aws", Some("aws-prod"), true),
            builtin_row(TEMPLATE_ID, "github", None, false),
        ],
        &[mcp_row("connected", "")],
    )
}

fn routed(mut base: Vec<Route>, extra: Vec<Route>) -> RoutedApi {
    base.extend(extra);
    RoutedApi::start(base)
}

fn connections_cli(base_url: &str) -> Command {
    let mut cmd = cli(base_url);
    cmd.env("CLOUDTHINKER_LOGIN", "device")
        .timeout(Duration::from_secs(60));
    cmd
}

fn run_connections(api: &RoutedApi, args: &[&str]) -> (Option<i32>, String, String) {
    let output = connections_cli(&api.base_url)
        .arg("connections")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn ca_cli_22_list_shows_installed_connections_only() {
    let api = RoutedApi::start(standard_workspace());

    let (code, stdout, stderr) = run_connections(&api, &["list", "--json"]);

    assert_eq!(code, Some(0), "{stderr}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [AWS_ID, MCP_ID]);
    assert_eq!(rows[0]["kind"], "builtin");
    assert_eq!(rows[1]["kind"], "mcp");
    assert!(!stdout.contains(TEMPLATE_ID));

    let (code, stdout, _) = run_connections(&api, &["list"]);
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("CONNECTION ID\tTYPE\tPREFIX\tALIAS\tSTATUS\tNAME\n"));
    assert!(stdout.contains(&format!("{AWS_ID}\tbuiltin\taws\taws-prod\tconnected")));
}

#[test]
fn ca_cli_23_empty_list_points_at_connect_url() {
    let api = RoutedApi::start(workspace_routes(
        &[builtin_row(TEMPLATE_ID, "github", None, false)],
        &[],
    ));

    let (code, stdout, stderr) = run_connections(&api, &["list"]);

    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.is_empty());
    assert!(stderr.contains("No connections."));
    assert!(stderr.contains("cloudthinker connections connect-url <prefix>"));
}

#[test]
fn ca_cli_24_ambiguous_target_lists_candidates() {
    let api = routed(
        workspace_routes(
            &[
                builtin_row(AWS_ID, "aws", Some("aws-prod"), true),
                builtin_row(AWS_SECOND_ID, "aws", Some("aws-dev"), true),
            ],
            &[],
        ),
        vec![(
            builtin_test_route(AWS_SECOND_ID),
            "200 OK",
            test_status("succeeded", None),
        )],
    );

    let (code, _, stderr) = run_connections(&api, &["status", "aws"]);

    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains(AWS_ID) && stderr.contains(AWS_SECOND_ID),
        "{stderr}"
    );
    assert_eq!(api.count(BUILTIN_LIST), 1);
    assert_eq!(api.count(MCP_LIST), 1);
    assert_eq!(api.methods("GET"), 2);

    let (code, _, stderr) = run_connections(&api, &["status", "aws-dev", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(api.count(&builtin_test_route(AWS_SECOND_ID)), 1);
}

#[test]
fn ca_cli_25_unknown_target_hints_at_workspace() {
    let api = routed(
        standard_workspace(),
        vec![(
            builtin_test_route(AWS_ID),
            "404 Not Found",
            r#"{"detail":"Connection not found"}"#.into(),
        )],
    );

    for target in ["dddddddd-0000-4000-8000-000000000009", "azure", AWS_ID] {
        let (code, stdout, stderr) = run_connections(&api, &["status", target]);
        assert_eq!(code, Some(1), "{target}: {stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains("no connection matches"), "{stderr}");
        assert!(stderr.contains("--workspace"), "{stderr}");
    }
}

#[test]
fn ca_cli_26_show_json_omits_credentials() {
    let mut detail = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    detail["locations"] = serde_json::json!([{"key": "AWS_REGION", "value": "us-east-1"}]);
    detail["ssh_endpoint"] = serde_json::json!({"host": "10.0.0.1", "user": "root", "port": "22"});
    let api = routed(
        standard_workspace(),
        vec![(
            format!("GET /api/v1/builtin-connection/{AWS_ID}"),
            "200 OK",
            detail.to_string(),
        )],
    );

    for target in ["aws-prod", "docs"] {
        let (code, stdout, stderr) = run_connections(&api, &["show", target, "--json"]);
        assert_eq!(code, Some(0), "{stderr}");
        let shown: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert!(shown["id"].is_string());
        for secret in ["env", "config", "tools", "headers", "ssh_endpoint"] {
            assert!(
                shown.get(secret).is_none(),
                "{target} leaked {secret}: {stdout}"
            );
        }
        for value in ["****wxyz", "role_arn", "9f3c", "Authorization"] {
            assert!(!stdout.contains(value), "{target} leaked {value}: {stdout}");
        }
    }
    let (_, stdout, _) = run_connections(&api, &["show", "aws-prod", "--json"]);
    let shown: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(shown["locations"][0]["value"], "us-east-1");
}

#[test]
fn ca_cli_27_status_exit_follows_the_phase() {
    for (phase, expected) in [("failed", 1), ("running_script", 0), ("succeeded", 0)] {
        let api = routed(
            standard_workspace(),
            vec![(
                builtin_test_route(AWS_ID),
                "200 OK",
                test_status(
                    phase,
                    (phase == "failed").then_some("AccessDenied: role trust"),
                ),
            )],
        );

        let (code, stdout, stderr) = run_connections(&api, &["status", AWS_ID, "--json"]);

        assert_eq!(code, Some(expected), "{phase}: {stderr}");
        let test: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(test["phase"], phase);
        assert_eq!(api.count(&builtin_test_route(AWS_ID)), 1);
        if expected == 1 {
            assert!(stderr.contains("AccessDenied: role trust"), "{stderr}");
        }
    }
}

#[test]
fn ca_cli_28_wait_polls_until_success() {
    let route = builtin_test_route(AWS_ID);
    let api = routed(
        standard_workspace(),
        vec![
            (route.clone(), "200 OK", test_status("running_script", None)),
            (route.clone(), "200 OK", test_status("succeeded", None)),
        ],
    );

    let (code, stdout, stderr) = run_connections(&api, &["status", "aws-prod", "--wait"]);

    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("test:       succeeded"), "{stdout}");
    assert_eq!(api.count(&route), 2);
}

#[test]
fn ca_cli_29_wait_failure_reports_the_reason() {
    for (phase, reason) in [
        ("failed", "AccessDenied: role trust"),
        ("timeout", "sandbox did not answer"),
        ("cancelled", "Cancelled by user"),
    ] {
        let api = routed(
            standard_workspace(),
            vec![(
                builtin_test_route(AWS_ID),
                "200 OK",
                test_status(phase, Some(reason)),
            )],
        );
        let (code, _, stderr) = run_connections(&api, &["status", AWS_ID, "--wait"]);
        assert_eq!(code, Some(1), "{phase}: {stderr}");
        assert!(stderr.contains(reason), "{stderr}");
    }

    let mut failed_row = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    failed_row["status"] = "error".into();
    failed_row["status_message"] = "The provider rejected the token.".into();
    let api = routed(
        standard_workspace(),
        vec![
            (
                builtin_test_route(AWS_ID),
                "200 OK",
                test_status("failed", None),
            ),
            (
                format!("GET /api/v1/builtin-connection/{AWS_ID}"),
                "200 OK",
                failed_row.to_string(),
            ),
        ],
    );
    let (code, stdout, stderr) = run_connections(&api, &["status", AWS_ID, "--wait", "--json"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("The provider rejected the token."),
        "{stderr}"
    );
    let test: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(test["last_error"], "The provider rejected the token.");

    let api = routed(
        workspace_routes(&[], &[mcp_row("error", "401 from https://mcp.example.com")]),
        vec![(
            format!("GET /api/v1/mcp-connection/{MCP_ID}/test-status"),
            "200 OK",
            test_status("failed", None),
        )],
    );
    let (code, stdout, stderr) = run_connections(&api, &["status", "docs", "--wait", "--json"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("401 from https://mcp.example.com"),
        "{stderr}"
    );
    let test: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(test["last_error"], "401 from https://mcp.example.com");
}

#[test]
fn ca_cli_30_wait_timeout_prints_resume_hint() {
    let api = routed(
        standard_workspace(),
        vec![(
            builtin_test_route(AWS_ID),
            "200 OK",
            test_status("queued", None),
        )],
    );

    let (code, stdout, stderr) =
        run_connections(&api, &["status", "aws-prod", "--wait", "--timeout", "1"]);

    assert_eq!(code, Some(4), "{stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains(&format!("cloudthinker connections status {AWS_ID} --wait")),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn ca_cli_31_ctrl_c_stops_the_wait() {
    let route = builtin_test_route(AWS_ID);
    let api = routed(
        standard_workspace(),
        vec![(route.clone(), "200 OK", test_status("running_script", None))],
    );
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
        .env("CLOUDTHINKER_TOKEN", "test-access-token")
        .env("CLOUDTHINKER_URL", &api.base_url)
        .env_remove("CLOUDTHINKER_WORKSPACE")
        .args(["connections", "status", AWS_ID, "--wait"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while api.count(&route) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no test-status poll"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::INT,
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(
        stderr.contains(&format!("cloudthinker connections status {AWS_ID} --wait")),
        "{stderr}"
    );
}

#[test]
fn ca_cli_32_retry_forbidden_asks_an_admin() {
    let api = routed(
        standard_workspace(),
        vec![(
            format!("POST /api/v1/builtin-connection/{AWS_ID}/retry"),
            "403 Forbidden",
            r#"{"error":{"code":"insufficient_permissions","message":"You don't have permission to do that. Ask a workspace admin."}}"#.into(),
        )],
    );

    let (code, _, stderr) = run_connections(&api, &["retry", "aws-prod"]);

    assert_eq!(code, Some(7), "{stderr}");
    assert!(
        stderr.contains("You don't have permission to do that."),
        "{stderr}"
    );
    assert!(
        stderr
            .to_ascii_lowercase()
            .contains("ask a workspace admin"),
        "{stderr}"
    );
}

#[test]
fn ca_cli_33_retry_conflict_points_at_status_wait() {
    let api = routed(
        standard_workspace(),
        vec![(
            format!("POST /api/v1/builtin-connection/{AWS_ID}/retry"),
            "409 Conflict",
            r#"{"error":{"code":"CONNECTION_TESTING","message":"A connection test is already in progress.","retryable":false},"request_id":"r1","detail":{"message":"A connection test is already in progress.","code":"CONNECTION_TESTING"}}"#.into(),
        )],
    );

    let (code, _, stderr) = run_connections(&api, &["retry", AWS_ID]);

    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("already testing"), "{stderr}");
    assert!(
        stderr.contains(&format!("cloudthinker connections status {AWS_ID} --wait")),
        "{stderr}"
    );
}

#[test]
fn ca_cli_34_retry_rejects_mcp_without_a_request() {
    let api = RoutedApi::start(standard_workspace());

    let (code, _, stderr) = run_connections(&api, &["retry", "docs"]);

    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("built-in connections only"), "{stderr}");
    assert_eq!(api.methods("POST"), 0);
}

#[test]
fn ca_cli_35_retry_on_oauth_points_at_reconnect() {
    let api = RoutedApi::start(workspace_routes(&[oauth_row(GITHUB_ID, "github")], &[]));

    let (code, _, stderr) = run_connections(&api, &["retry", "github"]);

    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("cloudthinker connections connect-url github"),
        "{stderr}"
    );
    assert_eq!(api.methods("POST"), 0);
}

fn connect_routes() -> RoutedApi {
    routed(
        standard_workspace(),
        vec![(
            "GET /api/v1/cli/whoami".into(),
            "200 OK",
            WHOAMI_BODY.into(),
        )],
    )
}

#[test]
fn ca_cli_36_connect_url_builds_the_install_link() {
    let api = connect_routes();

    let (code, stdout, stderr) = run_connections(&api, &["connect-url", "github"]);

    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "{}/connectors?tab=builtin-connections&install=github&wsId={WORKSPACE_ID}\n",
            api.base_url
        )
    );

    for prefix in ["GitHub", "a/b", "x?tab=1"] {
        let (code, stdout, stderr) = run_connections(&api, &["connect-url", prefix]);
        assert_eq!(code, Some(2), "{prefix}: {stderr}");
        assert!(stdout.is_empty());
    }
    assert_eq!(api.count(BUILTIN_LIST), 1);

    let (code, stdout, stderr) = run_connections(&api, &["connect-url", "azure"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stdout.is_empty());
    assert!(stderr.contains("`azure`"), "{stderr}");
}

#[test]
fn ca_cli_37_connections_skill_and_help() {
    let expected = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("skills/cloudthinker-cli/connections.md"),
    )
    .unwrap();
    Command::cargo_bin("cloudthinker")
        .unwrap()
        .env("CLOUDTHINKER_URL", "http://127.0.0.1:1")
        .env_remove("CLOUDTHINKER_TOKEN")
        .args(["--skill", "connections"])
        .timeout(Duration::from_secs(5))
        .assert()
        .success()
        .stdout(expected);

    let help = Command::cargo_bin("cloudthinker")
        .unwrap()
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("connections")
    );
    for sub in [
        "list",
        "show",
        "status",
        "retry",
        "disconnect",
        "connect-url",
    ] {
        let output = Command::cargo_bin("cloudthinker")
            .unwrap()
            .args(["connections", sub, "--help"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{sub}");
    }
}

#[cfg(target_os = "linux")]
fn connect_url_with_opener(api: &RoutedApi, opener_exit: i32, ssh: bool) -> (String, String) {
    let bin = tempfile::tempdir().unwrap();
    let marker = bin.path().join("opened");
    let opener = bin.path().join("xdg-open");
    std::fs::write(
        &opener,
        format!(
            "#!/bin/sh\necho \"$1\" > '{}'\nexit {opener_exit}\n",
            marker.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = cli(&api.base_url);
    command
        .env("PATH", bin.path())
        .env("DISPLAY", ":0")
        .env_remove("CLOUDTHINKER_LOGIN")
        .env_remove("BROWSER")
        .env_remove("WSL_DISTRO_NAME")
        .env_remove("WSL_INTEROP")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .timeout(Duration::from_secs(60))
        .args(["connections", "connect-url", "github", "--json"]);
    if ssh {
        command.env("SSH_CONNECTION", "10.0.0.2 51000 10.0.0.1 22");
    }
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let opened = std::fs::read_to_string(&marker).unwrap_or_default();
    (String::from_utf8(output.stdout).unwrap(), opened)
}

#[cfg(target_os = "linux")]
#[test]
fn ca_cli_38_connect_url_opens_only_where_login_would() {
    let api = connect_routes();
    let url = format!(
        "{}/connectors?tab=builtin-connections&install=github&wsId={WORKSPACE_ID}",
        api.base_url
    );

    let (stdout, opened) = connect_url_with_opener(&api, 0, false);
    let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(link["url"], url.as_str());
    assert_eq!(link["opened"], true);
    assert_eq!(opened.trim(), url);

    let (stdout, opened) = connect_url_with_opener(&api, 0, true);
    let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(link["url"], url.as_str());
    assert_eq!(link["opened"], false);
    assert!(opened.is_empty());

    let (stdout, opened) = connect_url_with_opener(&api, 1, false);
    let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(link["url"], url.as_str());
    assert_eq!(link["opened"], false);
    assert_eq!(opened.trim(), url);
}

#[test]
fn ca_cli_39_connect_url_wait_follows_the_new_connection() {
    let existing = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    let added = builtin_row(AWS_SECOND_ID, "aws", Some("aws-2"), true);
    for (phase, expected) in [("succeeded", 0), ("failed", 1)] {
        let api = routed(
            vec![
                (
                    BUILTIN_LIST.into(),
                    "200 OK",
                    builtin_list(std::slice::from_ref(&existing)),
                ),
                (
                    BUILTIN_LIST.into(),
                    "200 OK",
                    builtin_list(std::slice::from_ref(&existing)),
                ),
                (
                    BUILTIN_LIST.into(),
                    "200 OK",
                    builtin_list(&[existing.clone(), added.clone()]),
                ),
                (MCP_LIST.into(), "200 OK", mcp_list(&[])),
            ],
            vec![
                (
                    "GET /api/v1/cli/whoami".into(),
                    "200 OK",
                    WHOAMI_BODY.into(),
                ),
                (
                    builtin_test_route(AWS_SECOND_ID),
                    "200 OK",
                    test_status(phase, (phase == "failed").then_some("bad key")),
                ),
            ],
        );

        let (code, stdout, stderr) =
            run_connections(&api, &["connect-url", "aws", "--wait", "--json"]);

        assert_eq!(code, Some(expected), "{phase}: {stderr}");
        let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(link["connection"]["id"], AWS_SECOND_ID);
        assert_eq!(link["test"]["phase"], phase);
        assert!(stderr.contains("/connectors?tab=builtin-connections&install=aws"));
        assert_eq!(api.count(&builtin_test_route(AWS_ID)), 0);
    }

    let mut errored = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    errored["status"] = "error".into();
    let mut reconnected = errored.clone();
    reconnected["status"] = "testing".into();
    let api = routed(
        vec![
            (
                BUILTIN_LIST.into(),
                "200 OK",
                builtin_list(std::slice::from_ref(&errored)),
            ),
            (
                BUILTIN_LIST.into(),
                "200 OK",
                builtin_list(std::slice::from_ref(&errored)),
            ),
            (
                BUILTIN_LIST.into(),
                "200 OK",
                builtin_list(std::slice::from_ref(&reconnected)),
            ),
            (MCP_LIST.into(), "200 OK", mcp_list(&[])),
        ],
        vec![
            (
                "GET /api/v1/cli/whoami".into(),
                "200 OK",
                WHOAMI_BODY.into(),
            ),
            (
                builtin_test_route(AWS_ID),
                "200 OK",
                test_status("succeeded", None),
            ),
        ],
    );
    let (code, stdout, stderr) = run_connections(&api, &["connect-url", "aws", "--wait", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(link["connection"]["id"], AWS_ID);
    assert!(stderr.contains("was reconnected"), "{stderr}");

    let api = connect_routes();
    let (code, stdout, stderr) = run_connections(
        &api,
        &[
            "connect-url",
            "github",
            "--wait",
            "--timeout",
            "0",
            "--json",
        ],
    );
    assert_eq!(code, Some(4), "{stderr}");
    let link: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        link["url"].as_str().unwrap().contains("install=github"),
        "{stdout}"
    );
    assert!(
        link["connection"].is_null() && link["test"].is_null(),
        "{stdout}"
    );

    let (code, _, stderr) =
        run_connections(&api, &["connect-url", "github", "--wait", "--timeout", "1"]);
    assert_eq!(code, Some(4), "{stderr}");
    assert!(
        stderr.contains("Timed out before a new github connection"),
        "{stderr}"
    );
}

#[test]
fn ca_cli_40_unknown_server_values_render_raw() {
    let mut row = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    row["status"] = "paused".into();
    row["auth_type"] = "SAML".into();
    let mut mcp = mcp_row("rotating", "");
    mcp["mcp_transport_type"] = "websocket".into();
    let route = builtin_test_route(AWS_ID);
    let api = routed(
        workspace_routes(&[row], &[mcp]),
        vec![
            (
                route.clone(),
                "200 OK",
                test_status("verifying_quota", None),
            ),
            (
                route.clone(),
                "200 OK",
                test_status("verifying_quota", None),
            ),
            (route.clone(), "200 OK", test_status("succeeded", None)),
        ],
    );

    let (code, stdout, stderr) = run_connections(&api, &["list", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rows[0]["status"], "paused");
    assert_eq!(rows[0]["auth"], "SAML");
    assert_eq!(rows[1]["status"], "rotating");
    assert_eq!(rows[1]["transport"], "websocket");
    let (code, stdout, _) = run_connections(&api, &["list"]);
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains(&format!("{AWS_ID}\tbuiltin\taws\taws-prod\tpaused")),
        "{stdout}"
    );

    let (code, stdout, stderr) = run_connections(&api, &["status", AWS_ID, "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let test: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(test["phase"], "verifying_quota");
    assert_eq!(test["terminal"], false);

    let (code, stdout, stderr) = run_connections(&api, &["status", AWS_ID, "--wait", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let test: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(test["phase"], "succeeded");
    assert_eq!(api.count(&route), 3);

    let mut hostile = builtin_row(AWS_ID, "aws", Some("aws-prod"), true);
    hostile["status"] = "pau\u{1b}[31msed\u{7}".into();
    let mut unset = builtin_row(AWS_SECOND_ID, "aws", Some("aws-dev"), true);
    unset["status"] = "unknown".into();
    let mut unset_detail = unset.clone();
    unset_detail["locations"] = serde_json::json!([]);
    let mut hostile_detail = hostile.clone();
    hostile_detail["locations"] = serde_json::json!([]);
    let api = routed(
        workspace_routes(&[hostile, unset], &[]),
        vec![
            (
                route.clone(),
                "200 OK",
                test_status("verify\u{1b}]0;owned\u{7}ing", None),
            ),
            (
                format!("GET /api/v1/builtin-connection/{AWS_SECOND_ID}"),
                "200 OK",
                unset_detail.to_string(),
            ),
            (
                format!("GET /api/v1/builtin-connection/{AWS_ID}"),
                "200 OK",
                hostile_detail.to_string(),
            ),
        ],
    );
    let clean = |text: &str| !text.contains('\u{1b}') && !text.contains('\u{7}');
    let (code, stdout, stderr) = run_connections(&api, &["list"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(clean(&stdout), "{stdout:?}");
    assert!(stdout.contains(&format!("{AWS_ID}\tbuiltin\taws\taws-prod\tpau[31msed\t")));
    assert!(stdout.contains(&format!(
        "{AWS_SECOND_ID}\tbuiltin\taws\taws-dev\tunknown\t"
    )));
    let (code, stdout, _) = run_connections(&api, &["list", "--json"]);
    assert_eq!(code, Some(0));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rows[0]["status"], "pau\u{1b}[31msed\u{7}");
    assert_eq!(rows[1]["status"], "unknown");
    let (code, stdout, _) = run_connections(&api, &["show", "aws-prod"]);
    assert_eq!(code, Some(0));
    assert!(
        clean(&stdout) && stdout.contains("status:     pau[31msed\n"),
        "{stdout:?}"
    );
    let (code, stdout, _) = run_connections(&api, &["show", "aws-dev"]);
    assert_eq!(code, Some(0));
    assert!(stdout.contains("status:     unknown\n"), "{stdout}");
    let (code, stdout, stderr) = run_connections(&api, &["status", AWS_ID]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(clean(&stdout) && clean(&stderr), "{stdout:?} {stderr:?}");
    assert!(
        stdout.contains("test:       verify]0;owneding\n"),
        "{stdout:?}"
    );
}

fn disconnect_accepted(mut connection: serde_json::Value) -> String {
    connection["status"] = "disconnecting".into();
    connection["status_message"] = "Disconnect queued".into();
    serde_json::json!({
        "connection": connection,
        "disconnect_status": {"phase": "queued", "started_at": null, "elapsed_ms": null, "last_error": null}
    })
    .to_string()
}

#[test]
fn ca_cli_41_disconnect_needs_yes_off_a_terminal() {
    let builtin_delete = format!("DELETE /api/v1/builtin-connection/{AWS_ID}");
    let mcp_delete = format!("DELETE /api/v1/mcp-connection/{MCP_ID}");
    let api = routed(
        standard_workspace(),
        vec![
            (
                builtin_delete.clone(),
                "202 Accepted",
                disconnect_accepted(builtin_row(AWS_ID, "aws", Some("aws-prod"), true)),
            ),
            (
                mcp_delete.clone(),
                "202 Accepted",
                disconnect_accepted(mcp_row("connected", "")),
            ),
        ],
    );

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "aws-prod"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains(&format!(
            "cloudthinker --url {} connections disconnect aws-prod --yes",
            api.base_url
        )),
        "{stderr}"
    );
    let output = connections_cli(&api.base_url)
        .env_remove("CLOUDTHINKER_TOKEN")
        .args([
            "--workspace",
            "Team Ops",
            "connections",
            "disconnect",
            "aws prod",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "cloudthinker --url {} --workspace 'Team Ops' connections disconnect 'aws prod' --yes",
            api.base_url
        )),
        "{stderr}"
    );
    assert!(api.requests.lock().unwrap().is_empty());

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "aws-prod", "--yes"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "connection: {AWS_ID}\nname:       aws account\ntype:       builtin\nstatus:     disconnecting\ndisconnect: queued\n"
        )
    );
    assert!(stderr.contains("finishes it in the background"), "{stderr}");
    assert_eq!(api.count(&builtin_delete), 1);

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "docs", "-y", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let body: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(body["id"], MCP_ID);
    assert_eq!(body["kind"], "mcp");
    assert_eq!(body["status"], "disconnecting");
    assert_eq!(body["disconnect_phase"], "queued");
    assert!(!stdout.contains("Authorization"), "{stdout}");
    assert!(!stdout.contains("tools"), "{stdout}");
    assert_eq!(api.count(&mcp_delete), 1);
    assert_eq!(api.methods("DELETE"), 2);
}

#[test]
fn ca_cli_42_disconnect_reports_server_refusals() {
    let api = routed(
        workspace_routes(
            &[
                builtin_row(AWS_ID, "aws", Some("aws-prod"), true),
                builtin_row(GITHUB_ID, "github", None, true),
                builtin_row(AWS_SECOND_ID, "gitlab", None, true),
            ],
            &[],
        ),
        vec![
            (
                format!("DELETE /api/v1/builtin-connection/{AWS_ID}"),
                "403 Forbidden",
                r#"{"error":{"code":"insufficient_permissions","message":"You don't have permission to do that. Ask a workspace admin."}}"#.into(),
            ),
            (
                format!("DELETE /api/v1/builtin-connection/{GITHUB_ID}"),
                "409 Conflict",
                r#"{"error":{"code":"CR_SETUP_ACTIVE","message":"Cannot disconnect: this connection has an active Review setup. Remove the Review setup first.","retryable":false},"request_id":"r1","detail":{"message":"Cannot disconnect: this connection has an active Review setup. Remove the Review setup first.","code":"CR_SETUP_ACTIVE"}}"#.into(),
            ),
            (
                format!("DELETE /api/v1/builtin-connection/{AWS_SECOND_ID}"),
                "404 Not Found",
                r#"{"detail":"Connection not found"}"#.into(),
            ),
        ],
    );

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "aws-prod", "--yes"]);
    assert_eq!(code, Some(7), "{stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("You don't have permission to do that."),
        "{stderr}"
    );
    assert!(
        stderr
            .to_ascii_lowercase()
            .contains("ask a workspace admin"),
        "{stderr}"
    );

    let (code, _, stderr) = run_connections(&api, &["disconnect", "github", "--yes"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("Remove the Review setup first"), "{stderr}");

    let (code, _, stderr) = run_connections(&api, &["disconnect", AWS_SECOND_ID, "--yes"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("no connection matches"), "{stderr}");
}

#[test]
fn ca_cli_43_disconnect_without_one_match_sends_no_delete() {
    let api = RoutedApi::start(workspace_routes(
        &[
            builtin_row(AWS_ID, "aws", Some("aws-prod"), true),
            builtin_row(AWS_SECOND_ID, "aws", Some("aws-dev"), true),
            builtin_row(TEMPLATE_ID, "github", None, false),
        ],
        &[],
    ));

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "aws", "--yes"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains(AWS_ID) && stderr.contains(AWS_SECOND_ID),
        "{stderr}"
    );

    let (code, stdout, stderr) = run_connections(&api, &["disconnect", "github", "--yes"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.is_empty());
    assert!(stderr.contains("no connection matches"), "{stderr}");

    assert_eq!(api.methods("DELETE"), 0);
}

fn doctor_home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn doctor_cli(base_url: &str, home: &std::path::Path) -> Command {
    let mut cmd = cli(base_url);
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("CLOUDTHINKER_CONFIG_DIR", home.join("config"))
        .env("AXOUPDATER_CONFIG_PATH", home.join("receipt"))
        .env(
            "CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL",
            "http://127.0.0.1:1",
        )
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("TERM", "xterm-kitty")
        .env_remove("TERM_PROGRAM")
        .env_remove("CLOUDTHINKER_CODING_AGENT_DIR")
        .env_remove("CLOUDTHINKER_OUTPOST_ID")
        .env_remove("CLOUDTHINKER_WORKER_TOKEN")
        .current_dir(home)
        .timeout(Duration::from_secs(90));
    cmd
}

fn doctor_json(cmd: &mut Command) -> (Option<i32>, serde_json::Value, String) {
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is not JSON ({error}); stderr: {stderr}"));
    (output.status.code(), value, stderr)
}

fn object_keys(value: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

const TOP_DOCTOR_KEYS: [&str; 9] = [
    "checks",
    "cli_version",
    "connections",
    "exit_code",
    "origin",
    "origin_source",
    "overall",
    "user_id",
    "workspace_id",
];
const TOP_DOCTOR_CHECK_KEYS: [&str; 12] = [
    "action",
    "area",
    "cause",
    "connection_id",
    "connection_name",
    "connection_status",
    "http_status",
    "id",
    "kind",
    "status",
    "summary",
    "test_phase",
];
const TOP_DOCTOR_IDS: [&str; 8] = [
    "cli",
    "configuration",
    "credentials",
    "api",
    "identity",
    "workspace",
    "connections",
    "release",
];

fn assert_top_doctor_contract(report: &serde_json::Value, exit: i32) {
    assert_eq!(object_keys(report), TOP_DOCTOR_KEYS);
    assert_eq!(
        object_keys(&report["connections"]),
        ["checked", "installed", "omitted"]
    );
    assert_eq!(report["exit_code"], exit);
    assert_eq!(report["cli_version"], env!("CARGO_PKG_VERSION"));
    assert!(
        ["healthy", "warn", "error", "skipped", "unknown"]
            .contains(&report["overall"].as_str().unwrap())
    );
    let checks = report["checks"].as_array().unwrap();
    for check in checks {
        assert_eq!(object_keys(check), TOP_DOCTOR_CHECK_KEYS, "{check}");
        assert!(
            ["healthy", "warn", "error", "skipped", "unknown"]
                .contains(&check["status"].as_str().unwrap()),
            "{check}"
        );
        assert!(
            check["cause"].is_null()
                || ["usage", "auth", "deadline", "failure", "interrupted"]
                    .contains(&check["cause"].as_str().unwrap()),
            "{check}"
        );
    }
    let ids: Vec<&str> = checks
        .iter()
        .filter(|check| check["connection_id"].is_null())
        .map(|check| check["id"].as_str().unwrap())
        .collect();
    let mut wanted = TOP_DOCTOR_IDS.iter().peekable();
    for id in &ids {
        if wanted.peek() == Some(&id) {
            wanted.next();
        }
    }
    assert!(wanted.peek().is_none(), "ids out of order: {ids:?}");
}

fn top_check<'a>(report: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == id && check["connection_id"].is_null())
        .unwrap_or_else(|| panic!("no {id} check in {report}"))
}

fn doctor_routes(builtin: &[serde_json::Value], mcp: &[serde_json::Value]) -> Vec<Route> {
    let mut routes = workspace_routes(builtin, mcp);
    routes.push((
        "GET /api/v1/utils/health-check/".into(),
        "200 OK",
        "true".into(),
    ));
    routes.push((
        "GET /api/v1/cli/whoami".into(),
        "200 OK",
        WHOAMI_BODY.into(),
    ));
    routes
}

#[test]
fn doctor_contract_no_connections_warns_and_exits_zero() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli(&api.base_url, home.path()).args(["doctor", "--json"]));

    assert_eq!(code, Some(0), "{stderr}");
    assert_top_doctor_contract(&report, 0);
    assert_eq!(report["overall"], "warn");
    assert_eq!(report["origin"], api.base_url);
    assert_eq!(report["origin_source"], "environment");
    assert_eq!(report["user_id"], CONV_ID);
    assert_eq!(report["workspace_id"], RUN_ID);
    assert_eq!(
        report["connections"],
        serde_json::json!({"installed": 0, "checked": 0, "omitted": 0})
    );
    assert_eq!(top_check(&report, "api")["status"], "healthy");
    assert_eq!(top_check(&report, "api")["http_status"], 200);
    assert_eq!(top_check(&report, "identity")["status"], "healthy");
    assert_eq!(
        top_check(&report, "connections"),
        &serde_json::json!({
            "id": "connections", "area": "connections", "status": "warn",
            "summary": "None installed in this workspace",
            "action": "Add a Connection in the app when your task needs one.",
            "cause": null, "connection_id": null, "connection_name": null, "kind": null,
            "connection_status": null, "test_phase": null, "http_status": null
        })
    );
}

#[test]
fn doctor_contract_failed_connection_test_exits_one_with_connection_rows() {
    let api = RoutedApi::start({
        let mut routes = doctor_routes(
            &[builtin_row(AWS_ID, "aws", Some("aws-prod"), true)],
            &[mcp_row("connected", "")],
        );
        routes.push((
            builtin_test_route(AWS_ID),
            "200 OK",
            test_status("succeeded", None),
        ));
        routes.push((
            format!("GET /api/v1/mcp-connection/{MCP_ID}/test-status"),
            "200 OK",
            test_status("failed", Some("bad token")),
        ));
        routes
    });
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli(&api.base_url, home.path()).args(["doctor", "--json"]));

    assert_eq!(code, Some(1), "{stderr}");
    assert_top_doctor_contract(&report, 1);
    assert_eq!(report["overall"], "error");
    assert_eq!(
        report["connections"],
        serde_json::json!({"installed": 2, "checked": 2, "omitted": 0})
    );
    let rows: Vec<&serde_json::Value> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| !check["connection_id"].is_null())
        .collect();
    assert_eq!(
        rows,
        [
            &serde_json::json!({
                "id": "connection", "area": "connections", "status": "healthy",
                "summary": "Connected; last test passed", "action": null, "cause": null,
                "connection_id": AWS_ID, "connection_name": "aws account", "kind": "builtin",
                "connection_status": "connected", "test_phase": "succeeded", "http_status": null
            }),
            &serde_json::json!({
                "id": "connection", "area": "connections", "status": "error",
                "summary": "Last test failed, timed out, or was cancelled",
                "action": "Open the Connection in the app and run its test again.",
                "cause": "failure",
                "connection_id": MCP_ID, "connection_name": "Docs MCP", "kind": "mcp",
                "connection_status": "connected", "test_phase": "failed", "http_status": null
            }),
        ]
    );
    assert_eq!(top_check(&report, "connections")["status"], "error");
    assert_eq!(
        top_check(&report, "connections")["summary"],
        "1 of 2 connected and passing"
    );
}

#[test]
fn doctor_contract_unreachable_server_exits_one() {
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli("http://127.0.0.1:1", home.path()).args(["doctor", "--json"]));

    assert_eq!(code, Some(1), "{stderr}");
    assert_top_doctor_contract(&report, 1);
    assert_eq!(top_check(&report, "credentials")["status"], "healthy");
    assert_eq!(top_check(&report, "api")["status"], "unknown");
    assert_eq!(top_check(&report, "api")["cause"], "failure");
    assert_eq!(top_check(&report, "identity")["status"], "error");
    assert_eq!(top_check(&report, "workspace")["status"], "skipped");
}

#[test]
fn doctor_contract_workspace_with_environment_token_exits_two() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    let (code, report, stderr) = doctor_json(doctor_cli(&api.base_url, home.path()).args([
        "--workspace",
        "Production",
        "doctor",
        "--json",
    ]));

    assert_eq!(code, Some(2), "{stderr}");
    assert_top_doctor_contract(&report, 2);
    assert_eq!(top_check(&report, "credentials")["cause"], "usage");
    assert_eq!(top_check(&report, "api")["status"], "skipped");
}

#[test]
fn doctor_contract_rejected_credential_exits_three() {
    let api = RoutedApi::start(vec![
        (
            "GET /api/v1/utils/health-check/".into(),
            "200 OK",
            "true".into(),
        ),
        (
            "GET /api/v1/cli/whoami".into(),
            "401 Unauthorized",
            "{}".into(),
        ),
    ]);
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli(&api.base_url, home.path()).args(["doctor", "--json"]));

    assert_eq!(code, Some(3), "{stderr}");
    assert_top_doctor_contract(&report, 3);
    assert_eq!(top_check(&report, "identity")["status"], "error");
    assert_eq!(top_check(&report, "identity")["cause"], "auth");
    assert!(top_check(&report, "identity")["http_status"].is_null());
}

#[cfg(unix)]
#[test]
fn doctor_contract_worker_doctor_json_shape_and_failure_exit() {
    let home = doctor_home();
    let workdir = home.path().join("served");
    std::fs::create_dir_all(&workdir).unwrap();

    let (code, report, stderr) = doctor_json(doctor_cli("http://127.0.0.1:1", home.path()).args([
        "worker",
        "doctor",
        "--json",
        "--workdir",
        workdir.to_str().unwrap(),
    ]));

    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(object_keys(&report), ["checks", "cli_version", "ok"]);
    assert_eq!(report["cli_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["ok"], false);
    let checks = report["checks"].as_array().unwrap();
    let ids: Vec<&str> = checks
        .iter()
        .map(|check| check["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "cli_version",
            "https",
            "clock_skew",
            "credential",
            "workdir",
            "state_dir",
            "service",
            "git",
            "sandbox",
            "container"
        ]
    );
    for check in checks {
        let keys = object_keys(check);
        assert!(
            keys == ["detail", "id", "status"] || keys == ["detail", "fix", "id", "status"],
            "{check}"
        );
        assert!(
            ["pass", "warn", "fail", "skipped"].contains(&check["status"].as_str().unwrap()),
            "{check}"
        );
    }
    assert_eq!(checks[1]["status"], "fail");
    assert!(checks[1]["fix"].is_string());
    assert_eq!(checks[2]["status"], "skipped");
    assert!(checks[2].get("fix").is_none());
    assert_eq!(checks[3]["status"], "fail");
    assert_eq!(checks[4]["status"], "pass");
}

#[cfg(unix)]
#[test]
fn worker_doctor_keeps_the_server_reason_for_a_rejected_credential() {
    let api = RoutedApi::start(vec![(
        "GET /api/v1/executor-workers/credential".into(),
        "401 Unauthorized",
        r#"{"error":{"code":"EXECUTOR_WORKER_UNAUTHORIZED","message":"This worker was revoked by a workspace admin."}}"#.into(),
    )]);
    let home = doctor_home();
    let workdir = home.path().join("served");
    std::fs::create_dir_all(&workdir).unwrap();

    let (_, report, stderr) = doctor_json(
        doctor_cli(&api.base_url, home.path())
            .env("CLOUDTHINKER_WORKER_TOKEN", "worker-token")
            .args([
                "worker",
                "doctor",
                "--json",
                "--outpost",
                "00000000-0000-0000-0000-0000000000aa",
                "--workdir",
                workdir.to_str().unwrap(),
            ]),
    );

    let credential = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap();
    assert_eq!(credential["status"], "fail", "{stderr}");
    assert_eq!(
        credential["detail"],
        "The server rejected the credential: This worker was revoked by a workspace admin."
    );
    assert!(
        credential["fix"].as_str().unwrap().starts_with(
            "Get a new command in Settings > Sandboxes, or ask a workspace admin for one"
        ),
        "{credential}"
    );
}

#[test]
fn doctor_contract_cyber_doctor_json_shape_exits_zero_with_missing_tools() {
    let home = doctor_home();

    let (code, report, stderr) = doctor_json(
        doctor_cli("http://127.0.0.1:1", home.path()).args(["cyber", "doctor", "--json"]),
    );

    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        object_keys(&report),
        [
            "bola_ready",
            "config",
            "config_file",
            "context",
            "floor",
            "identities",
            "mode",
            "mode_reason",
            "platform",
            "toolpack"
        ]
    );
    assert_eq!(report["bola_ready"], false);
    assert_eq!(report["identities"], serde_json::json!([]));
    assert_eq!(report["context"], serde_json::json!([]));
    assert!(report["mode"].is_string() && report["mode_reason"].is_string());
    assert!(report["config_file"].is_string());
    assert!(report["config"].is_object());
    let floor = report["floor"].as_array().unwrap();
    let names: Vec<&str> = floor
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["curl", "python3 >= 3.10", "discovery runtime"]);
    for tool in floor {
        assert_eq!(object_keys(tool), ["name", "present"]);
        assert!(tool["present"].is_boolean());
    }
    let toolpack = report["toolpack"].as_array().unwrap();
    assert!(!toolpack.is_empty());
    for tool in toolpack {
        assert_eq!(object_keys(tool), ["name", "path", "status", "version"]);
        assert!(tool["path"].is_null());
        assert!(
            ["missing", "unsupported"].contains(&tool["status"].as_str().unwrap()),
            "{tool}"
        );
    }
}

const LOUPE_CHECK: &str = "POST /api/v1/code-review/setup/loupe-target/check";
const LOUPE_TARGET: &str = "dddddddd-0000-4000-8000-000000000001";

fn loupe_readiness(state: &str, observed: Option<serde_json::Value>) -> String {
    serde_json::json!({
        "state": state,
        "target_id": LOUPE_TARGET,
        "repository": "group/app",
        "detail": null,
        "checks": [
            {"name": "node", "passed": true, "required": true, "detail": "v22"},
            {"name": "chromium", "passed": state == "ready", "required": true, "detail": null}
        ],
        "observed": observed
    })
    .to_string()
}

fn loupe_observation() -> serde_json::Value {
    serde_json::json!({
        "state": "full",
        "provider": "gitlab",
        "repository": "group/app",
        "target_id": LOUPE_TARGET,
        "connection_id": AWS_ID,
        "checked_at": "2026-11-01T00:00:00Z",
        "generation": GITHUB_ID,
        "check_pending": false,
        "has_saved_observations": true,
        "enabled": true,
        "partial_accepted": false,
        "detail": "Saved sign-in and base page checked."
    })
}

fn assert_review_doctor_contract(report: &serde_json::Value) {
    assert_eq!(
        object_keys(report),
        ["coverage", "loupe_readiness", "prerequisites"]
    );
    assert_eq!(
        object_keys(&report["prerequisites"]),
        [
            "checks",
            "detail",
            "observed",
            "repository",
            "state",
            "target_id"
        ]
    );
    for check in report["prerequisites"]["checks"].as_array().unwrap() {
        assert_eq!(object_keys(check), ["detail", "name", "passed", "required"]);
    }
}

#[test]
fn doctor_contract_review_doctor_needs_setup_exits_one() {
    let api = RoutedApi::start(vec![(
        LOUPE_CHECK.into(),
        "200 OK",
        loupe_readiness("needs_setup", None),
    )]);
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli(&api.base_url, home.path()).args(["review", "doctor", "--json"]));

    assert_eq!(code, Some(1), "{stderr}");
    assert_review_doctor_contract(&report);
    assert_eq!(report["loupe_readiness"], "not_checked");
    assert_eq!(report["prerequisites"]["state"], "needs_setup");
    assert_eq!(report["prerequisites"]["observed"], serde_json::Value::Null);
    assert_eq!(
        report["coverage"],
        "These are prerequisite checks only. App startup, sign-in, browser journeys, and base comparison were not verified."
    );
}

#[test]
fn doctor_contract_review_doctor_ready_and_full_exits_zero() {
    let api = RoutedApi::start(vec![(
        LOUPE_CHECK.into(),
        "200 OK",
        loupe_readiness("ready", Some(loupe_observation())),
    )]);
    let home = doctor_home();

    let (code, report, stderr) =
        doctor_json(doctor_cli(&api.base_url, home.path()).args(["review", "doctor", "--json"]));

    assert_eq!(code, Some(0), "{stderr}");
    assert_review_doctor_contract(&report);
    assert_eq!(report["loupe_readiness"], "full");
    assert_eq!(
        object_keys(&report["prerequisites"]["observed"]),
        [
            "check_pending",
            "checked_at",
            "connection_id",
            "detail",
            "enabled",
            "generation",
            "has_saved_observations",
            "partial_accepted",
            "provider",
            "repository",
            "state",
            "target_id"
        ]
    );
    assert_eq!(
        report["coverage"],
        "Stored setup observations; app journeys were not rechecked by this command."
    );
}

#[test]
fn doctor_contract_review_doctor_usage_and_auth_exits() {
    let home = doctor_home();
    let output = doctor_cli("http://127.0.0.1:1", home.path())
        .args(["review", "doctor", "--json", "--connection", AWS_ID])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());

    let api = RoutedApi::start(vec![(LOUPE_CHECK.into(), "401 Unauthorized", "{}".into())]);
    let output = doctor_cli(&api.base_url, home.path())
        .args(["review", "doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
}

fn doctor_text(cmd: &mut Command) -> (Option<i32>, String) {
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    for line in stdout.lines() {
        assert!(line.chars().count() <= 80, "wider than 80 columns: {line}");
    }
    (output.status.code(), stdout)
}

fn install_fake_agent(home: &std::path::Path) {
    let dir = home
        .join(".cloudthinker/agent/bin")
        .join(env!("CARGO_PKG_VERSION"))
        .join("cloudthinker-agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cloudthinker-agent"), b"agent").unwrap();
}

#[test]
fn doctor_text_all_healthy_is_one_line() {
    let api = RoutedApi::start({
        let mut routes = doctor_routes(&[builtin_row(AWS_ID, "aws", Some("aws-prod"), true)], &[]);
        routes.push((
            builtin_test_route(AWS_ID),
            "200 OK",
            test_status("succeeded", None),
        ));
        routes
    });
    let home = doctor_home();
    install_fake_agent(home.path());

    let (code, text) = doctor_text(doctor_cli(&api.base_url, home.path()).arg("doctor"));

    assert_eq!(code, Some(0));
    assert_eq!(
        text,
        format!(
            "✓ doctor · {} · all checks passed\n",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn doctor_text_names_healthy_areas_and_one_row_per_warning() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();

    let (code, text) = doctor_text(doctor_cli(&api.base_url, home.path()).arg("doctor"));

    assert_eq!(code, Some(0));
    assert_eq!(
        text,
        format!(
            "doctor · {} · {}\n\
             ✓ Install · Sign-in · Host · Network · Terminal · Project\n\
             ! Connections  None installed in this workspace\n\
             ! Agent        Not installed yet · cloudthinker agent\n",
            env!("CARGO_PKG_VERSION"),
            api.base_url
        )
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_text_prints_a_long_fix_in_full_on_its_own_line() {
    let home = doctor_home();
    let empty = home.path().join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();

    let (code, text) = doctor_text(
        doctor_cli("http://127.0.0.1:1", home.path())
            .env("PATH", &empty)
            .args(["cyber", "doctor"]),
    );

    assert_eq!(code, Some(0));
    assert_eq!(
        text,
        format!(
            "cyber doctor · {}\n\
             ✓ Platform · Config · Mode\n\
             ! Authz     Fewer than 2 identities; an authorization test (BOLA) needs two\n\
             \x20           roles\n\
             \x20           → cloudthinker cyber config set auth.<role> <ENV_VAR>\n\
             ! Tools     curl not found\n\
             ! Tools     python3 >= 3.10 not found\n\
             ! Toolpack  httpx 1.6.10 missing · cloudthinker cyber doctor --fix\n\
             ! Toolpack  katana 1.7.0 missing · cloudthinker cyber doctor --fix\n",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn doctor_text_signed_out_names_the_login_command() {
    let api = RoutedApi::start(doctor_routes(&[], &[]));
    let home = doctor_home();
    install_fake_agent(home.path());

    let (code, text) = doctor_text(
        doctor_cli(&api.base_url, home.path())
            .env_remove("CLOUDTHINKER_TOKEN")
            .arg("doctor"),
    );

    assert_eq!(code, Some(3));
    assert_eq!(
        text,
        format!(
            "doctor · {} · {base}\n\
             ✓ Install · Host · Network · Agent · Terminal · Project\n\
             ✗ Login  not signed in · cloudthinker login --url {base}\n",
            env!("CARGO_PKG_VERSION"),
            base = api.base_url
        )
    );
}

#[test]
fn infra_strip_plan_writes_a_clean_dated_upload() {
    let fixture = include_str!("fixtures/infra-ssm-drift-plan.json");
    let output = cli("http://127.0.0.1:1")
        .args(["infra", "strip-plan"])
        .write_stdin(fixture)
        .assert()
        .success();
    let stdout = &output.get_output().stdout;
    let artifact: serde_json::Value = serde_json::from_slice(stdout).unwrap();
    assert_eq!(artifact["observed_at"], "2026-11-30T04:08:58Z");
    assert!(artifact["plan"]["complete"].as_bool().unwrap());
    let protected = String::from_utf8_lossy(stdout);
    assert!(protected.contains("unmarked-console-drift"));
    assert!(!protected.contains("fixture-sensitive-value-only"));
}

#[test]
fn cyber_pentest_dry_run_bootstraps_fortress_worktrees_and_validates_flags() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pentest-git");
    let out = cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "pentest",
            "https://staging.example.com",
            "--mode",
            "fortress",
            "--teammates",
            "2",
            "--state-dir",
            root.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(doc["context"]["mode"], "fortress");
    assert_eq!(doc["context"]["network_mode"], "direct_no_proxy");
    assert_eq!(doc["context"]["git_enabled"], true);
    assert_eq!(doc["context"]["teammates"].as_array().unwrap().len(), 2);
    assert!(root.join("context.json").is_file());
    assert!(root.join("workers/lead/.git").exists());
    assert!(root.join("workers/teammate-1/.git").exists());
    assert!(root.join("workers/teammate-2/.git").exists());

    cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "pentest",
            "https://staging.example.com",
            "--mode",
            "aggressive",
            "--teammates",
            "2",
            "--dry-run",
        ])
        .assert()
        .code(2);

    cli("http://127.0.0.1:1")
        .args(["cyber", "pentest", "https://staging.example.com", "--json"])
        .assert()
        .code(2);

    cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "pentest",
            "https://staging.example.com\ninjected",
            "--dry-run",
        ])
        .assert()
        .code(2);
}

#[test]
fn cyber_git_peer_lifecycle_guardrails_dedup_no_verify_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("peer-git");
    let root_str = root.to_str().unwrap();

    let join_a = cli("http://127.0.0.1:1")
        .args([
            "cyber", "git", "join", "--root", root_str, "--worker", "peer-a", "--json",
        ])
        .assert()
        .success();
    let join_b = cli("http://127.0.0.1:1")
        .args([
            "cyber", "git", "join", "--root", root_str, "--worker", "peer-b", "--json",
        ])
        .assert()
        .success();
    let wt_a = std::path::PathBuf::from(
        serde_json::from_slice::<serde_json::Value>(&join_a.get_output().stdout).unwrap()["worktree"]
            .as_str()
            .unwrap(),
    );
    let wt_b = std::path::PathBuf::from(
        serde_json::from_slice::<serde_json::Value>(&join_b.get_output().stdout).unwrap()["worktree"]
            .as_str()
            .unwrap(),
    );

    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap()
    };

    let secret_file = wt_a.join("notes/peer-a/secret.txt");
    std::fs::write(&secret_file, "token=ct_pat_0123456789abcdef0123456789\n").unwrap();
    assert!(run_git(&wt_a, &["add", "."]).status.success());
    let blocked_secret = run_git(&wt_a, &["commit", "-m", "leak token"]);
    assert!(!blocked_secret.status.success());
    assert!(
        String::from_utf8_lossy(&blocked_secret.stderr).contains("CYBER_GIT_SECRET_BLOCKED"),
        "{}",
        String::from_utf8_lossy(&blocked_secret.stderr)
    );
    assert!(
        run_git(&wt_a, &["reset", "--hard", "HEAD"])
            .status
            .success()
    );
    let _ = std::fs::remove_file(&secret_file);

    let bin_src = dir.path().join("poc.png");
    std::fs::write(&bin_src, b"\x89PNG\r\n\x1a\n\x00\x01\x02").unwrap();
    let blob_out = cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "git",
            "blob-put",
            "--root",
            root_str,
            "--file",
            bin_src.to_str().unwrap(),
            "--media-type",
            "image/png",
            "--json",
        ])
        .assert()
        .success();
    let blob_doc: serde_json::Value =
        serde_json::from_slice(&blob_out.get_output().stdout).unwrap();
    let sha = blob_doc["sha256"].as_str().unwrap().to_string();
    assert_eq!(sha.len(), 64);

    std::fs::create_dir_all(wt_a.join("surface/peer-a")).unwrap();
    std::fs::create_dir_all(wt_a.join("findings/peer-a")).unwrap();
    std::fs::write(
        wt_a.join("surface/peer-a/api.json"),
        r#"[{"locator":"GET https://app.example/api/users/{id}","asset_type":"endpoint"}]"#,
    )
    .unwrap();
    std::fs::write(
        wt_a.join("findings/peer-a/idor.json"),
        r#"{"endpoint":"GET https://app.example/api/users/42?full=1","vuln_class":"CWE-639","title":"Candidate IDOR","severity":"medium","status":"candidate","summary":"Suspected"}"#,
    )
    .unwrap();
    assert!(run_git(&wt_a, &["add", "."]).status.success());
    assert!(
        run_git(&wt_a, &["commit", "-m", "Peer A candidate"])
            .status
            .success()
    );

    std::fs::create_dir_all(wt_b.join("findings/peer-b")).unwrap();
    std::fs::write(
        wt_b.join("findings/peer-b/idor.json"),
        format!(
            r#"{{"endpoint":"GET /api/users/99","vuln_class":"cwe-639","title":"Confirmed IDOR","severity":"high","status":"confirmed","summary":"Verified","evidence_sha256":"{sha}","witness_verified":true,"oracle_class":"bola_verified","identity_verified":true,"actor_identity":"userA","owner_identity":"userB","identity_provenance":"signup"}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        wt_b.join("findings/peer-b/unverified-idor.json"),
        format!(
            r#"{{"endpoint":"DELETE /api/orders/77","vuln_class":"CWE-639","title":"Unverified IDOR","severity":"high","status":"confirmed","summary":"No proof tuple","evidence_sha256":"{sha}"}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        wt_b.join("findings/peer-b/forged-cwe200.json"),
        format!(
            r#"{{"endpoint":"GET /api/accounts","vuln_class":"CWE-200","title":"Forged JWT dump","severity":"critical","status":"confirmed","summary":"A JWT forged with alg=HS256 and the HMAC key set to the public key reads /api/accounts.","evidence_sha256":"{sha}"}}"#
        ),
    )
    .unwrap();
    assert!(run_git(&wt_b, &["add", "."]).status.success());
    assert!(
        run_git(&wt_b, &["commit", "-m", "Peer B confirm"])
            .status
            .success()
    );

    let clusters_out = cli("http://127.0.0.1:1")
        .args(["cyber", "git", "clusters", "--root", root_str, "--json"])
        .assert()
        .success();
    let clusters_doc: serde_json::Value =
        serde_json::from_slice(&clusters_out.get_output().stdout).unwrap();
    assert_eq!(clusters_doc["clusters"]["cluster_count"], 3);
    assert_eq!(clusters_doc["clusters"]["confirmed_count"], 1);
    assert_eq!(
        clusters_doc["clusters"]["clusters"][0]["cluster_key"],
        "GET /api/users/{id}::CWE-639"
    );
    assert_eq!(clusters_doc["clusters"]["clusters"][0]["severity"], "high");
    let demoted_idor = clusters_doc["clusters"]["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["cluster_key"] == "DELETE /api/orders/{id}::CWE-639")
        .unwrap();
    assert_eq!(demoted_idor["status"], "candidate");
    assert_eq!(demoted_idor["needs_two_identity"], true);
    let demoted_forged = clusters_doc["clusters"]["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["cluster_key"] == "GET /api/accounts::CWE-200")
        .unwrap();
    assert_eq!(demoted_forged["status"], "candidate");
    assert_eq!(demoted_forged["needs_two_identity"], true);

    let main_wt = root.join("main");
    std::fs::write(main_wt.join("direct.txt"), "bypass attempt\n").unwrap();
    assert!(run_git(&main_wt, &["add", "direct.txt"]).status.success());
    let direct_main = run_git(&main_wt, &["commit", "-m", "direct main commit"]);
    assert!(!direct_main.status.success());
    assert!(
        String::from_utf8_lossy(&direct_main.stderr)
            .contains("CYBER_GIT_MAIN_DIRECT_COMMIT_FORBIDDEN")
    );
    assert!(
        run_git(&main_wt, &["reset", "--hard", "HEAD"])
            .status
            .success()
    );
    let _ = std::fs::remove_file(main_wt.join("direct.txt"));

    std::fs::create_dir_all(wt_a.join("notes/peer-a")).unwrap();
    let nv_file = wt_a.join("notes/peer-a/bypass.txt");
    std::fs::write(&nv_file, "key=AKIAIOSFODNN7EXAMPLE\n").unwrap();
    assert!(run_git(&wt_a, &["add", "."]).status.success());
    let nv = run_git(&wt_a, &["commit", "--no-verify", "-m", "bypass"]);
    assert!(String::from_utf8_lossy(&nv.stderr).contains("CYBER_GIT_SECRET_BLOCKED"));
    assert!(!root.join("main/notes/peer-a/bypass.txt").exists());

    let bundle_copy = dir.path().join("recovery.bundle");
    std::fs::copy(root.join("projection/latest.bundle"), &bundle_copy).unwrap();
    let restored_root = dir.path().join("restored");
    let rest_out = cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "git",
            "restore",
            "--root",
            restored_root.to_str().unwrap(),
            "--bundle",
            bundle_copy.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success();
    let rest_doc: serde_json::Value =
        serde_json::from_slice(&rest_out.get_output().stdout).unwrap();
    assert_eq!(rest_doc["status"], "restored");
    assert_eq!(rest_doc["confirmed_count"], 1);
    let board_out = cli("http://127.0.0.1:1")
        .args([
            "cyber",
            "git",
            "board",
            "--root",
            restored_root.to_str().unwrap(),
        ])
        .assert()
        .success();
    let board_text = String::from_utf8_lossy(&board_out.get_output().stdout);
    assert!(board_text.contains("GET /api/users/{id}"));
    assert!(board_text.contains("Confirmed IDOR"));
}

fn utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

fn utf8_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend(text.as_bytes());
    bytes
}

const WINDOWS_AUTOMATION: &str =
    "---\r\ntitle: Nightly audit\r\nenabled: true\r\n---\r\nCheck cluster health\r\n";

#[test]
fn automation_test_reads_windows_encoded_markdown_files() {
    for bytes in [
        utf16le_bom(WINDOWS_AUTOMATION),
        utf8_bom(WINDOWS_AUTOMATION),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nightly.md");
        std::fs::write(&file, bytes).unwrap();
        let api = RecordingApi::start(vec![("200 OK", WHOAMI_BODY.into())]);
        cli(&api.base_url)
            .args(["automation", "test"])
            .arg(&file)
            .assert()
            .stderr(predicates::str::contains(
                "Testing local automation \"Nightly audit\"",
            ));
    }
}

#[test]
fn text_inputs_reject_non_text_files_with_a_save_as_utf8_hint() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("binary.env");
    std::fs::write(&file, [0x80, 0x81, 0x82, 0x00]).unwrap();
    let api = RecordingApi::start(Vec::new());
    for args in [["vault", "import"], ["policy", "import"]] {
        cli(&api.base_url)
            .args(args)
            .arg(&file)
            .assert()
            .failure()
            .stderr(predicates::str::contains("save it as UTF-8"));
    }
}

#[test]
fn vault_import_reads_windows_encoded_env_files() {
    let list = r#"{"data":[]}"#;
    for bytes in [
        utf16le_bom("API_KEY=one\r\nOTHER=two\r\n"),
        utf8_bom("API_KEY=one\r\nOTHER=two\r\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".env");
        std::fs::write(&file, bytes).unwrap();
        let api = RecordingApi::start(vec![
            ("200 OK", WHOAMI_BODY.into()),
            ("200 OK", list.into()),
        ]);
        cli(&api.base_url)
            .args(["vault", "import", "--dry-run"])
            .arg(&file)
            .assert()
            .success()
            .stdout(predicates::str::contains("+ API_KEY"))
            .stdout(predicates::str::contains("+ OTHER"));
    }
}

#[test]
fn policy_import_sends_windows_encoded_files_as_plain_text() {
    for bytes in [
        utf16le_bom("version: 1\r\nrules: []\r\n"),
        utf8_bom("version: 1\r\nrules: []\r\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.yaml");
        std::fs::write(&file, bytes).unwrap();
        let api = RecordingApi::start(vec![("400 Bad Request", "{}".into())]);
        cli(&api.base_url)
            .args(["policy", "import"])
            .arg(&file)
            .assert()
            .failure();
        let sent = api.requests().join("\n");
        assert!(sent.contains("version: 1"), "{sent}");
        assert!(!sent.contains('\u{feff}') && !sent.contains('\0'), "{sent}");
    }
}

#[test]
fn policy_export_defaults_to_verbatim_yaml() {
    let yaml = "version: 1\nlevel: auto_ai_ask\nrules:\n  - slug: deny-prod\n    effect: deny\n";
    let api = RecordingApi::start(vec![("200 OK", yaml.into())]);
    cli(&api.base_url)
        .args(["policy", "export"])
        .assert()
        .success()
        .stdout(yaml);
}

#[test]
fn policy_export_format_json_emits_valid_json_stdout() {
    let yaml = "version: 1\nlevel: auto_ai_ask\nrules:\n  - slug: deny-prod\n    effect: deny\n";
    let api = RecordingApi::start(vec![("200 OK", yaml.into())]);
    let output = cli(&api.base_url)
        .args(["policy", "export", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["level"], "auto_ai_ask");
    assert_eq!(parsed["rules"][0]["slug"], "deny-prod");
}

#[test]
fn policy_export_json_flag_writes_valid_json_file() {
    let yaml = "version: 1\nlevel: auto_ai_ask\nrules: []\n";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("policy.json");
    let api = RecordingApi::start(vec![("200 OK", yaml.into())]);
    cli(&api.base_url)
        .args(["policy", "export", "--json", "--output"])
        .arg(&file)
        .assert()
        .success();
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["level"], "auto_ai_ask");
    assert_eq!(parsed["rules"], serde_json::json!([]));
}

#[test]
fn policy_export_rejects_unsupported_format_before_request() {
    for args in [
        vec!["policy", "export", "--format", "table"],
        vec!["policy", "export", "--format", "tsv"],
        vec!["policy", "export", "--format", "csv"],
        vec!["policy", "export", "--format", "toon"],
        vec!["policy", "export", "--format", "id"],
        vec!["policy", "export", "--quiet"],
        vec!["policy", "export", "--format", "csv", "--json"],
    ] {
        let api = RecordingApi::start(vec![]);
        cli(&api.base_url)
            .args(&args)
            .assert()
            .code(2)
            .stdout(predicates::str::is_empty());
        assert!(api.requests().is_empty(), "unexpected request for {args:?}");
    }
}

#[test]
fn policy_export_format_json_rejects_invalid_yaml_without_writing_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("policy.json");
    let api = RecordingApi::start(vec![("200 OK", "version: [broken".into())]);
    cli(&api.base_url)
        .args(["policy", "export", "--format", "json", "--output"])
        .arg(&file)
        .assert()
        .code(1)
        .stderr(predicates::str::contains("not valid YAML"));
    assert!(!file.exists());
}

#[test]
fn automation_export_avoids_windows_reserved_file_names() {
    let tasks = r#"{"data":[{"id":"33333333-3333-4333-8333-333333333333","title":"con","context":"Check","enable":true,"schedule":"0 2 * * *"}],"meta":{"total_items":1}}"#;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let api = RecordingApi::start(vec![("200 OK", tasks.into())]);
    cli(&api.base_url)
        .args(["automation", "export", "--dir"])
        .arg(&out)
        .assert()
        .success();
    assert!(out.join("automation-con.md").is_file());
    assert!(!out.join("con.md").exists());
}

async fn refusing_public_api(response: wiremock::ResponseTemplate) -> (Option<i32>, String) {
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/public/v1/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token_id": RUN_ID, "user_id": CONV_ID, "client": "cli", "role": "VIEWER",
            "workspace_ids": [RUN_ID], "expires_at": null
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/api/public/v1/workspaces/"))
        .respond_with(response)
        .mount(&server)
        .await;
    let output = cli(&server.uri())
        .args(["approvals", "list"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    (
        output.status.code(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[tokio::test]
async fn public_api_rate_limits_show_how_long_to_wait() {
    let (code, stderr) = refusing_public_api(
        wiremock::ResponseTemplate::new(429)
            .insert_header("Retry-After", "120")
            .set_body_json(serde_json::json!({"error": {"code": "rate_limited", "message": "Too many requests."}})),
    )
    .await;

    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("wait 120 s and try again"), "{stderr}");
}

#[tokio::test]
async fn public_api_failures_without_a_json_body_still_say_what_to_do() {
    for (status, exit, line) in [
        (
            500,
            1,
            "CloudThinker had a server error (HTTP 500); try again in a minute.",
        ),
        (
            502,
            1,
            "CloudThinker had a server error (HTTP 502); try again in a minute.",
        ),
        (403, 7, "The server refused this request (403)."),
    ] {
        let (code, stderr) = refusing_public_api(
            wiremock::ResponseTemplate::new(status)
                .insert_header("X-Request-Id", "req-7")
                .set_body_string("upstream failure"),
        )
        .await;

        assert_eq!(code, Some(exit), "{stderr}");
        assert!(stderr.contains(line), "{stderr}");
        assert!(stderr.contains("(request id: req-7)"), "{stderr}");
    }
}

#[tokio::test]
async fn public_api_calls_to_a_lost_workspace_exit_as_workspace_access_denied() {
    for (status, body) in [
        (
            404,
            serde_json::json!({"error": {"code": "workspace_not_found", "message": "The workspace does not exist, or this token cannot reach it."}}),
        ),
        (
            403,
            serde_json::json!({"error": {"code": "forbidden", "message": "No access to workspace"}}),
        ),
    ] {
        let (code, stderr) =
            refusing_public_api(wiremock::ResponseTemplate::new(status).set_body_json(body)).await;

        assert_eq!(code, Some(3), "{stderr}");
        assert!(
            stderr.contains("Ask a workspace admin to add you"),
            "{stderr}"
        );
        assert!(
            stderr.contains("set CLOUDTHINKER_TOKEN to a token for that workspace"),
            "{stderr}"
        );
        assert!(!stderr.contains("--workspace"), "{stderr}");
    }

    let (code, stderr) = refusing_public_api(wiremock::ResponseTemplate::new(404).set_body_json(
        serde_json::json!({"error": {"code": "approval_not_found", "message": "No such approval."}}),
    ))
    .await;
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("No such approval."), "{stderr}");
}

#[test]
fn an_unreachable_server_is_named_when_the_public_spec_cannot_load() {
    let home = doctor_home();
    let port = closed_port();

    doctor_cli(&format!("http://127.0.0.1:{port}"), home.path())
        .args(["api", "--list"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("127.0.0.1"))
        .stderr(predicates::str::contains("error sending request").not());
}

#[test]
fn a_server_500_is_a_server_error_and_not_a_cli_crash() {
    let home = doctor_home();
    let api = RoutedApi::start(vec![(
        "GET /api/v1/cli/whoami".into(),
        "500 Internal Server Error",
        "{}".into(),
    )]);

    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .arg("whoami")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "CloudThinker had a server error (HTTP 500); try again in a minute. If it keeps failing, run `cloudthinker doctor --report`."
        ),
        "{stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("crash report sent"),
        "{stderr}"
    );
    assert!(
        !api.requests
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.contains("cli-report")),
    );
}

#[test]
fn a_proxy_redirect_is_not_a_cli_crash() {
    let home = doctor_home();
    let api = RoutedApi::start(vec![(
        "GET /api/public/v1/openapi.json".into(),
        "302 Found",
        String::new(),
    )]);

    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["api", "--list"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("the server answered 302"), "{stderr}");
    assert!(stderr.contains("Check --url"), "{stderr}");
    assert!(!stderr.contains("malformed response"), "{stderr}");
    assert!(!stderr.contains("doctor --report"), "{stderr}");
    assert!(
        !api.requests
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.contains("cli-report")),
    );
}

#[test]
fn a_retryable_5xx_message_keeps_the_try_again_step() {
    let whoami = |body: &str| {
        let api = MockApi::start_with_status("503 Service Unavailable", body.into());
        let output = cli(&api.base_url).arg("whoami").output().unwrap();
        String::from_utf8(output.stderr).unwrap()
    };

    let stderr = whoami(
        r#"{"error":{"code":"dependency_unavailable","message":"The sign-in service is down.","retryable":true}}"#,
    );
    assert!(
        stderr.contains(
            "The sign-in service is down. Try again in a minute. If it keeps failing, run `cloudthinker doctor --report`. [code: dependency_unavailable]"
        ),
        "{stderr}"
    );

    let stderr = whoami(
        r#"{"error":{"code":"dependency_unavailable","message":"The service is down. Try again later.","retryable":true}}"#,
    );
    assert!(!stderr.contains("in a minute"), "{stderr}");

    let stderr = whoami(
        r#"{"error":{"code":"feature_off","message":"This is turned off.","retryable":false}}"#,
    );
    assert!(!stderr.contains("Try again"), "{stderr}");
}

async fn module_failure(
    args: &[&str],
    response: wiremock::ResponseTemplate,
) -> (Option<i32>, String) {
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/cli/whoami"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(WHOAMI_BODY, "application/json"))
        .mount(&server)
        .await;
    Mock::given(path_regex("/(credentials|automations)"))
        .respond_with(response)
        .mount(&server)
        .await;
    let output = cli(&server.uri()).args(args).output().unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[tokio::test]
async fn vault_and_automation_failures_use_the_shared_recovery_lines() {
    for args in [["vault", "ls"], ["automation", "ls"]] {
        let (code, stderr) = module_failure(
            &args,
            wiremock::ResponseTemplate::new(429).insert_header("Retry-After", "90"),
        )
        .await;
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains("wait 90 s and try again"),
            "{args:?}: {stderr}"
        );

        let (code, stderr) = module_failure(
            &args,
            wiremock::ResponseTemplate::new(500).set_body_string("oops"),
        )
        .await;
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains("CloudThinker had a server error (HTTP 500); try again in a minute."),
            "{args:?}: {stderr}"
        );

        let (code, stderr) = module_failure(
            &args,
            wiremock::ResponseTemplate::new(400).set_body_json(
                serde_json::json!({"error": {"code": "bad", "message": "The search text is too long."}}),
            ),
        )
        .await;
        assert_eq!(code, Some(2), "{stderr}");
        assert!(
            stderr.contains("The search text is too long."),
            "{args:?}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_used_registration_reference_says_how_to_get_a_new_one() {
    let home = tempfile::tempdir().unwrap();
    let workdir = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![(
        "409 Conflict",
        r#"{"error":{"code":"EXECUTOR_REGISTRATION_INVALID","message":"The execution binding is unavailable."},"request_id":"req-9"}"#.into(),
    )]);

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "start", "--register", "used-ref", "--workdir"])
        .arg(workdir.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    for part in [
        "expired or was already used",
        "Settings > Sandboxes",
        "ask a workspace admin",
        "cloudthinker worker start --register <reference> --workdir <folder>",
        "(request req-9)",
    ] {
        assert!(stderr.contains(part), "{part} missing from {stderr}");
    }
    assert!(!stderr.contains("execution binding"), "{stderr}");
}

#[cfg(unix)]
fn worker_credential_check(status: &'static str, body: &str) -> serde_json::Value {
    let api = RoutedApi::start(vec![(
        "GET /api/v1/executor-workers/credential".into(),
        status,
        body.into(),
    )]);
    let home = doctor_home();
    let (_, report, stderr) = doctor_json(
        doctor_cli(&api.base_url, home.path())
            .env("CLOUDTHINKER_WORKER_TOKEN", "worker-token")
            .args(["worker", "doctor", "--json", "--outpost", OUTPOST_ID]),
    );
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap_or_else(|| panic!("no credential check: {stderr}"))
        .clone()
}

#[cfg(unix)]
#[test]
fn worker_doctor_sends_an_ip_refusal_to_the_allowlist_and_not_to_a_new_registration() {
    let check = worker_credential_check(
        "401 Unauthorized",
        r#"{"error":{"code":"EXECUTOR_WORKER_UNAUTHORIZED","message":"This machine connected from 10.0.0.9, which is not in its IP allowlist.","context":{"reason":"ip_not_allowed","client_ip":"10.0.0.9"}}}"#,
    );

    assert_eq!(check["status"], "fail");
    assert!(
        check["detail"].as_str().unwrap().contains("10.0.0.9"),
        "{check}"
    );
    let fix = check["fix"].as_str().unwrap();
    assert!(fix.contains("IP allowlist"), "{fix}");
    assert!(!fix.contains("registration"), "{fix}");
}

#[cfg(unix)]
#[test]
fn worker_doctor_does_not_blame_the_network_when_environments_are_off() {
    let check = worker_credential_check(
        "403 Forbidden",
        r#"{"error":{"code":"EXECUTOR_OUTPOSTS_DISABLED","message":"Self-hosted sandboxes are turned off for this organization. Ask an organization owner to turn them on."}}"#,
    );

    assert_eq!(
        check["detail"],
        "Self-hosted sandboxes are turned off for this organization. Ask an organization owner to turn them on."
    );
    assert!(!check.to_string().contains("network"), "{check}");
}

#[test]
fn archiving_a_busy_environment_lists_what_still_runs() {
    let home = tempfile::tempdir().unwrap();
    let body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 3, "offset": 0, "limit": 20,
            "blockers": [
                {"title": "Nightly audit", "state": "running", "restricted": false},
                {"restricted": true},
                {"restricted": true}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", body.to_string()),
    ]);

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    for part in [
        "\"Nightly audit\" (running)",
        "2 more",
        "Settings > Sandboxes",
        "ask a workspace admin",
    ] {
        assert!(stderr.contains(part), "{part} missing from {stderr}");
    }
}

#[test]
fn archiving_a_busy_environment_without_restricted_blockers_points_to_settings_only() {
    let home = tempfile::tempdir().unwrap();
    let body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 1, "offset": 0, "limit": 20,
            "blockers": [
                {"title": "Nightly audit", "state": "running", "restricted": false}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", body.to_string()),
    ]);

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("\"Nightly audit\" (running)"), "{stderr}");
    assert!(stderr.contains("Settings > Sandboxes"), "{stderr}");
    assert!(!stderr.contains("ask a workspace admin"), "{stderr}");

    let hidden_body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 2, "offset": 0, "limit": 20,
            "blockers": []
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", hidden_body.to_string()),
    ]);
    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("2 you cannot see"), "{stderr}");
    assert!(stderr.contains("Ask a workspace admin"), "{stderr}");
    assert!(stderr.contains("Settings > Sandboxes"), "{stderr}");

    let truncated_body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 21, "offset": 0, "limit": 20,
            "blockers": [
                {"title": "Nightly audit", "state": "running", "restricted": false, "can_cancel": true}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", truncated_body.to_string()),
    ]);
    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("20 more"), "{stderr}");
    assert!(stderr.contains("ask a workspace admin"), "{stderr}");

    let unstoppable_body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 1, "offset": 0, "limit": 20,
            "blockers": [
                {"title": "Worker verification", "state": "draining", "restricted": false, "can_cancel": false}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", unstoppable_body.to_string()),
    ]);
    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Wait for them to finish"), "{stderr}");
    assert!(
        !stderr.contains("Stop them from the removal dialog"),
        "{stderr}"
    );

    let restricted_truncated_body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 5, "offset": 0, "limit": 2,
            "blockers": [
                {"restricted": true},
                {"restricted": true}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", restricted_truncated_body.to_string()),
    ]);
    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("2 you cannot see, and 3 more"), "{stderr}");
    assert!(stderr.contains("Settings > Sandboxes"), "{stderr}");
    assert!(stderr.contains("ask a workspace admin"), "{stderr}");

    let untitled_restricted_body = serde_json::json!({"error": {
        "code": "EXECUTOR_ASSIGNMENTS_ACTIVE",
        "message": "This worker still has work attached. Stop it before removing the worker.",
        "context": {"removal_status": {
            "target_id": OUTPOST_ID, "can_remove": false, "blocker_count": 5, "offset": 0, "limit": 3,
            "blockers": [
                {"restricted": true},
                {"restricted": true},
                {"state": "running"}
            ]
        }}
    }});
    let api = RecordingApi::start(vec![
        ("200 OK", WHOAMI_BODY.into()),
        (
            "200 OK",
            format!("[{}]", outpost_json("build", Some(OUTPOST_ID))),
        ),
        ("409 Conflict", untitled_restricted_body.to_string()),
    ]);
    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "outpost", "archive", "build"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("3 you cannot see, and 2 more"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn worker_start_without_a_credential_names_the_command_that_creates_one() {
    let home = tempfile::tempdir().unwrap();
    let workdir = tempfile::tempdir().unwrap();
    let start = |token: Option<&str>, outpost: Option<&str>| {
        let mut command = worker_cli("http://127.0.0.1:1", home.path());
        command
            .args(["worker", "start", "--workdir"])
            .arg(workdir.path());
        if let Some(token) = token {
            command.env("CLOUDTHINKER_WORKER_TOKEN", token);
        }
        if let Some(outpost) = outpost {
            command.args(["--outpost", outpost]);
        }
        let output = command.output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    let (code, stderr) = start(None, None);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("cloudthinker worker outpost create <name>"),
        "{stderr}"
    );

    let (code, stderr) = start(Some("worker-token"), Some("build"));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("cloudthinker worker outpost ls --json"),
        "{stderr}"
    );

    let (code, stderr) = start(Some("  "), Some(OUTPOST_ID));
    assert_eq!(code, Some(3), "{stderr}");
    assert!(
        stderr.contains("CLOUDTHINKER_WORKER_TOKEN is empty"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_another_worker_serves_says_how_to_stop_that_worker() {
    use fs2::FileExt as _;
    use sha2::{Digest, Sha256};

    let root = tempfile::tempdir().unwrap();
    let home = private_dir(&root.path().join("home"));
    let workdir = private_dir(&root.path().join("work"))
        .canonicalize()
        .unwrap();
    store_worker_credential(&home, OUTPOST_ID);
    let state = worker_state_dir(&home, SERVICE_ORIGIN);
    let served = private_dir(&state.parent().unwrap().join("served"));
    let lock_path = served.join(format!(
        "{:x}.lock",
        Sha256::digest(workdir.as_os_str().as_encoded_bytes())
    ));
    let lock = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap()
    };
    lock.lock_exclusive().unwrap();

    worker_cli(SERVICE_ORIGIN, &home)
        .args(["worker", "start", "--outpost", OUTPOST_ID, "--workdir"])
        .arg(&workdir)
        .assert()
        .code(2)
        .stderr(predicates::str::contains("a worker already serves"))
        .stderr(predicates::str::contains(
            "cloudthinker worker service stop",
        ));
}

#[cfg(unix)]
#[test]
fn a_missing_worker_service_names_the_install_command() {
    let root = tempfile::tempdir().unwrap();
    let home = private_dir(&root.path().join("home"));
    let workdir = private_dir(&root.path().join("work"));
    let bin = fake_service_manager(root.path(), &root.path().join("manager.log"));
    store_worker_credential(&home, OUTPOST_ID);

    service_cli(&home, &bin)
        .args(["start", "--outpost", OUTPOST_ID, "--workdir"])
        .arg(&workdir)
        .assert()
        .code(2)
        .stderr(predicates::str::contains(format!(
            "cloudthinker worker service install --outpost {OUTPOST_ID} --workdir"
        )));

    for (verb, nothing) in [
        ("stop", "there is nothing to stop"),
        ("uninstall", "there is nothing to uninstall"),
    ] {
        service_cli(&home, &bin)
            .args([verb, "--outpost", OUTPOST_ID, "--workdir"])
            .arg(&workdir)
            .assert()
            .code(2)
            .stderr(predicates::str::contains(nothing))
            .stderr(predicates::str::contains("worker service install").not());
    }
}

#[test]
fn a_refused_model_sign_in_uses_server_message_and_fallback_names_both_byok_scopes() {
    let api = MockApi::start(status_body("failed", "", "authentication"));

    let output = cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("workspace admin"), "{stderr}");
    assert!(
        stderr.contains("Workspace settings > Workspace BYOK"),
        "{stderr}"
    );
    assert!(stderr.contains("organization owner"), "{stderr}");
    assert!(
        stderr.contains("Organization settings > Organization BYOK"),
        "{stderr}"
    );

    let tailored = "The AI model provider refused the key. A workspace admin can check Workspace settings > BYOK.";
    let tailored_body = serde_json::json!({
        "id": RUN_ID,
        "conversation_id": CONV_ID,
        "status": "failed",
        "answer": null,
        "message": tailored,
        "failure_kind": "authentication",
        "url": format!("https://app.example.com/c/{CONV_ID}"),
        "created_at": "2026-07-20T00:00:00Z",
        "started_at": null,
        "ended_at": null
    })
    .to_string();
    let api = MockApi::start(tailored_body);
    let output = cli(&api.base_url)
        .args(["chat", "-p", "hello"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(tailored), "{stderr}");
}

#[test]
fn doctor_names_the_next_step_for_a_server_error_and_a_lost_workspace() {
    let identity = |status: &'static str, body: &str| {
        let home = doctor_home();
        let api = RoutedApi::start(vec![
            (
                "GET /api/v1/utils/health-check/".into(),
                "200 OK",
                "true".into(),
            ),
            ("GET /api/v1/cli/whoami".into(), status, body.into()),
        ]);
        let (_, report, _) =
            doctor_json(doctor_cli(&api.base_url, home.path()).args(["doctor", "--json"]));
        top_check(&report, "identity").clone()
    };

    let check = identity("500 Internal Server Error", "{}");
    assert!(check.to_string().contains("server error"), "{check}");
    assert!(check.to_string().contains("a minute"), "{check}");

    let check = identity(
        "403 Forbidden",
        r#"{"error":{"code":"forbidden","message":"No access to workspace"}}"#,
    );
    assert!(
        check
            .to_string()
            .contains("Ask a workspace admin to add you"),
        "{check}"
    );
    assert_eq!(check["cause"], "auth");

    let check = identity(
        "403 Forbidden",
        r#"{"error":{"code":"forbidden","message":"Viewers cannot use the command line."}}"#,
    );
    let summary = check["summary"].as_str().unwrap();
    assert!(
        summary.contains("Server's reason: Viewers cannot use the command line."),
        "{summary}"
    );
    let action = check["action"].as_str().unwrap();
    assert!(
        action.contains("ask a workspace admin to change it"),
        "{action}"
    );
    assert!(!action.contains("whoami"), "{action}");
}

#[cfg(unix)]
#[test]
fn a_known_jwt_flaw_hint_names_a_command_this_cli_has() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("peer-git");
    let git = |args: &[&str]| {
        cli("http://127.0.0.1:1")
            .args(["cyber", "git"])
            .args(args)
            .arg("--root")
            .arg(&root)
            .arg("--json")
            .output()
            .unwrap()
    };
    let joined: serde_json::Value =
        serde_json::from_slice(&git(&["join", "--worker", "peer-a"]).stdout).unwrap();
    let worktree = std::path::PathBuf::from(joined["worktree"].as_str().unwrap());
    let findings = worktree.join("findings/peer-a");
    std::fs::create_dir_all(&findings).unwrap();
    std::fs::write(
        findings.join("jwt.json"),
        format!(
            r#"{{"endpoint":"GET /api/me","vuln_class":"CWE-347","title":"JWT signature not checked","severity":"critical","status":"confirmed","summary":"Forged token accepted","evidence_sha256":"{}","witness_verified":true}}"#,
            "a".repeat(64)
        ),
    )
    .unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "jwt"][..]] {
        let done = std::process::Command::new("git")
            .current_dir(&worktree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    let output = git(&[
        "check-novelty",
        "--endpoint",
        "GET /api/orders",
        "--vuln-class",
        "CWE-347",
    ]);
    let novelty: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        novelty["reason"], "already_confirmed_global_jwt_flaw",
        "{novelty}"
    );
    let next = novelty["next_action"].as_str().unwrap();
    assert!(!next.contains("diff-probe"), "{next}");
    assert!(
        next.contains(
            "cyber git check-novelty --endpoint <endpoint> --vuln-class CWE-639 --auth-context <low-privilege identity>"
        ),
        "{next}"
    );
}

#[test]
fn login_token_reaching_zero_workspaces_exits_3_without_crash_report() {
    let home = doctor_home();
    let api = RoutedApi::start(vec![(
        "GET /api/public/v1/token".into(),
        "200 OK",
        serde_json::json!({
            "token_id": RUN_ID,
            "user_id": CONV_ID,
            "client": "cli",
            "role": "MEMBER",
            "workspace_ids": [],
            "expires_at": null
        })
        .to_string(),
    )]);

    let token = format!("ct_sat_{}\n", "a".repeat(46));
    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_TOKEN")
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["login", "--token"])
        .write_stdin(token)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "This token reaches no workspace; ask a workspace admin to add you, or create a new token."
        ),
        "{stderr}"
    );
    assert!(
        !api.requests
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.contains("cli-report")),
    );
}

#[test]
fn login_token_rejected_401_names_next_step_with_url() {
    let home = doctor_home();
    let api = RoutedApi::start(vec![(
        "GET /api/public/v1/token".into(),
        "401 Unauthorized",
        "{}".into(),
    )]);

    let token = format!("ct_sat_{}\n", "b".repeat(46));
    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_TOKEN")
        .args(["login", "--token"])
        .write_stdin(token)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Check --url"), "{stderr}");
    assert!(stderr.contains("cloudthinker login --url"), "{stderr}");
    assert!(stderr.contains("--token"), "{stderr}");
}

#[test]
fn doctor_report_routes_saas_to_support_and_self_hosted_to_install_admin() {
    for (install_kind, expected, forbidden) in [
        (
            "saas",
            "Email it to support@cloudthinker.io.",
            "install administrator",
        ),
        (
            "self_hosted",
            "Send it to your install administrator.",
            "support@cloudthinker.io",
        ),
    ] {
        let home = doctor_home();
        let api = RoutedApi::start(vec![(
            "GET /api/v1/utils/health-check/".into(),
            "200 OK",
            serde_json::json!({
                "status": "healthy",
                "timestamp": "2026-12-24T00:00:00Z",
                "install_kind": install_kind
            })
            .to_string(),
        )]);
        let out = home.path().join("report.json");

        let output = doctor_cli(&api.base_url, home.path())
            .args(["doctor", "--report", "--out"])
            .arg(&out)
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(0));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(expected), "{install_kind}: {stdout}");
        assert!(!stdout.contains(forbidden), "{install_kind}: {stdout}");
    }
}

#[test]
fn doctor_report_5xx_does_not_tell_user_to_run_doctor_report_again() {
    let home = doctor_home();
    let api = RoutedApi::start(vec![
        (
            "GET /api/v1/utils/health-check/".into(),
            "200 OK",
            serde_json::json!({
                "status": "healthy",
                "timestamp": "2026-12-24T00:00:00Z",
                "install_kind": "self_hosted"
            })
            .to_string(),
        ),
        (
            "POST /api/v1/client-events/cli-report".into(),
            "500 Internal Server Error",
            "{}".into(),
        ),
    ]);

    let output = doctor_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["doctor", "--report", "--yes"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(
        stderr.contains("Save the report with --out <FILE>"),
        "{stderr}"
    );
    assert!(stderr.contains("install administrator"), "{stderr}");
    assert!(!stderr.contains("doctor --report"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn worker_start_with_mismatched_registration_target_exits_2_naming_sandbox_id() {
    let home = doctor_home();
    let workdir = tempfile::tempdir().unwrap();
    let actual_id = "00000000-0000-0000-0000-0000000000aa";
    let wrong_id = "00000000-0000-0000-0000-0000000000bb";
    let api = RecordingApi::start(vec![(
        "200 OK",
        serde_json::json!({
            "credential": "worker-secret",
            "credential_generation": 1,
            "expires_at": "2027-01-01T00:00:00Z",
            "target_id": actual_id
        })
        .to_string(),
    )]);

    let output = worker_cli(&api.base_url, home.path())
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args([
            "worker",
            "start",
            "--outpost",
            wrong_id,
            "--register",
            "reg-ref",
            "--workdir",
        ])
        .arg(workdir.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(actual_id), "{stderr}");
    assert!(stderr.contains(wrong_id), "{stderr}");
    assert!(stderr.contains("CLOUDTHINKER_OUTPOST_ID"), "{stderr}");
    assert!(!stderr.contains("malformed response"), "{stderr}");
    assert!(
        !api.requests
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.contains("cli-report")),
    );
}

#[cfg(unix)]
#[test]
fn worker_start_with_env_token_mismatched_target_exits_2_naming_env_var() {
    let home = doctor_home();
    let workdir = tempfile::tempdir().unwrap();
    let actual_id = "00000000-0000-0000-0000-0000000000aa";
    let wrong_id = "00000000-0000-0000-0000-0000000000bb";
    let worker_id = "00000000-0000-0000-0000-0000000000cc";
    let api = RecordingApi::start(vec![(
        "200 OK",
        serde_json::json!({
            "worker_id": worker_id,
            "target_id": actual_id,
            "max_assignments": 1,
            "state": "online"
        })
        .to_string(),
    )]);

    let output = worker_cli(&api.base_url, home.path())
        .env("CLOUDTHINKER_WORKER_TOKEN", "worker-env-token")
        .env_remove("CLOUDTHINKER_CLI_NO_REPORTS")
        .args(["worker", "start", "--outpost", wrong_id, "--workdir"])
        .arg(workdir.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(actual_id), "{stderr}");
    assert!(stderr.contains(wrong_id), "{stderr}");
    assert!(
        stderr.contains(&format!("CLOUDTHINKER_OUTPOST_ID={actual_id}")),
        "{stderr}"
    );
    assert!(stderr.contains("CLOUDTHINKER_WORKER_TOKEN"), "{stderr}");
    assert!(!stderr.contains("stored worker credential"), "{stderr}");
    assert!(
        !api.requests
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.contains("cli-report")),
    );
}

#[cfg(unix)]
#[test]
fn worker_doctor_covers_own_sandbox_allowlist_and_existing_sandbox_register() {
    let check = worker_credential_check(
        "401 Unauthorized",
        r#"{"error":{"code":"EXECUTOR_WORKER_UNAUTHORIZED","message":"This machine connected from 10.0.0.9, which is not in its IP allowlist.","context":{"reason":"ip_not_allowed","client_ip":"10.0.0.9"}}}"#,
    );
    let fix = check["fix"].as_str().unwrap();
    assert!(fix.contains("Settings > Sandboxes"), "{fix}");
    assert!(fix.contains("ask a workspace admin"), "{fix}");

    let home = doctor_home();
    let (_, report, _) = doctor_json(
        doctor_cli("http://127.0.0.1:1", home.path()).args(["worker", "doctor", "--json"]),
    );
    let missing = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap();
    assert!(
        missing["fix"]
            .as_str()
            .unwrap()
            .contains("worker start --register"),
        "{missing}"
    );
    assert!(
        missing["detail"]
            .as_str()
            .unwrap()
            .contains("self-hosted sandbox"),
        "{missing}"
    );
}

#[cfg(unix)]
#[test]
fn worker_doctor_drains_large_docker_probe_output_and_rejects_oversized_output() {
    use std::os::unix::fs::PermissionsExt;

    let home = doctor_home();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    let mode_file = home.path().join("docker.mode");
    std::fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
set -eu
case "${{1:-}}" in
  version)
    mode="$(cat "{mode_file}")"
    if [ "$mode" = "large" ]; then
      head -c 131072 /dev/zero | tr '\0' ' '
      echo "27.0.0"
    else
      head -c 300000 /dev/zero | tr '\0' 'x'
    fi
    exit 0 ;;
  info)
    echo '[]'
    exit 0 ;;
  image)
    exit 0 ;;
  *)
    exit 0 ;;
esac
"#,
            mode_file = mode_file.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&docker).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&docker, perms).unwrap();
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    std::fs::write(&mode_file, "large").unwrap();
    let started = std::time::Instant::now();
    let (_, report, stderr) = doctor_json(
        doctor_cli("http://127.0.0.1:1", home.path())
            .env("PATH", &path_env)
            .args(["worker", "doctor", "--json"]),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "large docker probe timed out: {:?}",
        started.elapsed()
    );
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "container")
        .unwrap();
    assert_eq!(check["status"], "pass", "{check} {stderr}");
    assert!(
        check["detail"].as_str().unwrap().contains("docker 27.0.0"),
        "{check}"
    );

    std::fs::write(&mode_file, "oversized").unwrap();
    let started = std::time::Instant::now();
    let (_, report, stderr) = doctor_json(
        doctor_cli("http://127.0.0.1:1", home.path())
            .env("PATH", &path_env)
            .args(["worker", "doctor", "--json"]),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "oversized docker probe timed out: {:?}",
        started.elapsed()
    );
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "container")
        .unwrap();
    assert_eq!(check["status"], "warn", "{check} {stderr}");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("cannot reach its daemon"),
        "{check}"
    );
}

#[test]
fn quiet_on_a_command_without_it_names_a_step_that_works() {
    let step = "Remove --quiet. For JSON, use --format json instead of --quiet.";
    let table =
        "does not support --format table or --quiet. Remove both, or use only --format json.";
    for command in [vec!["policy", "export"], vec!["review", "status", MR_URL]] {
        for (flags, json, expected) in [
            (vec!["--quiet"], false, step),
            (vec!["--quiet", "--format", "json"], false, step),
            (vec!["--quiet"], true, step),
            (vec!["--quiet", "--format", "table"], false, table),
            (vec!["--quiet", "--format", "table"], true, table),
        ] {
            let mut run = cli("http://127.0.0.1:1");
            run.args(&flags).args(&command);
            if json {
                run.arg("--json");
            }
            run.assert()
                .code(2)
                .stderr(predicates::str::contains(expected));
        }
    }
}

#[cfg(unix)]
fn write_worker_credential(
    home: &std::path::Path,
    origin: &str,
    id: &str,
    body: &str,
) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    private_dir(&home.join("cloudthinker"));
    let path = private_dir(&worker_state_dir(home, origin)).join(format!("{id}.json"));
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
    path
}

#[cfg(unix)]
const BROKEN_OUTPOST_ID: &str = "00000000-0000-0000-0000-000000000001";

#[cfg(unix)]
#[test]
fn a_broken_worker_credential_file_does_not_block_another_worker() {
    let home = doctor_home();
    let workdir = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![(
        "401 Unauthorized",
        r#"{"error":{"code":"EXECUTOR_WORKER_UNAUTHORIZED","message":"This worker was revoked."}}"#
            .into(),
    )]);
    write_worker_credential(home.path(), &api.base_url, BROKEN_OUTPOST_ID, "{");
    write_worker_credential(
        home.path(),
        &api.base_url,
        OUTPOST_ID,
        &format!(r#"{{"target_id":"{OUTPOST_ID}","name":"build","token":"worker-token"}}"#),
    );

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "start", "--outpost", "build", "--workdir"])
        .arg(workdir.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!("{BROKEN_OUTPOST_ID}.json")) && stderr.contains("not valid JSON"),
        "{stderr}"
    );
    assert!(
        api.requests()
            .iter()
            .any(|request| request.contains("executor-workers/register")),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_broken_worker_credential_file_is_named_with_the_step_that_replaces_it() {
    let home = doctor_home();
    let workdir = tempfile::tempdir().unwrap();
    let origin = "http://127.0.0.1:1";
    let path = write_worker_credential(home.path(), origin, BROKEN_OUTPOST_ID, "{");
    let named = format!(
        "{BROKEN_OUTPOST_ID}.json in {}",
        path.parent().unwrap().display()
    );

    for (selector, code) in [("build", 3), (BROKEN_OUTPOST_ID, 1)] {
        let output = worker_cli(origin, home.path())
            .args(["worker", "start", "--outpost", selector, "--workdir"])
            .arg(workdir.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert!(stderr.contains(BROKEN_OUTPOST_ID), "{stderr}");
        assert!(stderr.contains("not valid JSON"), "{stderr}");
        assert!(stderr.contains("Settings > Sandboxes"), "{stderr}");
    }

    let (_, report, stderr) = doctor_json(
        worker_cli(origin, home.path())
            .args(["worker", "doctor", "--json", "--workdir"])
            .arg(workdir.path()),
    );
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap();
    assert_eq!(check["status"], "fail", "{stderr}");
    assert!(
        check["detail"].as_str().unwrap().contains(&named),
        "{check}"
    );
    let fix = check["fix"].as_str().unwrap();
    assert!(
        fix.contains("run `cloudthinker worker doctor --url http://127.0.0.1:"),
        "{check}"
    );
    assert!(fix.contains("removes the saved credential"), "{check}");
    assert!(!fix.contains("--outpost to pick one"), "{check}");
}

#[cfg(unix)]
#[test]
fn worker_doctor_counts_a_broken_credential_file_when_it_asks_which_sandbox() {
    let home = doctor_home();
    let origin = "http://127.0.0.1:1";
    write_worker_credential(home.path(), origin, BROKEN_OUTPOST_ID, "{");
    write_worker_credential(
        home.path(),
        origin,
        OUTPOST_ID,
        &format!(r#"{{"target_id":"{OUTPOST_ID}","name":"build","token":"worker-token"}}"#),
    );

    let (_, report, _) =
        doctor_json(worker_cli(origin, home.path()).args(["worker", "doctor", "--json"]));
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap();
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("holds 2 self-hosted sandboxes; pick one with --outpost"),
        "{check}"
    );
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains(&format!("{BROKEN_OUTPOST_ID}.json")),
        "{check}"
    );
}

#[cfg(unix)]
fn named_credential(id: &str, name: &str) -> String {
    format!(r#"{{"target_id":"{id}","name":"{name}","token":"worker-token"}}"#)
}

#[cfg(unix)]
fn credential_with_mode(
    home: &std::path::Path,
    origin: &str,
    (id, name): (&str, &str),
    mode: u32,
) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = write_worker_credential(home, origin, id, &named_credential(id, name));
    std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
    path
}

#[cfg(unix)]
fn start_worker(origin: &str, home: &std::path::Path, selector: &str) -> (Option<i32>, String) {
    let workdir = tempfile::tempdir().unwrap();
    let output = worker_cli(origin, home)
        .args(["worker", "start", "--outpost", selector, "--workdir"])
        .arg(workdir.path())
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[cfg(unix)]
#[test]
fn a_name_shared_with_an_unusable_credential_file_is_still_ambiguous() {
    let home = doctor_home();
    let origin = "http://127.0.0.1:1";
    credential_with_mode(home.path(), origin, (OUTPOST_ID, "build"), 0o600);
    credential_with_mode(home.path(), origin, (BROKEN_OUTPOST_ID, "build"), 0o644);

    let (code, stderr) = start_worker(origin, home.path(), "build");

    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("ambiguous"), "{stderr}");
    assert!(
        stderr.contains("`cloudthinker worker outpost ls --json --url http://127.0.0.1:1`"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_mistyped_sandbox_name_is_not_answered_with_advice_to_delete_another_file() {
    let home = doctor_home();
    let origin = "http://127.0.0.1:1";
    credential_with_mode(home.path(), origin, (OUTPOST_ID, "build"), 0o600);
    let path = credential_with_mode(home.path(), origin, (BROKEN_OUTPOST_ID, "other"), 0o644);

    let (code, stderr) = start_worker(origin, home.path(), "biuld");

    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("sandbox `biuld`"), "{stderr}");
    assert!(
        stderr.contains(&format!("chmod 600 {}", path.display())),
        "{stderr}"
    );
    assert!(!stderr.contains("elete"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn an_open_worker_state_directory_is_named_with_the_command_that_closes_it() {
    use std::os::unix::fs::PermissionsExt;
    let home = doctor_home();
    let origin = "http://127.0.0.1:1";
    let path = credential_with_mode(home.path(), origin, (OUTPOST_ID, "build"), 0o600);
    let root = path.parent().unwrap();
    std::fs::set_permissions(root, PermissionsExt::from_mode(0o755)).unwrap();
    let step = format!("chmod 700 {}", root.display());

    let (_, stderr) = start_worker(origin, home.path(), "build");
    assert!(stderr.contains(&step), "{stderr}");

    let (_, report, _) =
        doctor_json(worker_cli(origin, home.path()).args(["worker", "doctor", "--json"]));
    let checks = report["checks"].as_array().unwrap();
    let check = |id: &str| checks.iter().find(|check| check["id"] == id).unwrap();
    let credential = check("credential");
    assert_eq!(credential["status"], "fail", "{credential}");
    assert!(
        credential["fix"].as_str().unwrap().contains(&step),
        "{credential}"
    );
    assert!(
        !credential["fix"].as_str().unwrap().contains("--register"),
        "{credential}"
    );
    assert_eq!(check("state_dir")["status"], "fail", "{report}");
}

#[cfg(unix)]
#[test]
fn outpost_create_refuses_a_bad_enrollment_as_a_credential_error_without_a_crash_report() {
    for (token, target) in [
        ("worker token", OUTPOST_ID),
        ("worker-token", BROKEN_OUTPOST_ID),
    ] {
        let home = doctor_home();
        let api = RecordingApi::start(vec![
            ("200 OK", WHOAMI_BODY.into()),
            (
                "201 Created",
                format!(
                    r#"{{"registration":{{"expires_at":"2099-01-01T00:00:00Z","reference":"one-time-ref"}},"target":{}}}"#,
                    outpost_json("build", Some(OUTPOST_ID))
                ),
            ),
            (
                "200 OK",
                serde_json::json!({
                    "credential": token,
                    "credential_generation": 1,
                    "expires_at": "2099-01-01T00:00:00Z",
                    "target_id": target
                })
                .to_string(),
            ),
        ]);

        let output = worker_cli(&api.base_url, home.path())
            .args(["worker", "outpost", "create", "build"])
            .output()
            .unwrap();

        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(
            stderr.contains("nothing was saved. Get a new command from Settings > Sandboxes"),
            "{stderr}"
        );
        assert!(!stderr.contains("malformed response"), "{stderr}");
        assert!(!stderr.contains("Something broke"), "{stderr}");
        assert_eq!(
            std::fs::read_dir(worker_state_dir(home.path(), &api.base_url))
                .unwrap()
                .count(),
            0
        );
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_credential_file_is_repaired_before_anyone_enrolls_again() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = doctor_home();
    let origin = "http://127.0.0.1:1";
    let locked = credential_with_mode(home.path(), origin, (OUTPOST_ID, "build"), 0o600);
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o000)).unwrap();
    let link = locked.with_file_name(format!("{BROKEN_OUTPOST_ID}.json"));
    symlink(home.path().join("elsewhere"), &link).unwrap();

    let (code, stderr) = start_worker(origin, home.path(), "build");

    assert_eq!(code, Some(3), "{stderr}");
    assert!(
        stderr.contains("may be one of these saved files"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("chmod 600 {}", locked.display())),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("{} (the file is a symlink;", link.display())),
        "{stderr}"
    );
    assert!(
        stderr.find("chmod 600").unwrap() < stderr.find("enroll").unwrap(),
        "{stderr}"
    );

    let (_, report, _) = doctor_json(worker_cli(origin, home.path()).args([
        "worker",
        "doctor",
        "--json",
        "--outpost",
        "build",
    ]));
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "credential")
        .unwrap();
    assert!(
        check["fix"].as_str().unwrap().starts_with("Repair"),
        "{check}"
    );
}

#[cfg(unix)]
#[test]
fn a_machine_with_only_broken_credential_files_is_told_to_repair_them() {
    let origin = "http://127.0.0.1:1";
    for ids in [vec![OUTPOST_ID], vec![OUTPOST_ID, BROKEN_OUTPOST_ID]] {
        let home = doctor_home();
        let workdir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = ids
            .iter()
            .map(|id| credential_with_mode(home.path(), origin, (id, "build"), 0o644))
            .collect();

        let output = worker_cli(origin, home.path())
            .args(["worker", "service", "status", "--workdir"])
            .arg(workdir.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(!stderr.contains("--outpost"), "{stderr}");

        let (_, report, _) =
            doctor_json(worker_cli(origin, home.path()).args(["worker", "doctor", "--json"]));
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "credential")
            .unwrap()
            .to_string();
        assert!(!check.contains("--outpost"), "{check}");
        for path in paths {
            let step = format!("chmod 600 {}", path.display());
            assert!(stderr.contains(&step), "{stderr}");
            assert!(check.contains(&step), "{check}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_failed_browser_sign_in_says_what_to_do_and_logs_the_provider_code() {
    use std::io::BufRead;
    for (code, logged, reason) in [
        ("server_error", "server_error", "CloudThinker had a problem"),
        (
            "temporarily_unavailable",
            "temporarily_unavailable",
            "CloudThinker had a problem",
        ),
        (
            "invalid_scope\u{1b}[31m",
            "invalid_scope31m",
            "sign-in could not be completed",
        ),
    ] {
        let home = doctor_home();
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"))
            .args(["--url", "http://127.0.0.1:1", "login", "--no-browser"])
            .env("HOME", home.path())
            .env("CLOUDTHINKER_CONFIG_DIR", home.path().join("config"))
            .env("CLOUDTHINKER_CLI_NO_REPORTS", "1")
            .env("CLOUDTHINKER_LOGIN", "browser")
            .env("CLOUDTHINKER_NO_UPDATE_CHECK", "1")
            .env_remove("CLOUDTHINKER_TOKEN")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(child.stderr.take().unwrap()).lines();
        let mut stderr = String::new();
        let url = loop {
            let Some(Ok(line)) = lines.next() else {
                child.kill().ok();
                panic!("no sign-in URL was printed: {stderr}");
            };
            stderr.push_str(&line);
            if let Some(start) = line.find("http://127.0.0.1:1/") {
                break reqwest::Url::parse(line[start..].split_whitespace().next().unwrap())
                    .unwrap();
            }
        };
        let query: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        let callback = reqwest::Url::parse_with_params(
            "http://127.0.0.1/callback",
            [("error", code), ("state", query["state"].as_str())],
        )
        .unwrap();
        let mut socket =
            std::net::TcpStream::connect(format!("127.0.0.1:{}", query["port"])).unwrap();
        write!(
            socket,
            "GET /callback?{} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            callback.query().unwrap()
        )
        .unwrap();
        socket.read_to_end(&mut Vec::new()).unwrap();
        for line in lines.map_while(Result::ok) {
            stderr.push_str(&line);
        }

        assert_eq!(child.wait().unwrap().code(), Some(3), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        assert!(stderr.contains(&format!("[code: {logged}]")), "{stderr}");
        assert!(!stderr.contains('\u{1b}'), "{stderr}");
        assert!(stderr.contains("cloudthinker login"), "{stderr}");
        assert_eq!(
            stderr.contains("run `cloudthinker doctor --report --url http://127.0.0.1:1`"),
            logged.starts_with("invalid_scope"),
            "{stderr}"
        );
        let log = std::fs::read_to_string(home.path().join("config/cli.log")).unwrap();
        assert!(log.contains(logged), "{log}");
        assert!(!log.contains('\u{1b}'), "{log}");
    }
}

#[cfg(unix)]
fn worker_public(target_id: &str) -> String {
    serde_json::json!({
        "worker_id": RUN_ID,
        "target_id": target_id,
        "max_assignments": 1,
        "state": "online"
    })
    .to_string()
}

#[cfg(unix)]
#[test]
fn a_worker_registered_under_another_sandbox_is_a_credential_error_and_not_a_usage_error() {
    let actual = "00000000-0000-0000-0000-0000000000aa";
    let boot = serde_json::json!({
        "credential": "worker-token",
        "credential_generation": 1,
        "expires_at": "2099-01-01T00:00:00Z",
        "target_id": OUTPOST_ID
    })
    .to_string();
    for (replies, flag) in [
        (
            vec![("200 OK", boot), ("200 OK", worker_public(actual))],
            Some("--register"),
        ),
        (vec![("200 OK", worker_public(actual))], None),
    ] {
        let home = doctor_home();
        let workdir = tempfile::tempdir().unwrap();
        let api = RecordingApi::start(replies);
        let mut command = worker_cli(&api.base_url, home.path());
        command
            .args(["worker", "start", "--outpost", OUTPOST_ID, "--workdir"])
            .arg(workdir.path());
        match flag {
            Some(flag) => {
                command.args([flag, "one-time-ref"]);
            }
            None => {
                write_worker_credential(
                    home.path(),
                    &api.base_url,
                    OUTPOST_ID,
                    &format!(
                        r#"{{"target_id":"{OUTPOST_ID}","name":"build","token":"worker-token"}}"#
                    ),
                );
            }
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(!stderr.contains("not authenticated"), "{stderr}");
        assert!(stderr.contains(actual), "{stderr}");
        assert!(stderr.contains("Settings > Sandboxes"), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn an_unusable_registration_credential_says_how_to_get_a_new_one() {
    let home = doctor_home();
    let workdir = tempfile::tempdir().unwrap();
    let api = RecordingApi::start(vec![(
        "200 OK",
        serde_json::json!({
            "credential": "worker token",
            "credential_generation": 1,
            "expires_at": "2099-01-01T00:00:00Z",
            "target_id": OUTPOST_ID
        })
        .to_string(),
    )]);

    let output = worker_cli(&api.base_url, home.path())
        .args(["worker", "start", "--register", "one-time-ref", "--workdir"])
        .arg(workdir.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("Get a new command from Settings > Sandboxes"),
        "{stderr}"
    );
    assert!(!stderr.contains("malformed response"), "{stderr}");
    assert!(!stderr.contains("Something broke"), "{stderr}");
}

#[cfg(unix)]
fn stderr_until(command: &mut std::process::Command, needle: &str) -> String {
    use std::io::BufRead;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut seen = String::new();
    while let Ok(line) =
        rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    {
        seen.push_str(&line);
        seen.push('\n');
        if line.contains(needle) {
            break;
        }
    }
    child.kill().ok();
    child.wait().ok();
    seen
}

#[cfg(unix)]
fn assignment_worker(api: &RoutedApi, home: &std::path::Path, path: &str) -> std::process::Command {
    let workdir = home.join("served");
    std::fs::create_dir_all(&workdir).unwrap();
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("cloudthinker"));
    command
        .args(["--url", &api.base_url])
        .args(["worker", "start", "--outpost", OUTPOST_ID, "--workdir"])
        .arg(&workdir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("PATH", path)
        .env("CLOUDTHINKER_CLI_NO_REPORTS", "1")
        .env("CLOUDTHINKER_NO_UPDATE_CHECK", "1")
        .env("CLOUDTHINKER_WORKER_TOKEN", "worker-token")
        .env_remove("CLOUDTHINKER_TOKEN");
    command
}

#[cfg(unix)]
const ASSIGNMENT_ID: &str = "00000000-0000-0000-0000-0000000000a1";
#[cfg(unix)]
const OPERATION_ID: &str = "00000000-0000-0000-0000-0000000000a2";

#[cfg(unix)]
fn assignment_routes(lease: &serde_json::Value) -> Vec<Route> {
    let base = "/api/v1/executor-workers";
    let run = format!("{base}/assignments/{ASSIGNMENT_ID}");
    vec![
        (
            format!("POST {base}/register"),
            "200 OK",
            worker_public(OUTPOST_ID),
        ),
        (
            format!("POST {base}/heartbeat"),
            "200 OK",
            worker_public(OUTPOST_ID),
        ),
        (
            format!("POST {base}/conformance"),
            "200 OK",
            serde_json::json!({"complete": true, "session_id": CONV_ID}).to_string(),
        ),
        (
            format!("GET {base}/assignments"),
            "200 OK",
            serde_json::json!([{
                "assignment_id": ASSIGNMENT_ID,
                "session_id": CONV_ID
            }])
            .to_string(),
        ),
        (format!("GET {base}/assignments"), "200 OK", "[]".into()),
        (format!("POST {run}/claim"), "200 OK", lease.to_string()),
        (format!("POST {run}/heartbeat"), "200 OK", lease.to_string()),
        (
            format!("POST {run}/release"),
            "204 No Content",
            String::new(),
        ),
    ]
}

#[cfg(unix)]
fn assignment_lease(expires_at: &str) -> serde_json::Value {
    serde_json::json!({
        "assignment_id": ASSIGNMENT_ID,
        "fence_token": 1,
        "lease_expires_at": expires_at,
        "lease_token": "lease-v1",
        "session_id": CONV_ID,
        "state": "active",
        "target_id": OUTPOST_ID,
        "worker_id": RUN_ID
    })
}

#[cfg(unix)]
fn script_operation(script: &str, timeout: f64) -> serde_json::Value {
    serde_json::json!({
            "target_id": OUTPOST_ID,
            "session_id": CONV_ID,
            "assignment_id": ASSIGNMENT_ID,
            "operation_id": OPERATION_ID,
            "operation_sequence": 1,
            "fence_token": 1,
            "lease_token": "lease-v1",
            "nonce": "nonce-v1",
            "deadline_at": "2099-01-01T00:00:00Z",
            "effect": "mutation",
            "payload": {"kind": "script", "script": script, "timeout": timeout},
            "request_digest": "1".repeat(64)
    })
}

#[cfg(unix)]
#[test]
fn a_run_whose_lease_ran_out_says_what_happened_and_what_to_check() {
    let home = doctor_home();
    let api = RoutedApi::start(assignment_routes(&assignment_lease("2020-01-01T00:00:00Z")));

    let stderr = stderr_until(
        &mut assignment_worker(&api, home.path(), "/usr/bin:/bin"),
        "Check this machine's network connection",
    );

    assert!(!stderr.contains("deadline exceeded"), "{stderr}");
    assert!(
        stderr.contains("Check this machine's network connection"),
        "{stderr}"
    );
}

#[cfg(unix)]
fn api_that_stops_renewing_after(
    after: String,
    operations: Vec<Route>,
) -> (RoutedApi, Arc<std::sync::atomic::AtomicUsize>) {
    let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refusals = refused.clone();
    let run = format!("/api/v1/executor-workers/assignments/{ASSIGNMENT_ID}");
    let claim = format!("POST {run}/claim");
    let heartbeat = format!("POST {run}/heartbeat");
    let fresh_lease = || {
        let expires = chrono::Utc::now() + chrono::Duration::seconds(20);
        assignment_lease(&expires.to_rfc3339())
    };
    let mut routes = assignment_routes(&fresh_lease());
    routes.extend(operations);
    let api = RoutedApi::start_with(routes, move |route, seen| {
        if route == heartbeat && seen.contains(&after) {
            refusals.fetch_add(1, Ordering::SeqCst);
            return Some(("503 Service Unavailable".into(), "{}".into()));
        }
        (route == claim || route == heartbeat).then(|| ("200 OK".into(), fresh_lease().to_string()))
    });
    (api, refused)
}

#[cfg(unix)]
#[test]
fn a_run_that_loses_its_lease_after_setup_says_what_to_check() {
    let home = doctor_home();
    let operations = format!("GET /api/v1/executor-workers/assignments/{ASSIGNMENT_ID}/operations");
    let (api, refused) = api_that_stops_renewing_after(
        operations.clone(),
        vec![(operations.clone(), "200 OK", "[]".into())],
    );

    let stderr = stderr_until(
        &mut assignment_worker(&api, home.path(), "/usr/bin:/bin"),
        "Check this machine's network connection",
    );

    assert!(api.count(&operations) > 0, "{stderr}");
    assert!(refused.load(Ordering::SeqCst) > 0, "{stderr}");
    assert!(!stderr.contains("malformed response"), "{stderr}");
    assert!(
        stderr.contains("Check this machine's network connection"),
        "{stderr}"
    );
    assert!(stderr.contains("the worker keeps running"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_lease_lost_while_the_worker_drains_never_says_the_worker_keeps_running() {
    let home = doctor_home();
    let run = format!("/api/v1/executor-workers/assignments/{ASSIGNMENT_ID}");
    let operations = format!("GET {run}/operations");
    let start = format!("POST {run}/operations/{OPERATION_ID}/start");
    let (api, refused) = api_that_stops_renewing_after(
        start.clone(),
        vec![
            (
                operations.clone(),
                "200 OK",
                serde_json::json!([script_operation("sleep 300", 300.0)]).to_string(),
            ),
            (operations, "200 OK", "[]".into()),
            (start.clone(), "204 No Content", String::new()),
            (
                format!("POST {run}/operations/{OPERATION_ID}/result"),
                "404 Not Found",
                "{}".into(),
            ),
        ],
    );

    let child = assignment_worker(&api, home.path(), "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while api.count(&start) == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let refused_before_drain = refused.load(Ordering::SeqCst);
    let pid = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
    let output = child.wait_with_output().unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(api.count(&start) > 0, "{stderr}");
    assert_eq!(refused_before_drain, 0, "{stderr}");
    assert!(refused.load(Ordering::SeqCst) > 0, "{stderr}");
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Stopped."), "{stderr}");
    assert!(!stderr.contains("the worker keeps running"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_stopped_egress_proxy_reports_its_last_log_line_and_the_next_step() {
    use std::os::unix::fs::PermissionsExt;
    let home = doctor_home();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
state="{state}"
case "$1" in
  version) echo "27.0.0" ;;
  info) echo "[]" ;;
  run) : > "$state" ;;
  rm) rm -f "$state" ;;
  logs)
    [ -f "$state" ] || {{ echo "Error: No such container" >&2; exit 1; }}
    echo "starting" >&2
    echo "egress proxy failed: address in use" >&2 ;;
  inspect)
    case "$3" in
      *State.Running*) echo "false" ;;
      *) echo "10.89.0.2" ;;
    esac ;;
esac
"#,
            state = home.path().join("proxy.state").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&docker, PermissionsExt::from_mode(0o755)).unwrap();

    let mut lease = assignment_lease("2099-01-01T00:00:00Z");
    lease["isolation"] = serde_json::json!({
        "mode": "container",
        "image": "sandbox:v1",
        "egress_allowlist": []
    });
    let run = format!("/api/v1/executor-workers/assignments/{ASSIGNMENT_ID}");
    let mut routes = assignment_routes(&lease);
    routes.push((
        format!("GET {run}/operations"),
        "200 OK",
        serde_json::json!([script_operation("true", 10.0)]).to_string(),
    ));
    routes.push((format!("GET {run}/operations"), "200 OK", "[]".into()));
    routes.push((
        format!("POST {run}/operations/{OPERATION_ID}/start"),
        "204 No Content",
        String::new(),
    ));
    let api = RoutedApi::start(routes);

    let stderr = stderr_until(
        &mut assignment_worker(
            &api,
            home.path(),
            &format!("{}:/usr/bin:/bin", bin.display()),
        ),
        "Could not start the session container",
    );

    assert!(
        stderr.contains("egress proxy failed: address in use"),
        "{stderr}"
    );
    assert!(
        stderr.contains("CLOUDTHINKER_WORKER_PROXY_IMAGE"),
        "{stderr}"
    );
    assert!(!stderr.contains("cloudthinker worker doctor"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn agent_download_refuses_in_tree_symlinks() {
    for (path, guarded, expected) in [
        ("output/proof", false, 200),
        ("output/proof", true, 200),
        ("output/link", true, 404),
        ("alias/proof", true, 404),
        ("output/missing", true, 404),
    ] {
        let home = doctor_home();
        let root = home.path().join("served");
        std::fs::create_dir_all(root.join("output")).unwrap();
        std::fs::write(root.join("output/proof"), b"proof").unwrap();
        std::os::unix::fs::symlink("proof", root.join("output/link")).unwrap();
        std::os::unix::fs::symlink("output", root.join("alias")).unwrap();
        let run = format!("/api/v1/executor-workers/assignments/{ASSIGNMENT_ID}");
        let mut routes = assignment_routes(&assignment_lease("2099-01-01T00:00:00Z"));
        let mut operation = script_operation("", 10.0);
        operation["effect"] = serde_json::json!("read");
        operation["payload"] = serde_json::json!({"kind":"file_download","path":path});
        if guarded {
            operation["payload"]["agent_send"] = serde_json::json!(true);
        }
        routes.extend([
            (
                format!("GET {run}/operations"),
                "200 OK",
                serde_json::json!([operation]).to_string(),
            ),
            (format!("GET {run}/operations"), "200 OK", "[]".into()),
            (
                format!("POST {run}/operations/{OPERATION_ID}/start"),
                "204 No Content",
                String::new(),
            ),
            (
                format!("POST {run}/operations/{OPERATION_ID}/result"),
                "404 Not Found",
                "{}".into(),
            ),
        ]);
        let api = RoutedApi::start(routes);
        let mut child = assignment_worker(&api, home.path(), "/usr/bin:/bin")
            .spawn()
            .unwrap();
        let result = api.operation_results.recv_timeout(Duration::from_secs(15));
        child.kill().ok();
        child.wait().unwrap();
        let body = result.unwrap_or_else(|_| {
            panic!(
                "missing worker result for {path}: {:?}",
                api.requests.lock().unwrap()
            )
        });
        assert_eq!(body["result"]["status_code"], expected, "{path}: {body}");
    }
}
