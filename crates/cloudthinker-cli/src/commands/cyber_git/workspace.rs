use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fs2::FileExt;
use tempfile::NamedTempFile;

use crate::engine::private_fs;

pub const GIT_TIMEOUT_SECONDS: u64 = 30;
pub const LOCK_TIMEOUT_SECONDS: u64 = 60;
const LOCK_POLL_MILLIS: u64 = 50;
const GIT_WAIT_POLL_MILLIS: u64 = 10;
pub const FS_NEXT: &str = "check filesystem permissions";
pub const DISK_NEXT: &str = "check disk space and permissions";

const GIT_ENV_STRIP: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

#[derive(Debug, Clone)]
pub struct GitWorkspaceError {
    pub code: String,
    pub message: String,
    pub next_action: String,
}

impl GitWorkspaceError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        next_action: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            next_action: next_action.into(),
        }
    }
}

impl fmt::Display for GitWorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}\nContext: resource=git\nNEXT_ACTIONS: {}",
            self.code, self.message, self.next_action
        )
    }
}

impl std::error::Error for GitWorkspaceError {}

pub fn io_err<E: fmt::Display>(
    what: impl fmt::Display,
    next: &'static str,
) -> impl FnOnce(E) -> GitWorkspaceError {
    move |err| GitWorkspaceError::new("CYBER_GIT_IO_ERROR", format!("{what}: {err}"), next)
}

fn private_dir(dir: &Path, next: &'static str) -> Result<(), GitWorkspaceError> {
    private_fs::create_private_dir(dir)
        .map_err(|err| GitWorkspaceError::new("CYBER_GIT_IO_ERROR", err, next))
}

pub fn create_private_dir(dir: &Path) -> Result<(), GitWorkspaceError> {
    private_dir(dir, FS_NEXT)
}

#[derive(Debug)]
pub struct GitOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
}

impl GitOutput {
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn text(&self) -> String {
        self.stdout_lossy().trim().to_string()
    }

    pub fn lines(&self) -> Vec<String> {
        self.stdout_lossy()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }
}

pub struct RepoLock {
    file: File,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub repository: PathBuf,
    pub integration: PathBuf,
    pub workers_dir: PathBuf,
    pub blobs_dir: PathBuf,
    pub projection_dir: PathBuf,
    pub worker: String,
    pub working: PathBuf,
}

pub fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

pub fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn validate_worker_name(raw: &str) -> Result<String, GitWorkspaceError> {
    let trimmed = raw.trim();
    let valid_first = trimmed
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if trimmed.len() > 128 || !valid_first || !valid_rest {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_WORKER_INVALID",
            format!("Invalid worker identifier '{raw}'."),
            "start with an ASCII letter or digit and use only letters, digits, '-' or '_' (max 128 chars)",
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_root(raw: PathBuf) -> Result<PathBuf, GitWorkspaceError> {
    if raw.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_ROOT_INVALID",
            format!(
                "Root path '{}' must not contain '..' segments.",
                raw.display()
            ),
            "supply an explicit normalized path without '..'",
        ));
    }
    let abs = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .map_err(|err| {
                GitWorkspaceError::new(
                    "CYBER_GIT_ROOT_INVALID",
                    format!("Could not resolve current directory: {err}"),
                    "pass an absolute --root path",
                )
            })?
            .join(raw)
    };
    if let Ok(meta) = fs::symlink_metadata(&abs) {
        if meta.file_type().is_symlink() {
            return Err(GitWorkspaceError::new(
                "CYBER_GIT_SYMLINK_FORBIDDEN",
                format!("Root path '{}' must not be a symlink.", abs.display()),
                "use a regular directory for CYBER_GIT_ROOT",
            ));
        }
        if !meta.is_dir() {
            return Err(GitWorkspaceError::new(
                "CYBER_GIT_ROOT_INVALID",
                format!("Root path '{}' is not a directory.", abs.display()),
                "use a directory path for CYBER_GIT_ROOT",
            ));
        }
    }
    Ok(abs)
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Option<JoinHandle<Vec<u8>>> {
    pipe.map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    })
}

fn joined(handle: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}

impl Workspace {
    pub fn new(root: PathBuf, worker: String) -> Result<Self, GitWorkspaceError> {
        let root = normalize_root(root)?;
        let worker = validate_worker_name(&worker)?;
        let workers_dir = root.join("workers");
        Ok(Self {
            repository: root.join("repository.git"),
            integration: root.join("main"),
            blobs_dir: root.join("blobs").join("sha256"),
            projection_dir: root.join("projection"),
            working: workers_dir.join(&worker),
            workers_dir,
            worker,
            root,
        })
    }

    pub fn resolve(
        root_override: Option<PathBuf>,
        worker_override: Option<String>,
    ) -> Result<Self, GitWorkspaceError> {
        let inferred = infer_from_cwd();
        let root = root_override
            .or_else(|| env_non_empty("CYBER_GIT_ROOT").map(PathBuf::from))
            .or_else(|| inferred.as_ref().map(|loc| loc.root.clone()))
            .ok_or_else(|| {
                GitWorkspaceError::new(
                    "CYBER_GIT_ROOT_REQUIRED",
                    "CYBER_GIT_ROOT is not set and current directory is not inside an investigation worktree.",
                    "pass --root <dir> or set CYBER_GIT_ROOT",
                )
            })?;
        let worker = worker_override
            .or_else(|| env_non_empty("CYBER_GIT_WORKER"))
            .or_else(|| inferred.and_then(|loc| loc.worker))
            .unwrap_or_else(|| "lead".to_string());
        Self::new(root, worker)
    }

    pub fn resolve_for_hook() -> Result<Self, GitWorkspaceError> {
        if let Some(loc) = infer_from_cwd() {
            if loc.in_main {
                return Err(GitWorkspaceError::new(
                    "CYBER_GIT_MAIN_DIRECT_COMMIT_FORBIDDEN",
                    "Direct commits inside the integration 'main/' worktree are forbidden.",
                    "commit inside your worker worktree under workers/<worker>/ so hooks auto-merge into main",
                ));
            }
            if let Some(worker) = loc.worker {
                return Self::new(loc.root, worker);
            }
        }
        Self::resolve(None, None)
    }

    pub fn branch_name(&self) -> String {
        format!("worker/{}", self.worker)
    }

    pub fn has_repository(&self) -> bool {
        self.repository.join("HEAD").is_file()
    }

    pub fn require_repository(&self) -> Result<(), GitWorkspaceError> {
        if self.has_repository() {
            return Ok(());
        }
        Err(GitWorkspaceError::new(
            "CYBER_GIT_NOT_INITIALIZED",
            format!(
                "Local investigation repository '{}' does not exist.",
                self.repository.display()
            ),
            "run 'cloudthinker cyber git join' first",
        ))
    }

    pub fn ensure_aux_dirs(&self) -> Result<(), GitWorkspaceError> {
        for dir in [
            &self.root,
            &self.workers_dir,
            &self.blobs_dir,
            &self.projection_dir,
        ] {
            private_dir(dir, "check filesystem permissions for CYBER_GIT_ROOT")?;
        }
        Ok(())
    }

    pub fn repo_lock(&self) -> Result<RepoLock, GitWorkspaceError> {
        private_dir(
            &self.root,
            "check filesystem permissions for CYBER_GIT_ROOT",
        )?;
        let lock_path = self.root.join(".pentest-git.lock");
        let failed = |message: String, next: &str| {
            GitWorkspaceError::new("CYBER_GIT_LOCK_FAILED", message, next)
        };
        let file = private_fs::open_private_file(&lock_path).map_err(|err| {
            failed(
                err,
                "remove any unsafe lock symlink and check permissions on CYBER_GIT_ROOT",
            )
        })?;
        let meta = file.metadata().map_err(|err| {
            failed(
                format!("Could not stat lock '{}': {err}", lock_path.display()),
                "check permissions on CYBER_GIT_ROOT",
            )
        })?;
        if !meta.is_file() {
            return Err(failed(
                format!("Lock path '{}' is not a regular file.", lock_path.display()),
                "remove the non-regular file at .pentest-git.lock and retry",
            ));
        }
        let contended_raw = fs2::lock_contended_error().raw_os_error();
        let deadline = Instant::now() + Duration::from_secs(LOCK_TIMEOUT_SECONDS);
        loop {
            let err = match file.try_lock_exclusive() {
                Ok(()) => return Ok(RepoLock { file }),
                Err(err) => err,
            };
            let contended = err.kind() == io::ErrorKind::WouldBlock
                || (contended_raw.is_some() && err.raw_os_error() == contended_raw);
            if !contended {
                return Err(failed(
                    format!("Could not lock '{}': {err}", lock_path.display()),
                    "check filesystem lock support and permissions on CYBER_GIT_ROOT",
                ));
            }
            if Instant::now() >= deadline {
                return Err(GitWorkspaceError::new(
                    "CYBER_GIT_LOCK_TIMEOUT",
                    format!(
                        "Timed out acquiring repository lock '{}': {err}",
                        lock_path.display()
                    ),
                    "wait for concurrent peer commit to finish and retry",
                ));
            }
            thread::sleep(Duration::from_millis(LOCK_POLL_MILLIS));
        }
    }

    pub fn git(&self, args: &[&str]) -> Result<GitOutput, GitWorkspaceError> {
        self.git_raw(args, None, None, None, &[0])
    }

    pub fn git_in(&self, cwd: &Path, args: &[&str]) -> Result<GitOutput, GitWorkspaceError> {
        self.git_raw(args, Some(cwd), None, None, &[0])
    }

    pub fn git_test(&self, cwd: Option<&Path>, args: &[&str]) -> Result<bool, GitWorkspaceError> {
        Ok(self.git_raw(args, cwd, None, None, &[0, 1])?.code == 0)
    }

    pub fn git_raw(
        &self,
        args: &[&str],
        cwd: Option<&Path>,
        stdin_data: Option<&[u8]>,
        index_file: Option<&str>,
        allowed: &[i32],
    ) -> Result<GitOutput, GitWorkspaceError> {
        let mut cmd = Command::new("git");
        for key in GIT_ENV_STRIP {
            cmd.env_remove(key);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        if let Some(idx) = index_file {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        #[cfg(windows)]
        let null_hooks = "core.hooksPath=NUL";
        #[cfg(not(windows))]
        let null_hooks = "core.hooksPath=/dev/null";
        let author_email = format!("user.email={}@cyber.local", self.worker);
        for config in [
            null_hooks,
            "core.quotePath=false",
            "protocol.allow=never",
            "commit.gpgsign=false",
            "user.name=Cyber Agent",
            &author_email,
        ] {
            cmd.args(["-c", config]);
        }
        match cwd {
            Some(dir) => cmd.current_dir(dir),
            None => cmd.arg("--git-dir").arg(&self.repository),
        };
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_data.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let failed = |message: String, next: &str| {
            GitWorkspaceError::new("CYBER_GIT_COMMAND_FAILED", message, next)
        };
        let mut child = cmd.spawn().map_err(|err| {
            failed(
                format!("Failed to spawn git: {err}"),
                "ensure git is installed and available on PATH",
            )
        })?;
        let writer = match (stdin_data, child.stdin.take()) {
            (Some(bytes), Some(mut stdin)) => {
                let owned = bytes.to_vec();
                Some(thread::spawn(move || stdin.write_all(&owned)))
            }
            _ => None,
        };
        let stdout_handle = drain(child.stdout.take());
        let stderr_handle = drain(child.stderr.take());
        let deadline = Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECONDS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(GIT_WAIT_POLL_MILLIS));
                }
                Ok(None) => {
                    break Err(GitWorkspaceError::new(
                        "CYBER_GIT_TIMEOUT",
                        format!(
                            "git {} timed out after {GIT_TIMEOUT_SECONDS}s.",
                            args.join(" ")
                        ),
                        "retry the git operation or inspect stuck processes",
                    ));
                }
                Err(err) => {
                    break Err(failed(
                        format!("Failed waiting for git: {err}"),
                        "retry the git operation",
                    ));
                }
            }
        };
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(h) = writer {
            let _ = h.join();
        }
        let stdout = joined(stdout_handle);
        let stderr = joined(stderr_handle);
        let code = status?.code().unwrap_or(-1);
        if !allowed.contains(&code) {
            return Err(failed(
                format!(
                    "git {} failed (exit {code}): {}",
                    args.join(" "),
                    String::from_utf8_lossy(&stderr).trim()
                ),
                "inspect git status inside the worktree and retry",
            ));
        }
        Ok(GitOutput { code, stdout })
    }

    pub fn main_sha(&self) -> Result<String, GitWorkspaceError> {
        Ok(self.git(&["rev-parse", "refs/heads/main"])?.text())
    }

    pub fn resolve_commit_sha(&self, raw: &str) -> Result<String, GitWorkspaceError> {
        let spec = format!("{}^{{commit}}", raw.trim());
        let out = self.git_raw(
            &["rev-parse", "--verify", "--end-of-options", &spec],
            None,
            None,
            None,
            &[0, 1, 128],
        )?;
        let sha = out.text();
        if out.code != 0 || sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(GitWorkspaceError::new(
                "CYBER_GIT_COMMIT_INVALID",
                format!("Invalid or unknown commit reference '{raw}'."),
                "provide a valid commit SHA inside the investigation repository",
            ));
        }
        Ok(sha)
    }

    pub fn merged(&self, commit: &str) -> Result<bool, GitWorkspaceError> {
        self.git_test(
            None,
            &["merge-base", "--is-ancestor", commit, "refs/heads/main"],
        )
    }

    pub fn merge_head(&self) -> Result<bool, GitWorkspaceError> {
        self.git_test(
            Some(&self.integration),
            &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
        )
    }

    pub fn conflicts(&self) -> Result<Vec<String>, GitWorkspaceError> {
        Ok(self
            .git_raw(
                &["diff", "--name-only", "--diff-filter=U"],
                Some(&self.integration),
                None,
                None,
                &[0, 1],
            )?
            .lines())
    }

    pub fn add_worktree(
        &self,
        path: &Path,
        new_branch: Option<&str>,
        start: &str,
    ) -> Result<(), GitWorkspaceError> {
        let path = path.to_string_lossy();
        match new_branch {
            Some(branch) => self.git(&["worktree", "add", "-b", branch, "--", &path, start]),
            None => self.git(&["worktree", "add", "--", &path, start]),
        }
        .map(drop)
    }
}

pub fn remove_path_if_present(path: &Path) -> Result<(), GitWorkspaceError> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        fs::remove_file(path)
    } else {
        fs::remove_dir_all(path)
    }
    .map_err(io_err(
        format!("Could not remove '{}'", path.display()),
        FS_NEXT,
    ))
}

pub fn atomic_write_bytes(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> Result<(), GitWorkspaceError> {
    let parent = path.parent().ok_or_else(|| {
        GitWorkspaceError::new(
            "CYBER_GIT_IO_ERROR",
            format!("Path '{}' has no parent directory.", path.display()),
            "provide a valid path",
        )
    })?;
    let shown = path.display();
    fs::create_dir_all(parent).map_err(io_err(
        format!("Could not create '{}'", parent.display()),
        FS_NEXT,
    ))?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(io_err(
        format!("Could not create temp file in '{}'", parent.display()),
        FS_NEXT,
    ))?;
    tmp.write_all(bytes).map_err(io_err(
        format!("Could not write temp file for '{shown}'"),
        DISK_NEXT,
    ))?;
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(m))
            .map_err(io_err(format!("Could not set mode on '{shown}'"), FS_NEXT))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    tmp.as_file().sync_all().map_err(io_err(
        format!("Could not sync temp file for '{shown}'"),
        DISK_NEXT,
    ))?;
    tmp.persist(path).map_err(|err| {
        io_err(format!("Could not atomically replace '{shown}'"), FS_NEXT)(err.error)
    })?;
    Ok(())
}

pub fn atomic_write_text(path: &Path, text: &str) -> Result<(), GitWorkspaceError> {
    atomic_write_bytes(path, text.as_bytes(), None)
}

fn strip_nul_json(val: serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => {
            if s.contains('\0') {
                serde_json::Value::String(s.replace('\0', ""))
            } else {
                serde_json::Value::String(s)
            }
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(strip_nul_json).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(k, v)| (k.replace('\0', ""), strip_nul_json(v)))
                .collect(),
        ),
        other => other,
    }
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    serde_json::from_value(strip_nul_json(value)).ok()
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

struct InferredLocation {
    root: PathBuf,
    worker: Option<String>,
    in_main: bool,
}

fn infer_from_cwd() -> Option<InferredLocation> {
    let cwd = std::env::current_dir().ok()?;
    let canonical = dunce::canonicalize(&cwd).unwrap_or(cwd);
    let is_root = |dir: &Path| dir.join("repository.git").join("HEAD").is_file();
    let found = |root: &Path, worker: Option<&str>, in_main: bool| InferredLocation {
        root: root.to_path_buf(),
        worker: worker.map(ToOwned::to_owned),
        in_main,
    };
    for ancestor in canonical.ancestors() {
        if let Some(parent) = ancestor.parent()
            && let Some(name) = ancestor.file_name().and_then(|n| n.to_str())
        {
            if name == "main" && is_root(parent) {
                return Some(found(parent, None, true));
            }
            if parent.file_name().and_then(|n| n.to_str()) == Some("workers")
                && let Some(root) = parent.parent()
                && is_root(root)
            {
                return Some(found(root, Some(name), false));
            }
        }
        if is_root(ancestor) {
            return Some(found(ancestor, None, false));
        }
    }
    None
}
