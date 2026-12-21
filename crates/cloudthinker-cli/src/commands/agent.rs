use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::commands::{WORKSPACE_ENV_VAR, build_client, env_token_is_set};
use crate::engine::exit::{self, ExitCode};
use crate::engine::{login_guide, output};
use cloudthinker_client::URL_ENV_VAR;
use cloudthinker_client::{
    CliIdentity, CtError, agent_bin_root, any_agent_installed, host_target_triple, install_agent,
    installed_agent_binary, release_base,
};

pub(crate) const AGENT_VERSION: &str = match option_env!("CLOUDTHINKER_HOTBUILD_AGENT_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

const AGENT_BIN_ENV_VAR: &str = "CLOUDTHINKER_AGENT_BIN";

const BIN_ENV_VAR: &str = "CLOUDTHINKER_BIN";

const GC_MARKERS_ENV_VAR: &str = "BUN_JSC_numberOfGCMarkers";
const MAX_LOCAL_REVIEW_STDOUT_BYTES: usize = crate::engine::local_review::MAX_ANSWER_BYTES;
const MAX_LOCAL_REVIEW_STDERR_BYTES: usize = 64 * 1024;
const AGENT_HELP: &str = include_str!("../agent_help.txt");

pub async fn run(base_url: &str, workspace: Option<&str>, args: Vec<OsString>) -> ExitCode {
    run_with_env(base_url, workspace, args, Vec::new()).await
}

pub async fn run_with_env(
    base_url: &str,
    workspace: Option<&str>,
    args: Vec<OsString>,
    extra_env: Vec<(&'static str, String)>,
) -> ExitCode {
    let mut timing = crate::engine::timing::PhaseTimer::from_env();
    timing.mark("wrapper.dispatch");
    if asks_for_help(&args) {
        return match output::print_text(AGENT_HELP) {
            Ok(()) => ExitCode::Ok,
            Err(error) => exit::report(&CtError::Transport(error)),
        };
    }
    let pending_check = crate::commands::update::offer_on_start(base_url).await;
    timing.mark("wrapper.update_check");
    let identity = resolve_identity(base_url, workspace).await;
    pending_check.settle().await;
    crate::commands::update::report_cached_withdrawal();
    let workspace_id = match identity {
        Ok(identity) => Some(identity.workspace_id.to_string()),
        Err(code) => return code,
    };
    timing.mark("wrapper.identity");
    let binary = match resolve_binary().await {
        Ok(binary) => binary,
        Err(err) => return exit::report(&err),
    };
    timing.mark("wrapper.install_check");
    #[cfg(unix)]
    if extra_env.is_empty() && outlives_ssh(&args) {
        let mut env = vec![(URL_ENV_VAR, base_url.to_string())];
        env.extend(workspace.map(|workspace| (WORKSPACE_ENV_VAR, workspace.to_string())));
        return crate::engine::remote::client::run_here(env).await;
    }
    exec_agent(&binary, args, base_url, workspace_id, extra_env)
}

#[cfg(unix)]
fn outlives_ssh(args: &[OsString]) -> bool {
    let set = |key: &str| std::env::var_os(key).is_some_and(|value| !value.is_empty());
    args.is_empty()
        && std::env::var_os(crate::engine::remote::paths::REMOTE_ENV).is_none()
        && (set("SSH_CONNECTION") || set("SSH_TTY"))
        && !set("TMUX")
        && !set("STY")
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
}

fn asks_for_help(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

async fn resolve_identity(
    base_url: &str,
    workspace: Option<&str>,
) -> Result<CliIdentity, ExitCode> {
    let client = build_client(base_url, workspace).map_err(|error| exit::report(&error))?;
    let error = match client.whoami().await {
        Ok(identity) => return Ok(identity),
        Err(error) => error,
    };
    let provenance = client
        .credential_provenance()
        .map_err(|error| exit::report(&error))?;
    let plan = login_guide::plan(&error, provenance, std::io::stdin().is_terminal());
    if let Some((line, next)) =
        login_guide::explain(&error, plan, &cloudthinker_client::login_command(base_url))
    {
        output::eprintln_error(&line);
        output::progress(&next);
    }
    match plan {
        login_guide::Plan::Report => Err(exit::report(&error)),
        login_guide::Plan::Tell(_) => Err(ExitCode::Auth),
        login_guide::Plan::LogIn => {
            match crate::commands::login::run(
                base_url,
                crate::commands::login::LoginOptions::default(),
            )
            .await
            {
                ExitCode::Ok => {}
                code => return Err(code),
            }
            whoami(base_url, workspace)
                .await
                .map_err(|error| exit::report(&error))
        }
    }
}

pub(super) struct LocalReviewAgent {
    binary: PathBuf,
    workspace_id: uuid::Uuid,
}

pub(super) async fn prepare_local_review(
    base_url: &str,
    workspace: Option<&str>,
) -> Result<LocalReviewAgent, ExitCode> {
    let identity = resolve_identity(base_url, workspace).await?;
    let binary = resolve_binary()
        .await
        .map_err(|error| exit::report(&error))?;
    Ok(LocalReviewAgent {
        binary,
        workspace_id: identity.workspace_id,
    })
}

#[cfg(unix)]
struct ProcessGroupGuard(Option<rustix::process::Pid>);

#[cfg(unix)]
impl ProcessGroupGuard {
    fn from_child(child: &tokio::process::Child) -> Self {
        let pid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw);
        Self(pid)
    }

    fn kill(&self) {
        if let Some(pid) = self.0 {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(not(unix))]
struct ProcessGroupGuard;

#[cfg(not(unix))]
impl ProcessGroupGuard {
    fn from_child(_child: &tokio::process::Child) -> Self {
        Self
    }

    fn kill(&self) {}

    fn disarm(&mut self) {}
}

async fn read_bounded<R>(mut reader: R, limit: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut kept = Vec::new();
    let mut limited = (&mut reader).take((limit as u64).saturating_add(1));
    limited.read_to_end(&mut kept).await?;
    let truncated = kept.len() > limit;
    if truncated {
        kept.truncate(limit);
        let mut sink = tokio::io::sink();
        let _ = tokio::io::copy(&mut reader, &mut sink).await;
    }
    Ok((kept, truncated))
}

pub(super) async fn run_local_review(
    agent: &LocalReviewAgent,
    base_url: &str,
    repository: &Path,
    prompt: &str,
    timeout: std::time::Duration,
) -> Result<String, ExitCode> {
    if timeout.is_zero() {
        output::eprintln_error(
            "timed out waiting for the local CloudThinker Agent; rerun the review with a longer --timeout",
        );
        return Err(ExitCode::Timeout);
    }
    let binary = &agent.binary;
    let session_dir = tempfile::tempdir().map_err(|error| {
        output::eprintln_error(&format!(
            "could not create a temporary local agent session: {error}"
        ));
        ExitCode::JobFailed
    })?;
    let mut command = tokio::process::Command::new(binary);
    command
        .current_dir(repository)
        .args([
            "--cloudthinker-local-review",
            "--models",
            "cloudthinker/*",
            "--tools",
            "read,grep,find,ls",
            "--no-extensions",
            "--no-skills",
            "--no-context-files",
            "--session-dir",
        ])
        .arg(session_dir.path())
        .arg("--print")
        .env(URL_ENV_VAR, base_url)
        .env_remove(WORKSPACE_ENV_VAR)
        .env_remove(BIN_ENV_VAR)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if std::env::var_os(GC_MARKERS_ENV_VAR).is_none() {
        command.env(GC_MARKERS_ENV_VAR, "1");
    }
    if !env_token_is_set() {
        command.env(WORKSPACE_ENV_VAR, agent.workspace_id.to_string());
    }
    if let Some(own_binary) = own_binary() {
        command.env(BIN_ENV_VAR, own_binary);
    }
    let mut child = command.spawn().map_err(|error| {
        output::eprintln_error(&format!(
            "could not run local CloudThinker Agent {}: {error}",
            binary.display()
        ));
        ExitCode::JobFailed
    })?;
    let mut group = ProcessGroupGuard::from_child(&child);
    let mut stdin = child.stdin.take().ok_or_else(|| {
        output::eprintln_error("could not send the review to the local CloudThinker Agent");
        ExitCode::JobFailed
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        output::eprintln_error("could not read stdout from the local CloudThinker Agent");
        ExitCode::JobFailed
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        output::eprintln_error("could not read stderr from the local CloudThinker Agent");
        ExitCode::JobFailed
    })?;
    let feed = async move {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
        drop(stdin);
    };
    let result = tokio::time::timeout(timeout, async {
        tokio::join!(
            feed,
            read_bounded(stdout, MAX_LOCAL_REVIEW_STDOUT_BYTES),
            read_bounded(stderr, MAX_LOCAL_REVIEW_STDERR_BYTES),
            child.wait(),
        )
    })
    .await;
    let (stdout_bytes, stdout_truncated) = match result {
        Ok(((), stdout_res, stderr_res, status_res)) => {
            group.disarm();
            let status = status_res.map_err(|error| {
                output::eprintln_error(&format!(
                    "could not wait for local CloudThinker Agent: {error}"
                ));
                ExitCode::JobFailed
            })?;
            let (stderr_bytes, stderr_truncated) = stderr_res.map_err(|error| {
                output::eprintln_error(&format!(
                    "could not read stderr from local CloudThinker Agent: {error}"
                ));
                ExitCode::JobFailed
            })?;
            if !status.success() {
                let detail = String::from_utf8_lossy(&stderr_bytes);
                let suffix = if stderr_truncated { " (truncated)" } else { "" };
                output::eprintln_error(&format!(
                    "local CloudThinker Agent failed: {}{suffix}",
                    detail.trim()
                ));
                return Err(ExitCode::JobFailed);
            }
            stdout_res.map_err(|error| {
                output::eprintln_error(&format!(
                    "could not read stdout from local CloudThinker Agent: {error}"
                ));
                ExitCode::JobFailed
            })?
        }
        Err(_) => {
            group.kill();
            crate::engine::platform::kill_process_tree(child.id()).await;
            let _ = child.kill().await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
            group.disarm();
            output::eprintln_error(
                "timed out waiting for the local CloudThinker Agent; rerun the review to try again",
            );
            return Err(ExitCode::Timeout);
        }
    };
    if stdout_truncated {
        output::eprintln_error("CloudThinker review response exceeds the 64 KiB limit");
        return Err(ExitCode::JobFailed);
    }
    String::from_utf8(stdout_bytes).map_err(|error| {
        output::eprintln_error(&format!(
            "local CloudThinker Agent returned non-UTF-8 output: {error}"
        ));
        ExitCode::JobFailed
    })
}

async fn whoami(base_url: &str, workspace: Option<&str>) -> Result<CliIdentity, CtError> {
    build_client(base_url, workspace)?.whoami().await
}

async fn resolve_binary() -> cloudthinker_client::CtResult<PathBuf> {
    if let Some(path) = std::env::var_os(AGENT_BIN_ENV_VAR) {
        output::warn(&format!(
            "agent: environment variable {AGENT_BIN_ENV_VAR} is set, so the local agent runs from that path instead of the installed release"
        ));
        return Ok(PathBuf::from(path));
    }
    let bin_root = agent_bin_root()?;
    if let Some(binary) = installed_agent_binary(&bin_root, AGENT_VERSION) {
        return Ok(binary);
    }
    let triple = host_target_triple()?;
    let step = output::step(&format!("Setting up cloudthinker {AGENT_VERSION}"));
    let installed = install_agent(&release_base()?, AGENT_VERSION, triple, &bin_root).await?;
    drop(step);
    for failure in &installed.prune_failures {
        output::warn(&format!("agent: {failure}"));
    }
    Ok(installed.binary)
}

pub async fn prefetch_bundle(version: &str) -> cloudthinker_client::CtResult<()> {
    if std::env::var_os(AGENT_BIN_ENV_VAR).is_some() {
        return Ok(());
    }
    let bin_root = agent_bin_root()?;
    if installed_agent_binary(&bin_root, version).is_some() {
        return Ok(());
    }
    install_agent(&release_base()?, version, host_target_triple()?, &bin_root)
        .await
        .map(|_| ())
}

pub(crate) fn ready() -> bool {
    std::env::var_os(AGENT_BIN_ENV_VAR).is_some()
        || agent_bin_root()
            .ok()
            .and_then(|root| installed_agent_binary(&root, AGENT_VERSION))
            .is_some()
}

pub fn bundle_in_use() -> bool {
    std::env::var_os(AGENT_BIN_ENV_VAR).is_none()
        && agent_bin_root().is_ok_and(|bin_root| any_agent_installed(&bin_root))
}

fn own_binary() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

fn agent_command(
    binary: &Path,
    args: Vec<OsString>,
    base_url: &str,
    workspace_id: Option<String>,
    extra_env: Vec<(&'static str, String)>,
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .args(args)
        .env(URL_ENV_VAR, base_url)
        .env_remove("CLOUDTHINKER_TOKEN");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    if std::env::var_os(GC_MARKERS_ENV_VAR).is_none() {
        command.env(GC_MARKERS_ENV_VAR, "1");
    }
    match own_binary() {
        Some(own_binary) => command.env(BIN_ENV_VAR, own_binary),
        None => command.env_remove(BIN_ENV_VAR),
    };
    match workspace_id {
        Some(workspace_id) => command.env(WORKSPACE_ENV_VAR, workspace_id),
        None => command.env_remove(WORKSPACE_ENV_VAR),
    };
    command
}

#[cfg(unix)]
fn exec_agent(
    binary: &Path,
    args: Vec<OsString>,
    base_url: &str,
    workspace_id: Option<String>,
    extra_env: Vec<(&'static str, String)>,
) -> ExitCode {
    use std::os::unix::process::CommandExt;

    let mut command = agent_command(binary, args, base_url, workspace_id, extra_env);
    crate::engine::crash::stop_tracking();
    let error = command.exec();
    output::eprintln_error(&format!("could not run {}: {error}", binary.display()));
    ExitCode::JobFailed
}

#[cfg(windows)]
fn exec_agent(
    binary: &Path,
    args: Vec<OsString>,
    base_url: &str,
    workspace_id: Option<String>,
    extra_env: Vec<(&'static str, String)>,
) -> ExitCode {
    let mut command = agent_command(binary, args, base_url, workspace_id, extra_env);
    let absorb_ctrl_c = tokio::signal::windows::ctrl_c();
    crate::engine::crash::stop_tracking();
    let status = command.spawn().and_then(|mut child| child.wait());
    drop(absorb_ctrl_c);
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            output::eprintln_error(&format!("could not run {}: {error}", binary.display()));
            ExitCode::JobFailed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_help_request_skips_the_login() {
        assert!(asks_for_help(&["--help".into()]));
        assert!(asks_for_help(&["--tui-mode".into(), "-h".into()]));
        assert!(!asks_for_help(&["--tui-mode".into(), "fullscreen".into()]));
        assert!(!asks_for_help(&[]));
        assert!(!asks_for_help(&["-p".into(), "--".into(), "--help".into()]));
    }

    #[tokio::test]
    async fn read_bounded_caps_output_and_drains_reader() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, reader) = tokio::io::duplex(256);
        let payload = vec![b'x'; 2048];
        let writer_task = tokio::spawn(async move {
            writer.write_all(&payload).await.expect("write all");
            writer.shutdown().await.expect("shutdown");
        });
        let (kept, truncated) = read_bounded(reader, 128).await.expect("bounded read");
        writer_task.await.expect("writer finished");
        assert!(truncated);
        assert_eq!(kept.len(), 128);

        let (mut writer, reader) = tokio::io::duplex(256);
        writer.write_all(&[b'a'; 128]).await.expect("exact write");
        writer.shutdown().await.expect("shutdown");
        drop(writer);
        let (kept, truncated) = read_bounded(reader, 128).await.expect("exact read");
        assert!(!truncated);
        assert_eq!(kept.len(), 128);
    }

    #[tokio::test]
    async fn run_local_review_with_zero_timeout_returns_timeout_without_spawning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = LocalReviewAgent {
            binary: dir.path().join("does-not-exist"),
            workspace_id: uuid::Uuid::new_v4(),
        };
        let result = run_local_review(
            &agent,
            "https://app.cloudthinker.io",
            dir.path(),
            "prompt",
            std::time::Duration::ZERO,
        )
        .await;
        assert_eq!(result, Err(ExitCode::Timeout));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_local_review_sets_gc_markers_and_rejects_oversized_stdout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker_script = dir.path().join("marker-agent");
        std::fs::write(
            &marker_script,
            "#!/bin/sh\ncat >/dev/null\nprintf '%s' \"$BUN_JSC_numberOfGCMarkers\"\n",
        )
        .expect("write marker script");
        std::fs::set_permissions(&marker_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let agent = LocalReviewAgent {
            binary: marker_script,
            workspace_id: uuid::Uuid::new_v4(),
        };
        let output = run_local_review(
            &agent,
            "https://app.cloudthinker.io",
            dir.path(),
            "prompt",
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("agent output");
        let expected = std::env::var(GC_MARKERS_ENV_VAR).unwrap_or_else(|_| "1".to_string());
        assert_eq!(output, expected);

        let huge_script = dir.path().join("huge-agent");
        let oversize = MAX_LOCAL_REVIEW_STDOUT_BYTES + 2048;
        std::fs::write(
            &huge_script,
            format!("#!/bin/sh\ncat >/dev/null\nhead -c {oversize} /dev/zero | tr '\\0' 'a'\n"),
        )
        .expect("write huge script");
        std::fs::set_permissions(&huge_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let huge_agent = LocalReviewAgent {
            binary: huge_script,
            workspace_id: uuid::Uuid::new_v4(),
        };
        let result = run_local_review(
            &huge_agent,
            "https://app.cloudthinker.io",
            dir.path(),
            "prompt",
            std::time::Duration::from_secs(5),
        )
        .await;
        assert_eq!(result, Err(ExitCode::JobFailed));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_local_review_timeout_kills_process_group_descendants() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("grandchild.pid");
        let script = dir.path().join("slow-agent");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                pid_file.display()
            ),
        )
        .expect("write slow script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let agent = LocalReviewAgent {
            binary: script,
            workspace_id: uuid::Uuid::new_v4(),
        };
        let result = run_local_review(
            &agent,
            "https://app.cloudthinker.io",
            dir.path(),
            "prompt",
            std::time::Duration::from_millis(if cfg!(target_os = "macos") { 2000 } else { 300 }),
        )
        .await;
        assert_eq!(result, Err(ExitCode::Timeout));
        let raw_pid = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse::<i32>()
            .expect("valid pid");
        let grandchild = rustix::process::Pid::from_raw(raw_pid).expect("pid");
        let mut dead = false;
        for _ in 0..20 {
            if rustix::process::test_kill_process(grandchild).is_err() {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(dead, "grandchild process {raw_pid} should be terminated");
    }
}
