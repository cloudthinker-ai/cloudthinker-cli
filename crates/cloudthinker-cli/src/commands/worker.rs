use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use cloudthinker_client::auth::worker_store::{WorkerCredential, WorkerStore};
use cloudthinker_client::{CtError, CtResult, worker_api::WorkerClient, worker_types as api};
use serde::Serialize;
use uuid::Uuid;

use super::build_client;
use super::worker_service::{self, ServiceCommand};
use crate::engine::{
    exit::{self, ExitCode},
    output,
};

#[path = "worker_credentials.rs"]
mod worker_credentials;

#[cfg(unix)]
use worker_credentials::Rotator;
#[cfg(unix)]
use worker_credentials::resolve_credential;

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(not(unix))]
fn unsupported_platform() -> CtError {
    let text = if cfg!(windows) {
        "the worker is not available on Windows; run it in WSL2 or on a Linux host"
    } else {
        "worker requires Linux or macOS"
    };
    CtError::Usage(text.into())
}

#[derive(Debug, Args)]
pub struct WorkerArgs {
    #[command(subcommand)]
    command: WorkerCommand,
}

#[derive(Debug, Subcommand)]
enum WorkerCommand {
    #[command(
        about = "Create, list, or archive the self-hosted sandboxes this workspace can run work on"
    )]
    Outpost {
        #[command(subcommand)]
        command: OutpostCommand,
    },
    #[command(
        about = "Serve one folder on this machine as a self-hosted sandbox worker until interrupted"
    )]
    Start(StartArgs),
    #[command(about = "Keep a worker running under systemd --user or launchd")]
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    #[command(
        about = "Check that this machine can run a worker and print one fix for each problem"
    )]
    Doctor(DoctorArgs),
    #[command(about = "List or clean up the git worktrees this machine made for conversations")]
    Worktrees {
        #[command(subcommand)]
        command: WorktreesCommand,
    },
    #[command(about = "Show one self-hosted sandbox's availability as the workspace sees it")]
    Status {
        #[arg(help = "Self-hosted sandbox UUID or exact name")]
        #[arg(long, env = "CLOUDTHINKER_OUTPOST_ID")]
        outpost: String,

        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Supervise one background command for a running worker")]
    #[command(hide = true)]
    BgShim(BgShimArgs),
    #[command(about = "Run one command inside the Landlock sandbox of a running worker")]
    #[command(hide = true)]
    SandboxExec(SandboxExecArgs),
    #[command(about = "Run the session-network HTTP egress proxy that enforces the host allowlist")]
    #[command(hide = true)]
    EgressProxy(EgressProxyArgs),
}

#[derive(Debug, Subcommand)]
enum WorktreesCommand {
    #[command(
        about = "List worktrees with their branch, last use, and whether they hold uncommitted changes"
    )]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Only this self-hosted sandbox's worktrees: UUID or exact name")]
        #[arg(long)]
        outpost: Option<String>,

        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Remove worktrees unused for 14 days that have no uncommitted changes")]
    Prune {
        #[arg(help = "Only this self-hosted sandbox's worktrees: UUID or exact name")]
        #[arg(long)]
        outpost: Option<String>,

        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum OutpostCommand {
    #[command(
        about = "Register a new self-hosted sandbox and store its worker credential on this machine"
    )]
    Create {
        #[arg(help = "Display name, unique within the scope")]
        name: String,

        #[arg(help = "Let the whole workspace run work on it instead of you alone")]
        #[arg(long)]
        shared: bool,

        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "List the self-hosted sandboxes this workspace can run work on")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Retire a self-hosted sandbox so no further work is routed to it")]
    Archive {
        #[arg(help = "Self-hosted sandbox UUID or exact name")]
        outpost: String,

        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    #[arg(
        help = "Self-hosted sandbox UUID or exact name; defaults to the only self-hosted sandbox set up on this machine"
    )]
    #[arg(long, env = "CLOUDTHINKER_OUTPOST_ID")]
    outpost: Option<String>,

    #[arg(help = "The folder you serve or plan to serve")]
    #[arg(long, default_value = ".")]
    workdir: PathBuf,

    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    json: bool,
}

#[cfg(unix)]
impl DoctorArgs {
    pub(super) fn outpost(&self) -> Option<&str> {
        self.outpost.as_deref()
    }

    pub(super) fn workdir(&self) -> &std::path::Path {
        &self.workdir
    }

    pub(super) fn json(&self) -> bool {
        self.json
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    #[arg(help = "Self-hosted sandbox UUID or exact name; omit it only with `--register`")]
    #[arg(long, env = "CLOUDTHINKER_OUTPOST_ID")]
    outpost: Option<String>,

    #[arg(help = "The one folder file tools are confined to; shell commands run here")]
    #[arg(long)]
    workdir: PathBuf,

    #[arg(help = "How many assignments this worker serves at once")]
    #[arg(long,default_value_t=4,value_parser=clap::value_parser!(u16).range(1..=32))]
    concurrency: u16,

    #[arg(help = "One-time registration reference from the install command")]
    #[arg(long, allow_hyphen_values = true)]
    register: Option<String>,

    #[arg(help = "Short display name for the served folder. Defaults to `<folder> · <hostname>`")]
    #[arg(long)]
    label: Option<String>,

    #[arg(
        help = "Pass this variable's value from the worker's own environment to shell commands. Give the name only, not NAME=VALUE; repeat for more"
    )]
    #[arg(long = "env", value_name = "NAME")]
    env: Vec<String>,

    #[arg(help = "Pass this shell's whole environment to shell commands")]
    #[arg(long)]
    inherit_env: bool,

    #[arg(
        help = "Serve a replaced folder at --workdir as a new folder for this self-hosted sandbox"
    )]
    #[arg(long)]
    reset_folder: bool,

    #[arg(help = "Print worker logs on stderr as plain text or as one JSON object per line")]
    #[arg(long, value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,

    #[arg(help = "Also print each file and shell step, for debugging")]
    #[arg(short, long)]
    verbose: bool,

    #[arg(help = "Serve /healthz and /metrics on this address, for example 127.0.0.1:9464")]
    #[arg(long)]
    health_addr: Option<SocketAddr>,

    #[arg(
        help = "Read the worker credential from this machine's worker store, as an installed service does"
    )]
    #[arg(long, hide = true)]
    stored_credential: bool,

    #[arg(
        help = "Run the worker as a background service that keeps running after you close this terminal"
    )]
    #[arg(
        long,
        conflicts_with_all = ["env", "inherit_env", "reset_folder", "log_format", "verbose", "health_addr", "stored_credential"]
    )]
    background: bool,
}

#[derive(Debug, Args)]
pub struct BgShimArgs {
    #[arg(help = "The task's private state directory, holding its command file")]
    #[arg(long)]
    pub task_dir: PathBuf,
    #[arg(help = "Stop the command after this many seconds")]
    #[arg(long)]
    pub timeout_secs: u64,
    #[arg(help = "Run the command inside the Landlock sandbox")]
    #[arg(long)]
    pub sandbox: bool,
    #[arg(
        help = "Let the sandboxed command read and run files beneath this path; repeat for more"
    )]
    #[arg(long, value_name = "PATH", requires = "sandbox")]
    pub read: Vec<PathBuf>,
    #[arg(
        help = "Let the sandboxed command read and write files beneath this path; repeat for more"
    )]
    #[arg(long, value_name = "PATH", requires = "sandbox")]
    pub write: Vec<PathBuf>,
    #[arg(help = "Run the command inside this session container instead of on this machine")]
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with = "sandbox",
        requires_all = ["container_runtime", "container_cwd"]
    )]
    pub container: Option<String>,
    #[arg(help = "The Docker program that reaches the session container")]
    #[arg(long, value_name = "PATH", requires = "container")]
    pub container_runtime: Option<PathBuf>,
    #[arg(help = "The folder inside the session container where the command starts")]
    #[arg(long, value_name = "PATH", requires = "container")]
    pub container_cwd: Option<PathBuf>,
    #[arg(help = "Pass this environment variable into the session container; repeat for more")]
    #[arg(long = "container-env", value_name = "KEY", requires = "container")]
    pub container_env: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SandboxExecArgs {
    #[arg(help = "Only check that this machine fully enforces the sandbox, then exit")]
    #[arg(long, conflicts_with_all = ["read", "write", "command"])]
    pub probe: bool,
    #[arg(help = "Let the command read and run files beneath this path; repeat for more")]
    #[arg(long, value_name = "PATH")]
    pub read: Vec<PathBuf>,
    #[arg(help = "Let the command read and write files beneath this path; repeat for more")]
    #[arg(long, value_name = "PATH")]
    pub write: Vec<PathBuf>,
    #[arg(help = "The program to run and its arguments, after `--`")]
    #[arg(last = true, required_unless_present = "probe")]
    pub command: Vec<std::ffi::OsString>,
}

#[derive(Serialize)]
struct OutpostOutput {
    target_id: Uuid,
    name: String,
    status: String,
}

pub async fn run(base_url: &str, workspace: Option<&str>, args: WorkerArgs) -> ExitCode {
    if let WorkerCommand::Doctor(args) = args.command {
        return doctor(base_url, args).await;
    }
    match execute(base_url, workspace, args).await {
        Ok(()) => ExitCode::Ok,
        Err(error) => exit::report(&error),
    }
}

#[cfg(unix)]
async fn doctor(base_url: &str, args: DoctorArgs) -> ExitCode {
    super::worker_doctor::run(base_url, args).await
}

#[cfg(not(unix))]
async fn doctor(_base_url: &str, _args: DoctorArgs) -> ExitCode {
    exit::report(&unsupported_platform())
}

async fn execute(base_url: &str, workspace: Option<&str>, args: WorkerArgs) -> CtResult<()> {
    match args.command {
        WorkerCommand::Doctor(_) => Ok(()),
        WorkerCommand::Start(args) => start(base_url, workspace, args).await,
        WorkerCommand::BgShim(args) => bg_shim(args).await,
        WorkerCommand::SandboxExec(args) => sandbox_exec(args),
        WorkerCommand::EgressProxy(args) => egress_proxy(args).await,
        WorkerCommand::Service { command } => worker_service::execute(base_url, workspace, command),
        WorkerCommand::Worktrees { command } => worktrees(base_url, command),
        WorkerCommand::Outpost {
            command: OutpostCommand::Create { name, shared, json },
        } => {
            let store = WorkerStore::open_default(base_url)?;
            let client = build_client(base_url, workspace)?;
            let created = client.create_outpost(&name, shared).await?;
            let boot =
                WorkerClient::exchange(base_url, &created.registration.reference, CLI_VERSION)
                    .await?;
            if created.target.target_id != Some(boot.target_id) {
                return Err(CtError::Protocol(
                    "worker registration target mismatch".into(),
                ));
            }
            store.save(&WorkerCredential {
                target_id: boot.target_id,
                name: created.target.name.clone(),
                token: boot.credential,
            })?;
            let human = output::outpost_created_line(&created.target.name, boot.target_id);
            let result = OutpostOutput {
                target_id: boot.target_id,
                name: created.target.name,
                status: "pending".into(),
            };
            output::emit_worker(&result, &human, json).map_err(CtError::Store)
        }
        WorkerCommand::Outpost {
            command: OutpostCommand::Ls { json },
        } => {
            let choices = build_client(base_url, workspace)?.list_outposts().await?;
            let choices: Vec<_> = choices
                .into_iter()
                .filter(|choice| choice.target_id.is_some())
                .collect();
            let human = output::outpost_list_text(&choices);
            output::emit_worker(&choices, &human, json).map_err(CtError::Store)
        }
        WorkerCommand::Outpost {
            command: OutpostCommand::Archive { outpost, json },
        } => {
            let client = build_client(base_url, workspace)?;
            let choices = client.list_outposts().await?;
            let choice = resolve(&choices, &outpost)?;
            let id = choice
                .target_id
                .ok_or_else(|| CtError::Usage("managed execution cannot be archived".into()))?;
            client.archive_outpost(id).await?;
            let human = output::outpost_archived_line(&choice.name);
            let result = OutpostOutput {
                target_id: id,
                name: choice.name.clone(),
                status: "archived".into(),
            };
            output::emit_worker(&result, &human, json).map_err(CtError::Store)
        }
        WorkerCommand::Status { outpost, json } => {
            let statuses = build_client(base_url, workspace)?
                .list_outpost_status()
                .await?;
            let choices: Vec<_> = statuses
                .iter()
                .map(|status| status.choice.clone())
                .collect();
            let target_id = resolve(&choices, &outpost)?.target_id;
            let status = statuses
                .iter()
                .find(|status| status.choice.target_id == target_id)
                .ok_or_else(|| CtError::Usage(OUTPOST_NOT_FOUND.into()))?;
            output::emit_worker(status, &output::outpost_status_text(status), json)
                .map_err(CtError::Store)
        }
    }
}

const OUTPOST_NOT_FOUND: &str =
    "outpost not found. List self-hosted sandboxes with `cloudthinker worker outpost ls`.";

fn resolve<'a>(
    choices: &'a [api::ExecutorChoicePublic],
    selector: &str,
) -> CtResult<&'a api::ExecutorChoicePublic> {
    let matches: Vec<_> = choices
        .iter()
        .filter(|c| {
            c.target_id.is_some()
                && (c.name == selector || c.target_id.is_some_and(|id| id.to_string() == selector))
        })
        .collect();
    match matches.as_slice() {
        [choice] => Ok(choice),
        [] => Err(CtError::Usage(OUTPOST_NOT_FOUND.into())),
        _ => Err(CtError::Usage(
            "self-hosted sandbox name is ambiguous; use its id. List ids with `cloudthinker worker outpost ls --json`."
                .into(),
        )),
    }
}

#[cfg(unix)]
fn default_label(workdir: &std::path::Path) -> Option<String> {
    let resolved = std::fs::canonicalize(workdir).ok();
    let folder = resolved
        .as_deref()
        .unwrap_or(workdir)
        .file_name()?
        .to_str()
        .map(label_safe)
        .filter(|name| !name.is_empty())?;
    Some(match hostname() {
        Some(host) => format!("{folder} · {host}"),
        None => folder,
    })
}

#[cfg(unix)]
fn label_safe(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| if ch == '/' || ch == '\\' { '-' } else { ch })
        .collect()
}

#[cfg(unix)]
fn hostname() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })?;
    Some(label_safe(&raw)).filter(|host| !host.is_empty())
}

#[cfg(unix)]
fn build_registration(
    identity: &crate::worker::config::WorkdirIdentity,
    concurrency: u16,
    label: Option<&str>,
    sandbox: &crate::worker::sandbox::Support,
    containers: bool,
) -> CtResult<api::RegisterWorkerRequest> {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let mut capabilities = vec![
        api::ExecutorCapability::FilesRead,
        api::ExecutorCapability::FilesWrite,
        api::ExecutorCapability::Shell,
        api::ExecutorCapability::Artifacts,
        api::ExecutorCapability::BackgroundShell,
    ];
    if crate::worker::worktree::git_supports_worktrees() {
        capabilities.push(api::ExecutorCapability::Worktree);
    }
    if sandbox.is_ready() {
        capabilities.push(api::ExecutorCapability::Sandbox);
    }
    if containers {
        capabilities.push(api::ExecutorCapability::ContainerIsolation);
    }
    Ok(api::RegisterWorkerRequest {
        worker_instance_id: Uuid::new_v4(),
        worker_installation_id: identity.installation_id,
        workdir_id: identity.workdir_id,
        protocol_version: 1
            .try_into()
            .map_err(|_| CtError::Protocol("invalid worker protocol".into()))?,
        max_assignments: u64::from(concurrency)
            .try_into()
            .map_err(|_| CtError::Usage("invalid worker concurrency".into()))?,
        os_arch: format!("{os}-{}", std::env::consts::ARCH)
            .parse()
            .map_err(|_| {
                CtError::Usage("worker requires Linux or macOS on x86_64 or aarch64".into())
            })?,
        capabilities,
        label: label.map(str::to_owned),
        repository: None,
    })
}

#[cfg(unix)]
async fn start(base_url: &str, workspace: Option<&str>, mut args: StartArgs) -> CtResult<()> {
    use crate::worker::{
        background::ShimImage,
        config::WorkdirIdentity,
        container::{Containers, Detection, Runtime},
        executor::WorkdirExecutor,
        runtime,
        sandbox::SandboxContext,
        shell,
        telemetry::{self, Fields, Level},
    };
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;
    let json_logs = args.log_format == LogFormat::Json;
    telemetry::init(json_logs, usize::from(args.concurrency), args.verbose);
    if !args.workdir.is_dir() {
        return Err(CtError::Usage(
            "--workdir must name an existing directory".into(),
        ));
    }
    let label = args.label.take().or_else(|| default_label(&args.workdir));
    if let Some(label) = label.as_deref()
        && (label.contains('/') || label.contains('\\') || label.chars().any(char::is_control))
    {
        return Err(CtError::Usage(
            "--label must be a short display name, not a path".into(),
        ));
    }
    let drift_profile = crate::worker::drift_runner::configured()?;
    if drift_profile.is_some() && (args.background || args.inherit_env || !args.env.is_empty()) {
        return Err(CtError::Usage(
            "Start the drift runner in the foreground with its configuration file.".into(),
        ));
    }
    let store = WorkerStore::open_default(base_url)?;
    let (credential, rotates) = resolve_credential(base_url, &store, &args).await?;
    if args.background {
        if !rotates {
            return Err(CtError::Usage(
                "--background needs a credential saved on this machine; start once with --register instead of CLOUDTHINKER_WORKER_TOKEN".into(),
            ));
        }
        return worker_service::background(
            base_url,
            workspace,
            worker_service::BackgroundRequest {
                target_id: credential.target_id,
                workdir: args.workdir,
                concurrency: args.concurrency,
                label,
            },
        );
    }
    if args.reset_folder {
        WorkdirIdentity::forget(&args.workdir, store.state_root())?;
    }
    let identity = Arc::new(WorkdirIdentity::open(
        &args.workdir,
        store.state_root(),
        credential.target_id,
    )?);
    let environment = shell::environment(&args.env, args.inherit_env)
        .map_err(|code| CtError::Usage(code.into()))?;
    let client = WorkerClient::new(base_url, &credential.token, CLI_VERSION)?;
    let sandbox = SandboxContext::detect(store.state_root(), &identity.path).await;
    let runtime = match Runtime::detect_async().await {
        Detection::Ready(runtime) => Some(runtime),
        Detection::Unavailable(_) => None,
    };
    let mut registration = build_registration(
        &identity,
        args.concurrency,
        label.as_deref(),
        &sandbox.support,
        runtime.is_some(),
    )?;
    if drift_profile.is_some() {
        registration.capabilities = vec![api::ExecutorCapability::Infra];
    }
    let containers = Containers::new(
        runtime,
        identity.installation_id,
        identity.workdir_id,
        &identity.state,
    );
    containers.remove_labelled().await;
    let shim = match std::env::current_exe() {
        Ok(path) => ShimImage::open(path, &environment).await,
        Err(error) => Err(error),
    }
    .map_err(|_| CtError::Store("worker executable unavailable".into()))?;
    if let Some(reason) = shim.refusal() {
        telemetry::emit(
            Level::Warn,
            "background_unavailable",
            Fields::default(),
            &format!("Background jobs are unavailable inside this service unit: {reason}"),
        );
    }
    let executor = Arc::new(
        WorkdirExecutor::new(
            identity,
            environment,
            vec![credential.token.clone()],
            shim,
            sandbox,
        )
        .with_containers(containers)
        .with_drift_profile(drift_profile),
    );
    let containers_executor = executor.clone();
    let rotation: Option<runtime::RotationHook> = rotates.then(|| {
        let rotator = Arc::new(Rotator {
            store,
            client: client.clone(),
            executor: executor.clone(),
            target_id: credential.target_id,
            name: credential.name.clone(),
            token: std::sync::Mutex::new(credential.token.clone()),
        });
        Arc::new(move || -> runtime::RotationFuture {
            let rotator = rotator.clone();
            Box::pin(async move { rotator.rotate().await })
        }) as runtime::RotationHook
    });
    let signals = runtime::Signals::default();
    let handler = signals.clone();
    let draining = executor.clone();
    let listen = |kind| {
        tokio::signal::unix::signal(kind)
            .map_err(|_| CtError::Protocol("worker signal handler unavailable".into()))
    };
    let mut term = listen(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = listen(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {_=interrupt.recv()=>{},_=term.recv()=>{}}
        telemetry::stopping(draining.running());
        handler.drain.cancel();
        tokio::select! {_=interrupt.recv()=>{},_=term.recv()=>{}}
        telemetry::emit(
            Level::Info,
            "worker_cancelling",
            Fields::default(),
            "Cancelling running operations.",
        );
        handler.abort.cancel();
    });
    let health_stop = CancellationToken::new();
    if let Some(address) = args.health_addr {
        let listener = telemetry::bind(address).await?;
        if !address.ip().is_loopback() {
            telemetry::emit(
                Level::Warn,
                "health_exposed",
                Fields::default(),
                "--health-addr is not a loopback address; /healthz and /metrics have no authentication.",
            );
        }
        telemetry::serve(listener, health_stop.clone());
    }
    if json_logs {
        telemetry::emit(Level::Info, "worker_serving", Fields::default(), "");
    } else {
        let name = if credential.name == worker_credentials::UNNAMED_OUTPOST {
            output::short_id(credential.target_id)
        } else {
            credential.name.clone()
        };
        output::print_worker_header(&output::WorkerHeader {
            name: &name,
            folder: &executor.identity.path,
            label: label.as_deref(),
            server: base_url,
            concurrency: args.concurrency,
            version: CLI_VERSION,
        });
    }
    let outcome = runtime::run(
        client,
        executor,
        registration,
        signals,
        credential.target_id,
        rotation,
    )
    .await;
    containers_executor.containers.shutdown().await;
    health_stop.cancel();
    if outcome.is_ok() {
        telemetry::stopped();
    }
    outcome
}

#[cfg(not(unix))]
async fn start(_base_url: &str, _workspace: Option<&str>, _args: StartArgs) -> CtResult<()> {
    Err(unsupported_platform())
}

#[cfg(unix)]
#[derive(Serialize)]
struct WorktreeRow {
    outpost_id: Uuid,
    #[serde(flatten)]
    worktree: crate::worker::worktree::Listed,
}

#[cfg(unix)]
#[derive(Serialize)]
struct PrunedRow {
    outpost_id: Uuid,
    #[serde(flatten)]
    pruned: crate::worker::worktree::Pruned,
}

#[cfg(unix)]
fn state_directories(store: &WorkerStore, outpost: Option<&str>) -> CtResult<Vec<(Uuid, PathBuf)>> {
    let wanted = match outpost {
        None => None,
        Some(selector) => Some(match Uuid::parse_str(selector) {
            Ok(id) => id,
            Err(_) => store.load(selector)?.target_id,
        }),
    };
    let mut found = Vec::new();
    let Ok(outposts) = std::fs::read_dir(store.state_root()) else {
        return Ok(found);
    };
    for entry in outposts.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        if wanted.is_some_and(|wanted| wanted != id) || !entry.path().is_dir() {
            continue;
        }
        let Ok(workdirs) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for workdir in workdirs.flatten() {
            if workdir.path().join("worktrees").is_dir() {
                found.push((id, workdir.path()));
            }
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(unix)]
fn worktrees(base_url: &str, command: WorktreesCommand) -> CtResult<()> {
    use crate::worker::worktree;
    let store = WorkerStore::open_default(base_url)?;
    match command {
        WorktreesCommand::Ls { outpost, json } => {
            let mut rows = Vec::new();
            for (outpost_id, state) in state_directories(&store, outpost.as_deref())? {
                rows.extend(
                    worktree::list(&state)
                        .into_iter()
                        .map(|worktree| WorktreeRow {
                            outpost_id,
                            worktree,
                        }),
                );
            }
            let human = if rows.is_empty() {
                "No worktrees on this machine.".to_owned()
            } else {
                rows.iter()
                    .map(|row| {
                        let record = &row.worktree.record;
                        output::terminal_text(&format!(
                            "{}  {}  from {}  {}  {}",
                            record.branch,
                            row.worktree.state,
                            record.base,
                            idle_text(record.last_used),
                            row.worktree.path.display()
                        ))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            output::emit_worker(&rows, &human, json).map_err(CtError::Store)
        }
        WorktreesCommand::Prune { outpost, json } => {
            let mut rows = Vec::new();
            for (outpost_id, state) in state_directories(&store, outpost.as_deref())? {
                rows.extend(
                    worktree::prune(&state, std::time::SystemTime::now(), worktree::MAX_IDLE)
                        .into_iter()
                        .map(|pruned| PrunedRow { outpost_id, pruned }),
                );
            }
            let human = if rows.is_empty() {
                "Nothing to prune. Only worktrees unused for 14 days are considered.".to_owned()
            } else {
                rows.iter()
                    .map(|row| {
                        output::terminal_text(&format!(
                            "{}  {}",
                            row.pruned.branch, row.pruned.outcome
                        ))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            output::emit_worker(&rows, &human, json).map_err(CtError::Store)
        }
    }
}

#[cfg(unix)]
fn idle_text(last_used: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!("used {}d ago", now.saturating_sub(last_used) / 86_400)
}

#[cfg(not(unix))]
fn worktrees(_base_url: &str, _command: WorktreesCommand) -> CtResult<()> {
    Err(unsupported_platform())
}

#[cfg(unix)]
async fn bg_shim(args: BgShimArgs) -> CtResult<()> {
    super::bg_shim::run(args).await
}

#[cfg(not(unix))]
async fn bg_shim(_args: BgShimArgs) -> CtResult<()> {
    Err(unsupported_platform())
}

#[cfg(unix)]
fn sandbox_exec(args: SandboxExecArgs) -> CtResult<()> {
    use crate::worker::sandbox;
    use std::os::unix::process::CommandExt;
    let refused = |error: sandbox::SandboxError| CtError::Usage(error.to_string());
    if args.probe {
        return sandbox::probe_self().map_err(refused);
    }
    let (program, arguments) = args
        .command
        .split_first()
        .ok_or_else(|| CtError::Usage("name the command to run after `--`".into()))?;
    crate::engine::crash::stop_tracking();
    sandbox::restrict(&args.read, &args.write).map_err(refused)?;
    let error = std::process::Command::new(program).args(arguments).exec();
    Err(CtError::Usage(format!(
        "the sandboxed command could not start: {error}"
    )))
}

#[cfg(not(unix))]
fn sandbox_exec(_args: SandboxExecArgs) -> CtResult<()> {
    Err(CtError::Usage("the sandbox needs Linux".into()))
}

#[derive(Debug, Args)]
pub struct EgressProxyArgs {
    #[arg(help = "Address and port to listen on")]
    #[arg(long)]
    pub listen: std::net::SocketAddr,
    #[arg(help = "File with one allowed host pattern per line")]
    #[arg(long)]
    pub allowlist_file: PathBuf,
    #[arg(help = "Destination port to allow; repeat for more (default 80 and 443)")]
    #[arg(long = "allow-port")]
    pub allow_port: Vec<u16>,
}

#[cfg(unix)]
async fn egress_proxy(args: EgressProxyArgs) -> CtResult<()> {
    crate::worker::egress_proxy::run(args.listen, args.allowlist_file, args.allow_port)
        .await
        .map_err(|error| CtError::Usage(format!("egress proxy failed: {error}")))
}

#[cfg(not(unix))]
async fn egress_proxy(_args: EgressProxyArgs) -> CtResult<()> {
    Err(unsupported_platform())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(name: &str, target_id: Option<Uuid>) -> api::ExecutorChoicePublic {
        api::ExecutorChoicePublic {
            availability: api::ExecutorAvailability::Available,
            capabilities: vec![api::ExecutorCapability::Shell],
            kind: if target_id.is_some() {
                api::ExecutorChoiceKind::Outpost
            } else {
                api::ExecutorChoiceKind::Managed
            },
            last_verified_at: None,
            name: name.to_owned(),
            scope: api::ExecutorScope::Personal,
            target_id,
            verification_error: None,
            git: false,
            head_branch: None,
            branches: Vec::new(),
            worktree_supported: false,
            cli_version: None,
            cli_version_status: None,
            workers_disabled: None,
            isolation: None,
            container_image: None,
            egress_allowlist: Vec::new(),
            ip_allowlist: Vec::new(),
            isolation_supported: false,
        }
    }

    #[test]
    fn ca_wo_21_resolve_matches_an_outpost_by_name_or_id() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let choices = vec![choice("build", Some(first)), choice("deploy", Some(second))];

        assert_eq!(resolve(&choices, "build").unwrap().target_id, Some(first));
        assert_eq!(
            resolve(&choices, &second.to_string()).unwrap().target_id,
            Some(second)
        );
    }

    #[test]
    fn ca_wo_21_resolve_rejects_an_unknown_or_ambiguous_selector() {
        let choices = vec![
            choice("build", Some(Uuid::from_u128(1))),
            choice("build", Some(Uuid::from_u128(2))),
        ];

        let ambiguous = resolve(&choices, "build").unwrap_err();
        assert!(
            matches!(&ambiguous, CtError::Usage(message) if message.contains("ambiguous") && message.contains("`cloudthinker worker outpost ls --json`")),
            "got {ambiguous:?}"
        );
        let missing = resolve(&choices, "release").unwrap_err();
        assert!(
            matches!(&missing, CtError::Usage(message) if message == OUTPOST_NOT_FOUND),
            "got {missing:?}"
        );
    }

    #[test]
    fn ca_wo_21_resolve_never_selects_managed_execution() {
        let choices = vec![choice("Managed", None)];

        assert!(matches!(
            resolve(&choices, "Managed"),
            Err(CtError::Usage(_))
        ));
    }
}
