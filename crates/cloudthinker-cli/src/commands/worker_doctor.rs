use std::path::Path;
use std::process::Command;

use cloudthinker_client::auth::worker_store::{StoreFailure, WORKER_TOKEN_ENV, WorkerStore};
use cloudthinker_client::doctor::{Area, Check, Fix, Report, Status};
use cloudthinker_client::worker_api::{
    ProbeFailure, WorkerClient, outposts_disabled_message, probe_origin,
};
use cloudthinker_client::{CtError, UpdateCache, display_origin, origin_of, update_cache_path};
use serde::Serialize;
use uuid::Uuid;

use super::worker::DoctorArgs;
use super::worker_service;
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::worker::container::{self, Detection, Runtime};
use crate::worker::sandbox::{self, SandboxContext, Support};
use crate::worker::worktree::WORKTREES_DIR;

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
const SKEW_WARN_SECONDS: i64 = 10;
const SKEW_FAIL_SECONDS: i64 = 30;
const MIN_GIT: (u32, u32) = (2, 38);
const STATE_SCAN_LIMIT: usize = 2000;
const EXPIRY_WARN_DAYS: i64 = 7;

fn row(id: &'static str, status: Status, detail: impl Into<String>) -> Check {
    let label = match id {
        "cli_version" => "CLI",
        "https" => "HTTPS",
        "clock_skew" => "Clock",
        "credential" => "Credential",
        "workdir" => "Folder",
        "state_dir" => "State",
        "service" => "Service",
        "git" => "Git",
        "sandbox" => "Sandbox",
        "container" => "Container",
        other => other,
    };
    Check::new(Area::Worker, id, status, detail).label(label)
}

fn pass(id: &'static str, detail: impl Into<String>) -> Check {
    row(id, Status::Pass, detail)
}

fn skipped(id: &'static str, detail: impl Into<String>) -> Check {
    row(id, Status::Skipped, detail)
}

#[derive(Serialize)]
struct WireCheck {
    id: &'static str,
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

#[derive(Serialize)]
struct Wire {
    cli_version: &'static str,
    ok: bool,
    checks: Vec<WireCheck>,
}

fn wire(report: Report) -> Wire {
    Wire {
        cli_version: CLI_VERSION,
        ok: report
            .checks
            .iter()
            .all(|check| check.status != Status::Fail),
        checks: report
            .checks
            .into_iter()
            .map(|check| WireCheck {
                id: check.id,
                status: match check.status {
                    Status::Pass => "pass",
                    Status::Warn => "warn",
                    Status::Fail | Status::Unknown => "fail",
                    Status::Skipped => "skipped",
                },
                fix: check.fix_text(),
                detail: check.summary,
            })
            .collect(),
    }
}

pub async fn run(base_url: &str, args: DoctorArgs) -> ExitCode {
    let mut report = Report::new("worker doctor", CLI_VERSION);
    report.server = origin_of(base_url)
        .ok()
        .map(|origin| display_origin(&origin).to_string());
    report.checks = collect(base_url, &args).await;
    let code = exit::for_doctor(report.outcome());
    match output::emit_doctor(report, args.json(), wire) {
        Ok(()) => code,
        Err(error) => {
            output::eprintln_error(&error);
            ExitCode::JobFailed
        }
    }
}

async fn collect(base_url: &str, args: &DoctorArgs) -> Vec<Check> {
    let mut checks = vec![version_check()];
    let (network, skew) = network_checks(base_url).await;
    let reachable = network.status != Status::Fail;
    checks.push(network);
    checks.push(skew);
    let credential = stored_credential(base_url, args.outpost());
    checks.push(credential_check(base_url, &credential, reachable).await);
    checks.push(workdir_check(base_url, args.workdir()));
    checks.push(state_dir_check(base_url));
    checks.push(service_check(base_url, &credential, args.workdir()));
    checks.push(git_check());
    checks.push(sandbox_check(
        sandbox_support(base_url, args.workdir()).await,
    ));
    checks.push(container_check(Runtime::detect_async().await).await);
    checks
}

fn version_check() -> Check {
    let latest = update_cache_path()
        .ok()
        .map(|path| UpdateCache::load(&path))
        .and_then(|cache| cache.latest_version);
    let note = "The server publishes no minimum or recommended version yet.";
    match latest {
        Some(latest) if numeric_version(&latest) > numeric_version(CLI_VERSION) => row(
            "cli_version",
            Status::Warn,
            format!("CLI {CLI_VERSION}; {latest} is available."),
        )
        .fix(Fix::Step(
            "Run `cloudthinker update`, then restart the worker.".into(),
        )),
        _ => pass("cli_version", format!("CLI {CLI_VERSION}. {note}")),
    }
}

fn numeric_version(text: &str) -> (u64, u64, u64) {
    let core = text.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn env_note() -> String {
    let proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    let ca = ["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .into_iter()
        .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    format!(
        "proxy {}; custom CA {}",
        proxy.map_or("none".to_owned(), |name| format!("{name} is set")),
        ca.map_or("none".to_owned(), |name| format!("{name} is set"))
    )
}

async fn network_checks(base_url: &str) -> (Check, Check) {
    let skipped_skew = |why: &str| skipped("clock_skew", format!("Not measured: {why}."));
    let origin = match origin_of(base_url) {
        Ok(origin) => origin,
        Err(error) => {
            return (
                row("https", Status::Fail, error.to_string()).fix(Fix::Step(
                    "Pass a full URL such as https://app.cloudthinker.io with --url.".into(),
                )),
                skipped_skew("the server URL is invalid"),
            );
        }
    };
    let loopback = origin.starts_with("http://127.0.0.1")
        || origin.starts_with("http://localhost")
        || origin.starts_with("http://[::1]");
    if !origin.starts_with("https://") && !loopback {
        return (
            row("https", Status::Fail, "The server URL does not use HTTPS.")
                .fix(Fix::Step("Use an https:// URL with --url.".into())),
            skipped_skew("the server URL does not use HTTPS"),
        );
    }
    match probe_origin(base_url).await {
        Ok(probe) => {
            let reached = format!(
                "Reached {origin} in {} ms (HTTP {}; {}).",
                probe.elapsed.as_millis(),
                probe.status,
                env_note()
            );
            let network = if probe.status >= 500 {
                row("https", Status::Warn, reached).fix(Fix::Step(
                    "Wait a few minutes and run the check again; the server is failing.".into(),
                ))
            } else {
                pass("https", reached)
            };
            (network, skew_check(probe.skew))
        }
        Err(failure) => (
            probe_failure_check(failure, &origin),
            skipped_skew("the server is unreachable"),
        ),
    }
}

fn probe_failure_check(failure: ProbeFailure, origin: &str) -> Check {
    let (detail, fix) = match failure {
        ProbeFailure::Dns => (
            "The host name did not resolve.",
            "Check the host name in --url and your DNS or VPN.",
        ),
        ProbeFailure::Timeout => (
            "The server did not answer within 10 seconds.",
            "Check your firewall, or set HTTPS_PROXY if your network needs a proxy.",
        ),
        ProbeFailure::Tls => (
            "The TLS handshake failed.",
            "If a proxy re-signs HTTPS, set SSL_CERT_FILE to your company CA bundle.",
        ),
        ProbeFailure::Connect => (
            "The connection was refused or blocked.",
            "Allow outbound HTTPS to the server, or set HTTPS_PROXY.",
        ),
        ProbeFailure::Other => (
            "The request failed.",
            "Check the network and the --url value.",
        ),
    };
    row("https", Status::Fail, format!("{detail} ({origin})")).fix(Fix::Step(fix.into()))
}

fn skew_check(skew: Option<chrono::Duration>) -> Check {
    let Some(skew) = skew else {
        return skipped("clock_skew", "The server sent no Date header.");
    };
    let seconds = skew.num_seconds();
    let direction = if seconds >= 0 { "behind" } else { "ahead of" };
    let detail = format!(
        "This machine's clock is {} s {direction} the server.",
        seconds.abs()
    );
    let fix = "Turn on network time sync, for example `sudo timedatectl set-ntp true`.";
    if seconds.abs() > SKEW_FAIL_SECONDS {
        row("clock_skew", Status::Fail, detail).fix(Fix::Step(fix.into()))
    } else if seconds.abs() > SKEW_WARN_SECONDS {
        row("clock_skew", Status::Warn, detail).fix(Fix::Step(fix.into()))
    } else {
        pass("clock_skew", detail)
    }
}

enum StoredCredential {
    Found { target_id: Uuid, token: String },
    Missing(String),
    Broken { problem: String, step: String },
}

fn stored_credential(base_url: &str, selector: Option<&str>) -> StoredCredential {
    if let Some(token) = std::env::var(WORKER_TOKEN_ENV)
        .ok()
        .filter(|token| !token.trim().is_empty())
        && let Some(target_id) = selector.and_then(|value| Uuid::parse_str(value).ok())
    {
        return StoredCredential::Found { target_id, token };
    }
    let Ok(root) = WorkerStore::default_state_root(base_url) else {
        return StoredCredential::Missing("The worker state directory is unavailable.".into());
    };
    if !root.is_dir() {
        return StoredCredential::Missing(
            "No self-hosted sandbox is set up on this machine for this server.".into(),
        );
    }
    match WorkerStore::inspect(base_url, selector) {
        Ok(selected) => StoredCredential::Found {
            target_id: selected.credential.target_id,
            token: selected.credential.token,
        },
        Err(
            StoreFailure::Problem { problem, step } | StoreFailure::Unmatched { problem, step },
        ) => StoredCredential::Broken { problem, step },
        Err(StoreFailure::Refused(error)) => StoredCredential::Missing(error.to_string()),
    }
}

async fn credential_check(base_url: &str, credential: &StoredCredential, reachable: bool) -> Check {
    let token = match credential {
        StoredCredential::Found { token, .. } => token,
        StoredCredential::Missing(detail) => {
            return row("credential", Status::Fail, detail.clone()).fix(Fix::Step(
                "Run `cloudthinker worker start --register <reference> --workdir <folder>` with a command from Settings > Sandboxes, run `cloudthinker worker outpost create <name>` to create one, or pass --outpost to pick one."
                    .into(),
            ));
        }
        StoredCredential::Broken { problem, step } => {
            return row("credential", Status::Fail, format!("{problem}.")).fix(Fix::Step(format!(
                "{step} Then run `{}` again.",
                cloudthinker_client::server_command("worker doctor", base_url)
            )));
        }
    };
    if !reachable {
        return skipped("credential", "Not checked: the server is unreachable.");
    }
    let client = match WorkerClient::new(base_url, token, CLI_VERSION) {
        Ok(client) => client,
        Err(error) => return row("credential", Status::Fail, error.to_string()),
    };
    match client.credential_status().await {
        Ok(status) => {
            let expires_at = status.expires_at;
            let days = (expires_at - chrono::Utc::now()).num_days();
            let detail = format!(
                "The server accepts the credential. It expires {}.",
                expires_at.format("%Y-%m-%d")
            );
            if days < EXPIRY_WARN_DAYS {
                row("credential", Status::Warn, detail).fix(Fix::Step(
                    "Start the worker to renew it, or get a new command in Settings > Sandboxes (or ask a workspace admin for one).".into()))
            } else {
                pass("credential", detail)
            }
        }
        Err(CtError::Auth(reason)) => row(
            "credential",
            Status::Fail,
            format!("The server rejected the credential: {reason}"),
        )
        .fix(Fix::Step(
            cloudthinker_client::worker_api::REGISTRATION_REENROLL_STEP.into(),
        )),
        Err(CtError::WorkerAddress(reason)) => row(
            "credential",
            Status::Fail,
            format!("The server refused this machine's address: {reason}"),
        )
        .fix(Fix::Step(
            "For your own self-hosted sandbox, add this machine's address to its IP allowlist under Settings > Sandboxes; for a shared one, ask a workspace admin. Then run the check again.".into())),
        Err(error) => match outposts_disabled_message(&error) {
            Some(message) => row("credential", Status::Fail, message.to_owned())
                .fix(Fix::Step("Run the check again after they are turned on.".into())),
            None => row("credential", Status::Fail, error.to_string()).fix(Fix::Step(
                "Run the check again in a minute. If it still fails, check this machine's network."
                    .into(),
            )),
        },
    }
}

fn workdir_check(base_url: &str, workdir: &Path) -> Check {
    use crate::worker::config::{SavedIdentity, WorkdirIdentity};
    use rustix::fs::{Access, access};
    let path = match workdir.canonicalize() {
        Ok(path) if path.is_dir() => path,
        _ => {
            return row(
                "workdir",
                Status::Fail,
                format!("{} is not an existing directory.", workdir.display()),
            )
            .fix(Fix::Step("Pass an existing folder with --workdir.".into()));
        }
    };
    if access(&path, Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK).is_err() {
        return row(
            "workdir",
            Status::Fail,
            "This user cannot read, write, and enter the folder.",
        )
        .fix(Fix::Step(
            "Run `chmod u+rwx` on the folder, or serve a folder you own.".into(),
        ));
    }
    let Ok(state_root) = WorkerStore::default_state_root(base_url) else {
        return pass("workdir", "The folder is readable and writable.");
    };
    match WorkdirIdentity::saved(&path, &state_root) {
        Ok(SavedIdentity::Matches) => pass(
            "workdir",
            "The folder is readable and writable, and matches its saved identity.",
        ),
        Ok(SavedIdentity::Absent) => pass(
            "workdir",
            "The folder is readable and writable. The worker saves its identity at first start.",
        ),
        Ok(SavedIdentity::Replaced) => row(
            "workdir",
            Status::Fail,
            "The folder was replaced since a worker last served it.",
        )
        .fix(Fix::Step(
            "Run `cloudthinker worker start` once with --reset-folder to serve the new folder."
                .into(),
        )),
        Err(error) => row("workdir", Status::Fail, error.to_string()),
    }
}

fn state_dir_check(base_url: &str) -> Check {
    let Ok(root) = WorkerStore::default_state_root(base_url) else {
        return skipped("state_dir", "The worker state directory is unavailable.");
    };
    if !root.is_dir() {
        return skipped(
            "state_dir",
            "No worker state yet; the worker creates it with safe modes.",
        );
    }
    let mut loose = Vec::new();
    if std::fs::metadata(&root).is_ok_and(|metadata| {
        std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o077 != 0
    }) {
        loose.push("the state directory itself".to_owned());
    }
    let mut seen = 0;
    scan_state(&root, &root, &mut loose, &mut seen);
    if loose.is_empty() {
        return pass(
            "state_dir",
            "State directories are 0700 and files are 0600.",
        );
    }
    row(
        "state_dir",
        Status::Fail,
        format!(
            "{} state entries let other users in, for example {}.",
            loose.len(),
            loose[0]
        ),
    )
    .fix(Fix::Step(format!(
        "Run `chmod -R go-rwx {}`.",
        output::shell_word(&root.display().to_string())
    )))
}

fn scan_state(root: &Path, dir: &Path, loose: &mut Vec<String>, seen: &mut usize) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let checkouts = dir.file_name() == Some(std::ffi::OsStr::new(WORKTREES_DIR));
    for entry in entries.flatten() {
        *seen += 1;
        if *seen > STATE_SCAN_LIMIT {
            return;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || (checkouts && metadata.is_dir()) {
            continue;
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            loose.push(
                path.strip_prefix(root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
            );
        }
        if metadata.is_dir() {
            scan_state(root, &path, loose, seen);
        }
    }
}

fn service_check(base_url: &str, credential: &StoredCredential, workdir: &Path) -> Check {
    let StoredCredential::Found { target_id, .. } = credential else {
        return skipped("service", "Not checked: no outpost credential.");
    };
    let health = match worker_service::health(base_url, *target_id, workdir) {
        Ok(health) => health,
        Err(error) => {
            return skipped("service", format!("Not checked: {error}."));
        }
    };
    match health.state {
        "absent" => skipped(
            "service",
            "No service is installed. The worker stops when its terminal closes.",
        )
        .fix(Fix::Step(
            "Run `cloudthinker worker service install` to keep it running.".into(),
        )),
        "active" => match health.linger {
            Some(false) => row(
                "service",
                Status::Warn,
                format!(
                    "The {} service is active, but it stops at logout and reboot.",
                    health.manager
                ),
            )
            .fix(Fix::Step("Run `sudo loginctl enable-linger $USER`.".into())),
            _ => pass(
                "service",
                format!("The {} service is active.", health.manager),
            ),
        },
        state => row(
            "service",
            Status::Warn,
            format!("The {} service is {state}.", health.manager),
        )
        .fix(Fix::Step(
            "Run `cloudthinker worker service start`, then `worker service status`.".into(),
        )),
    }
}

fn git_check() -> Check {
    let fix = "Install git 2.38 or newer. Worktree mode needs it.";
    let Ok(output) = Command::new("git").arg("--version").output() else {
        return row("git", Status::Warn, "git is not installed.").fix(Fix::Step(fix.into()));
    };
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let version = text
        .split_whitespace()
        .nth(2)
        .map(|version| {
            let mut parts = version
                .split('.')
                .map(|part| part.parse::<u32>().unwrap_or(0));
            (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
        })
        .unwrap_or((0, 0));
    if version >= MIN_GIT {
        pass("git", text)
    } else {
        row("git", Status::Warn, format!("{text} is too old.")).fix(Fix::Step(fix.into()))
    }
}

async fn sandbox_support(base_url: &str, workdir: &Path) -> Support {
    match (
        WorkerStore::default_state_root(base_url),
        workdir.canonicalize(),
    ) {
        (Ok(state_root), Ok(served)) => SandboxContext::detect(&state_root, &served).await.support,
        _ => sandbox::probe().await,
    }
}

fn sandbox_check(support: Support) -> Check {
    match support {
        Support::Ready => pass(
            "sandbox",
            "Sandbox (Loupe): Landlock and the UNIX socket filter are enforced, so Loupe can run merge-request code here.",
        ),
        Support::Unavailable(reason) => row(
            "sandbox",
            Status::Warn,
            format!(
                "Sandbox (Loupe): unavailable, {}.",
                reason.trim_end_matches('.')
            ),
        )
        .fix(Fix::Step(
            "Serve a project folder, not your home folder, from Linux 6.2 or newer with Landlock enabled (`landlock` in /sys/kernel/security/lsm). macOS and Windows cannot run Loupe.".into())),
    }
}

async fn container_check(detection: Detection) -> Check {
    let runtime = match detection {
        Detection::Ready(runtime) => runtime,
        Detection::Unavailable(reason) => {
            return row(
                "container",
                Status::Warn,
                format!("Container isolation: unavailable, {reason}."),
            )
            .fix(Fix::Step(
                "Install Docker and start it, then restart the worker. Only Workers set to container isolation need it.".into()));
        }
    };
    let mut missing = Vec::new();
    for image in [
        container::default_proxy_image(),
        container::default_sandbox_image(),
    ] {
        let present = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::process::Command::new(&runtime.program)
                .args(container::image_present_argv(&image))
                .env_clear()
                .envs(container::client_env())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|status| status.success());
        if !present {
            missing.push(image);
        }
    }
    let version = if runtime.version.is_empty() {
        container::RUNTIME.to_owned()
    } else {
        runtime.version.clone()
    };
    if missing.is_empty() {
        return pass(
            "container",
            format!("Container isolation: {version}, daemon reachable, images present."),
        );
    }
    let pulls = missing
        .iter()
        .map(|image| format!("`{} pull {image}`", container::RUNTIME))
        .collect::<Vec<_>>()
        .join(", ");
    row(
        "container",
        Status::Warn,
        format!(
            "Container isolation: {version}, daemon reachable; the first contained run downloads {}.",
            missing.join(", ")
        ),
    )
    .fix(Fix::Step(format!("To download them now, run {pulls}.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_scan_skips_worktree_checkouts_but_not_their_records() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let worktrees = root.join("outpost").join(WORKTREES_DIR);
        let checkout = worktrees.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        for dir in [root.join("outpost"), worktrees.clone()] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::set_permissions(&checkout, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(checkout.join("readme.md"), "base").unwrap();
        std::fs::set_permissions(
            checkout.join("readme.md"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let record = worktrees.join("record.json");
        std::fs::write(&record, "{}").unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (mut loose, mut seen) = (Vec::new(), 0);
        scan_state(root, root, &mut loose, &mut seen);
        assert_eq!(loose, vec!["outpost/worktrees/record.json".to_owned()]);
    }
}
