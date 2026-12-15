use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use cloudthinker_client::auth::worker_store::{private_directory, write_private};
use cloudthinker_client::worker_types as api;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::shell::{TailBuffer, tail};
use super::telemetry::{self, Fields, Level};

pub const UNAVAILABLE_CODE: &str = "EXECUTOR_ISOLATION_UNAVAILABLE";
pub const UNAVAILABLE_MESSAGE: &str = "This conversation must run its commands in a container, and this Worker cannot start one. Install Docker, check with `cloudthinker worker doctor`, then start the worker again.";
pub const RUNTIME: &str = "docker";
pub const PROXY_IMAGE_ENV: &str = "CLOUDTHINKER_WORKER_PROXY_IMAGE";
pub const SANDBOX_IMAGE_ENV: &str = "CLOUDTHINKER_WORKER_SANDBOX_IMAGE";
pub const IDLE_LIMIT: Duration = Duration::from_secs(15 * 60);
const PROXY_PORT: u16 = 3128;
const PROXY_HOST: &str = "cloudthinker-egress";
const PROXY_CONFIG_DIR: &str = "/etc/cloudthinker";
const ALLOWLIST_FILE: &str = "egress-allowlist";
const LABEL_KEY: &str = "cloudthinker.worker";
const STATE_DIR: &str = "containers";
const SESSION_HOME: &str = "/home/worker";
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const ADMIN_TIMEOUT: Duration = Duration::from_secs(300);
const DETECT_TIMEOUT: Duration = Duration::from_secs(10);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_SETTLE: Duration = Duration::from_millis(300);
const SHELL_WRAPPER: &str =
    r#"umask 022 && printf '%s' "$$" > "$1" && script=$(cat) && exec bash -c "$script" </dev/null"#;
const KILL_WRAPPER: &str = r#"pgid=$(cat "$2" 2>/dev/null) && kill -s "$1" -- "-$pgid""#;
const PROCESS_COUNT: &str = "n=0; for p in /proc/[0-9]*; do n=$((n+1)); done; echo \"$n\"";
const HOST_ONLY_ENV: [&str; 5] = ["PATH", "HOME", "USER", "TMPDIR", "SHELL"];
const CLIENT_ENV: [&str; 11] = [
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "CONTAINER_HOST",
    "CONTAINERS_CONF",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
];

#[derive(Debug, Clone)]
pub struct Runtime {
    pub program: PathBuf,
    pub version: String,
    pub rootless: bool,
}

pub enum Detection {
    Ready(Runtime),
    Unavailable(String),
}

impl Runtime {
    pub fn detect() -> Detection {
        let Some(program) = find_on_path(RUNTIME) else {
            return Detection::Unavailable(format!("{RUNTIME} is not installed"));
        };
        match probe(&program, &["version", "--format", "{{.Server.Version}}"]) {
            Some(server) => Detection::Ready(Runtime {
                version: format!("{RUNTIME} {}", server.trim()),
                rootless: probe(&program, &["info", "--format", "{{json .SecurityOptions}}"])
                    .is_some_and(|options| options.contains("name=rootless")),
                program,
            }),
            None => Detection::Unavailable(format!("{RUNTIME} cannot reach its daemon")),
        }
    }

    pub async fn detect_async() -> Detection {
        tokio::task::spawn_blocking(Self::detect)
            .await
            .unwrap_or_else(|_| Detection::Unavailable("runtime detection was interrupted".into()))
    }
}

fn probe(program: &Path, argv: &[&str]) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .args(argv)
        .env_clear()
        .envs(client_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + DETECT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    Some(out).filter(|text| !text.trim().is_empty())
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn container_user(rootless: bool) -> String {
    if rootless {
        return "0:0".into();
    }
    format!(
        "{}:{}",
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw()
    )
}

pub fn client_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| CLIENT_ENV.contains(&key.as_str()))
        .collect()
}

pub fn forwarded_env(environment: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    environment
        .iter()
        .filter(|(key, _)| {
            !HOST_ONLY_ENV.contains(&key.as_str()) && !CLIENT_ENV.contains(&key.as_str())
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

pub fn default_proxy_image() -> String {
    image_from_env(
        PROXY_IMAGE_ENV,
        "ghcr.io/cloudthinker-ai/cloudthinker-worker",
    )
}

pub fn default_sandbox_image() -> String {
    image_from_env(
        SANDBOX_IMAGE_ENV,
        "ghcr.io/cloudthinker-ai/cloudthinker-worker-sandbox",
    )
}

fn image_from_env(key: &str, repository: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("{repository}:{}", env!("CARGO_PKG_VERSION")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    pub network: String,
    pub proxy: String,
    pub session: String,
}

impl Names {
    pub fn of(owner: &Path) -> Self {
        let digest = Sha256::digest(owner.as_os_str().as_encoded_bytes());
        let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        Self {
            network: format!("ct-{short}-net"),
            proxy: format!("ct-{short}-egress"),
            session: format!("ct-{short}-session"),
        }
    }

    fn key(&self) -> &str {
        &self.session
    }
}

pub fn label(installation: Uuid, workdir: Uuid) -> String {
    format!("{LABEL_KEY}={installation}.{workdir}")
}

pub fn network_create_argv(label: &str, network: &str) -> Vec<String> {
    strings(&[
        "network",
        "create",
        "--internal",
        "--opt",
        "com.docker.network.bridge.inhibit_ipv4=true",
        "--label",
        label,
        network,
    ])
}

pub fn network_connect_argv(network: &str, container: &str) -> Vec<String> {
    strings(&["network", "connect", network, container])
}

pub fn proxy_run_argv(
    names: &Names,
    label: &str,
    user: &str,
    allowlist_dir: &Path,
    image: &str,
) -> Vec<String> {
    let mount = format!("{}:{PROXY_CONFIG_DIR}:ro", allowlist_dir.display());
    let listen = format!("0.0.0.0:{PROXY_PORT}");
    let allowlist = format!("{PROXY_CONFIG_DIR}/{ALLOWLIST_FILE}");
    strings(&[
        "run",
        "-d",
        "--name",
        &names.proxy,
        "--label",
        label,
        "--user",
        user,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--read-only",
        "-v",
        &mount,
        "--entrypoint",
        "cloudthinker",
        image,
        "worker",
        "egress-proxy",
        "--listen",
        &listen,
        "--allowlist-file",
        &allowlist,
    ])
}

pub fn proxy_address_argv(names: &Names) -> Vec<String> {
    let format = format!(
        "{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}",
        names.network
    );
    strings(&["inspect", "-f", &format, &names.proxy])
}

pub fn running_argv(container: &str) -> Vec<String> {
    strings(&["inspect", "-f", "{{.State.Running}}", container])
}

pub struct SessionSpec<'a> {
    pub names: &'a Names,
    pub label: &'a str,
    pub user: &'a str,
    pub proxy_address: &'a str,
    pub folder: &'a Path,
    pub extra_rw: &'a [&'a Path],
    pub read_only: &'a [&'a Path],
    pub image: &'a str,
}

pub fn session_run_argv(spec: &SessionSpec<'_>) -> Vec<String> {
    let proxy = format!("http://{PROXY_HOST}:{PROXY_PORT}");
    let folder = spec.folder.display().to_string();
    let mut argv = strings(&[
        "run",
        "-d",
        "--name",
        &spec.names.session,
        "--label",
        spec.label,
        "--network",
        &spec.names.network,
        "--dns",
        "127.0.0.1",
        "--add-host",
        &format!("{PROXY_HOST}:{}", spec.proxy_address),
        "--user",
        spec.user,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,nosuid,size=1g",
        "--tmpfs",
        &format!("{SESSION_HOME}:rw,nosuid"),
        "--pids-limit",
        "512",
        "--memory",
        "4g",
        "--cpus",
        "2",
        "-e",
        &format!("HOME={SESSION_HOME}"),
    ]);
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        argv.push("-e".into());
        argv.push(format!("{key}={proxy}"));
    }
    argv.push("-v".into());
    argv.push(format!("{folder}:{folder}:rw"));
    for path in spec.extra_rw {
        let path = path.display();
        argv.push("-v".into());
        argv.push(format!("{path}:{path}:rw"));
    }
    for path in spec.read_only {
        let path = path.display();
        argv.push("-v".into());
        argv.push(format!("{path}:{path}:ro"));
    }
    argv.extend(strings(&["-w", &folder, spec.image, "sleep", "infinity"]));
    argv
}

pub fn shell_argv(session: &str, cwd: &Path, env_keys: &[String], pgid_file: &str) -> Vec<String> {
    let mut argv = strings(&["exec", "-i", "-w", &cwd.display().to_string()]);
    for key in env_keys {
        argv.push("-e".into());
        argv.push(key.clone());
    }
    argv.extend(strings(&[
        session,
        "setsid",
        "-w",
        "bash",
        "-c",
        SHELL_WRAPPER,
        "cloudthinker",
        pgid_file,
    ]));
    argv
}

pub fn kill_argv(session: &str, pgid_file: &str, signal: &str) -> Vec<String> {
    strings(&[
        "exec",
        session,
        "bash",
        "-c",
        KILL_WRAPPER,
        "cloudthinker",
        signal,
        pgid_file,
    ])
}

pub fn busy_argv(session: &str) -> Vec<String> {
    strings(&["exec", session, "bash", "-c", PROCESS_COUNT])
}

pub fn remove_argv(containers: &[&str]) -> Vec<String> {
    let mut argv = strings(&["rm", "-f"]);
    argv.extend(containers.iter().map(|name| (*name).to_owned()));
    argv
}

pub fn network_remove_argv(networks: &[&str]) -> Vec<String> {
    let mut argv = strings(&["network", "rm"]);
    argv.extend(networks.iter().map(|name| (*name).to_owned()));
    argv
}

pub fn labelled_containers_argv(label: &str) -> Vec<String> {
    strings(&["ps", "-aq", "--filter", &format!("label={label}")])
}

pub fn labelled_networks_argv(label: &str) -> Vec<String> {
    strings(&["network", "ls", "-q", "--filter", &format!("label={label}")])
}

pub fn image_present_argv(image: &str) -> Vec<String> {
    strings(&["image", "inspect", image])
}

pub fn pgid_file(id: &str) -> String {
    format!("/tmp/.cloudthinker-{id}.pgid")
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

pub fn render_allowlist(entries: &[String]) -> String {
    let mut text = String::new();
    for entry in entries {
        let entry = entry.trim();
        if entry.is_empty() || entry.contains(char::is_whitespace) {
            continue;
        }
        text.push_str(entry);
        text.push('\n');
    }
    text
}

pub fn write_allowlist(dir: &Path, entries: &[String]) -> Result<(), &'static str> {
    let dir = private_directory(dir).map_err(|_| UNAVAILABLE_CODE)?;
    write_private(&dir, ALLOWLIST_FILE, render_allowlist(entries).as_bytes())
        .map_err(|_| UNAVAILABLE_CODE)
}

#[derive(Clone)]
pub struct Target {
    pub program: PathBuf,
    pub session: String,
}

struct Session {
    names: Names,
    image: String,
    allowlist_dir: PathBuf,
    allowlist: Vec<String>,
    last_used: Instant,
}

type SessionSlot = Arc<tokio::sync::Mutex<Option<Session>>>;

pub struct Containers {
    runtime: Option<Runtime>,
    label: String,
    state: PathBuf,
    user: String,
    sessions: Mutex<HashMap<String, SessionSlot>>,
    assignments: Mutex<HashMap<Uuid, String>>,
}

impl Containers {
    pub fn new(runtime: Option<Runtime>, installation: Uuid, workdir: Uuid, state: &Path) -> Self {
        let user = container_user(runtime.as_ref().is_some_and(|runtime| runtime.rootless));
        Self {
            runtime,
            label: label(installation, workdir),
            state: state.join(STATE_DIR),
            user,
            sessions: Mutex::new(HashMap::new()),
            assignments: Mutex::new(HashMap::new()),
        }
    }

    pub fn disabled() -> Self {
        Self::new(None, Uuid::nil(), Uuid::nil(), Path::new("/nonexistent"))
    }

    pub fn is_ready(&self) -> bool {
        self.runtime.is_some()
    }

    fn slot(&self, key: &str) -> SessionSlot {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = sessions.get(key) {
            return Arc::clone(slot);
        }
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        sessions.insert(key.to_owned(), Arc::clone(&slot));
        slot
    }

    fn existing_slot(&self, key: &str) -> Option<SessionSlot> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn prune_empty_slot(&self, key: &str, slot: &SessionSlot) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot) && Arc::strong_count(current) == 2)
        {
            sessions.remove(key);
        }
    }

    fn track_assignment(&self, assignment: Uuid, key: &str) {
        self.assignments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(assignment, key.to_owned());
    }

    fn has_active_assignments(&self, key: &str) -> bool {
        self.assignments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .any(|assigned| assigned == key)
    }

    fn has_other_assignment(&self, key: &str, assignment: Uuid) -> bool {
        self.assignments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(id, assigned)| *id != assignment && assigned == key)
    }

    pub async fn ensure(
        &self,
        assignment: Uuid,
        policy: &api::WorkerIsolationPolicy,
        folder: &Path,
        served: &Path,
        bundles: &Path,
    ) -> Result<Target, &'static str> {
        let runtime = self.runtime.as_ref().ok_or(UNAVAILABLE_CODE)?;
        let names = Names::of(folder);
        let key = names.key();
        let image = policy
            .image
            .as_deref()
            .filter(|image| !image.trim().is_empty())
            .map_or_else(default_sandbox_image, str::to_owned);
        let allowlist_dir = self.state.join(&names.session);
        let slot = self.slot(key);
        let mut guard = slot.lock().await;
        if let Some(session) = guard.as_mut() {
            let is_running = self.running(runtime, &session.names.session).await;
            if is_running {
                if session.image == image {
                    if session.allowlist != policy.egress_allowlist {
                        rewrite_allowlist(&session.allowlist_dir, &policy.egress_allowlist).await?;
                        session.allowlist = policy.egress_allowlist.clone();
                    }
                    session.last_used = Instant::now();
                    self.track_assignment(assignment, key);
                    return Ok(self.target(runtime, &names));
                }
                if self.has_other_assignment(key, assignment)
                    || busy(runtime, &session.names.session).await
                {
                    telemetry::emit(
                        Level::Warn,
                        "container_in_use",
                        Fields {
                            assignment_id: Some(assignment),
                            error_code: Some(UNAVAILABLE_CODE),
                            ..Fields::default()
                        },
                        "Could not replace the session container because another command or assignment is still using it.",
                    );
                    return Err(UNAVAILABLE_CODE);
                }
                if let Some(stale) = guard.take() {
                    self.teardown(runtime, &stale.names).await;
                }
            } else if busy(runtime, &session.names.session).await {
                if session.image == image {
                    if session.allowlist != policy.egress_allowlist {
                        rewrite_allowlist(&session.allowlist_dir, &policy.egress_allowlist).await?;
                        session.allowlist = policy.egress_allowlist.clone();
                    }
                    session.last_used = Instant::now();
                    self.track_assignment(assignment, key);
                    return Ok(self.target(runtime, &names));
                }
                telemetry::emit(
                    Level::Warn,
                    "container_in_use",
                    Fields {
                        assignment_id: Some(assignment),
                        error_code: Some(UNAVAILABLE_CODE),
                        ..Fields::default()
                    },
                    "Could not replace the session container because another command or assignment is still using it.",
                );
                return Err(UNAVAILABLE_CODE);
            } else if let Some(stale) = guard.take() {
                self.teardown(runtime, &stale.names).await;
            }
        }
        if let Err(code) = rewrite_allowlist(&allowlist_dir, &policy.egress_allowlist).await {
            self.prune_empty_slot(key, &slot);
            return Err(code);
        }
        let mut extra_rw = Vec::new();
        if served != folder {
            extra_rw.push(served);
        }
        let read_only = [bundles];
        let session = (&names, allowlist_dir.as_path(), image.as_str());
        let mounts = (extra_rw.as_slice(), read_only.as_slice());
        let mut started = self.start(runtime, session, folder, mounts).await;
        if started.is_err() {
            started = self.start(runtime, session, folder, mounts).await;
        }
        if let Err(reason) = started {
            telemetry::emit(
                Level::Warn,
                "container_start_failed",
                Fields {
                    assignment_id: Some(assignment),
                    error_code: Some(UNAVAILABLE_CODE),
                    ..Fields::default()
                },
                &format!("Could not start the session container: {reason}."),
            );
            self.teardown(runtime, &names).await;
            self.prune_empty_slot(key, &slot);
            return Err(UNAVAILABLE_CODE);
        }
        *guard = Some(Session {
            names: names.clone(),
            image,
            allowlist_dir,
            allowlist: policy.egress_allowlist.clone(),
            last_used: Instant::now(),
        });
        self.track_assignment(assignment, key);
        Ok(self.target(runtime, &names))
    }

    pub async fn refresh_allowlist(&self, assignment: Uuid, policy: &api::WorkerIsolationPolicy) {
        let key = self
            .assignments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&assignment)
            .cloned();
        let Some(key) = key else {
            return;
        };
        let Some(slot) = self.existing_slot(&key) else {
            return;
        };
        let Ok(mut guard) = slot.try_lock() else {
            return;
        };
        if let Some(session) = guard.as_mut()
            && session.allowlist != policy.egress_allowlist
            && rewrite_allowlist(&session.allowlist_dir, &policy.egress_allowlist)
                .await
                .is_ok()
        {
            session.allowlist = policy.egress_allowlist.clone();
        }
    }

    pub fn forget_assignment(&self, assignment: Uuid) {
        self.assignments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&assignment);
    }

    pub async fn reap_idle(&self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let entries: Vec<(String, SessionSlot)> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(key, slot)| (key.clone(), Arc::clone(slot)))
            .collect();
        for (key, slot) in entries {
            let Ok(mut guard) = slot.try_lock() else {
                continue;
            };
            let is_idle = match guard.as_ref() {
                Some(session) => session.last_used.elapsed() >= IDLE_LIMIT,
                None => {
                    self.prune_empty_slot(&key, &slot);
                    continue;
                }
            };
            if !is_idle || self.has_active_assignments(&key) {
                continue;
            }
            if busy(runtime, &key).await {
                if let Some(session) = guard.as_mut() {
                    session.last_used = Instant::now();
                }
                continue;
            }
            if self.has_active_assignments(&key) {
                continue;
            }
            if let Some(session) = guard.take() {
                self.teardown(runtime, &session.names).await;
            }
            self.prune_empty_slot(&key, &slot);
        }
    }

    pub async fn shutdown(&self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let entries: Vec<SessionSlot> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in entries {
            let mut guard = slot.lock().await;
            if let Some(session) = guard.take() {
                self.teardown(runtime, &session.names).await;
            }
        }
        self.remove_labelled().await;
    }

    pub async fn remove_labelled(&self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        if let Ok(ids) = admin(runtime, &labelled_containers_argv(&self.label)).await {
            let ids: Vec<&str> = ids.split_whitespace().collect();
            if !ids.is_empty() {
                let _ = admin(runtime, &remove_argv(&ids)).await;
            }
        }
        if let Ok(ids) = admin(runtime, &labelled_networks_argv(&self.label)).await {
            let ids: Vec<&str> = ids.split_whitespace().collect();
            if !ids.is_empty() {
                let _ = admin(runtime, &network_remove_argv(&ids)).await;
            }
        }
    }

    fn target(&self, runtime: &Runtime, names: &Names) -> Target {
        Target {
            program: runtime.program.clone(),
            session: names.session.clone(),
        }
    }

    async fn running(&self, runtime: &Runtime, container: &str) -> bool {
        admin(runtime, &running_argv(container))
            .await
            .is_ok_and(|state| state.trim() == "true")
    }

    async fn start(
        &self,
        runtime: &Runtime,
        session: (&Names, &Path, &str),
        folder: &Path,
        mounts: (&[&Path], &[&Path]),
    ) -> Result<(), String> {
        let (names, allowlist_dir, image) = session;
        let (extra_rw, read_only) = mounts;
        self.teardown(runtime, names).await;
        admin(runtime, &network_create_argv(&self.label, &names.network)).await?;
        let proxy_image = default_proxy_image();
        admin(
            runtime,
            &proxy_run_argv(names, &self.label, &self.user, allowlist_dir, &proxy_image),
        )
        .await?;
        admin(runtime, &network_connect_argv(&names.network, &names.proxy)).await?;
        tokio::time::sleep(PROXY_SETTLE).await;
        if !self.running(runtime, &names.proxy).await {
            return Err("the egress proxy container stopped right after it started".into());
        }
        let address = admin(runtime, &proxy_address_argv(names)).await?;
        let address = address.trim();
        if address.parse::<std::net::IpAddr>().is_err() {
            return Err("the egress proxy has no address on the session network".into());
        }
        admin(
            runtime,
            &session_run_argv(&SessionSpec {
                names,
                label: &self.label,
                user: &self.user,
                proxy_address: address,
                folder,
                extra_rw,
                read_only,
                image,
            }),
        )
        .await?;
        if self.running(runtime, &names.session).await {
            Ok(())
        } else {
            Err("the session container stopped right after it started".into())
        }
    }

    async fn teardown(&self, runtime: &Runtime, names: &Names) {
        let _ = admin(
            runtime,
            &remove_argv(&[names.session.as_str(), names.proxy.as_str()]),
        )
        .await;
        let _ = admin(runtime, &network_remove_argv(&[names.network.as_str()])).await;
    }

    #[cfg(test)]
    async fn backdate_last_used_for_test(&self, folder: &Path, age: Duration) {
        let names = Names::of(folder);
        if let Some(slot) = self.existing_slot(names.key()) {
            let mut guard = slot.lock().await;
            if let Some(session) = guard.as_mut()
                && let Some(earlier) = Instant::now().checked_sub(age)
            {
                session.last_used = earlier;
            }
        }
    }
}

async fn rewrite_allowlist(dir: &Path, entries: &[String]) -> Result<(), &'static str> {
    let dir = dir.to_path_buf();
    let entries = entries.to_vec();
    tokio::task::spawn_blocking(move || write_allowlist(&dir, &entries))
        .await
        .map_err(|_| UNAVAILABLE_CODE)?
}

async fn busy(runtime: &Runtime, session: &str) -> bool {
    admin(runtime, &busy_argv(session))
        .await
        .ok()
        .and_then(|count| count.trim().parse::<u32>().ok())
        .is_some_and(|count| count > 2)
}

async fn admin(runtime: &Runtime, argv: &[String]) -> Result<String, String> {
    let mut command = Command::new(&runtime.program);
    command
        .args(argv)
        .env_clear()
        .envs(client_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let step = format!(
        "{RUNTIME} {}",
        argv.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    );
    let output = match tokio::time::timeout(ADMIN_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("{step} failed: {error}")),
        Err(_) => return Err(format!("{step} timed out")),
    };
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<&str> = stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let detail = lines
            .iter()
            .rev()
            .find(|line| line.to_ascii_lowercase().contains("error"))
            .or(lines.last())
            .map_or("no output", |line| line.trim_start_matches("docker: "));
        Err(format!("{step} failed: {detail}"))
    }
}

pub async fn signal_group(program: &Path, session: &str, pgid_file: &str, signal: &str) -> bool {
    let mut command = Command::new(program);
    command
        .args(kill_argv(session, pgid_file, signal))
        .env_clear()
        .envs(client_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    matches!(
        tokio::time::timeout(SIGNAL_TIMEOUT, command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

pub async fn run_script(
    target: &Target,
    cwd: &Path,
    script: &str,
    environment: &BTreeMap<String, String>,
    deadline: DateTime<Utc>,
    timeout: Option<f64>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    let started = Instant::now();
    let duration = (deadline - Utc::now()).to_std().map_err(|_| "TIMEOUT")?;
    let duration = timeout
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| duration.min(Duration::from_secs_f64(t.min(3600.0))))
        .unwrap_or(duration);
    let forwarded = forwarded_env(environment);
    let keys: Vec<String> = forwarded.keys().cloned().collect();
    let pgid = pgid_file(&Uuid::new_v4().to_string());
    let mut child = Command::new(&target.program)
        .args(shell_argv(&target.session, cwd, &keys, &pgid))
        .env_clear()
        .envs(client_env())
        .envs(&forwarded)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| UNAVAILABLE_CODE)?;
    let mut stdin = child.stdin.take().ok_or("SHELL_UNAVAILABLE")?;
    let stdout = child.stdout.take().ok_or("SHELL_UNAVAILABLE")?;
    let stderr = child.stderr.take().ok_or("SHELL_UNAVAILABLE")?;
    let buffers = [TailBuffer::default(), TailBuffer::default()];
    let mut stdout_task = AbortOnDropHandle::new(tokio::spawn(tail(stdout, buffers[0].clone())));
    let mut stderr_task = AbortOnDropHandle::new(tokio::spawn(tail(stderr, buffers[1].clone())));
    if stdin.write_all(script.as_bytes()).await.is_err() {
        return Err("SHELL_UNAVAILABLE");
    }
    drop(stdin);
    let (status, reason) = tokio::select! {
        status = child.wait() => (status.ok(), None),
        _ = cancel.cancelled() => (None, Some("CANCELLED")),
        _ = tokio::time::sleep(duration) => (None, Some("TIMEOUT")),
    };
    let mut incomplete = false;
    let status = if reason.is_some() {
        signal_group(&target.program, &target.session, &pgid, "TERM").await;
        match tokio::time::timeout(CANCEL_GRACE, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            _ => {
                if !signal_group(&target.program, &target.session, &pgid, "KILL").await {
                    incomplete = true;
                }
                let _ = child.start_kill();
                match tokio::time::timeout(CANCEL_GRACE, child.wait()).await {
                    Ok(Ok(status)) => Some(status),
                    _ => {
                        incomplete = true;
                        None
                    }
                }
            }
        }
    } else {
        status
    };
    let mut text = Vec::new();
    for (handle, buffer) in [&mut stdout_task, &mut stderr_task]
        .into_iter()
        .zip(&buffers)
    {
        if !matches!(
            tokio::time::timeout(CANCEL_GRACE, &mut *handle).await,
            Ok(Ok(Ok(())))
        ) {
            handle.abort();
            incomplete = true;
        }
        text.push(buffer.text());
    }
    Ok(
        json!({"result":{"return_code":status.and_then(|s|s.code()).unwrap_or(-1),"stdout":text[0],"stderr":text[1],"duration":started.elapsed().as_secs_f64(),"error_code":reason,"cancel_incomplete":incomplete}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Names {
        Names::of(Path::new("/srv/project"))
    }

    #[test]
    fn the_cleanup_label_belongs_to_one_served_folder_not_the_whole_machine() {
        let machine = Uuid::new_v4();
        let first = label(machine, Uuid::new_v4());
        let second = label(machine, Uuid::new_v4());
        assert_ne!(first, second);
        assert!(first.starts_with(&format!("{LABEL_KEY}={machine}.")));
        assert_ne!(
            labelled_containers_argv(&first),
            labelled_containers_argv(&second)
        );
    }

    #[test]
    fn names_are_stable_short_and_scoped_to_the_folder() {
        let first = names();
        assert_eq!(first, Names::of(Path::new("/srv/project")));
        assert_ne!(first, Names::of(Path::new("/srv/other")));
        assert!(first.network.starts_with("ct-") && first.network.ends_with("-net"));
        assert!(first.proxy.ends_with("-egress"));
        assert!(first.session.ends_with("-session"));
        assert_eq!(first.session.len(), "ct-".len() + 12 + "-session".len());
    }

    #[test]
    fn the_session_container_has_no_dns_no_privileges_and_only_the_proxy_as_a_way_out() {
        let names = names();
        let argv = session_run_argv(&SessionSpec {
            names: &names,
            label: "cloudthinker.worker=1",
            user: "1000:1000",
            proxy_address: "10.89.0.2",
            folder: Path::new("/srv/project"),
            extra_rw: &[],
            read_only: &[Path::new("/state/bundles")],
            image: "sandbox:1",
        });
        let joined = argv.join(" ");
        for expected in [
            format!("--network {}", names.network),
            "--dns 127.0.0.1".into(),
            "--add-host cloudthinker-egress:10.89.0.2".into(),
            "--user 1000:1000".into(),
            "--cap-drop ALL".into(),
            "--security-opt no-new-privileges".into(),
            "--read-only".into(),
            "--tmpfs /tmp:rw,nosuid,size=1g".into(),
            "--tmpfs /home/worker:rw,nosuid".into(),
            "-e HOME=/home/worker".into(),
            "-e HTTPS_PROXY=http://cloudthinker-egress:3128".into(),
            "-e https_proxy=http://cloudthinker-egress:3128".into(),
            "--pids-limit 512 --memory 4g --cpus 2".into(),
            "-v /srv/project:/srv/project:rw".into(),
            "-v /state/bundles:/state/bundles:ro".into(),
            "-w /srv/project sandbox:1 sleep infinity".into(),
        ] {
            assert!(joined.contains(&expected), "missing {expected} in {joined}");
        }
        assert!(!joined.contains("--privileged"));
    }

    #[test]
    fn the_proxy_reads_a_mounted_folder_so_an_atomic_rewrite_reaches_it() {
        let names = names();
        let argv = proxy_run_argv(
            &names,
            "cloudthinker.worker=1",
            "1000:1000",
            Path::new("/state/containers/x"),
            "worker:1",
        );
        let joined = argv.join(" ");
        assert!(joined.contains("-v /state/containers/x:/etc/cloudthinker:ro"));
        assert!(joined.contains("--cap-drop ALL --security-opt no-new-privileges --read-only"));
        assert!(joined.ends_with(
            "--entrypoint cloudthinker worker:1 worker egress-proxy --listen 0.0.0.0:3128 --allowlist-file /etc/cloudthinker/egress-allowlist"
        ));
        assert!(!joined.contains("--network"));
        assert_eq!(
            network_create_argv("l", &names.network),
            [
                "network",
                "create",
                "--internal",
                "--opt",
                "com.docker.network.bridge.inhibit_ipv4=true",
                "--label",
                "l",
                names.network.as_str()
            ]
        );
    }

    #[test]
    fn a_command_names_its_environment_without_values_and_records_its_process_group() {
        let argv = shell_argv(
            "ct-abc-session",
            Path::new("/srv/project/src"),
            &["LANG".into(), "TOKEN".into()],
            "/tmp/.cloudthinker-1.pgid",
        );
        assert_eq!(
            argv,
            [
                "exec",
                "-i",
                "-w",
                "/srv/project/src",
                "-e",
                "LANG",
                "-e",
                "TOKEN",
                "ct-abc-session",
                "setsid",
                "-w",
                "bash",
                "-c",
                SHELL_WRAPPER,
                "cloudthinker",
                "/tmp/.cloudthinker-1.pgid",
            ]
        );
        assert_eq!(
            kill_argv("ct-abc-session", "/tmp/.cloudthinker-1.pgid", "TERM"),
            [
                "exec",
                "ct-abc-session",
                "bash",
                "-c",
                KILL_WRAPPER,
                "cloudthinker",
                "TERM",
                "/tmp/.cloudthinker-1.pgid",
            ]
        );
    }

    #[test]
    fn host_paths_and_runtime_settings_never_enter_the_container() {
        let environment = BTreeMap::from([
            ("PATH".to_owned(), "/host/bin".to_owned()),
            ("HOME".to_owned(), "/home/me".to_owned()),
            (
                "DOCKER_HOST".to_owned(),
                "unix:///run/docker.sock".to_owned(),
            ),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ]);
        let forwarded = forwarded_env(&environment);
        assert_eq!(forwarded.keys().collect::<Vec<_>>(), ["LANG"]);
    }

    #[test]
    fn an_allowlist_rewrite_replaces_the_file_and_an_empty_list_blocks_everything() {
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().join("allow");
        write_allowlist(&dir, &["api.github.com".into(), "*.pypi.org".into()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(ALLOWLIST_FILE)).unwrap(),
            "api.github.com\n*.pypi.org\n"
        );
        write_allowlist(&dir, &[" bad entry ".into()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(ALLOWLIST_FILE)).unwrap(),
            ""
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, [std::ffi::OsString::from(ALLOWLIST_FILE)]);
    }

    struct FakeDocker {
        program: PathBuf,
        started_marker: PathBuf,
        release_gate: PathBuf,
        busy_file: PathBuf,
        rm_log: PathBuf,
    }

    fn write_fake_docker(dir: &Path, slow_container: Option<&str>) -> FakeDocker {
        use std::os::unix::fs::PermissionsExt;

        let program = dir.join("fake-docker");
        let started_marker = dir.join("started");
        let release_gate = dir.join("release");
        let busy_file = dir.join("busy");
        let rm_log = dir.join("rm.log");
        let slow_name = slow_container.unwrap_or("");
        let script = format!(
            r#"#!/bin/sh
set -eu
cmd="${{1:-}}"
case "$cmd" in
  rm)
    printf '%s\n' "$*" >> "{rm_log}"
    exit 0
    ;;
  network)
    exit 0
    ;;
  run)
    name=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--name" ]; then
        name="$arg"
        break
      fi
      prev="$arg"
    done
    if [ -n "{slow_name}" ] && [ "$name" = "{slow_name}" ]; then
      : > "{started_marker}"
      while [ ! -f "{release_gate}" ]; do
        sleep 0.02
      done
    fi
    exit 0
    ;;
  inspect)
    case "${{3:-}}" in
      *State.Running*) echo "true" ;;
      *) echo "10.89.0.2" ;;
    esac
    exit 0
    ;;
  exec)
    if [ -f "{busy_file}" ]; then
      cat "{busy_file}"
    else
      echo "2"
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
            rm_log = rm_log.display(),
            slow_name = slow_name,
            started_marker = started_marker.display(),
            release_gate = release_gate.display(),
            busy_file = busy_file.display(),
        );
        std::fs::write(&program, script).unwrap();
        let mut perms = std::fs::metadata(&program).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&program, perms).unwrap();
        FakeDocker {
            program,
            started_marker,
            release_gate,
            busy_file,
            rm_log,
        }
    }

    fn policy(image: &str, allowlist: &[&str]) -> api::WorkerIsolationPolicy {
        api::WorkerIsolationPolicy {
            egress_allowlist: allowlist.iter().map(|s| (*s).to_owned()).collect(),
            image: Some(image.to_owned()),
            mode: api::WorkerIsolationPolicyMode::Container,
        }
    }

    fn fake_runtime(program: &Path) -> Runtime {
        Runtime {
            program: program.to_path_buf(),
            version: "docker 27.0.0".into(),
            rootless: false,
        }
    }

    #[tokio::test]
    async fn slow_container_start_on_one_key_does_not_block_other_keys_or_heartbeats() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        private_directory(&state).unwrap();
        let served = temp.path().join("repo");
        let folder_a = temp.path().join("wt-a");
        let folder_b = temp.path().join("wt-b");
        let folder_c = temp.path().join("wt-c");
        let bundles = temp.path().join("bundles");
        for dir in [&served, &folder_a, &folder_b, &folder_c, &bundles] {
            std::fs::create_dir(dir).unwrap();
        }
        let names_a = Names::of(&folder_a);
        let names_b = Names::of(&folder_b);
        let fake = write_fake_docker(temp.path(), Some(&names_a.proxy));
        let containers = Arc::new(Containers::new(
            Some(fake_runtime(&fake.program)),
            Uuid::new_v4(),
            Uuid::new_v4(),
            &state,
        ));

        let assignment_a = Uuid::new_v4();
        let assignment_b = Uuid::new_v4();
        let assignment_c = Uuid::new_v4();
        let base_policy = policy("sandbox:v1", &["api.github.com"]);

        containers
            .ensure(assignment_b, &base_policy, &folder_b, &served, &bundles)
            .await
            .unwrap();

        let slow_containers = Arc::clone(&containers);
        let slow_policy = base_policy.clone();
        let slow_folder_a = folder_a.clone();
        let slow_served = served.clone();
        let slow_bundles = bundles.clone();
        let slow_task = tokio::spawn(async move {
            slow_containers
                .ensure(
                    assignment_a,
                    &slow_policy,
                    &slow_folder_a,
                    &slow_served,
                    &slow_bundles,
                )
                .await
        });

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !fake.started_marker.exists() {
            assert!(
                Instant::now() < wait_deadline,
                "slow container start never reached docker run"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let updated_policy = policy("sandbox:v1", &["api.github.com", "crates.io"]);
        tokio::time::timeout(
            Duration::from_secs(5),
            containers.refresh_allowlist(assignment_b, &updated_policy),
        )
        .await
        .expect("refresh_allowlist on sibling key must not block");
        let allowlist_b = std::fs::read_to_string(
            state
                .join(STATE_DIR)
                .join(&names_b.session)
                .join(ALLOWLIST_FILE),
        )
        .unwrap();
        assert_eq!(allowlist_b, "api.github.com\ncrates.io\n");

        tokio::time::timeout(
            Duration::from_secs(5),
            containers.refresh_allowlist(assignment_a, &updated_policy),
        )
        .await
        .expect("refresh_allowlist on starting key must not block");

        tokio::time::timeout(Duration::from_secs(5), containers.reap_idle())
            .await
            .expect("reap_idle must not block while another key is starting");

        tokio::time::timeout(
            Duration::from_secs(10),
            containers.ensure(assignment_c, &base_policy, &folder_c, &served, &bundles),
        )
        .await
        .expect("ensure on independent key must not block")
        .unwrap();

        std::fs::write(&fake.release_gate, "go").unwrap();
        slow_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reap_idle_skips_actively_referenced_shared_container_until_released() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        private_directory(&state).unwrap();
        let served = temp.path().join("repo");
        let bundles = temp.path().join("bundles");
        std::fs::create_dir(&served).unwrap();
        std::fs::create_dir(&bundles).unwrap();
        let fake = write_fake_docker(temp.path(), None);
        let containers = Containers::new(
            Some(fake_runtime(&fake.program)),
            Uuid::new_v4(),
            Uuid::new_v4(),
            &state,
        );
        let assignment = Uuid::new_v4();
        let pol = policy("sandbox:v1", &["api.github.com"]);

        containers
            .ensure(assignment, &pol, &served, &served, &bundles)
            .await
            .unwrap();
        std::fs::write(&fake.rm_log, "").unwrap();
        containers
            .backdate_last_used_for_test(&served, IDLE_LIMIT + Duration::from_secs(60))
            .await;

        containers.reap_idle().await;
        assert_eq!(
            std::fs::read_to_string(&fake.rm_log).unwrap(),
            "",
            "reap_idle must not tear down a container referenced by a live assignment"
        );

        containers.forget_assignment(assignment);
        containers.reap_idle().await;
        assert!(
            std::fs::read_to_string(&fake.rm_log)
                .unwrap()
                .contains(&Names::of(&served).session),
            "reap_idle must tear down the idle container once no assignment references it"
        );
    }

    #[tokio::test]
    async fn ensure_does_not_tear_down_shared_container_while_referenced_or_busy() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        private_directory(&state).unwrap();
        let served = temp.path().join("repo");
        let bundles = temp.path().join("bundles");
        std::fs::create_dir(&served).unwrap();
        std::fs::create_dir(&bundles).unwrap();
        let fake = write_fake_docker(temp.path(), None);
        let containers = Containers::new(
            Some(fake_runtime(&fake.program)),
            Uuid::new_v4(),
            Uuid::new_v4(),
            &state,
        );
        let assignment_a = Uuid::new_v4();
        let assignment_b = Uuid::new_v4();
        let policy_v1 = policy("sandbox:v1", &["api.github.com"]);
        let policy_v2 = policy("sandbox:v2", &["crates.io"]);

        containers
            .ensure(assignment_a, &policy_v1, &served, &served, &bundles)
            .await
            .unwrap();
        std::fs::write(&fake.rm_log, "").unwrap();

        let err = containers
            .ensure(assignment_b, &policy_v2, &served, &served, &bundles)
            .await
            .err();
        assert_eq!(err, Some(UNAVAILABLE_CODE));
        assert_eq!(
            std::fs::read_to_string(&fake.rm_log).unwrap(),
            "",
            "ensure must not tear down a container referenced by another assignment"
        );
        let allowlist = std::fs::read_to_string(
            state
                .join(STATE_DIR)
                .join(Names::of(&served).session)
                .join(ALLOWLIST_FILE),
        )
        .unwrap();
        assert_eq!(allowlist, "api.github.com\n");

        containers.forget_assignment(assignment_a);
        std::fs::write(&fake.busy_file, "4\n").unwrap();
        let err = containers
            .ensure(assignment_b, &policy_v2, &served, &served, &bundles)
            .await
            .err();
        assert_eq!(err, Some(UNAVAILABLE_CODE));
        assert_eq!(
            std::fs::read_to_string(&fake.rm_log).unwrap(),
            "",
            "ensure must not tear down a busy container"
        );

        std::fs::write(&fake.busy_file, "2\n").unwrap();
        containers
            .ensure(assignment_b, &policy_v2, &served, &served, &bundles)
            .await
            .unwrap();
        assert!(
            std::fs::read_to_string(&fake.rm_log)
                .unwrap()
                .contains(&Names::of(&served).session),
            "ensure may replace the container once it is neither referenced nor busy"
        );
    }
}
