use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use cloudthinker_client::{CtClient, CtError, cyber_discovery_redact, wait_for_run_stop};
use tokio::io::{AsyncRead, AsyncReadExt};
use uuid::Uuid;

use super::Fail;
use crate::engine::{output, platform};

const PROCESS_OUTPUT_LIMIT: usize = 16 * 1024;
#[cfg(unix)]
const TERM_GRACE_PERIOD: Duration = Duration::from_millis(250);
const WAIT_AFTER_KILL: Duration = Duration::from_secs(2);

pub(super) struct RuntimeOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

#[cfg(unix)]
struct ProcessGroupGuard(Option<rustix::process::Pid>);

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
}

pub(super) async fn invoke(
    runtime: &Path,
    args: &[OsString],
    environment: &BTreeMap<OsString, OsString>,
    timeout: Duration,
    run_guard: Option<(&CtClient, Uuid)>,
) -> Result<RuntimeOutput, Fail> {
    let mut full_args = vec![OsString::from("-I"), runtime.as_os_str().to_os_string()];
    full_args.extend(args.iter().cloned());
    invoke_python(
        &full_args,
        environment,
        timeout,
        run_guard,
        "could not start embedded discovery runtime",
    )
    .await
}

pub(super) async fn invoke_python(
    args: &[OsString],
    environment: &BTreeMap<OsString, OsString>,
    timeout: Duration,
    run_guard: Option<(&CtClient, Uuid)>,
    spawn_failure: &str,
) -> Result<RuntimeOutput, Fail> {
    let mut command = tokio::process::Command::from(platform::python_command());
    command
        .args(args)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|_| Fail::Job(spawn_failure.to_string()))?;
    #[cfg(unix)]
    let mut group_guard = ProcessGroupGuard(runtime_pid(child.id()));
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(Fail::Job(
            "embedded discovery output pipes were unavailable".into(),
        ));
    };
    let auth_values: Vec<String> = environment
        .iter()
        .filter(|(name, _)| {
            name.to_string_lossy()
                .starts_with("CT_CYBER_DISCOVERY_AUTH_")
        })
        .map(|(_, value)| value.to_string_lossy().into_owned())
        .collect();
    let io_failure = |error: std::io::Error| Fail::Job(error.to_string());
    let stopped = async {
        match run_guard {
            Some((client, run_id)) => wait_for_run_stop(client, run_id).await,
            None => std::future::pending().await,
        }
    };
    let finished = tokio::time::timeout(timeout, async {
        tokio::select! {
            output = async {
                let (stdout, stderr) = tokio::try_join!(
                    read_bounded(stdout, PROCESS_OUTPUT_LIMIT),
                    stream_stderr(stderr, PROCESS_OUTPUT_LIMIT, auth_values),
                )
                .map_err(io_failure)?;
                let status = child.wait().await.map_err(io_failure)?;
                Ok::<_, Fail>(RuntimeOutput { status, stdout, stderr })
            } => output,
            error = stopped => Err(Fail::Client(error)),
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(Fail::Client(CtError::Timeout(
            "local Cyber discovery exceeded its deadline".into(),
        )))
    });
    if finished.is_err() {
        stop_runtime_process(&mut child).await;
    }
    #[cfg(unix)]
    {
        group_guard.0 = None;
    }
    finished
}

pub(super) async fn stop_runtime_process(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    {
        if let Some(pgid) = runtime_pid(child.id()) {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::TERM);
            let deadline = tokio::time::Instant::now() + TERM_GRACE_PERIOD;
            while tokio::time::Instant::now() < deadline {
                if matches!(
                    rustix::process::waitid(
                        rustix::process::WaitId::Pid(pgid),
                        rustix::process::WaitIdOptions::EXITED
                            | rustix::process::WaitIdOptions::NOHANG
                            | rustix::process::WaitIdOptions::NOWAIT,
                    ),
                    Ok(Some(_))
                ) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    {
        platform::kill_process_tree(child.id()).await;
        let _ = child.start_kill();
    }
    if !matches!(
        tokio::time::timeout(WAIT_AFTER_KILL, child.wait()).await,
        Ok(Ok(_))
    ) {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(WAIT_AFTER_KILL, child.wait()).await;
    }
}

#[cfg(unix)]
fn runtime_pid(process_id: Option<u32>) -> Option<rustix::process::Pid> {
    process_id
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
}

fn keep_tail(tail: &mut Vec<u8>, limit: usize) {
    if tail.len() > limit {
        tail.drain(..tail.len() - limit);
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut tail = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(tail);
        }
        tail.extend_from_slice(&buffer[..count]);
        keep_tail(&mut tail, limit);
    }
}

pub(super) async fn stream_stderr<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    auth_values: Vec<String>,
) -> std::io::Result<Vec<u8>> {
    let mut tail = Vec::new();
    let mut line = Vec::new();
    let mut buffer = [0u8; 4096];
    let mut overflow = false;
    let emit = |line: &[u8], overflow: bool, tail: &mut Vec<u8>| {
        let text = if overflow {
            "[discovery progress line exceeded limit]".to_string()
        } else {
            String::from_utf8_lossy(&cyber_discovery_redact(line, &auth_values)).into_owned()
        };
        let safe = output::terminal_text(&text);
        eprintln!("{safe}");
        tail.extend_from_slice(safe.as_bytes());
        tail.push(b'\n');
        keep_tail(tail, limit);
    };
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            if !line.is_empty() {
                emit(&line, overflow, &mut tail);
            }
            return Ok(tail);
        }
        for byte in &buffer[..count] {
            if *byte == b'\n' {
                emit(&line, overflow, &mut tail);
                line.clear();
                overflow = false;
            } else if line.len() < limit && !overflow {
                line.push(*byte);
            } else {
                line.clear();
                overflow = true;
            }
        }
    }
}
