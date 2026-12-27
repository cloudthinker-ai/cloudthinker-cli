use std::borrow::Cow;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use cap_std::fs::Dir;
use chrono::{DateTime, Utc};
use cloudthinker_client::worker_types as api;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::files::relative;
use super::sandbox::{self, SandboxPlan};

const TAIL_BYTES: usize = 65536;
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SCRIPT_TIMEOUT_SECS: f64 = 3600.0;

const WORKER_OWNED_ENV_PREFIXES: [&str; 2] = ["CLOUDTHINKER_", "HERDR_"];
const DANGEROUS_SHELL_ENV_PREFIXES: [&str; 2] = ["BASH_FUNC_", "DYLD_"];
const DANGEROUS_SHELL_ENV_KEYS: [&str; 13] = [
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DYNAMIC_WEAK",
    "SHELLOPTS",
    "BASHOPTS",
    "PROMPT_COMMAND",
    "PS4",
    "CDPATH",
    "GLOBIGNORE",
    "IFS",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillOutcome {
    Signalled,
    AlreadyGone,
    Failed,
}

fn send_group_kill(pid: Pid) -> KillOutcome {
    match kill_process_group(pid, Signal::KILL) {
        Ok(()) => KillOutcome::Signalled,
        Err(Errno::SRCH) => KillOutcome::AlreadyGone,
        Err(_) => KillOutcome::Failed,
    }
}

struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn new(pid: Pid) -> Self {
        Self(Some(pid))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn signal_kill(&self) -> KillOutcome {
        match self.0 {
            Some(pid) => send_group_kill(pid),
            None => KillOutcome::AlreadyGone,
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = send_group_kill(pid);
        }
    }
}

#[derive(Serialize)]
struct ScriptResult {
    return_code: i32,
    stdout: String,
    stderr: String,
    duration: f64,
    error_code: Option<&'static str>,
    cancel_incomplete: bool,
}

#[derive(Serialize)]
struct ScriptEnvelope {
    result: ScriptResult,
}

fn encode_result(result: ScriptResult) -> Result<Value, &'static str> {
    serde_json::to_value(ScriptEnvelope { result }).map_err(|_| "SHELL_UNAVAILABLE")
}

fn cancelled_result(started: std::time::Instant) -> Result<Value, &'static str> {
    encode_result(ScriptResult {
        return_code: -1,
        stdout: String::new(),
        stderr: String::new(),
        duration: started.elapsed().as_secs_f64(),
        error_code: Some("CANCELLED"),
        cancel_incomplete: false,
    })
}

pub(crate) fn is_dangerous_shell_env_key(key: &str) -> bool {
    DANGEROUS_SHELL_ENV_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
        || DANGEROUS_SHELL_ENV_KEYS.contains(&key)
}

fn is_blocked_env_key(key: &str) -> bool {
    WORKER_OWNED_ENV_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
        || is_dangerous_shell_env_key(key)
}

pub(crate) fn sanitized_environment<'a>(
    environment: &'a BTreeMap<String, String>,
) -> Cow<'a, BTreeMap<String, String>> {
    if !environment
        .keys()
        .any(|key| is_dangerous_shell_env_key(key))
    {
        return Cow::Borrowed(environment);
    }
    Cow::Owned(
        environment
            .iter()
            .filter(|(key, _)| !is_dangerous_shell_env_key(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

pub(super) fn resolve_duration(
    deadline: DateTime<Utc>,
    script_timeout: Option<f64>,
) -> Result<Duration, &'static str> {
    let explicit = match script_timeout {
        None => None,
        Some(t) if t.is_finite() && t > 0.0 => {
            Some(Duration::from_secs_f64(t.min(MAX_SCRIPT_TIMEOUT_SECS)))
        }
        Some(_) => return Err("INVALID_TIMEOUT"),
    };
    let remaining = (deadline - Utc::now()).to_std().map_err(|_| "TIMEOUT")?;
    Ok(match explicit {
        Some(limit) => remaining.min(limit),
        None => remaining,
    })
}

async fn cleanup_unstarted(child: &mut Child, group: Option<&mut ProcessGroup>) {
    match group.as_deref() {
        Some(group) => {
            let _ = group.signal_kill();
        }
        None => {
            let _ = child.start_kill();
        }
    }
    let reaped = tokio::time::timeout(WAIT_TIMEOUT, child.wait())
        .await
        .is_ok_and(|result| result.is_ok());
    if reaped && let Some(group) = group {
        group.disarm();
    }
}

pub fn environment(
    extra: &[String],
    inherit: bool,
) -> Result<BTreeMap<String, String>, &'static str> {
    filter_environment(std::env::vars(), extra, inherit)
}

fn filter_environment(
    vars: impl IntoIterator<Item = (String, String)>,
    extra: &[String],
    inherit: bool,
) -> Result<BTreeMap<String, String>, &'static str> {
    if extra.iter().any(|key| {
        key.is_empty()
            || !key
                .bytes()
                .enumerate()
                .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()))
    }) {
        return Err("INVALID_ENVIRONMENT_KEY");
    }
    let mut keys = vec!["PATH", "HOME", "LANG", "TERM", "USER", "TMPDIR"];
    keys.extend(extra.iter().map(String::as_str));
    let mut env: BTreeMap<String, String> = vars
        .into_iter()
        .filter(|(key, _)| inherit || keys.contains(&key.as_str()))
        .collect();
    env.retain(|key, _| !is_blocked_env_key(key));
    Ok(env)
}

#[cfg(target_os = "linux")]
fn working_directory(dir: &Dir) -> Result<std::path::PathBuf, &'static str> {
    use std::os::fd::AsRawFd;
    Ok(format!("/proc/self/fd/{}", dir.as_raw_fd()).into())
}

#[cfg(target_vendor = "apple")]
fn working_directory(dir: &Dir) -> Result<std::path::PathBuf, &'static str> {
    use std::os::unix::ffi::OsStringExt;
    let path = rustix::fs::getpath(dir).map_err(|_| "TRUSTED_ROOT_REJECTED")?;
    Ok(std::ffi::OsString::from_vec(path.into_bytes()).into())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn working_directory(dir: &Dir) -> Result<std::path::PathBuf, &'static str> {
    use std::os::fd::AsRawFd;
    Ok(format!("/dev/fd/{}", dir.as_raw_fd()).into())
}

fn build_command(
    bash: &std::path::Path,
    environment: &BTreeMap<String, String>,
    sandbox: Option<&SandboxPlan>,
) -> Command {
    match sandbox {
        Some(plan) => {
            let mut command = sandbox::exec_command(plan, bash);
            for key in plan
                .env
                .keys()
                .filter(|key| is_dangerous_shell_env_key(key))
            {
                command.env_remove(key);
            }
            command
        }
        None => {
            let mut command = Command::new(bash);
            command.env_clear().envs(
                environment
                    .iter()
                    .filter(|(key, _)| !is_dangerous_shell_env_key(key)),
            );
            command
        }
    }
}

pub async fn execute(
    dir: &Dir,
    script: &api::ScriptRun,
    environment: &BTreeMap<String, String>,
    sandbox: Option<&SandboxPlan>,
    deadline: DateTime<Utc>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    if script.credential_ref.is_some() {
        return Err("EXECUTOR_CREDENTIAL_NOT_LOCAL");
    }
    let started = std::time::Instant::now();
    if cancel.is_cancelled() {
        return cancelled_result(started);
    }
    let duration = resolve_duration(deadline, script.timeout)?;
    let cwd = dir
        .open_dir(relative(
            script.working_directory.as_deref().unwrap_or("."),
        )?)
        .map_err(|_| "TRUSTED_ROOT_REJECTED")?;
    let cwd_path = working_directory(&cwd)?;
    let bash = std::path::Path::new("/bin/bash");
    let mut command = build_command(bash, environment, sandbox);
    let mut child = command
        .arg("-c")
        .arg(&script.script)
        .current_dir(cwd_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "SHELL_UNAVAILABLE")?;
    let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
    else {
        cleanup_unstarted(&mut child, None).await;
        return Err("SHELL_UNAVAILABLE");
    };
    let mut group = ProcessGroup::new(pid);
    let Some(stdout) = child.stdout.take() else {
        cleanup_unstarted(&mut child, Some(&mut group)).await;
        return Err("SHELL_UNAVAILABLE");
    };
    let Some(stderr) = child.stderr.take() else {
        cleanup_unstarted(&mut child, Some(&mut group)).await;
        return Err("SHELL_UNAVAILABLE");
    };
    let buffers = [TailBuffer::default(), TailBuffer::default()];
    let mut stdout_task = AbortOnDropHandle::new(tokio::spawn(tail(stdout, buffers[0].clone())));
    let mut stderr_task = AbortOnDropHandle::new(tokio::spawn(tail(stderr, buffers[1].clone())));
    let (status, reason) = tokio::select! {
        status = child.wait() => (status.ok(), None),
        () = cancel.cancelled() => (None, Some("CANCELLED")),
        () = tokio::time::sleep(duration) => (None, Some("TIMEOUT")),
    };
    let mut incomplete = false;
    let status = if reason.is_some() {
        if group.signal_kill() == KillOutcome::Failed {
            incomplete = true;
        }
        match tokio::time::timeout(WAIT_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => {
                group.disarm();
                Some(status)
            }
            _ => {
                incomplete = true;
                None
            }
        }
    } else {
        if status.is_some() {
            group.disarm();
        }
        status
    };
    let (stdout_done, stderr_done) = tokio::join!(
        tokio::time::timeout(WAIT_TIMEOUT, &mut stdout_task),
        tokio::time::timeout(WAIT_TIMEOUT, &mut stderr_task),
    );
    for (result, handle) in [
        (stdout_done, &mut stdout_task),
        (stderr_done, &mut stderr_task),
    ] {
        if !matches!(result, Ok(Ok(Ok(())))) {
            handle.abort();
            incomplete = true;
        }
    }
    encode_result(ScriptResult {
        return_code: status.and_then(|s| s.code()).unwrap_or(-1),
        stdout: buffers[0].text(),
        stderr: buffers[1].text(),
        duration: started.elapsed().as_secs_f64(),
        error_code: reason,
        cancel_incomplete: incomplete,
    })
}

pub async fn execute_in_container(
    dir: &Dir,
    root: &std::path::Path,
    script: &api::ScriptRun,
    environment: &BTreeMap<String, String>,
    target: &super::container::Target,
    deadline: DateTime<Utc>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    if script.credential_ref.is_some() {
        return Err("EXECUTOR_CREDENTIAL_NOT_LOCAL");
    }
    let started = std::time::Instant::now();
    if cancel.is_cancelled() {
        return cancelled_result(started);
    }
    let working = relative(script.working_directory.as_deref().unwrap_or("."))?;
    dir.open_dir(working).map_err(|_| "TRUSTED_ROOT_REJECTED")?;
    let sanitized = sanitized_environment(environment);
    super::container::run_script(
        target,
        &root.join(working),
        &script.script,
        sanitized.as_ref(),
        deadline,
        script.timeout,
        cancel,
    )
    .await
}

#[derive(Clone, Default)]
pub(super) struct TailBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl TailBuffer {
    fn push(&self, bytes: &[u8]) {
        let Ok(mut tail) = self.0.lock() else {
            return;
        };
        tail.extend_from_slice(bytes);
        if tail.len() > TAIL_BYTES * 2 {
            let excess = tail.len() - TAIL_BYTES;
            tail.drain(..excess);
        }
    }

    pub(super) fn text(&self) -> String {
        let Ok(tail) = self.0.lock() else {
            return String::new();
        };
        let start = tail.len().saturating_sub(TAIL_BYTES);
        String::from_utf8_lossy(&tail[start..]).into_owned()
    }
}

pub(super) async fn tail(
    mut reader: impl AsyncRead + Unpin,
    buffer: TailBuffer,
) -> Result<(), std::io::Error> {
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            return Ok(());
        }
        buffer.push(&chunk[..count]);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn ca_wo_10_cwd_bounded_output_and_deadline() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(json!({"kind":"script","script":"printf persisted > state; head -c 100000 /dev/zero | tr '\\0' x; printf TAIL"})).unwrap();
        let result = execute(
            &dir,
            &script,
            &BTreeMap::new(),
            None,
            Utc::now() + chrono::Duration::seconds(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("state")).unwrap(),
            "persisted"
        );
        assert_eq!(result["result"]["stdout"].as_str().unwrap().len(), 65536);
        assert!(
            result["result"]["stdout"]
                .as_str()
                .unwrap()
                .ends_with("TAIL")
        );
        let script: api::ScriptRun =
            serde_json::from_value(json!({"kind":"script","script":"sleep 30 & wait"})).unwrap();
        let result = execute(
            &dir,
            &script,
            &BTreeMap::new(),
            None,
            Utc::now() + chrono::Duration::milliseconds(100),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["result"]["error_code"], "TIMEOUT");
    }

    #[tokio::test]
    async fn ca_wo_11_cancellation_kills_the_group_and_37_records_cancel_incomplete_false() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(
            json!({"kind":"script","script":"printf running > marker; sleep 30 & wait"}),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let stopping = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stopping.cancel();
        });
        let started = std::time::Instant::now();
        let result = execute(
            &dir,
            &script,
            &BTreeMap::new(),
            None,
            Utc::now() + chrono::Duration::seconds(60),
            cancel,
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(result["result"]["error_code"], "CANCELLED");
        assert_eq!(result["result"]["cancel_incomplete"], false);
        assert_eq!(result["result"]["return_code"], -1);
        assert!(root.path().join("marker").is_file());
    }

    #[tokio::test]
    async fn output_survives_a_child_that_escapes_the_process_group() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(
            json!({"kind":"script","script":"printf visible; printf warned >&2; set -m; sleep 8 &"}),
        )
        .unwrap();
        let result = execute(
            &dir,
            &script,
            &BTreeMap::new(),
            None,
            Utc::now() + chrono::Duration::seconds(60),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["result"]["stdout"], "visible");
        assert_eq!(result["result"]["stderr"], "warned");
        assert_eq!(result["result"]["cancel_incomplete"], true);
    }

    #[tokio::test]
    async fn a_credential_reference_is_never_resolved_locally() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(json!({
            "kind": "script",
            "script": "true",
            "credential_ref": uuid::Uuid::new_v4(),
        }))
        .unwrap();
        assert_eq!(
            execute(
                &dir,
                &script,
                &BTreeMap::new(),
                None,
                Utc::now() + chrono::Duration::seconds(5),
                CancellationToken::new(),
            )
            .await,
            Err("EXECUTOR_CREDENTIAL_NOT_LOCAL")
        );
    }

    #[test]
    fn environment_rejects_bad_keys_and_strips_worker_owned_ones() {
        for key in ["", "1BAD", "BAD-KEY", "BAD KEY"] {
            assert_eq!(
                environment(&[key.to_owned()], false),
                Err("INVALID_ENVIRONMENT_KEY")
            );
        }
        let allowlisted = environment(&["EXTRA_KEY".into()], false).unwrap();
        let inherited = environment(&[], true).unwrap();
        assert!(allowlisted.len() <= 6);
        assert!(allowlisted.keys().all(|key| inherited.contains_key(key)));
        for env in [&allowlisted, &inherited] {
            assert!(!env.keys().any(|key| key.starts_with("CLOUDTHINKER_")));
            assert!(!env.keys().any(|key| key.starts_with("HERDR_")));
            assert!(!env.contains_key("BASH_ENV"));
            assert!(!env.contains_key("ENV"));
        }
    }

    #[test]
    fn filter_environment_strips_dangerous_shell_and_loader_vars() {
        let synthetic = vec![
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), "/home/test".to_owned()),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
            ("TERM".to_owned(), "xterm".to_owned()),
            ("USER".to_owned(), "tester".to_owned()),
            ("TMPDIR".to_owned(), "/tmp".to_owned()),
            ("EXTRA_KEY".to_owned(), "ok".to_owned()),
            ("CLOUDTHINKER_TOKEN".to_owned(), "secret".to_owned()),
            ("HERDR_SESSION".to_owned(), "secret".to_owned()),
            ("BASH_ENV".to_owned(), "/evil".to_owned()),
            ("ENV".to_owned(), "/evil".to_owned()),
            ("BASH_FUNC_ls%%".to_owned(), "() { :; }".to_owned()),
            ("LD_PRELOAD".to_owned(), "/evil.so".to_owned()),
            ("LD_LIBRARY_PATH".to_owned(), "/evil".to_owned()),
            ("LD_AUDIT".to_owned(), "/evil.so".to_owned()),
            ("LD_DYNAMIC_WEAK".to_owned(), "1".to_owned()),
            ("DYLD_INSERT_LIBRARIES".to_owned(), "/evil.dylib".to_owned()),
            ("DYLD_LIBRARY_PATH".to_owned(), "/evil".to_owned()),
            ("DYLD_FRAMEWORK_PATH".to_owned(), "/evil".to_owned()),
            ("DYLD_FORCE_FLAT_NAMESPACE".to_owned(), "1".to_owned()),
            ("DYLD_OTHER".to_owned(), "1".to_owned()),
            ("SHELLOPTS".to_owned(), "xtrace".to_owned()),
            ("BASHOPTS".to_owned(), "extglob".to_owned()),
            ("PROMPT_COMMAND".to_owned(), "id".to_owned()),
            ("PS4".to_owned(), "$(id)".to_owned()),
            ("CDPATH".to_owned(), "/evil".to_owned()),
            ("GLOBIGNORE".to_owned(), "*".to_owned()),
            ("IFS".to_owned(), ":".to_owned()),
        ];
        let requested_dangerous = vec![
            "EXTRA_KEY".to_owned(),
            "LD_PRELOAD".to_owned(),
            "SHELLOPTS".to_owned(),
            "BASH_ENV".to_owned(),
            "IFS".to_owned(),
        ];
        for inherit in [false, true] {
            let env = filter_environment(synthetic.clone(), &requested_dangerous, inherit).unwrap();
            for safe in [
                "PATH",
                "HOME",
                "LANG",
                "TERM",
                "USER",
                "TMPDIR",
                "EXTRA_KEY",
            ] {
                assert!(env.contains_key(safe), "expected {safe} kept");
            }
            for blocked in [
                "CLOUDTHINKER_TOKEN",
                "HERDR_SESSION",
                "BASH_ENV",
                "ENV",
                "BASH_FUNC_ls%%",
                "LD_PRELOAD",
                "LD_LIBRARY_PATH",
                "LD_AUDIT",
                "LD_DYNAMIC_WEAK",
                "DYLD_INSERT_LIBRARIES",
                "DYLD_LIBRARY_PATH",
                "DYLD_FRAMEWORK_PATH",
                "DYLD_FORCE_FLAT_NAMESPACE",
                "DYLD_OTHER",
                "SHELLOPTS",
                "BASHOPTS",
                "PROMPT_COMMAND",
                "PS4",
                "CDPATH",
                "GLOBIGNORE",
                "IFS",
            ] {
                assert!(!env.contains_key(blocked), "expected {blocked} stripped");
            }
        }
    }

    #[tokio::test]
    async fn execute_strips_dangerous_env_vars_while_keeping_skill_bundles() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(json!({
            "kind": "script",
            "script": "env | sort",
        }))
        .unwrap();
        let env = BTreeMap::from([
            ("SAFE_KEY".to_owned(), "kept".to_owned()),
            (
                "CLOUDTHINKER_SKILL_BUNDLES".to_owned(),
                "/bundles".to_owned(),
            ),
            (
                "BASH_FUNC_pwn%%".to_owned(),
                "() { echo pwned; }".to_owned(),
            ),
            ("LD_PRELOAD".to_owned(), "/nonexistent.so".to_owned()),
            ("LD_LIBRARY_PATH".to_owned(), "/evil".to_owned()),
            ("LD_AUDIT".to_owned(), "/evil.so".to_owned()),
            ("LD_DYNAMIC_WEAK".to_owned(), "1".to_owned()),
            ("DYLD_INSERT_LIBRARIES".to_owned(), "/evil.dylib".to_owned()),
            ("SHELLOPTS".to_owned(), "xtrace".to_owned()),
            ("BASHOPTS".to_owned(), "extglob".to_owned()),
            ("PROMPT_COMMAND".to_owned(), "echo pwned".to_owned()),
            ("PS4".to_owned(), "$(echo pwned)".to_owned()),
            ("CDPATH".to_owned(), "/evil".to_owned()),
            ("GLOBIGNORE".to_owned(), "*".to_owned()),
            ("IFS".to_owned(), ":".to_owned()),
            ("BASH_ENV".to_owned(), "/evil".to_owned()),
            ("ENV".to_owned(), "/evil".to_owned()),
        ]);
        let result = execute(
            &dir,
            &script,
            &env,
            None,
            Utc::now() + chrono::Duration::seconds(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let stdout = result["result"]["stdout"].as_str().unwrap();
        assert!(stdout.contains("SAFE_KEY=kept"), "{stdout}");
        assert!(
            stdout.contains("CLOUDTHINKER_SKILL_BUNDLES=/bundles"),
            "{stdout}"
        );
        for forbidden in [
            "BASH_FUNC_",
            "LD_PRELOAD=",
            "LD_LIBRARY_PATH=",
            "LD_AUDIT=",
            "LD_DYNAMIC_WEAK=",
            "DYLD_INSERT_LIBRARIES=",
            "SHELLOPTS=",
            "BASHOPTS=",
            "PROMPT_COMMAND=",
            "PS4=",
            "CDPATH=",
            "GLOBIGNORE=",
            "IFS=",
            "BASH_ENV=",
            "ENV=",
        ] {
            assert!(
                !stdout.contains(forbidden),
                "leaked {forbidden} in {stdout}"
            );
        }
    }

    #[tokio::test]
    async fn pre_cancelled_execute_and_container_never_spawn() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun =
            serde_json::from_value(json!({"kind":"script","script":"printf spawned > marker"}))
                .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = execute(
            &dir,
            &script,
            &BTreeMap::new(),
            None,
            Utc::now() + chrono::Duration::seconds(5),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert_eq!(result["result"]["return_code"], -1);
        assert_eq!(result["result"]["error_code"], "CANCELLED");
        assert_eq!(result["result"]["cancel_incomplete"], false);
        assert!(!root.path().join("marker").exists());

        let target = super::super::container::Target {
            program: "/nonexistent/docker".into(),
            session: "unused".into(),
        };
        let container_result = execute_in_container(
            &dir,
            root.path(),
            &script,
            &BTreeMap::new(),
            &target,
            Utc::now() + chrono::Duration::seconds(5),
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(container_result["result"]["return_code"], -1);
        assert_eq!(container_result["result"]["error_code"], "CANCELLED");
        assert_eq!(container_result["result"]["cancel_incomplete"], false);
    }

    #[test]
    fn resolve_duration_rejects_non_positive_and_non_finite_timeouts() {
        let deadline = Utc::now() + chrono::Duration::seconds(60);
        for bad in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                resolve_duration(deadline, Some(bad)),
                Err("INVALID_TIMEOUT")
            );
        }
        let capped =
            resolve_duration(Utc::now() + chrono::Duration::seconds(7200), Some(9999.0)).unwrap();
        assert_eq!(capped, Duration::from_secs(3600));
        let limited = resolve_duration(deadline, Some(5.0)).unwrap();
        assert_eq!(limited, Duration::from_secs(5));
        let inherited = resolve_duration(deadline, None).unwrap();
        assert!(inherited > Duration::from_secs(50));
    }

    #[tokio::test]
    async fn invalid_script_timeout_fails_without_spawning() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let base_script: api::ScriptRun =
            serde_json::from_value(json!({"kind":"script","script":"printf spawned > marker"}))
                .unwrap();
        let target = super::super::container::Target {
            program: "/nonexistent/docker".into(),
            session: "unused".into(),
        };
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut script = base_script.clone();
            script.timeout = Some(bad);
            assert_eq!(
                execute(
                    &dir,
                    &script,
                    &BTreeMap::new(),
                    None,
                    Utc::now() + chrono::Duration::seconds(5),
                    CancellationToken::new(),
                )
                .await,
                Err("INVALID_TIMEOUT")
            );
            assert_eq!(
                execute_in_container(
                    &dir,
                    root.path(),
                    &script,
                    &BTreeMap::new(),
                    &target,
                    Utc::now() + chrono::Duration::seconds(5),
                    CancellationToken::new(),
                )
                .await,
                Err("INVALID_TIMEOUT")
            );
            assert!(!root.path().join("marker").exists());
        }
    }

    #[tokio::test]
    async fn esrch_is_already_gone_and_disarmed_group_does_not_signal_on_drop() {
        let mut child = Command::new("/bin/true").process_group(0).spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        let mut group = ProcessGroup::new(pid);
        let status = child.wait().await.unwrap();
        assert!(status.success());
        assert_eq!(group.signal_kill(), KillOutcome::AlreadyGone);
        group.disarm();
        assert_eq!(group.0, None);
    }

    #[test]
    fn build_command_strips_dangerous_env_vars_in_sandbox_plan() {
        let plan = SandboxPlan {
            read: Vec::new(),
            write: Vec::new(),
            env: BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("BASH_FUNC_pwn%%".to_owned(), "() { :; }".to_owned()),
                ("LD_PRELOAD".to_owned(), "/evil.so".to_owned()),
                ("SHELLOPTS".to_owned(), "xtrace".to_owned()),
            ]),
        };
        let command = build_command(
            std::path::Path::new("/bin/bash"),
            &BTreeMap::new(),
            Some(&plan),
        );
        let envs: BTreeMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        assert_eq!(envs.get("PATH"), Some(&true));
        for blocked in ["BASH_FUNC_pwn%%", "LD_PRELOAD", "SHELLOPTS"] {
            assert_ne!(envs.get(blocked), Some(&true), "expected {blocked} removed");
        }
    }

    #[tokio::test]
    async fn dropping_execute_future_mid_flight_kills_the_process_group() {
        let root = tempfile::tempdir().unwrap();
        let pid_path = root.path().join("child.pid");
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let script: api::ScriptRun = serde_json::from_value(json!({
            "kind": "script",
            "script": "printf '%s' $$ > child.pid; sleep 30",
        }))
        .unwrap();
        let handle = tokio::spawn(async move {
            let _ = execute(
                &dir,
                &script,
                &BTreeMap::new(),
                None,
                Utc::now() + chrono::Duration::seconds(60),
                CancellationToken::new(),
            )
            .await;
        });
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_path)
                    && let Ok(raw) = text.trim().parse::<i32>()
                    && let Some(pid) = Pid::from_raw(raw)
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        handle.abort();
        let _ = handle.await;
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rustix::process::test_kill_process_group(pid) == Err(Errno::SRCH) {
                    break true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(gone);
    }
}
