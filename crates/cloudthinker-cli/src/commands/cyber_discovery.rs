use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::process::Stdio;
use std::time::Duration;

use cloudthinker_client::{
    CtClient, CtError, CyberDiscoveryArtifacts, CyberDiscoveryHealth, CyberDiscoveryManifest,
    CyberExecutionHost, CyberRunBrief, CyberRunResult, cyber_discovery_artifacts,
    cyber_discovery_auth_value, cyber_discovery_identity_manifest,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::cyber_config::CyberConfigSnapshot;
use crate::engine::private_fs::{
    create_private_dir, open_nofollow, open_private_file,
    write_private_file_atomic as write_private_file,
};
use crate::engine::{exit, exit::ExitCode, output};

mod runtime_supervisor;

pub(super) const RUNTIME_BYTES: &[u8] = include_bytes!("../../runtime/cyber-discovery.pyz");
const MAX_CONTEXT_ENTRIES: usize = 20_000;
const MAX_CONTEXT_DEPTH: usize = 64;
const MAX_CONTEXT_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_CONTEXT_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
const MAX_IDENTITIES: usize = 20;
const ATTEMPT_RECORD: &str = "attempt.json";
const PYTHON_RUNTIME_PROBE: &str = "import sys\nif sys.version_info < (3, 10):\n    raise SystemExit(69)\nsys.path.insert(0, sys.argv[1])\nfrom cyber_discovery_schema import VERSION\nprint(VERSION)\n";
const PYTHON_VERSION_UNSUPPORTED_EXIT: i32 = 69;
const PYTHON_REQUIRED: &str =
    "local discovery requires Python 3.10 or newer; see `cloudthinker cyber doctor`";

#[derive(Debug)]
pub(super) enum Fail {
    Usage(String),
    Job(String),
    Client(CtError),
}

impl From<CtError> for Fail {
    fn from(error: CtError) -> Self {
        Self::Client(error)
    }
}

impl Fail {
    fn report(self) -> ExitCode {
        match self {
            Self::Usage(message) => {
                output::eprintln_error(&message);
                ExitCode::Usage
            }
            Self::Job(message) => {
                output::eprintln_error(&message);
                ExitCode::JobFailed
            }
            Self::Client(error) => exit::report(&error),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct AttemptInputs {
    version: u64,
    max_urls: u64,
    timeout: u64,
    repo_path: Option<PathBuf>,
    context: Vec<(String, String)>,
    identities: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct AttemptRecord {
    inputs: AttemptInputs,
    runner_succeeded: bool,
}

struct Outcome {
    health: CyberDiscoveryHealth,
    artifacts: CyberDiscoveryArtifacts,
    path: PathBuf,
    runner_succeeded: bool,
}

struct RunLock(File);

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

struct RunRoots {
    root: PathBuf,
    runtime: PathBuf,
    _lock: RunLock,
}

#[derive(Serialize)]
struct DiscoveryOutput<'a> {
    run_id: Uuid,
    health: &'a CyberDiscoveryHealth,
    artifacts: String,
    context_limits: Vec<String>,
}

#[derive(Serialize)]
struct LocalWorkspaceManifest {
    version: u8,
    run_id: Uuid,
    app_id: Uuid,
    conversation_id: Uuid,
    workspace_root: String,
    evidence_root: String,
    workflow_root: String,
}

pub(super) fn prepare_local_workspace(
    run_id: Uuid,
    app_id: Uuid,
    conversation_id: Uuid,
) -> Result<cloudthinker_client::LocalCyberWorkspace, String> {
    let run_root = state_root()?.join(run_id.to_string());
    prepare_local_workspace_at(&run_root, run_id, app_id, conversation_id)
}

fn prepare_local_workspace_at(
    run_root: &Path,
    run_id: Uuid,
    app_id: Uuid,
    conversation_id: Uuid,
) -> Result<cloudthinker_client::LocalCyberWorkspace, String> {
    let workspace = run_root.join("workspace");
    let evidence = workspace.join("evidence");
    let workflow = workspace.join("workflow");
    for directory in [
        run_root,
        workspace.as_path(),
        evidence.as_path(),
        workflow.as_path(),
    ] {
        create_private_dir(directory)?;
    }
    let manifest = workspace.join("manifest.json");
    let paths = cloudthinker_client::LocalCyberWorkspace {
        workspace_root: workspace.display().to_string(),
        evidence_root: evidence.display().to_string(),
        workflow_root: workflow.display().to_string(),
        manifest: manifest.display().to_string(),
    };
    let value = LocalWorkspaceManifest {
        version: 1,
        run_id,
        app_id,
        conversation_id,
        workspace_root: paths.workspace_root.clone(),
        evidence_root: paths.evidence_root.clone(),
        workflow_root: paths.workflow_root.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|error| format!("cannot encode local Cyber workspace manifest: {error}"))?;
    write_private_file(&manifest, &bytes)?;
    Ok(paths)
}

pub async fn discover(
    base_url: &str,
    workspace: Option<&str>,
    run_id: Uuid,
    max_urls: u64,
    timeout: u64,
    json: bool,
) -> ExitCode {
    discover_run(base_url, workspace, run_id, max_urls, timeout, json)
        .await
        .unwrap_or_else(Fail::report)
}

async fn discover_run(
    base_url: &str,
    workspace: Option<&str>,
    run_id: Uuid,
    max_urls: u64,
    timeout: u64,
    json: bool,
) -> Result<ExitCode, Fail> {
    if !(1..=20_000).contains(&max_urls) || !(1..=720).contains(&timeout) {
        return Err(Fail::Usage(
            "discovery bounds are max-urls 1..20000 and timeout 1..720 seconds".into(),
        ));
    }
    let client = super::build_client(base_url, workspace)?;
    let run = client.cyber_get_run(run_id).await?;
    if run.execution_host != CyberExecutionHost::Local || run.result != CyberRunResult::Running {
        return Err(Fail::Usage(
            "discovery requires a RUNNING local Cyber run".into(),
        ));
    }
    let conversation_id = run.conversation_id.ok_or_else(|| {
        Fail::Usage(
            "bind this local run to the current CloudThinker session before discovery".into(),
        )
    })?;
    let brief = client.cyber_bind_run(run_id, conversation_id).await?;
    if brief.run_id != run_id
        || brief.execution_host != CyberExecutionHost::Local
        || brief.result != CyberRunResult::Running
    {
        return Err(Fail::Job(
            "CloudThinker returned a different or non-running local run brief".into(),
        ));
    }
    if brief.targets.len() != 1 {
        return Err(Fail::Usage(
            "the embedded discovery runtime currently supports exactly one frozen run target"
                .into(),
        ));
    }
    let roots = RunRoots::open(run_id).map_err(Fail::Job)?;
    ensure_runtime(&roots.runtime).map_err(Fail::Job)?;
    let directories = super::cyber_doctor::installed_tool_directories().map_err(Fail::Job)?;
    let mut environment = child_environment(child_path(directories).map_err(Fail::Job)?);
    let ca_file = roots.root.join("trusted-roots.pem");
    write_private_file(
        &ca_file,
        cloudthinker_client::trusted_roots_pem().as_bytes(),
    )
    .map_err(Fail::Job)?;
    environment.insert(
        "CT_CYBER_DISCOVERY_CA_FILE".into(),
        ca_file.into_os_string(),
    );
    let version = probe_runtime_version(&roots.runtime, &environment).await?;
    let config = CyberConfigSnapshot::load();
    let inputs = AttemptInputs::new(&config, version, max_urls, timeout)?;
    let outcome = match try_reuse_latest(run_id, &roots, &environment, &inputs).await {
        Some(outcome) => outcome,
        None => run_attempt(&client, &brief, &roots, &environment, &config, inputs).await?,
    };
    match cloudthinker_client::ensure_run_running(&client, run_id).await {
        Ok(()) => {}
        Err(CtError::Protocol(_)) => {
            return Err(Fail::Job(
                "local Cyber run stopped before discovery evidence could be uploaded".into(),
            ));
        }
        Err(error) => return Err(error.into()),
    }
    client
        .cyber_publish_discovery(run_id, outcome.artifacts)
        .await
        .map_err(|error| match error {
            CtError::Usage(message) => Fail::Job(message),
            error => Fail::Client(error),
        })?;
    let result = DiscoveryOutput {
        run_id,
        health: &outcome.health,
        artifacts: outcome.path.display().to_string(),
        context_limits: config
            .context_items()
            .into_iter()
            .filter(|(_, source)| is_url(source))
            .map(|(label, _)| format!("context `{label}` is a URL reference; save relevant material locally to include it"))
            .collect(),
    };
    let rendered = if json {
        output::emit_json(&result)
    } else {
        render_health(&result)
    };
    rendered.map_err(Fail::Job)?;
    Ok(
        if !outcome.runner_succeeded || outcome.health.overall_state == "FAILED" {
            ExitCode::JobFailed
        } else {
            ExitCode::Ok
        },
    )
}

fn is_url(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

impl AttemptInputs {
    fn new(
        config: &CyberConfigSnapshot,
        version: u64,
        max_urls: u64,
        timeout: u64,
    ) -> Result<Self, Fail> {
        let cwd = std::env::current_dir()
            .map_err(|error| Fail::Job(format!("cannot read the current directory: {error}")))?;
        let repo_path = match config.resolved_values().get("repo_path") {
            Some(configured) => {
                let path = cwd.join(configured);
                let canonical = path.canonicalize().map_err(|error| {
                    Fail::Usage(format!(
                        "configured Cyber repo_path cannot be read at {}: {error}",
                        path.display()
                    ))
                })?;
                if !canonical.is_dir() {
                    return Err(Fail::Usage(format!(
                        "configured Cyber repo_path is not a directory: {}",
                        canonical.display()
                    )));
                }
                Some(canonical)
            }
            None => config
                .effective_values()
                .get("repo_path")
                .map(|path| cwd.join(path))
                .filter(|path| path.is_dir())
                .and_then(|path| path.canonicalize().ok()),
        };
        let context = config
            .context_items()
            .into_iter()
            .map(|(label, source)| {
                let source = if is_url(&source) {
                    source
                } else {
                    cwd.join(source).display().to_string()
                };
                (label, source)
            })
            .collect();
        let identities = config
            .auth_identities()
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        Ok(Self {
            version,
            max_urls,
            timeout,
            repo_path,
            context,
            identities,
        })
    }
}

async fn run_attempt(
    client: &CtClient,
    brief: &CyberRunBrief,
    roots: &RunRoots,
    environment: &BTreeMap<OsString, OsString>,
    config: &CyberConfigSnapshot,
    inputs: AttemptInputs,
) -> Result<Outcome, Fail> {
    let attempt_id = Uuid::new_v4();
    let attempt = roots.root.join(format!("attempt-{attempt_id}"));
    let context_dir = attempt.join("context");
    let discovery_dir = attempt.join("discovery");
    let manifest_path = attempt.join("manifest.json");
    for directory in [&attempt, &context_dir, &discovery_dir] {
        create_private_dir(directory).map_err(Fail::Job)?;
    }
    let (mut context_entries, mut context_budget) = (0usize, 0u64);
    for (index, (label, source)) in inputs.context.iter().enumerate() {
        if is_url(source) {
            eprintln!(
                "discovery context `{label}` is a URL reference; save relevant material locally to include it"
            );
            continue;
        }
        let source = Path::new(source);
        if !source.exists() {
            return Err(Fail::Usage(format!(
                "Cyber context `{label}` does not exist at {}",
                source.display()
            )));
        }
        copy_context_entry(
            source,
            &context_dir.join(format!("context-{index}")),
            &mut context_entries,
            &mut context_budget,
            0,
        )
        .map_err(Fail::Usage)?;
    }
    if inputs.identities.len() > MAX_IDENTITIES {
        return Err(Fail::Usage(format!(
            "local discovery supports at most {MAX_IDENTITIES} configured Cyber identities"
        )));
    }
    let mut run_environment = environment.clone();
    let mut identity_refs = Vec::new();
    for (index, label) in inputs.identities.iter().enumerate() {
        let (name, value) = config
            .probe_auth_header(Some(label))
            .map_err(Fail::Usage)?
            .ok_or_else(|| {
                Fail::Usage(format!(
                    "Cyber identity `{label}` has no authentication header"
                ))
            })?;
        let auth = cyber_discovery_auth_value(&format!("{name}: {value}")).map_err(Fail::Usage)?;
        let child_env = format!("CT_CYBER_DISCOVERY_AUTH_{index}");
        run_environment.insert(OsString::from(&child_env), OsString::from(auth));
        identity_refs.push((label.clone(), child_env));
    }
    run_environment.insert(
        OsString::from("CYBER_IDENTITIES_JSON"),
        OsString::from(cyber_discovery_identity_manifest(&identity_refs)),
    );
    let workspace_dir = match &inputs.repo_path {
        Some(path) => path.clone(),
        None => std::env::current_dir()
            .map_err(|error| Fail::Job(format!("cannot read the current directory: {error}")))?,
    };
    let manifest = CyberDiscoveryManifest {
        version: inputs.version,
        run_id: brief.run_id,
        targets: brief.targets.clone(),
        frameworks: brief.frameworks.clone(),
        mode: brief.mode.clone(),
        intensity: brief.intensity.clone(),
        context_dir: context_dir.display().to_string(),
        workspace_dir: workspace_dir.display().to_string(),
        repository_roots: inputs
            .repo_path
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        identity_labels: inputs.identities.clone(),
        repository_available: inputs.repo_path.is_some(),
    };
    write_private_file(
        &manifest_path,
        manifest.to_json().map_err(Fail::Job)?.as_bytes(),
    )
    .map_err(Fail::Job)?;
    let run_output = runtime_supervisor::invoke(
        &roots.runtime,
        &[
            "run".into(),
            "--manifest".into(),
            manifest_path.clone().into_os_string(),
            "--discovery-dir".into(),
            discovery_dir.clone().into_os_string(),
            "--max-urls".into(),
            inputs.max_urls.to_string().into(),
            "--timeout".into(),
            inputs.timeout.to_string().into(),
        ],
        &run_environment,
        Duration::from_secs(inputs.timeout.saturating_add(30)),
        Some((client, brief.run_id)),
    )
    .await?;
    let runner_succeeded = run_output.status.success();
    if !attempt_is_valid(&roots.runtime, &attempt, environment).await {
        let detail = if runner_succeeded {
            "embedded discovery did not produce a canonically valid report"
        } else {
            "embedded discovery failed before producing a canonically valid report"
        };
        return Err(Fail::Job(format!(
            "{detail}; attempt retained at {}: {}",
            attempt.display(),
            String::from_utf8_lossy(&run_output.stderr)
        )));
    }
    let (health, artifacts) =
        cyber_discovery_artifacts(brief.run_id, &discovery_dir).map_err(Fail::Job)?;
    let record = serde_json::to_vec(&AttemptRecord {
        inputs,
        runner_succeeded,
    })
    .map_err(|error| Fail::Job(format!("cannot encode discovery attempt record: {error}")))?;
    write_private_file(&attempt.join(ATTEMPT_RECORD), &record).map_err(Fail::Job)?;
    write_private_file(
        &roots.root.join("latest"),
        attempt_id.to_string().as_bytes(),
    )
    .map_err(Fail::Job)?;
    Ok(Outcome {
        health,
        artifacts,
        path: discovery_dir,
        runner_succeeded,
    })
}

async fn try_reuse_latest(
    run_id: Uuid,
    roots: &RunRoots,
    environment: &BTreeMap<OsString, OsString>,
    inputs: &AttemptInputs,
) -> Option<Outcome> {
    let latest = fs::read_to_string(roots.root.join("latest")).ok()?;
    let attempt = roots
        .root
        .join(format!("attempt-{}", Uuid::parse_str(latest.trim()).ok()?));
    let record: AttemptRecord =
        serde_json::from_slice(&fs::read(attempt.join(ATTEMPT_RECORD)).ok()?).ok()?;
    if record.inputs != *inputs
        || !record.runner_succeeded
        || !attempt_is_valid(&roots.runtime, &attempt, environment).await
    {
        return None;
    }
    let path = attempt.join("discovery");
    let (health, artifacts) = cyber_discovery_artifacts(run_id, &path).ok()?;
    (health.overall_state != "FAILED").then_some(Outcome {
        health,
        artifacts,
        path,
        runner_succeeded: record.runner_succeeded,
    })
}

async fn probe_runtime_version(
    runtime: &Path,
    environment: &BTreeMap<OsString, OsString>,
) -> Result<u64, Fail> {
    let output = runtime_supervisor::invoke_python(
        &[
            "-I".into(),
            "-c".into(),
            PYTHON_RUNTIME_PROBE.into(),
            runtime.as_os_str().to_os_string(),
        ],
        environment,
        Duration::from_secs(10),
        None,
        PYTHON_REQUIRED,
    )
    .await?;
    if output.status.code() == Some(PYTHON_VERSION_UNSUPPORTED_EXIT) {
        return Err(Fail::Job(PYTHON_REQUIRED.into()));
    }
    if !output.status.success() {
        return Err(Fail::Job(
            "embedded discovery runtime version probe failed".into(),
        ));
    }
    std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .ok_or_else(|| Fail::Job("embedded discovery runtime returned an invalid version".into()))
}

async fn attempt_is_valid(
    runtime: &Path,
    attempt: &Path,
    environment: &BTreeMap<OsString, OsString>,
) -> bool {
    let output = runtime_supervisor::invoke(
        runtime,
        &[
            "validate".into(),
            "--manifest".into(),
            attempt.join("manifest.json").into_os_string(),
            "--report".into(),
            attempt
                .join("discovery")
                .join("report.full.json")
                .into_os_string(),
        ],
        environment,
        Duration::from_secs(30),
        None,
    )
    .await;
    matches!(output, Ok(output) if output.status.success())
}

fn child_path(mut directories: Vec<PathBuf>) -> Result<OsString, String> {
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    std::env::join_paths(directories)
        .map_err(|error| format!("could not construct discovery PATH: {error}"))
}

fn child_environment(path: OsString) -> BTreeMap<OsString, OsString> {
    let mut environment = BTreeMap::from([(OsString::from("PATH"), path)]);
    for name in ["HOME", "LANG", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            environment.insert(OsString::from(name), value);
        }
    }
    environment
        .entry(OsString::from("TMPDIR"))
        .or_insert_with(|| std::env::temp_dir().into_os_string());
    environment
}

fn ensure_runtime(path: &Path) -> Result<(), String> {
    if fs::read(path).ok().as_deref() == Some(RUNTIME_BYTES) {
        return Ok(());
    }
    write_private_file(path, RUNTIME_BYTES)
}

impl RunRoots {
    fn open(run_id: Uuid) -> Result<Self, String> {
        let root = state_root()?.join(run_id.to_string());
        Self::open_at(root)
    }

    fn open_at(root: PathBuf) -> Result<Self, String> {
        create_private_dir(&root)?;
        let lock_path = root.join("run.lock");
        let lock_file = open_private_file(&lock_path)?;
        lock_file
            .try_lock_exclusive()
            .map_err(|_| "another discovery command is active for this run".to_string())?;
        Ok(Self {
            runtime: root.join("cyber-discovery.pyz"),
            root,
            _lock: RunLock(lock_file),
        })
    }
}

fn state_root() -> Result<PathBuf, String> {
    let root = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|path| path.join(".local/state"))
        })
        .ok_or_else(|| "could not resolve the local CloudThinker state directory".to_string())?;
    let root = root.join("cloudthinker").join("cyber").join("runs");
    create_private_dir(&root)?;
    Ok(root)
}

fn copy_context_entry(
    source: &Path,
    destination: &Path,
    entry_count: &mut usize,
    total_bytes: &mut u64,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_CONTEXT_DEPTH || *entry_count >= MAX_CONTEXT_ENTRIES {
        return Err("Cyber context exceeds the local entry-count or depth limit".into());
    }
    *entry_count += 1;
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("cannot inspect Cyber context {}: {error}", source.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Cyber context symlink is not supported: {}",
            source.display()
        ));
    }
    if metadata.is_file() {
        let stage_error = |error: std::io::Error| {
            format!("cannot stage Cyber context {}: {error}", source.display())
        };
        let mut file = open_nofollow(OpenOptions::new().read(true), source).map_err(stage_error)?;
        let opened = file.metadata().map_err(stage_error)?;
        if !opened.is_file() {
            return Err(format!(
                "Cyber context is not a regular file: {}",
                source.display()
            ));
        }
        let bytes = opened.len();
        if bytes > MAX_CONTEXT_FILE_BYTES
            || total_bytes.saturating_add(bytes) > MAX_CONTEXT_TOTAL_BYTES
        {
            return Err(format!(
                "Cyber context exceeds the local staging limit at {}",
                source.display()
            ));
        }
        create_private_dir(destination)?;
        let filename = source
            .file_name()
            .ok_or_else(|| format!("Cyber context file has no filename: {}", source.display()))?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut staged =
            open_nofollow(&mut options, &destination.join(filename)).map_err(stage_error)?;
        let copied = std::io::copy(&mut std::io::Read::take(&mut file, bytes), &mut staged)
            .map_err(stage_error)?;
        *total_bytes += copied;
        return Ok(());
    }
    if metadata.is_dir() {
        create_private_dir(destination)?;
        for entry in fs::read_dir(source)
            .map_err(|error| format!("cannot read Cyber context {}: {error}", source.display()))?
        {
            let entry =
                entry.map_err(|error| format!("cannot read Cyber context entry: {error}"))?;
            let destination = if entry
                .file_type()
                .map_err(|error| format!("cannot inspect Cyber context entry: {error}"))?
                .is_dir()
            {
                destination.join(entry.file_name())
            } else {
                destination.to_path_buf()
            };
            copy_context_entry(
                &entry.path(),
                &destination,
                entry_count,
                total_bytes,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

fn render_health(result: &DiscoveryOutput<'_>) -> Result<(), String> {
    let mut lines = vec![
        format!("run        {}", result.run_id),
        format!(
            "discovery  {} ({} candidates)",
            output::terminal_text(&result.health.overall_state),
            result.health.total_candidates
        ),
        format!("artifacts  {}", output::terminal_text(&result.artifacts)),
    ];
    for collector in &result.health.collector_results {
        lines.push(format!(
            "collector  {}  {}  {}",
            output::terminal_text(&collector.collector),
            output::terminal_text(&collector.state),
            output::terminal_text(&collector.reason)
        ));
    }
    for blind_spot in &result.health.blind_spots {
        lines.push(format!("blind spot  {}", output::terminal_text(blind_spot)));
    }
    for limit in &result.context_limits {
        lines.push(format!("context    {}", output::terminal_text(limit)));
    }
    output::print_lines(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    async fn assert_processes_terminated(pids: &[u32], description: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let alive = pids.iter().find_map(|pid| {
                let status = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .unwrap();
                let process_state = String::from_utf8_lossy(&status.stdout);
                (!process_state.trim().is_empty() && !process_state.trim_start().starts_with('Z'))
                    .then_some((*pid, process_state.trim().to_owned()))
            });
            let Some((pid, process_state)) = alive else {
                return;
            };
            if std::time::Instant::now() >= deadline {
                let diagnostic = std::process::Command::new("ps")
                    .args(["-o", "stat=,wchan=", "-p", &pid.to_string()])
                    .output()
                    .unwrap();
                let proc_status = fs::read_to_string(format!("/proc/{pid}/status"))
                    .unwrap_or_else(|error| format!("unavailable: {error}"));
                let pending_signals = proc_status
                    .lines()
                    .filter(|line| line.starts_with("SigPnd:") || line.starts_with("ShdPnd:"))
                    .collect::<Vec<_>>()
                    .join("; ");
                panic!(
                    "{description} survived cancellation; pid={pid}; initial_state={process_state}; ps={}; pending_signals={pending_signals}",
                    String::from_utf8_lossy(&diagnostic.stdout).trim()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    struct DescendantCleanup(Vec<u32>);

    #[cfg(unix)]
    impl Drop for DescendantCleanup {
        fn drop(&mut self) {
            for pid in &self.0 {
                if let Ok(pid) = i32::try_from(*pid)
                    && let Some(pid) = rustix::process::Pid::from_raw(pid)
                {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                }
            }
        }
    }

    #[test]
    fn context_file_keeps_its_extension_and_missing_or_symlink_inputs_fail() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("openapi.yaml");
        fs::write(&source, "openapi: 3.1.0").unwrap();
        let destination = root.path().join("context-0");
        let mut count = 0;
        let mut bytes = 0;
        copy_context_entry(&source, &destination, &mut count, &mut bytes, 0).unwrap();
        assert_eq!(
            fs::read(destination.join("openapi.yaml")).unwrap(),
            b"openapi: 3.1.0"
        );
        assert!(
            copy_context_entry(
                &root.path().join("missing.yaml"),
                &destination,
                &mut count,
                &mut bytes,
                0
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.path().join("linked.yaml");
            symlink(&source, &link).unwrap();
            assert!(copy_context_entry(&link, &destination, &mut count, &mut bytes, 0).is_err());
        }
    }

    #[test]
    fn run_lock_excludes_a_second_process_and_releases_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("run-state");
        let first = RunRoots::open_at(root.clone()).unwrap();
        assert!(RunRoots::open_at(root.clone()).is_err());
        drop(first);
        assert!(RunRoots::open_at(root).is_ok());
    }

    #[test]
    fn run_workspace_reopens_without_losing_partial_artifacts() {
        let directory = tempfile::tempdir().unwrap();
        let run_id = Uuid::from_u128(1);
        let app_id = Uuid::from_u128(2);
        let conversation_id = Uuid::from_u128(3);
        let run_root = directory.path().join(run_id.to_string());
        let first = prepare_local_workspace_at(&run_root, run_id, app_id, conversation_id).unwrap();
        let candidate = Path::new(&first.evidence_root)
            .join("findings/candidates/open")
            .join("candidate.md");
        let report = Path::new(&first.evidence_root)
            .join("output")
            .join("report.pdf");
        fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(&candidate, "draft finding").unwrap();
        fs::write(&report, b"partial report").unwrap();
        fs::write(
            Path::new(&first.workflow_root).join("journal.jsonl"),
            "stage=scan\n",
        )
        .unwrap();

        let resumed =
            prepare_local_workspace_at(&run_root, run_id, app_id, conversation_id).unwrap();

        assert_eq!(first.workspace_root, resumed.workspace_root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                run_root.as_path(),
                Path::new(&resumed.workspace_root),
                Path::new(&resumed.evidence_root),
                Path::new(&resumed.workflow_root),
            ] {
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        assert_eq!(fs::read(candidate).unwrap(), b"draft finding");
        assert_eq!(fs::read(report).unwrap(), b"partial report");
        assert_eq!(
            fs::read(Path::new(&resumed.workflow_root).join("journal.jsonl")).unwrap(),
            b"stage=scan\n"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(resumed.manifest).unwrap()).unwrap();
        assert_eq!(manifest["run_id"], run_id.to_string());
        assert_eq!(manifest["app_id"], app_id.to_string());
        assert_eq!(manifest["conversation_id"], conversation_id.to_string());
        assert_eq!(manifest["workspace_root"], resumed.workspace_root);
        assert_eq!(manifest["evidence_root"], resumed.evidence_root);
        assert_eq!(manifest["workflow_root"], resumed.workflow_root);
        assert!(manifest.get("memory_root").is_none());
    }

    #[test]
    fn a_later_run_keeps_its_workspace_separate_from_the_prior_run() {
        let directory = tempfile::tempdir().unwrap();
        let prior = prepare_local_workspace_at(
            &directory.path().join(Uuid::from_u128(1).to_string()),
            Uuid::from_u128(1),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
        )
        .unwrap();
        let later = prepare_local_workspace_at(
            &directory.path().join(Uuid::from_u128(2).to_string()),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(5),
        )
        .unwrap();
        fs::write(Path::new(&prior.evidence_root).join("partial.txt"), "keep").unwrap();

        assert_ne!(prior.workspace_root, later.workspace_root);
        assert_eq!(
            fs::read(Path::new(&prior.evidence_root).join("partial.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn context_directory_preserves_relative_layout() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("schemas")).unwrap();
        fs::write(source.join("openapi.yaml"), "openapi: 3.1.0").unwrap();
        fs::write(source.join("schemas/model.yaml"), "type: object").unwrap();
        let destination = root.path().join("staged");
        copy_context_entry(&source, &destination, &mut 0, &mut 0, 0).unwrap();
        assert!(destination.join("openapi.yaml").is_file());
        assert!(destination.join("schemas/model.yaml").is_file());
    }

    #[test]
    fn context_staging_bounds_empty_directories_and_depth() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let destination = root.path().join("staged");
        let mut entries = 20_000;
        let mut bytes = 0;
        assert!(copy_context_entry(&source, &destination, &mut entries, &mut bytes, 0).is_err());
        let mut deepest = source.clone();
        for _ in 0..65 {
            deepest = deepest.join("nested");
        }
        fs::create_dir_all(deepest).unwrap();
        entries = 0;
        assert!(copy_context_entry(&source, &destination, &mut entries, &mut bytes, 0).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_child_runs_in_its_own_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.py");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let environment = child_environment(inherited_path);
        fs::write(&path, "import os; print(os.getpid(), os.getpgrp())\n").unwrap();
        let output =
            runtime_supervisor::invoke(&path, &[], &environment, Duration::from_secs(5), None)
                .await
                .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut identity = stdout.split_whitespace();
        let process_id = identity.next().unwrap();
        let process_group = identity.next().unwrap();
        assert_eq!(process_group, process_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_timeout_returns_timeout_without_a_child_readiness_dependency() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.py");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let environment = child_environment(inherited_path);
        fs::write(&path, "import time; time.sleep(30)\n").unwrap();

        let error =
            runtime_supervisor::invoke(&path, &[], &environment, Duration::from_millis(100), None)
                .await
                .err()
                .expect("runtime deadline should be reported");

        assert!(matches!(error, Fail::Client(CtError::Timeout(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_terminates_descendants_in_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let root_path = directory.path().join("runtime.py");
        let child_path = directory.path().join("child.py");
        let child_pid_path = directory.path().join("child.pid");
        let grandchild_pid_path = directory.path().join("grandchild.pid");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let environment = child_environment(inherited_path);
        fs::write(
            &child_path,
            "import os, subprocess, sys, time\ngrandchild = subprocess.Popen(['sleep', '30'])\ntemporary = sys.argv[1] + '.tmp'\nwith open(temporary, 'w') as output: output.write(str(grandchild.pid))\nos.replace(temporary, sys.argv[1])\ntime.sleep(30)\n",
        )
        .unwrap();
        fs::write(
            &root_path,
            format!(
                "import os, subprocess, sys, time\nchild = subprocess.Popen([sys.executable, {:?}, {:?}])\ntemporary = {:?} + '.tmp'\nwith open(temporary, 'w') as output: output.write(str(child.pid))\nos.replace(temporary, {:?})\ntime.sleep(30)\n",
                child_path.display().to_string(),
                grandchild_pid_path.display().to_string(),
                child_pid_path.display().to_string(),
                child_pid_path.display().to_string()
            ),
        )
        .unwrap();

        let mut child = tokio::process::Command::new("python3")
            .arg("-I")
            .arg(&root_path)
            .env_clear()
            .envs(&environment)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut cleanup = DescendantCleanup(Vec::new());
        let child_pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = fs::read_to_string(&child_pid_path) {
                    break pid.trim().parse::<u32>().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runtime child should publish its pid");
        cleanup.0.push(child_pid);
        let grandchild_pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = fs::read_to_string(&grandchild_pid_path) {
                    break pid.trim().parse::<u32>().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runtime grandchild should publish its pid");
        cleanup.0.push(grandchild_pid);

        runtime_supervisor::stop_runtime_process(&mut child).await;

        assert_processes_terminated(&[child_pid, grandchild_pid], "process group descendants")
            .await;
    }

    #[tokio::test]
    async fn streamed_stderr_redacts_secrets_split_across_reads() {
        use tokio::io::AsyncWriteExt;
        let auth = cyber_discovery_auth_value("Authorization: Bearer ultra-secret-token").unwrap();
        let (mut writer, reader) = tokio::io::duplex(128);
        let task = tokio::spawn(runtime_supervisor::stream_stderr(reader, 1024, vec![auth]));
        writer
            .write_all(b"collector saw Bearer ultra-")
            .await
            .unwrap();
        writer.write_all(b"secret-token\n").await.unwrap();
        drop(writer);
        let tail = task.await.unwrap().unwrap();
        let tail = String::from_utf8(tail).unwrap();
        assert!(!tail.contains("ultra-secret-token"));
        assert!(tail.contains("[redacted]"));
    }

    #[tokio::test]
    async fn overlong_stderr_line_is_replaced_without_exposing_prefix() {
        use tokio::io::AsyncWriteExt;
        let auth = cyber_discovery_auth_value("Authorization: Bearer super-secret-token").unwrap();
        let (mut writer, reader) = tokio::io::duplex(128);
        let task = tokio::spawn(runtime_supervisor::stream_stderr(reader, 64, vec![auth]));
        writer.write_all(&[b'x'; 50]).await.unwrap();
        writer
            .write_all(b"Bearer super-secret-token\n")
            .await
            .unwrap();
        drop(writer);
        let tail = task.await.unwrap().unwrap();
        let tail = String::from_utf8(tail).unwrap();
        assert!(!tail.contains("Bearer sup"));
        assert!(!tail.contains("super-secret-token"));
        assert!(tail.contains("[discovery progress line exceeded limit]"));
    }
}
