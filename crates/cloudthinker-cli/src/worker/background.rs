use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt};
use chrono::{DateTime, Utc};
use cloudthinker_client::auth::worker_store::{private_directory, write_private};
use cloudthinker_client::worker_types as api;
use rustix::fs::FlockOperation;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, getpgid, getpgrp, getpid, kill_process, kill_process_group};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::config::WorkdirIdentity;
use super::container;
use super::files::relative;
use super::sandbox::SandboxPlan;
use super::shell::sanitized_environment;

pub(crate) const STREAM_CAP_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const PAGE_ENCODED_BYTES: usize = 1024 * 1024;
pub(crate) const STATE_BUDGET_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const RETENTION: Duration = Duration::from_secs(86_400);
pub(crate) const EXIT_CODE_UNKNOWN_TERMINAL: i32 = -1;
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(30);
pub(crate) const COMMAND_FILE: &str = "cmd.sh";
pub(crate) const LOCK_FILE: &str = "task.lock";
pub(crate) const ABORTED_FILE: &str = "aborted";
pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const STDOUT_FILE: &str = "stdout";
pub(crate) const STDERR_FILE: &str = "stderr";
pub(crate) const EXIT_FILE: &str = "exit";
pub(crate) const TRUNCATED_FILE: &str = "truncated";
const BG_DIR: &str = "bg";
const DEFAULT_TIMEOUT_SECS: u64 = 1800;
const START_WAIT: Duration = Duration::from_secs(2);
const START_POLL: Duration = Duration::from_millis(20);
const ABORT_WAIT: Duration = Duration::from_secs(5);
const CONTAINER_ABORT_TERM_GRACE: Duration = Duration::from_secs(CANCEL_GRACE.as_secs() + 5);
const ABORT_POLL: Duration = Duration::from_millis(10);
const CHILD_REAP_WAIT: Duration = Duration::from_secs(1);
const TAIL_POLL: Duration = Duration::from_millis(250);
const TAIL_DEADLINE_MARGIN: Duration = Duration::from_secs(5);
const PAGE_OVERHEAD_BYTES: usize = 160;
const MAX_TASK_ID_LEN: usize = 64;
const GC_GRACE: Duration = Duration::from_secs(60);
const BUS_ENV: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
const SCOPE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const UNIT_ENV: &str = "INVOCATION_ID";

#[derive(Serialize, Deserialize)]
pub(crate) struct TaskManifest {
    pub(crate) pid: u32,
    pub(crate) started_at: String,
    pub(crate) timeout_secs: u64,
}

pub(crate) struct TaskDir {
    dir: Dir,
    path: PathBuf,
}

pub(crate) enum Liveness {
    Exited(i32),
    Running(Option<Pid>),
    Vanished,
}

pub struct ShimImage {
    #[cfg(target_os = "linux")]
    image: std::fs::File,
    #[cfg(not(target_os = "linux"))]
    path: PathBuf,
    launch: Launch,
}

struct Spawn<'a> {
    environment: &'a BTreeMap<String, String>,
    sandbox: Option<&'a SandboxPlan>,
    container: Option<ContainerSpawn<'a>>,
}

struct ContainerSpawn<'a> {
    target: &'a container::Target,
    cwd: PathBuf,
    keys: Vec<String>,
}

pub enum Launch {
    Direct,
    Scope(BTreeMap<String, String>),
    Refused(String),
}

impl ShimImage {
    pub async fn open(
        path: PathBuf,
        environment: &BTreeMap<String, String>,
    ) -> std::io::Result<Self> {
        let probe = probe_transient_scope(environment).await;
        Self::assemble(
            path,
            launch_mode(probe, std::env::var_os(UNIT_ENV).is_some()),
        )
    }

    fn assemble(path: PathBuf, launch: Launch) -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(target_os = "linux")]
            image: std::fs::File::open(&path)?,
            #[cfg(not(target_os = "linux"))]
            path,
            launch,
        })
    }

    pub fn refusal(&self) -> Option<&str> {
        match &self.launch {
            Launch::Refused(reason) => Some(reason),
            Launch::Direct | Launch::Scope(_) => None,
        }
    }

    fn command(
        &self,
        environment: &BTreeMap<String, String>,
    ) -> Result<tokio::process::Command, &'static str> {
        #[cfg(target_os = "linux")]
        let (program, stdout) = (
            PathBuf::from("/proc/self/fd/1"),
            Stdio::from(
                self.image
                    .try_clone()
                    .map_err(|_| "EXECUTOR_BACKGROUND_START_FAILED")?,
            ),
        );
        #[cfg(not(target_os = "linux"))]
        let (program, stdout) = (self.path.clone(), Stdio::null());
        let sanitized = sanitized_environment(environment);
        let mut command = match &self.launch {
            Launch::Scope(bus) => {
                let mut command = tokio::process::Command::new("systemd-run");
                command
                    .args(["--user", "--scope", "--collect", "--quiet", "--"])
                    .arg(program)
                    .env_clear()
                    .envs(sanitized.as_ref())
                    .envs(bus);
                command
            }
            Launch::Direct => {
                let mut command = tokio::process::Command::new(program);
                command.env_clear().envs(sanitized.as_ref());
                command
            }
            Launch::Refused(_) => return Err("EXECUTOR_BACKGROUND_START_FAILED"),
        };
        command.stdout(stdout);
        Ok(command)
    }
}

fn launch_mode(probe: Result<BTreeMap<String, String>, String>, inside_unit: bool) -> Launch {
    match probe {
        Ok(bus) => Launch::Scope(bus),
        Err(reason) if inside_unit => Launch::Refused(reason),
        Err(_) => Launch::Direct,
    }
}

pub(crate) async fn probe_transient_scope(
    environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    if !cfg!(target_os = "linux") {
        return Err("transient scopes need Linux".into());
    }
    let bus: BTreeMap<String, String> = BUS_ENV
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| ((*key).into(), value)))
        .collect();
    let sanitized = sanitized_environment(environment);
    let probe = tokio::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--collect", "--quiet", "--", "true"])
        .env_clear()
        .envs(sanitized.as_ref())
        .envs(&bus)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(SCOPE_PROBE_TIMEOUT, probe).await {
        Ok(Ok(output)) if output.status.success() => Ok(bus),
        Ok(Ok(output)) => Err(format!(
            "systemd-run --user --scope probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(Err(error)) => Err(format!("systemd-run could not run: {error}")),
        Err(_) => Err(format!(
            "systemd-run --user --scope probe timed out after {} s",
            SCOPE_PROBE_TIMEOUT.as_secs()
        )),
    }
}

pub(crate) async fn execute(
    identity: Arc<WorkdirIdentity>,
    shim: Arc<ShimImage>,
    op: api::BackgroundOperation,
    environment: BTreeMap<String, String>,
    confinement: (Option<SandboxPlan>, Option<container::Target>),
    deadline: DateTime<Utc>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    if op.credential_ref.is_some() {
        return Err("EXECUTOR_CREDENTIAL_NOT_LOCAL");
    }
    validate_task_id(&op.task_id)?;
    match op.action {
        api::BackgroundAction::Start => {
            start(
                identity,
                shim,
                op,
                environment,
                confinement,
                deadline,
                cancel,
            )
            .await
        }
        api::BackgroundAction::Tail => {
            let wait = tail_wait(op.wait_seconds, deadline)?;
            blocking(move || tail(&identity, &op, wait, &cancel)).await
        }
        api::BackgroundAction::Cancel => {
            blocking(move || cancel_task(&identity, &op.task_id)).await
        }
        api::BackgroundAction::Cleanup => blocking(move || cleanup(&identity, &op.task_id)).await,
    }
}

async fn blocking<F>(action: F) -> Result<Value, &'static str>
where
    F: FnOnce() -> Result<Value, &'static str> + Send + 'static,
{
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| "EXECUTOR_BACKGROUND_INTERRUPTED")?
}

fn validate_task_id(task_id: &str) -> Result<(), &'static str> {
    if task_id.is_empty()
        || task_id.len() > MAX_TASK_ID_LEN
        || !task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("EXECUTOR_PATH_INVALID");
    }
    Ok(())
}

fn bg_root(identity: &WorkdirIdentity) -> Result<Dir, &'static str> {
    private_directory(&identity.state.join(BG_DIR))
        .map_err(|_| "EXECUTOR_BACKGROUND_STATE_UNAVAILABLE")
}

impl TaskDir {
    fn open(identity: &WorkdirIdentity, task_id: &str) -> Result<Option<Self>, &'static str> {
        match bg_root(identity)?.open_dir(task_id) {
            Ok(dir) => Ok(Some(Self {
                dir,
                path: identity.state.join(BG_DIR).join(task_id),
            })),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err("EXECUTOR_BACKGROUND_STATE_UNAVAILABLE"),
        }
    }
}

async fn start(
    identity: Arc<WorkdirIdentity>,
    shim: Arc<ShimImage>,
    op: api::BackgroundOperation,
    environment: BTreeMap<String, String>,
    confinement: (Option<SandboxPlan>, Option<container::Target>),
    deadline: DateTime<Utc>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    if cancel.is_cancelled() {
        return Err("EXECUTOR_BACKGROUND_START_FAILED");
    }
    let timeout_secs = resolve_timeout_secs(op.timeout)?;
    if deadline <= Utc::now() {
        return Err("EXECUTOR_BACKGROUND_START_FAILED");
    }
    let (sandbox, target) = confinement;
    let cmd = op.cmd.ok_or("EXECUTOR_BACKGROUND_START_FAILED")?;
    let working_directory = op.working_directory.unwrap_or_else(|| ".".into());
    let container_cwd = identity.path.join(relative(&working_directory)?);
    let task_id = op.task_id;
    let prepared = {
        let identity = identity.clone();
        let task_id = task_id.clone();
        tokio::task::spawn_blocking(move || prepare(&identity, &task_id, &working_directory, &cmd))
            .await
            .map_err(|_| "EXECUTOR_BACKGROUND_INTERRUPTED")?
    };
    let Some((task, cwd)) = prepared? else {
        return Ok(json!({"started": false}));
    };
    let sanitized_env = sanitized_environment(&environment);
    let forwarded = container::forwarded_env(sanitized_env.as_ref());
    let container_environment: BTreeMap<String, String> = container::client_env()
        .into_iter()
        .chain(forwarded.clone())
        .collect();
    let spawn = match &target {
        Some(target) => Spawn {
            environment: &container_environment,
            sandbox: None,
            container: Some(ContainerSpawn {
                target,
                cwd: container_cwd,
                keys: forwarded.into_keys().collect(),
            }),
        },
        None => Spawn {
            environment: sandbox
                .as_ref()
                .map_or(sanitized_env.as_ref(), |plan| &plan.env),
            sandbox: sandbox.as_ref(),
            container: None,
        },
    };
    let is_container = target.is_some();
    match launch(&task, cwd, &shim, spawn, timeout_secs, deadline, cancel).await {
        LaunchOutcome::Started => Ok(json!({"started": true})),
        LaunchOutcome::Failed { code, child } => {
            abort_launch(identity, task_id, child, is_container).await;
            Err(code)
        }
    }
}

fn prepare(
    identity: &WorkdirIdentity,
    task_id: &str,
    working_directory: &str,
    cmd: &str,
) -> Result<Option<(TaskDir, OwnedFd)>, &'static str> {
    let cwd = identity
        .root
        .open_dir(relative(working_directory)?)
        .map_err(|_| "TRUSTED_ROOT_REJECTED")?;
    let root = bg_root(identity)?;
    if identity.background_bytes.load(Ordering::Relaxed) > STATE_BUDGET_BYTES {
        return Err("EXECUTOR_BACKGROUND_BUDGET_EXCEEDED");
    }
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match root.create_dir_with(task_id, &builder) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(None),
        Err(_) => return Err("EXECUTOR_BACKGROUND_START_FAILED"),
    }
    let task = TaskDir::open(identity, task_id)?.ok_or("EXECUTOR_BACKGROUND_START_FAILED")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let written = task
        .dir
        .open_with(COMMAND_FILE, &options)
        .and_then(|mut file| {
            file.write_all(cmd.as_bytes())
                .and_then(|()| file.sync_all())
        })
        .and_then(|()| task.dir.open_with(LOCK_FILE, &options).map(|_| ()));
    if written.is_err() {
        let _ = root.remove_dir_all(task_id);
        return Err("EXECUTOR_BACKGROUND_START_FAILED");
    }
    Ok(Some((task, OwnedFd::from(cwd))))
}

enum LaunchOutcome {
    Started,
    Failed {
        code: &'static str,
        child: Option<tokio::process::Child>,
    },
}

fn resolve_timeout_secs(timeout: Option<i64>) -> Result<u64, &'static str> {
    match timeout {
        None => Ok(DEFAULT_TIMEOUT_SECS),
        Some(t) if t > 0 => u64::try_from(t).map_err(|_| "INVALID_TIMEOUT"),
        Some(_) => Err("INVALID_TIMEOUT"),
    }
}

async fn launch(
    task: &TaskDir,
    cwd: OwnedFd,
    shim: &ShimImage,
    spawn: Spawn<'_>,
    timeout_secs: u64,
    deadline: DateTime<Utc>,
    cancel: CancellationToken,
) -> LaunchOutcome {
    if cancel.is_cancelled() || deadline <= Utc::now() {
        return LaunchOutcome::Failed {
            code: "EXECUTOR_BACKGROUND_START_FAILED",
            child: None,
        };
    }
    let mut command = match shim.command(spawn.environment) {
        Ok(command) => command,
        Err(code) => return LaunchOutcome::Failed { code, child: None },
    };
    command
        .args(["worker", "bg-shim", "--task-dir"])
        .arg(&task.path)
        .arg("--timeout-secs")
        .arg(timeout_secs.to_string());
    if let Some(plan) = spawn.sandbox {
        command.arg("--sandbox").args(plan.arguments());
    }
    if let Some(launch) = &spawn.container {
        command
            .arg("--container")
            .arg(&launch.target.session)
            .arg("--container-runtime")
            .arg(&launch.target.program)
            .arg("--container-cwd")
            .arg(&launch.cwd);
        for key in &launch.keys {
            command.arg("--container-env").arg(key);
        }
    }
    let mut child = match command
        .stdin(Stdio::from(cwd))
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            return LaunchOutcome::Failed {
                code: "EXECUTOR_BACKGROUND_START_FAILED",
                child: None,
            };
        }
    };
    let wait = (deadline - Utc::now())
        .to_std()
        .unwrap_or_default()
        .min(START_WAIT);
    let started = tokio::time::Instant::now();
    loop {
        if task.dir.exists(MANIFEST_FILE) {
            return LaunchOutcome::Started;
        }
        let exited = child.try_wait().ok().flatten().is_some();
        if exited || cancel.is_cancelled() || started.elapsed() >= wait {
            return if task.dir.exists(MANIFEST_FILE) {
                LaunchOutcome::Started
            } else {
                LaunchOutcome::Failed {
                    code: "EXECUTOR_BACKGROUND_START_FAILED",
                    child: Some(child),
                }
            };
        }
        tokio::time::sleep(START_POLL).await;
    }
}

enum AbortStep {
    Removed,
    LockHeld {
        has_manifest: bool,
        signaled_term: bool,
    },
}

async fn abort_launch(
    identity: Arc<WorkdirIdentity>,
    task_id: String,
    mut child: Option<tokio::process::Child>,
    is_container: bool,
) {
    {
        let identity = identity.clone();
        let task_id = task_id.clone();
        let _ = tokio::task::spawn_blocking(move || write_abort_fence(&identity, &task_id)).await;
    }
    let started = tokio::time::Instant::now();
    let abort_wait = if is_container {
        CONTAINER_ABORT_TERM_GRACE + ABORT_WAIT
    } else {
        ABORT_WAIT
    };
    let mut term_sent_at: Option<tokio::time::Instant> = None;
    let mut removed = false;
    loop {
        if let Some(proc) = child.as_mut()
            && matches!(proc.try_wait(), Ok(Some(_)))
        {
            child = None;
        }
        let elapsed_past_grace =
            term_sent_at.is_some_and(|at| at.elapsed() >= CONTAINER_ABORT_TERM_GRACE);
        let step = {
            let identity = identity.clone();
            let task_id = task_id.clone();
            let term_already_sent = term_sent_at.is_some();
            tokio::task::spawn_blocking(move || {
                abort_step(
                    &identity,
                    &task_id,
                    is_container,
                    term_already_sent,
                    elapsed_past_grace,
                )
            })
            .await
            .unwrap_or(AbortStep::LockHeld {
                has_manifest: false,
                signaled_term: term_sent_at.is_some(),
            })
        };
        match step {
            AbortStep::Removed => {
                removed = true;
                break;
            }
            AbortStep::LockHeld {
                has_manifest,
                signaled_term,
            } => {
                if signaled_term && term_sent_at.is_none() {
                    term_sent_at = Some(tokio::time::Instant::now());
                }
                if !has_manifest && let Some(proc) = child.as_mut() {
                    if matches!(proc.try_wait(), Ok(Some(_))) {
                        child = None;
                    } else if let Some(pid) = proc.id().and_then(safe_pid) {
                        if is_container {
                            if term_sent_at.is_none() {
                                let _ = signal_process(pid, Signal::TERM);
                                term_sent_at = Some(tokio::time::Instant::now());
                            }
                        } else if is_safe_process_group(pid) {
                            if let Err(err) = kill_process_group(pid, Signal::KILL)
                                && err != Errno::SRCH
                            {
                                let _ = signal_process(pid, Signal::KILL);
                            }
                        } else {
                            let _ = signal_process(pid, Signal::KILL);
                        }
                    }
                }
            }
        }
        if started.elapsed() >= abort_wait {
            break;
        }
        tokio::time::sleep(ABORT_POLL).await;
    }
    if !removed {
        let identity = identity.clone();
        let task_id = task_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            kill_supervisor(&identity, &task_id);
            remove_task_dir(&identity, &task_id);
        })
        .await;
    }
    if let Some(child) = child {
        reap_child(child, term_sent_at.is_none()).await;
    }
}

async fn reap_child(mut child: tokio::process::Child, send_term: bool) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if send_term && let Some(pid) = child.id().and_then(safe_pid) {
        let _ = signal_process(pid, Signal::TERM);
    }
    if tokio::time::timeout(CHILD_REAP_WAIT, child.wait())
        .await
        .is_ok()
    {
        return;
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(CHILD_REAP_WAIT, child.wait()).await;
}

fn write_abort_fence(identity: &WorkdirIdentity, task_id: &str) {
    if let Ok(Some(task)) = TaskDir::open(identity, task_id) {
        let _ = write_private(&task.dir, ABORTED_FILE, b"1");
    }
}

fn abort_step(
    identity: &WorkdirIdentity,
    task_id: &str,
    is_container: bool,
    term_already_sent: bool,
    escalate_to_kill: bool,
) -> AbortStep {
    let Ok(Some(task)) = TaskDir::open(identity, task_id) else {
        return AbortStep::Removed;
    };
    let Ok(lock) = task.dir.open(LOCK_FILE) else {
        remove_task_dir(identity, task_id);
        return AbortStep::Removed;
    };
    if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
        remove_task_dir(identity, task_id);
        drop(lock);
        return AbortStep::Removed;
    }
    if let Some(pid) = manifest_pid(&task) {
        if is_container && !escalate_to_kill {
            if !term_already_sent {
                let _ = signal_group(pid, Signal::TERM);
            }
            return AbortStep::LockHeld {
                has_manifest: true,
                signaled_term: true,
            };
        }
        let _ = signal_group(pid, Signal::KILL);
        return AbortStep::LockHeld {
            has_manifest: true,
            signaled_term: term_already_sent,
        };
    }
    AbortStep::LockHeld {
        has_manifest: false,
        signaled_term: term_already_sent,
    }
}

fn remove_task_dir(identity: &WorkdirIdentity, task_id: &str) {
    if let Ok(Some(task)) = TaskDir::open(identity, task_id) {
        let _ = task.dir.remove_file(COMMAND_FILE);
    }
    if let Ok(root) = bg_root(identity) {
        let _ = root.remove_dir_all(task_id);
    }
}

fn kill_supervisor(identity: &WorkdirIdentity, task_id: &str) {
    if let Ok(Some(task)) = TaskDir::open(identity, task_id)
        && let Some(pid) = supervisor_pid(&task)
    {
        let _ = signal_group(pid, Signal::KILL);
    }
}

pub(crate) fn liveness(task: &TaskDir) -> Liveness {
    liveness_of(task, || manifest_pid(task))
}

fn liveness_of(task: &TaskDir, pid: impl FnOnce() -> Option<Pid>) -> Liveness {
    if let Some(code) = exit_code(task) {
        return Liveness::Exited(code);
    }
    let Ok(lock) = task.dir.open(LOCK_FILE) else {
        return Liveness::Vanished;
    };
    if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return Liveness::Running(pid());
    }
    exit_code(task).map_or(Liveness::Vanished, Liveness::Exited)
}

fn supervisor_pid(task: &TaskDir) -> Option<Pid> {
    supervisor_pid_of(task, || manifest_pid(task))
}

fn supervisor_pid_of(task: &TaskDir, pid: impl FnOnce() -> Option<Pid>) -> Option<Pid> {
    let lock = task.dir.open(LOCK_FILE).ok()?;
    rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .is_err()
        .then(pid)
        .flatten()
}

fn exit_code(task: &TaskDir) -> Option<i32> {
    task.dir
        .read_to_string(EXIT_FILE)
        .ok()
        .map(|text| text.trim().parse().unwrap_or(EXIT_CODE_UNKNOWN_TERMINAL))
}

fn manifest(task: &TaskDir) -> Option<TaskManifest> {
    let bytes = task.dir.read(MANIFEST_FILE).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn manifest_pid(task: &TaskDir) -> Option<Pid> {
    pid_of(manifest(task).as_ref())
}

fn safe_pid(raw: u32) -> Option<Pid> {
    let raw = i32::try_from(raw).ok()?;
    (raw > 1).then(|| Pid::from_raw(raw)).flatten()
}

fn is_safe_process_group(pid: Pid) -> bool {
    pid.as_raw_nonzero().get() > 1 && pid != getpgrp() && getpgid(Some(pid)) == Ok(pid)
}

fn signal_group(pid: Pid, signal: Signal) -> bool {
    is_safe_process_group(pid) && kill_process_group(pid, signal).is_ok()
}

fn signal_process(pid: Pid, signal: Signal) -> bool {
    pid.as_raw_nonzero().get() > 1 && pid != getpid() && kill_process(pid, signal).is_ok()
}

fn pid_of(manifest: Option<&TaskManifest>) -> Option<Pid> {
    safe_pid(manifest?.pid)
}

fn tail_wait(wait_seconds: Option<i64>, deadline: DateTime<Utc>) -> Result<Duration, &'static str> {
    let requested = match wait_seconds {
        None => Duration::ZERO,
        Some(seconds) => u64::try_from(seconds)
            .map(Duration::from_secs)
            .map_err(|_| "INVALID_TIMEOUT")?,
    };
    let until_deadline = (deadline - Utc::now())
        .to_std()
        .unwrap_or_default()
        .saturating_sub(TAIL_DEADLINE_MARGIN);
    Ok(requested.min(until_deadline))
}

fn tail(
    identity: &WorkdirIdentity,
    op: &api::BackgroundOperation,
    wait: Duration,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let task = TaskDir::open(identity, &op.task_id)?.ok_or("EXECUTOR_BACKGROUND_TASK_UNKNOWN")?;
    let offset = offset_of(op.offset)?;
    let stderr_offset = offset_of(op.stderr_offset)?;
    let started = Instant::now();
    while quiet(&task, offset, stderr_offset) && !cancel.is_cancelled() {
        let Some(remaining) = wait.checked_sub(started.elapsed()).filter(|r| !r.is_zero()) else {
            break;
        };
        std::thread::sleep(remaining.min(TAIL_POLL));
    }
    page_of(&task, offset, stderr_offset)
}

fn quiet(task: &TaskDir, offset: u64, stderr_offset: u64) -> bool {
    matches!(liveness(task), Liveness::Running(_))
        && stream_len(task, STDOUT_FILE) <= offset
        && stream_len(task, STDERR_FILE) <= stderr_offset
}

fn stream_len(task: &TaskDir, name: &str) -> u64 {
    task.dir.metadata(name).map_or(0, |metadata| metadata.len())
}

fn page_of(task: &TaskDir, offset: u64, stderr_offset: u64) -> Result<Value, &'static str> {
    let terminal = match liveness(task) {
        Liveness::Running(_) => None,
        Liveness::Exited(code) => Some(code),
        Liveness::Vanished => Some(EXIT_CODE_UNKNOWN_TERMINAL),
    };
    let marker = task
        .dir
        .exists(TRUNCATED_FILE)
        .then(|| format!("[output truncated at {} MiB]\n", STREAM_CAP_BYTES >> 20));
    let budget = PAGE_ENCODED_BYTES - PAGE_OVERHEAD_BYTES;
    let hold_partial = terminal.is_none();
    let (stdout, new_offset, stdout_complete) =
        page(task, STDOUT_FILE, offset, budget, hold_partial)?;
    let (mut stderr, new_stderr_offset, stderr_complete) = page(
        task,
        STDERR_FILE,
        stderr_offset,
        budget
            .saturating_sub(encoded_len(&stdout))
            .saturating_sub(marker.as_ref().map_or(0, String::len)),
        hold_partial,
    )?;
    let exit_code = terminal.filter(|_| stdout_complete && stderr_complete);
    if let (Some(_), Some(marker)) = (exit_code, marker) {
        stderr.push_str(&marker);
    }
    Ok(json!({
        "stdout_text": stdout,
        "stderr_text": stderr,
        "new_offset": new_offset,
        "new_stderr_offset": new_stderr_offset,
        "exit_code": exit_code,
    }))
}

fn offset_of(value: Option<i64>) -> Result<u64, &'static str> {
    value.map_or(Ok(0), |value| {
        u64::try_from(value).map_err(|_| "EXECUTOR_BACKGROUND_OFFSET_INVALID")
    })
}

fn page(
    task: &TaskDir,
    name: &str,
    offset: u64,
    budget: usize,
    hold_partial: bool,
) -> Result<(String, u64, bool), &'static str> {
    let mut file = match task.dir.open(name) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok((String::new(), offset, true));
        }
        Err(_) => return Err("EXECUTOR_BACKGROUND_STATE_UNAVAILABLE"),
    };
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| "EXECUTOR_BACKGROUND_STATE_UNAVAILABLE")?;
    let mut raw = Vec::new();
    file.take(budget as u64 + 4)
        .read_to_end(&mut raw)
        .map_err(|_| "EXECUTOR_BACKGROUND_STATE_UNAVAILABLE")?;
    let eof = raw.len() <= budget;
    let cut = if !eof {
        boundary(&raw, budget)
    } else if hold_partial {
        raw.len() - incomplete_tail(&raw)
    } else {
        raw.len()
    };
    let (text, consumed) = fit(&raw[..cut], budget);
    Ok((text, offset + consumed as u64, eof && consumed == raw.len()))
}

fn fit(raw: &[u8], budget: usize) -> (String, usize) {
    let mut len = raw.len();
    loop {
        let text = String::from_utf8_lossy(&raw[..len]);
        let encoded = encoded_len(&text);
        if encoded <= budget || len == 0 {
            return (text.into_owned(), len);
        }
        let shrunk =
            usize::try_from(u128::from(len as u64) * budget as u128 / encoded as u128).unwrap_or(0);
        len = boundary(raw, shrunk.min(len - 1));
    }
}

fn incomplete_tail(raw: &[u8]) -> usize {
    for back in 1..=raw.len().min(3) {
        let lead = raw[raw.len() - back];
        if lead & 0xC0 == 0x80 {
            continue;
        }
        let need = match lead {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => return 0,
        };
        return if need > back { back } else { 0 };
    }
    0
}

fn boundary(raw: &[u8], cut: usize) -> usize {
    let mut len = cut;
    while len > 0 && cut - len < 3 && raw.get(len).is_some_and(|byte| byte & 0xC0 == 0x80) {
        len -= 1;
    }
    if len == 0 { cut } else { len }
}

fn encoded_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |s| s.len())
}

fn cancel_task(identity: &WorkdirIdentity, task_id: &str) -> Result<Value, &'static str> {
    let signaled = match TaskDir::open(identity, task_id)? {
        Some(task) => match liveness(&task) {
            Liveness::Running(Some(pid)) => signal_group(pid, Signal::TERM),
            _ => false,
        },
        None => false,
    };
    Ok(json!({"signaled": signaled}))
}

pub(crate) fn gc(identity: &WorkdirIdentity, now: SystemTime) {
    collect(identity, now, RETENTION, STATE_BUDGET_BYTES);
}

struct Scanned {
    task_id: String,
    age: Duration,
    bytes: u64,
    running: bool,
    pid: Option<Pid>,
}

fn collect(identity: &WorkdirIdentity, now: SystemTime, retention: Duration, budget: u64) {
    let Ok(root) = bg_root(identity) else {
        return;
    };
    let mut tasks = scan(identity, &root, now);
    tasks.sort_by_key(|task| std::cmp::Reverse(task.age));
    let mut total: u64 = tasks.iter().map(|task| task.bytes).sum();
    for task in tasks {
        let expired = task.age > retention;
        let evictable = !task.running && task.age >= GC_GRACE && total > budget;
        if !expired && !evictable {
            continue;
        }
        if let Some(pid) = task.pid {
            let _ = signal_group(pid, Signal::KILL);
        }
        if root.remove_dir_all(&task.task_id).is_ok() {
            total -= task.bytes;
        }
    }
    identity.background_bytes.store(total, Ordering::Relaxed);
}

fn scan(identity: &WorkdirIdentity, root: &Dir, now: SystemTime) -> Vec<Scanned> {
    let Ok(entries) = root.entries() else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let task_id = entry.ok()?.file_name().into_string().ok()?;
            let task = TaskDir::open(identity, &task_id).ok()??;
            let manifest = manifest(&task);
            Some(Scanned {
                age: age(&task, manifest.as_ref(), now),
                bytes: dir_bytes(&task.dir),
                running: matches!(
                    liveness_of(&task, || pid_of(manifest.as_ref())),
                    Liveness::Running(_)
                ),
                pid: supervisor_pid_of(&task, || pid_of(manifest.as_ref())),
                task_id,
            })
        })
        .collect()
}

fn age(task: &TaskDir, manifest: Option<&TaskManifest>, now: SystemTime) -> Duration {
    let started = manifest
        .and_then(|manifest| DateTime::parse_from_rfc3339(&manifest.started_at).ok())
        .map(SystemTime::from)
        .or_else(|| {
            task.dir
                .dir_metadata()
                .ok()?
                .modified()
                .ok()
                .map(cap_std::time::SystemTime::into_std)
        });
    started
        .and_then(|started| now.duration_since(started).ok())
        .unwrap_or_default()
}

fn dir_bytes(dir: &Dir) -> u64 {
    dir.entries().map_or(0, |entries| {
        entries
            .filter_map(|entry| entry.ok()?.metadata().ok())
            .map(|metadata| metadata.len())
            .sum()
    })
}

fn cleanup(identity: &WorkdirIdentity, task_id: &str) -> Result<Value, &'static str> {
    kill_supervisor(identity, task_id);
    match bg_root(identity)?.remove_dir_all(task_id) {
        Ok(()) => Ok(json!({"cleaned": true})),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(json!({"cleaned": true})),
        Err(_) => Err("EXECUTOR_BACKGROUND_CLEANUP_FAILED"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct Fixture {
        temporary: tempfile::TempDir,
        work: PathBuf,
        state: PathBuf,
        outpost: Uuid,
        identity: Arc<WorkdirIdentity>,
        shim: Arc<ShimImage>,
    }

    fn shim_binary() -> PathBuf {
        let mut shim = std::env::current_exe().unwrap();
        shim.pop();
        shim.pop();
        shim.push("cloudthinker");
        assert!(
            shim.is_file(),
            "run `cargo test` for the whole crate so the cloudthinker binary exists"
        );
        shim
    }

    async fn fixture() -> Fixture {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let state = temporary.path().join("state");
        private_directory(&state).unwrap();
        let outpost = Uuid::new_v4();
        let identity = Arc::new(WorkdirIdentity::open(&work, &state, outpost).unwrap());
        let shim = Arc::new(
            ShimImage::open(shim_binary(), &BTreeMap::new())
                .await
                .unwrap(),
        );
        Fixture {
            temporary,
            work,
            state,
            outpost,
            identity,
            shim,
        }
    }

    fn fake_task(fixture: &Fixture, task_id: &str, started_at: DateTime<Utc>, bytes: u64) {
        let root = bg_root(&fixture.identity).unwrap();
        root.create_dir(task_id).unwrap();
        let dir = root.open_dir(task_id).unwrap();
        let manifest = TaskManifest {
            pid: 1,
            started_at: started_at.to_rfc3339(),
            timeout_secs: 60,
        };
        dir.write(MANIFEST_FILE, serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        dir.write(EXIT_FILE, b"0").unwrap();
        dir.create(STDOUT_FILE).unwrap().set_len(bytes).unwrap();
    }

    fn rewrite_started_at(task: &TaskDir, started_at: DateTime<Utc>) {
        let bytes = task.dir.read(MANIFEST_FILE).unwrap();
        let mut manifest: TaskManifest = serde_json::from_slice(&bytes).unwrap();
        manifest.started_at = started_at.to_rfc3339();
        task.dir
            .write(MANIFEST_FILE, serde_json::to_vec(&manifest).unwrap())
            .unwrap();
    }

    async fn wait_for<F: Fn() -> bool>(condition: F) {
        for _ in 0..100 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("condition not reached within 10 s");
    }

    fn operation(action: &str, task_id: &str, extra: Value) -> api::BackgroundOperation {
        let mut value = json!({"kind": "background", "action": action, "task_id": task_id});
        for (key, item) in extra.as_object().unwrap() {
            value[key] = item.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    impl Fixture {
        async fn run(&self, op: api::BackgroundOperation) -> Result<Value, &'static str> {
            self.run_with(
                op,
                Utc::now() + chrono::Duration::seconds(60),
                CancellationToken::new(),
            )
            .await
        }

        async fn run_with(
            &self,
            op: api::BackgroundOperation,
            deadline: DateTime<Utc>,
            cancel: CancellationToken,
        ) -> Result<Value, &'static str> {
            execute(
                self.identity.clone(),
                self.shim.clone(),
                op,
                BTreeMap::new(),
                (None, None),
                deadline,
                cancel,
            )
            .await
        }

        async fn timed_tail(
            &self,
            task_id: &str,
            wait_seconds: i64,
            deadline: DateTime<Utc>,
            cancel: CancellationToken,
        ) -> (Value, Duration) {
            let started = Instant::now();
            let page = self
                .run_with(
                    operation(
                        "tail",
                        task_id,
                        json!({"offset": 0, "stderr_offset": 0, "wait_seconds": wait_seconds}),
                    ),
                    deadline,
                    cancel,
                )
                .await
                .unwrap();
            (page, started.elapsed())
        }

        async fn start(&self, task_id: &str, cmd: &str) -> Value {
            self.run(operation("start", task_id, json!({"cmd": cmd})))
                .await
                .unwrap()
        }

        async fn tail(&self, task_id: &str, offset: u64, stderr_offset: u64) -> Value {
            self.run(operation(
                "tail",
                task_id,
                json!({"offset": offset, "stderr_offset": stderr_offset}),
            ))
            .await
            .unwrap()
        }

        async fn drain(&self, task_id: &str) -> (String, String, i32, Vec<Value>) {
            let (mut stdout, mut stderr) = (String::new(), String::new());
            let (mut offset, mut stderr_offset) = (0, 0);
            let mut pages = Vec::new();
            for _ in 0..600 {
                let page = self.tail(task_id, offset, stderr_offset).await;
                stdout.push_str(page["stdout_text"].as_str().unwrap());
                stderr.push_str(page["stderr_text"].as_str().unwrap());
                offset = page["new_offset"].as_u64().unwrap();
                stderr_offset = page["new_stderr_offset"].as_u64().unwrap();
                let exit = page["exit_code"].as_i64();
                pages.push(page);
                if let Some(code) = exit {
                    return (stdout, stderr, code as i32, pages);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("task {task_id} never reached a terminal state");
        }

        fn task(&self, task_id: &str) -> Option<TaskDir> {
            TaskDir::open(&self.identity, task_id).unwrap()
        }

        async fn restart_worker(self) -> Self {
            let Fixture {
                temporary,
                work,
                state,
                outpost,
                identity,
                shim,
            } = self;
            assert_eq!(Arc::strong_count(&identity), 1);
            drop(identity);
            drop(shim);
            let identity = Arc::new(WorkdirIdentity::open(&work, &state, outpost).unwrap());
            let shim = Arc::new(
                ShimImage::open(shim_binary(), &BTreeMap::new())
                    .await
                    .unwrap(),
            );
            Fixture {
                temporary,
                work,
                state,
                outpost,
                identity,
                shim,
            }
        }
    }

    #[tokio::test]
    async fn ca_bg_01_02_09_start_is_idempotent_and_cleanup_converges() {
        let fixture = fixture().await;
        assert_eq!(
            fixture.start("t1", "sleep 30").await,
            json!({"started": true})
        );
        let task = fixture.task("t1").unwrap();
        assert!(task.dir.exists(MANIFEST_FILE));
        let pid = manifest_pid(&task).unwrap();
        assert!(matches!(liveness(&task), Liveness::Running(Some(p)) if p == pid));
        assert_eq!(
            fixture.start("t1", "sleep 30").await,
            json!({"started": false})
        );
        assert_eq!(manifest_pid(&task), Some(pid));
        let page = fixture.tail("t1", 0, 0).await;
        assert_eq!(page["exit_code"], Value::Null);
        assert_eq!(
            fixture.run(operation("cleanup", "t1", json!({}))).await,
            Ok(json!({"cleaned": true}))
        );
        assert!(fixture.task("t1").is_none());
        assert_eq!(
            fixture.run(operation("cleanup", "t1", json!({}))).await,
            Ok(json!({"cleaned": true}))
        );
        assert_eq!(
            fixture.run(operation("cancel", "t1", json!({}))).await,
            Ok(json!({"signaled": false}))
        );
        assert_eq!(
            fixture.run(operation("tail", "t1", json!({}))).await,
            Err("EXECUTOR_BACKGROUND_TASK_UNKNOWN")
        );
    }

    #[tokio::test]
    async fn ca_bg_03_17_verbatim_command_and_sliced_tail() {
        let fixture = fixture().await;
        let cmd = "printf 'a\"b\\n'\necho \"it's\" é\necho err 1>&2\nexit 3";
        assert_eq!(fixture.start("t2", cmd).await, json!({"started": true}));
        let (stdout, stderr, code, _) = fixture.drain("t2").await;
        assert_eq!(stdout, "a\"b\nit's é\n");
        assert_eq!(stderr, "err\n");
        assert_eq!(code, 3);
        let page = fixture.tail("t2", 4, 1).await;
        assert_eq!(page["stdout_text"], "it's é\n");
        assert_eq!(page["stderr_text"], "rr\n");
        assert_eq!(page["new_offset"], stdout.len() as u64);
        assert_eq!(page["new_stderr_offset"], 4);
        assert_eq!(page["exit_code"], 3);
        assert_eq!(
            fixture
                .task("t2")
                .unwrap()
                .dir
                .read_to_string(COMMAND_FILE)
                .unwrap(),
            cmd
        );
    }

    #[tokio::test]
    async fn ca_bg_07_cancel_terminates_the_group() {
        let fixture = fixture().await;
        fixture
            .start("t3", "trap 'exit 143' TERM; sleep 60 & wait")
            .await;
        assert_eq!(
            fixture.run(operation("cancel", "t3", json!({}))).await,
            Ok(json!({"signaled": true}))
        );
        let (_, _, code, _) = fixture.drain("t3").await;
        assert_eq!(code, 143);
        assert_eq!(
            fixture.run(operation("cancel", "t3", json!({}))).await,
            Ok(json!({"signaled": false}))
        );
    }

    #[tokio::test]
    async fn ca_bg_11_shim_enforces_its_own_timeout() {
        let fixture = fixture().await;
        fixture
            .run(operation(
                "start",
                "t4",
                json!({"cmd": "sleep 60", "timeout": 1}),
            ))
            .await
            .unwrap();
        let (_, _, code, _) = fixture.drain("t4").await;
        assert_eq!(code, 143);
    }

    #[tokio::test]
    async fn ca_bg_18_pages_stay_under_the_encoded_cap_and_offsets_sum_to_the_bytes() {
        let fixture = fixture().await;
        fixture
            .start(
                "t5",
                "head -c 300000 /dev/urandom; head -c 300000 /dev/urandom >&2",
            )
            .await;
        let (_, _, code, pages) = fixture.drain("t5").await;
        assert_eq!(code, 0);
        assert!(pages.len() > 1);
        for page in &pages {
            assert!(serde_json::to_vec(page).unwrap().len() <= PAGE_ENCODED_BYTES);
        }
        let last = pages.last().unwrap();
        assert_eq!(last["new_offset"], 300000);
        assert_eq!(last["new_stderr_offset"], 300000);
    }

    #[tokio::test]
    async fn ca_bg_19_daemon_grandchild_does_not_delay_the_exit_code_and_dies_at_cleanup() {
        let fixture = fixture().await;
        fixture
            .start("t6", "sleep 300 & echo $! > daemon.pid; echo up; exit 0")
            .await;
        let (stdout, _, code, _) = fixture.drain("t6").await;
        assert_eq!(stdout, "up\n");
        assert_eq!(code, 0);
        let task = fixture.task("t6").unwrap();
        let shim = supervisor_pid(&task).unwrap();
        let daemon: i32 = std::fs::read_to_string(fixture.work.join("daemon.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let daemon = Pid::from_raw(daemon).unwrap();
        assert!(rustix::process::test_kill_process(daemon).is_ok());
        assert_eq!(
            fixture.run(operation("cleanup", "t6", json!({}))).await,
            Ok(json!({"cleaned": true}))
        );
        assert!(fixture.task("t6").is_none());
        wait_for(|| {
            rustix::process::test_kill_process_group(shim).is_err()
                && rustix::process::test_kill_process(daemon).is_err()
        })
        .await;
    }

    #[tokio::test]
    async fn ca_bg_13_14_credential_ref_escaping_working_directory_and_bad_task_id_are_rejected() {
        let fixture = fixture().await;
        assert_eq!(
            fixture
                .run(operation(
                    "start",
                    "t7",
                    json!({"cmd": "true", "working_directory": "../x"}),
                ))
                .await,
            Err("TRUSTED_ROOT_REJECTED")
        );
        assert!(fixture.task("t7").is_none());
        assert_eq!(
            fixture
                .run(operation("start", "../t7", json!({"cmd": "true"})))
                .await,
            Err("EXECUTOR_PATH_INVALID")
        );
        assert_eq!(
            fixture
                .run(operation(
                    "start",
                    "t8",
                    json!({"cmd": "true", "credential_ref": Uuid::new_v4()}),
                ))
                .await,
            Err("EXECUTOR_CREDENTIAL_NOT_LOCAL")
        );
    }

    #[tokio::test]
    async fn ca_bg_20_unspawnable_shim_removes_the_task_dir() {
        let mut fixture = fixture().await;
        let empty = fixture.temporary.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        fixture.shim = Arc::new(ShimImage::open(empty, &BTreeMap::new()).await.unwrap());
        assert_eq!(
            fixture
                .run(operation("start", "t9", json!({"cmd": "true"})))
                .await,
            Err("EXECUTOR_BACKGROUND_START_FAILED")
        );
        assert!(fixture.task("t9").is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shim_image_survives_replacing_the_binary_on_disk() {
        let mut fixture = fixture().await;
        let copy = fixture.temporary.path().join("cloudthinker-copy");
        std::fs::copy(shim_binary(), &copy).unwrap();
        fixture.shim = Arc::new(
            ShimImage::open(copy.clone(), &BTreeMap::new())
                .await
                .unwrap(),
        );
        let replacement = fixture.temporary.path().join("cloudthinker-new");
        std::fs::write(&replacement, "").unwrap();
        std::fs::rename(&replacement, &copy).unwrap();
        assert_eq!(
            fixture.start("t10", "echo alive").await,
            json!({"started": true})
        );
        let (stdout, _, code, _) = fixture.drain("t10").await;
        assert_eq!((stdout.as_str(), code), ("alive\n", 0));
    }

    #[tokio::test]
    async fn ca_bg_04_05_worker_restart_leaves_the_job_running() {
        let fixture = fixture().await;
        fixture.start("t11", "echo first; sleep 5; echo done").await;
        wait_for(|| {
            fixture
                .task("t11")
                .unwrap()
                .dir
                .read_to_string(STDOUT_FILE)
                .is_ok_and(|text| text == "first\n")
        })
        .await;
        let page = fixture.tail("t11", 0, 0).await;
        assert_eq!(page["stdout_text"], "first\n");
        assert_eq!(page["exit_code"], Value::Null);
        let offset = page["new_offset"].as_u64().unwrap();
        let fixture = fixture.restart_worker().await;
        assert!(matches!(
            liveness(&fixture.task("t11").unwrap()),
            Liveness::Running(Some(_))
        ));
        let page = fixture.tail("t11", offset, 0).await;
        assert_eq!(page["new_offset"], offset);
        let (stdout, _, code, _) = fixture.drain("t11").await;
        assert_eq!((stdout.as_str(), code), ("first\ndone\n", 0));
    }

    #[tokio::test]
    async fn ca_bg_06_lost_supervisor_without_an_exit_file_is_unknown_terminal() {
        let fixture = fixture().await;
        fixture.start("t12", "sleep 30").await;
        let pid = manifest_pid(&fixture.task("t12").unwrap()).unwrap();
        kill_process_group(pid, Signal::KILL).unwrap();
        wait_for(|| matches!(liveness(&fixture.task("t12").unwrap()), Liveness::Vanished)).await;
        let page = fixture.tail("t12", 0, 0).await;
        assert_eq!(page["exit_code"], EXIT_CODE_UNKNOWN_TERMINAL);
        assert_eq!(
            fixture.run(operation("cleanup", "t12", json!({}))).await,
            Ok(json!({"cleaned": true}))
        );
    }

    #[tokio::test]
    async fn ca_bg_10_capped_stream_carries_one_truncation_marker() {
        let fixture = fixture().await;
        fixture.start("t13", "yes | head -c 41943040").await;
        let (stdout, stderr, code, pages) = fixture.drain("t13").await;
        assert_eq!(code, 0);
        assert_eq!(stdout.len() as u64, STREAM_CAP_BYTES);
        let task = fixture.task("t13").unwrap();
        assert!(task.dir.exists(TRUNCATED_FILE));
        assert!(task.dir.metadata(STDOUT_FILE).unwrap().len() <= STREAM_CAP_BYTES);
        assert_eq!(stderr, "[output truncated at 32 MiB]\n");
        assert_eq!(pages.last().unwrap()["stderr_text"], stderr);
        assert_eq!(pages.last().unwrap()["new_stderr_offset"], 0);
        assert_eq!(
            pages
                .iter()
                .filter(|page| page["stderr_text"].as_str().unwrap().contains("truncated"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ca_bg_16_gc_removes_expired_and_over_budget_dirs_but_not_young_running_ones() {
        let fixture = fixture().await;
        let now = Utc::now();
        fake_task(&fixture, "expired", now - chrono::Duration::hours(25), 10);
        fake_task(&fixture, "older", now - chrono::Duration::hours(3), 100);
        fake_task(&fixture, "newer", now - chrono::Duration::hours(2), 50);
        fixture.start("expired-running", "sleep 60").await;
        let expired_pid = manifest_pid(&fixture.task("expired-running").unwrap()).unwrap();
        rewrite_started_at(
            &fixture.task("expired-running").unwrap(),
            now - chrono::Duration::hours(25),
        );
        fixture.start("young-running", "sleep 60").await;
        collect(&fixture.identity, SystemTime::now(), RETENTION, u64::MAX);
        assert!(fixture.task("expired").is_none());
        assert!(fixture.task("expired-running").is_none());
        assert!(fixture.task("older").is_some());
        assert!(fixture.task("newer").is_some());
        wait_for(|| rustix::process::test_kill_process_group(expired_pid).is_err()).await;
        let total = fixture.identity.background_bytes.load(Ordering::Relaxed);
        collect(&fixture.identity, SystemTime::now(), RETENTION, total - 1);
        assert!(fixture.task("older").is_none());
        assert!(fixture.task("newer").is_some());
        collect(&fixture.identity, SystemTime::now(), RETENTION, 0);
        assert!(fixture.task("newer").is_none());
        let young = fixture.task("young-running").unwrap();
        assert!(matches!(liveness(&young), Liveness::Running(Some(_))));
        assert_eq!(
            fixture
                .run(operation("cleanup", "young-running", json!({})))
                .await,
            Ok(json!({"cleaned": true}))
        );
    }

    #[tokio::test]
    async fn ca_bg_16_start_over_budget_is_refused() {
        let fixture = fixture().await;
        fake_task(&fixture, "huge", Utc::now(), STATE_BUDGET_BYTES + 1);
        gc(&fixture.identity, SystemTime::now());
        assert_eq!(
            fixture
                .run(operation("start", "t14", json!({"cmd": "true"})))
                .await,
            Err("EXECUTOR_BACKGROUND_BUDGET_EXCEEDED")
        );
        assert!(fixture.task("t14").is_none());
    }

    #[tokio::test]
    async fn ca_bg_16_admission_reads_the_measurement_gc_published() {
        let fixture = fixture().await;
        fake_task(&fixture, "huge", Utc::now(), STATE_BUDGET_BYTES + 1);
        assert_eq!(fixture.identity.background_bytes.load(Ordering::Relaxed), 0);
        collect(
            &fixture.identity,
            SystemTime::now(),
            RETENTION,
            STATE_BUDGET_BYTES,
        );
        assert!(
            fixture.identity.background_bytes.load(Ordering::Relaxed) > STATE_BUDGET_BYTES,
            "gc did not publish the over-budget measurement"
        );
        assert_eq!(
            fixture
                .run(operation("start", "over", json!({"cmd": "true"})))
                .await,
            Err("EXECUTOR_BACKGROUND_BUDGET_EXCEEDED")
        );
        rewrite_started_at(
            &fixture.task("huge").unwrap(),
            Utc::now() - chrono::Duration::hours(25),
        );
        gc(&fixture.identity, SystemTime::now());
        assert_eq!(fixture.identity.background_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(
            fixture.start("under", "true").await,
            json!({"started": true})
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ca_bg_05_transient_scope_moves_the_job_out_of_the_worker_cgroup() {
        let fixture = fixture().await;
        if !matches!(fixture.shim.launch, Launch::Scope(_)) {
            eprintln!("skipped: systemd-run --user --scope is unavailable here");
            return;
        }
        assert_eq!(
            fixture.start("t15", "sleep 30").await,
            json!({"started": true})
        );
        let pid = manifest_pid(&fixture.task("t15").unwrap()).unwrap();
        let job =
            std::fs::read_to_string(format!("/proc/{}/cgroup", pid.as_raw_nonzero())).unwrap();
        let worker = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        assert_ne!(job, worker);
        assert!(job.contains(".scope"));
        assert_eq!(
            fixture.run(operation("cleanup", "t15", json!({}))).await,
            Ok(json!({"cleaned": true}))
        );
    }

    #[tokio::test]
    async fn ca_bg_14_symlink_swapped_after_start_cannot_redirect_the_job() {
        let fixture = fixture().await;
        let real = fixture.work.join("real");
        let other = fixture.work.join("other");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = fixture.work.join("link");
        std::os::unix::fs::symlink("real", &link).unwrap();
        fixture
            .run(operation(
                "start",
                "t16",
                json!({"cmd": "sleep 1; pwd -P", "working_directory": "link"}),
            ))
            .await
            .unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("other", &link).unwrap();
        let (stdout, _, code, _) = fixture.drain("t16").await;
        assert_eq!(code, 0);
        assert_eq!(
            stdout.trim(),
            real.canonicalize().unwrap().to_string_lossy()
        );
    }

    #[tokio::test]
    async fn refused_launch_fails_every_start_and_leaves_no_dir() {
        let mut fixture = fixture().await;
        fixture.shim = Arc::new(
            ShimImage::assemble(shim_binary(), Launch::Refused("no user manager".into())).unwrap(),
        );
        assert_eq!(fixture.shim.refusal(), Some("no user manager"));
        assert_eq!(
            fixture
                .run(operation("start", "t17", json!({"cmd": "true"})))
                .await,
            Err("EXECUTOR_BACKGROUND_START_FAILED")
        );
        assert!(fixture.task("t17").is_none());
    }

    #[test]
    fn launch_mode_refuses_only_inside_a_unit() {
        assert!(matches!(
            launch_mode(Err("probe failed".into()), true),
            Launch::Refused(reason) if reason == "probe failed"
        ));
        assert!(matches!(
            launch_mode(Err("probe failed".into()), false),
            Launch::Direct
        ));
        assert!(matches!(
            launch_mode(Ok(BTreeMap::new()), true),
            Launch::Scope(_)
        ));
    }

    #[tokio::test]
    async fn negative_offsets_are_refused() {
        let fixture = fixture().await;
        fixture.start("t18", "true").await;
        assert_eq!(
            fixture
                .run(operation("tail", "t18", json!({"offset": -1})))
                .await,
            Err("EXECUTOR_BACKGROUND_OFFSET_INVALID")
        );
        assert_eq!(
            fixture
                .run(operation("tail", "t18", json!({"stderr_offset": -5})))
                .await,
            Err("EXECUTOR_BACKGROUND_OFFSET_INVALID")
        );
        assert_eq!(offset_of(None), Ok(0));
        assert_eq!(offset_of(Some(7)), Ok(7));
    }

    #[tokio::test]
    async fn a_running_tail_holds_back_an_incomplete_utf8_sequence() {
        let fixture = fixture().await;
        bg_root(&fixture.identity)
            .unwrap()
            .create_dir("t19")
            .unwrap();
        let task = fixture.task("t19").unwrap();
        task.dir.write(STDOUT_FILE, b"a\xC3").unwrap();
        assert_eq!(
            page(&task, STDOUT_FILE, 0, 1000, true).unwrap(),
            ("a".into(), 1, false)
        );
        task.dir.write(STDOUT_FILE, b"a\xC3\xA9").unwrap();
        assert_eq!(
            page(&task, STDOUT_FILE, 1, 1000, true).unwrap(),
            ("\u{e9}".into(), 3, true)
        );
        task.dir.write(STDOUT_FILE, b"a\xC3").unwrap();
        assert_eq!(
            page(&task, STDOUT_FILE, 0, 1000, false).unwrap(),
            ("a\u{fffd}".into(), 2, true)
        );
        assert_eq!(incomplete_tail(b"abc"), 0);
        assert_eq!(incomplete_tail(b"\xE2\x82"), 2);
        assert_eq!(incomplete_tail(b"\xF0\x9F\x98"), 3);
        assert_eq!(incomplete_tail(b"\xC3\xA9"), 0);
        assert_eq!(incomplete_tail(b"\xA9"), 0);
    }

    fn far_deadline() -> DateTime<Utc> {
        Utc::now() + chrono::Duration::seconds(60)
    }

    #[tokio::test]
    async fn a_waiting_tail_returns_as_soon_as_bytes_arrive() {
        let fixture = fixture().await;
        fixture.start("w1", "sleep 1; echo hi; sleep 120").await;
        let (page, elapsed) = fixture
            .timed_tail("w1", 30, far_deadline(), CancellationToken::new())
            .await;
        fixture
            .run(operation("cancel", "w1", json!({})))
            .await
            .unwrap();
        assert_eq!(page["stdout_text"], "hi\n");
        assert_eq!(page["exit_code"], Value::Null);
        assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn a_waiting_tail_on_a_silent_job_returns_empty_after_the_wait() {
        let fixture = fixture().await;
        fixture.start("w2", "sleep 120").await;
        let (page, elapsed) = fixture
            .timed_tail("w2", 2, far_deadline(), CancellationToken::new())
            .await;
        fixture
            .run(operation("cancel", "w2", json!({})))
            .await
            .unwrap();
        assert_eq!(page["stdout_text"], "");
        assert_eq!(page["stderr_text"], "");
        assert_eq!(page["exit_code"], Value::Null);
        assert!(elapsed >= Duration::from_secs(2), "took {elapsed:?}");
        assert!(elapsed < Duration::from_secs(12), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn a_waiting_tail_returns_as_soon_as_the_job_exits() {
        let fixture = fixture().await;
        fixture.start("w3", "sleep 1; exit 7").await;
        let (page, elapsed) = fixture
            .timed_tail("w3", 30, far_deadline(), CancellationToken::new())
            .await;
        assert_eq!(page["exit_code"], 7);
        assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn a_cancelled_token_ends_the_wait_early() {
        let fixture = fixture().await;
        fixture.start("w4", "sleep 30").await;
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            trigger.cancel();
        });
        let (page, elapsed) = fixture.timed_tail("w4", 10, far_deadline(), cancel).await;
        assert_eq!(page["exit_code"], Value::Null);
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn a_non_empty_page_is_never_delayed_by_the_wait() {
        let fixture = fixture().await;
        fixture.start("w5", "echo now; sleep 30").await;
        wait_for(|| {
            fixture
                .task("w5")
                .unwrap()
                .dir
                .read_to_string(STDOUT_FILE)
                .is_ok_and(|text| text == "now\n")
        })
        .await;
        let (page, elapsed) = fixture
            .timed_tail("w5", 20, far_deadline(), CancellationToken::new())
            .await;
        assert_eq!(page["stdout_text"], "now\n");
        assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn the_wait_stops_a_margin_before_the_envelope_deadline() {
        let fixture = fixture().await;
        fixture.start("w6", "sleep 30").await;
        let deadline = Utc::now() + chrono::Duration::seconds(6);
        let (page, elapsed) = fixture
            .timed_tail("w6", 20, deadline, CancellationToken::new())
            .await;
        assert_eq!(page["exit_code"], Value::Null);
        assert!(elapsed >= Duration::from_millis(800), "took {elapsed:?}");
        assert!(elapsed < Duration::from_millis(2500), "took {elapsed:?}");
    }

    #[tokio::test]
    async fn aborted_launch_waits_for_lock_and_prevents_unmanifested_shim_from_running() {
        let fixture = fixture().await;
        let marker = fixture.work.join("orphan-lock.txt");
        let cmd = format!("echo ORPHAN > '{}'; sleep 30", marker.display());
        let (task, cwd) = prepare(&fixture.identity, "race-lock", ".", &cmd)
            .unwrap()
            .unwrap();
        let lock = task.dir.open(LOCK_FILE).unwrap();
        rustix::fs::flock(&lock, FlockOperation::LockExclusive).unwrap();

        let child = tokio::process::Command::new(shim_binary())
            .args(["worker", "bg-shim", "--task-dir"])
            .arg(&task.path)
            .args(["--timeout-secs", "30"])
            .stdin(Stdio::from(cwd))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let identity = fixture.identity.clone();
        let abort_task = tokio::spawn(async move {
            abort_launch(identity, "race-lock".into(), Some(child), false).await;
        });

        wait_for(|| task.dir.exists(ABORTED_FILE)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            fixture.task("race-lock").is_some(),
            "abort must wait for task.lock before removing the task directory"
        );
        assert!(!task.dir.exists(MANIFEST_FILE));

        drop(lock);
        abort_task.await.unwrap();
        assert!(fixture.task("race-lock").is_none());
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!marker.exists(), "aborted shim must never execute cmd.sh");
    }

    #[tokio::test]
    async fn cancelled_launch_before_manifest_leaves_no_dir_or_orphan() {
        let fixture = fixture().await;
        let marker = fixture.work.join("orphan-cancel.txt");
        let cmd = format!("sleep 0.2; echo ORPHAN > '{}'", marker.display());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let res = fixture
            .run_with(
                operation("start", "c1", json!({"cmd": cmd})),
                far_deadline(),
                cancel,
            )
            .await;
        assert_eq!(res, Err("EXECUTOR_BACKGROUND_START_FAILED"));
        assert!(fixture.task("c1").is_none());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !marker.exists(),
            "cancelled launch must never leave an orphaned command running"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abort_step_in_container_mode_sends_sigterm_before_sigkill() {
        use std::os::unix::process::CommandExt;

        let fixture = fixture().await;
        let marker = fixture.work.join("got-term.txt");
        let trap_ready = fixture.work.join("trap-ready.txt");
        let (task, _cwd) = prepare(&fixture.identity, "race-container", ".", "sleep 30")
            .unwrap()
            .unwrap();
        let lock = task.dir.open(LOCK_FILE).unwrap();
        rustix::fs::flock(&lock, FlockOperation::LockExclusive).unwrap();

        let script = format!(
            "trap 'echo got-term > \"{}\"; exit 0' TERM; : > \"{}\"; sleep 60",
            marker.display(),
            trap_ready.display()
        );
        let mut proc = std::process::Command::new("/bin/bash")
            .args(["-c", &script])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let manifest = TaskManifest {
            pid: proc.id(),
            started_at: Utc::now().to_rfc3339(),
            timeout_secs: 60,
        };
        write_private(
            &task.dir,
            MANIFEST_FILE,
            &serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        wait_for(|| trap_ready.exists()).await;

        let step = abort_step(&fixture.identity, "race-container", true, false, false);
        assert!(matches!(
            step,
            AbortStep::LockHeld {
                has_manifest: true,
                signaled_term: true,
            }
        ));
        wait_for(|| marker.exists()).await;
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "got-term");
        let status = proc.wait().unwrap();
        assert!(status.success());

        drop(lock);
        assert!(matches!(
            abort_step(&fixture.identity, "race-container", true, true, false),
            AbortStep::Removed
        ));
        assert!(fixture.task("race-container").is_none());
    }

    #[test]
    fn resolve_timeout_secs_rejects_non_positive_and_defaults_none() {
        assert_eq!(resolve_timeout_secs(None), Ok(DEFAULT_TIMEOUT_SECS));
        assert_eq!(resolve_timeout_secs(Some(1)), Ok(1));
        assert_eq!(resolve_timeout_secs(Some(7200)), Ok(7200));
        for bad in [0, -1, -60, i64::MIN] {
            assert_eq!(resolve_timeout_secs(Some(bad)), Err("INVALID_TIMEOUT"));
        }
    }

    #[tokio::test]
    async fn invalid_start_timeout_fails_before_creating_task_dir() {
        let fixture = fixture().await;
        for bad in [0, -1, -300, i64::MIN] {
            let res = fixture
                .run(operation(
                    "start",
                    "bad-timeout",
                    json!({"cmd": "echo SHOULD_NOT_RUN", "timeout": bad}),
                ))
                .await;
            assert_eq!(res, Err("INVALID_TIMEOUT"));
            assert!(
                fixture.task("bad-timeout").is_none(),
                "invalid timeout {bad} must fail before prepare() creates a task directory"
            );
        }
    }

    #[tokio::test]
    async fn negative_tail_wait_seconds_is_refused() {
        let fixture = fixture().await;
        assert_eq!(
            tail_wait(None, far_deadline()),
            Ok(Duration::ZERO),
            "omitted wait_seconds stays zero"
        );
        assert_eq!(
            tail_wait(Some(0), far_deadline()),
            Ok(Duration::ZERO),
            "zero wait_seconds stays valid"
        );
        assert_eq!(tail_wait(Some(-1), far_deadline()), Err("INVALID_TIMEOUT"));
        fixture.start("tw1", "true").await;
        assert_eq!(
            fixture
                .run(operation("tail", "tw1", json!({"wait_seconds": -5})))
                .await,
            Err("INVALID_TIMEOUT")
        );
    }

    #[tokio::test]
    async fn pre_cancelled_and_expired_start_never_create_task_dir_or_spawn() {
        let fixture = fixture().await;
        let marker = fixture.work.join("never.txt");
        let cmd = format!("echo RAN > '{}'", marker.display());

        let cancel = CancellationToken::new();
        cancel.cancel();
        let res = fixture
            .run_with(
                operation("start", "pre-cancel", json!({"cmd": cmd})),
                far_deadline(),
                cancel,
            )
            .await;
        assert_eq!(res, Err("EXECUTOR_BACKGROUND_START_FAILED"));
        assert!(fixture.task("pre-cancel").is_none());

        let expired = Utc::now() - chrono::Duration::seconds(1);
        let res = fixture
            .run_with(
                operation("start", "pre-expired", json!({"cmd": cmd})),
                expired,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(res, Err("EXECUTOR_BACKGROUND_START_FAILED"));
        assert!(fixture.task("pre-expired").is_none());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn launch_rechecks_cancel_and_deadline_before_spawning() {
        let fixture = fixture().await;
        let marker = fixture.work.join("launch-never.txt");
        let cmd = format!("echo RAN > '{}'", marker.display());
        let (task, cwd) = prepare(&fixture.identity, "l-cancel", ".", &cmd)
            .unwrap()
            .unwrap();
        let env = BTreeMap::new();
        let spawn = Spawn {
            environment: &env,
            sandbox: None,
            container: None,
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = launch(&task, cwd, &fixture.shim, spawn, 30, far_deadline(), cancel).await;
        assert!(matches!(
            outcome,
            LaunchOutcome::Failed {
                code: "EXECUTOR_BACKGROUND_START_FAILED",
                child: None,
            }
        ));
        let (task2, cwd2) = prepare(&fixture.identity, "l-expired", ".", &cmd)
            .unwrap()
            .unwrap();
        let spawn2 = Spawn {
            environment: &env,
            sandbox: None,
            container: None,
        };
        let outcome2 = launch(
            &task2,
            cwd2,
            &fixture.shim,
            spawn2,
            30,
            Utc::now() - chrono::Duration::seconds(1),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            outcome2,
            LaunchOutcome::Failed {
                code: "EXECUTOR_BACKGROUND_START_FAILED",
                child: None,
            }
        ));
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn background_env_sanitizes_dangerous_vars_and_keeps_safe_and_bundle_vars() {
        let fixture = fixture().await;
        let dirty_env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("SAFE_KEY".to_owned(), "kept".to_owned()),
            (
                "CLOUDTHINKER_SKILL_BUNDLES".to_owned(),
                "/bundles".to_owned(),
            ),
            ("BASH_ENV".to_owned(), "/evil".to_owned()),
            ("ENV".to_owned(), "/evil".to_owned()),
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
        ]);

        // Verify ShimImage::command strips dangerous vars for direct & sandbox envs.
        let cmd = fixture.shim.command(&dirty_env).unwrap();
        let envs: BTreeMap<_, _> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        assert_eq!(envs.get("SAFE_KEY"), Some(&true));
        assert_eq!(envs.get("CLOUDTHINKER_SKILL_BUNDLES"), Some(&true));
        for forbidden in [
            "BASH_ENV",
            "ENV",
            "BASH_FUNC_pwn%%",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "LD_DYNAMIC_WEAK",
            "DYLD_INSERT_LIBRARIES",
            "SHELLOPTS",
            "BASHOPTS",
            "PROMPT_COMMAND",
            "PS4",
            "CDPATH",
            "GLOBIGNORE",
            "IFS",
        ] {
            assert_ne!(
                envs.get(forbidden),
                Some(&true),
                "expected {forbidden} stripped by ShimImage::command"
            );
        }

        // Verify a real spawned background command sees safe + bundle vars and none of the dangerous ones.
        execute(
            fixture.identity.clone(),
            fixture.shim.clone(),
            operation("start", "env-check", json!({"cmd": "env | sort"})),
            dirty_env,
            (None, None),
            far_deadline(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let (stdout, _, code, _) = fixture.drain("env-check").await;
        assert_eq!(code, 0);
        assert!(stdout.contains("SAFE_KEY=kept"), "{stdout}");
        assert!(
            stdout.contains("CLOUDTHINKER_SKILL_BUNDLES=/bundles"),
            "{stdout}"
        );
        for forbidden in [
            "BASH_ENV=",
            "ENV=",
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
        ] {
            assert!(
                !stdout.contains(forbidden),
                "leaked {forbidden} in background stdout: {stdout}"
            );
        }
    }

    #[test]
    fn safe_pid_and_group_guards_reject_init_worker_group_and_non_leaders() {
        assert_eq!(safe_pid(0), None);
        assert_eq!(safe_pid(1), None);
        assert_eq!(safe_pid(u32::MAX), None);
        assert_eq!(safe_pid((i32::MAX as u32) + 1), None);
        assert!(safe_pid(2).is_some());

        let init_manifest = TaskManifest {
            pid: 1,
            started_at: Utc::now().to_rfc3339(),
            timeout_secs: 60,
        };
        assert_eq!(pid_of(Some(&init_manifest)), None);

        let init = Pid::from_raw(1).unwrap();
        assert!(!is_safe_process_group(init));
        assert!(!signal_group(init, Signal::KILL));
        assert!(!signal_process(init, Signal::KILL));

        let own_group = getpgrp();
        assert!(!is_safe_process_group(own_group));
        assert!(!signal_group(own_group, Signal::KILL));
        assert!(!signal_process(getpid(), Signal::KILL));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abort_launch_kills_non_leader_child_without_signaling_worker_group() {
        let fixture = fixture().await;
        let (task, _cwd) = prepare(&fixture.identity, "non-leader", ".", "sleep 30")
            .unwrap()
            .unwrap();
        let lock = task.dir.open(LOCK_FILE).unwrap();
        rustix::fs::flock(&lock, FlockOperation::LockExclusive).unwrap();

        // Spawn a child intentionally left in our own process group (no setsid/process_group(0)).
        let child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id().and_then(safe_pid).unwrap();
        assert_eq!(getpgid(Some(child_pid)), Ok(getpgrp()));
        assert!(!is_safe_process_group(child_pid));

        let identity = fixture.identity.clone();
        let abort_task = tokio::spawn(async move {
            abort_launch(identity, "non-leader".into(), Some(child), false).await;
        });

        wait_for(|| rustix::process::test_kill_process(child_pid).is_err()).await;
        drop(lock);
        abort_task.await.unwrap();
        assert!(fixture.task("non-leader").is_none());
    }

    #[tokio::test]
    async fn page_and_fit_handle_nul_bytes_without_stalling() {
        let fixture = fixture().await;
        bg_root(&fixture.identity)
            .unwrap()
            .create_dir("nul-page")
            .unwrap();
        let task = fixture.task("nul-page").unwrap();
        task.dir.write(EXIT_FILE, b"0").unwrap();
        // Fill stdout past one page of NUL bytes (each encodes to 6 JSON bytes: \u0000).
        let stdout_bytes = vec![0u8; 200_000];
        let stderr_bytes = vec![0u8; 100];
        task.dir.write(STDOUT_FILE, &stdout_bytes).unwrap();
        task.dir.write(STDERR_FILE, &stderr_bytes).unwrap();

        let (mut offset, mut stderr_offset) = (0u64, 0u64);
        let mut exited = None;
        for _ in 0..10 {
            let page_val = page_of(&task, offset, stderr_offset).unwrap();
            assert!(serde_json::to_vec(&page_val).unwrap().len() <= PAGE_ENCODED_BYTES);
            let next_offset = page_val["new_offset"].as_u64().unwrap();
            let next_stderr = page_val["new_stderr_offset"].as_u64().unwrap();
            assert!(
                next_offset > offset || next_stderr > stderr_offset,
                "pagination stalled at ({offset}, {stderr_offset})"
            );
            offset = next_offset;
            stderr_offset = next_stderr;
            exited = page_val["exit_code"].as_i64();
            if exited.is_some() {
                break;
            }
        }
        assert_eq!(exited, Some(0));
        assert_eq!(offset, stdout_bytes.len() as u64);
        assert_eq!(stderr_offset, stderr_bytes.len() as u64);

        // When budget < 8 and input starts with NUL, fit returns empty cleanly without looping.
        assert_eq!(fit(b"\x00abc", 5), (String::new(), 0));
    }
}
