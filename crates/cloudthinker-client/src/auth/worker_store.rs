use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::store::config_dir;
use crate::{CtError, CtResult, origin_of, shell_word};

pub const WORKER_TOKEN_ENV: &str = "CLOUDTHINKER_WORKER_TOKEN";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCredential {
    pub target_id: Uuid,
    pub name: String,
    pub token: String,
}

pub fn validate_worker_token(token: &str) -> CtResult<()> {
    if token.trim().is_empty() {
        return Err(CtError::Auth("worker credential token is empty".into()));
    }
    if !token.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(CtError::Auth(
            "worker credential token contains invalid characters".into(),
        ));
    }
    Ok(())
}

pub struct WorkerStore {
    dir: Dir,
    state_root: PathBuf,
    list_command: String,
}

impl WorkerStore {
    pub fn open_default(base_url: &str) -> CtResult<Self> {
        Self::open(&config_dir()?.join("worker-state"), base_url)
    }

    pub fn default_state_root(base_url: &str) -> CtResult<PathBuf> {
        let origin = origin_of(base_url)?;
        let digest = format!("{:x}", Sha256::digest(origin.as_bytes()));
        Ok(config_dir()?.join("worker-state").join(digest))
    }

    pub fn open(root: &Path, base_url: &str) -> CtResult<Self> {
        Ok(Self::open_at(root, base_url)?)
    }

    fn open_at(root: &Path, base_url: &str) -> Result<Self, StoreFailure> {
        let origin = origin_of(base_url)?;
        let digest = format!("{:x}", Sha256::digest(origin.as_bytes()));
        let state_root = root.join(digest);
        let dir = open_private_directory(&state_root)?;
        Ok(Self {
            dir,
            state_root,
            list_command: crate::server_command("worker outpost ls --json", base_url),
        })
    }

    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    pub fn save(&self, credential: &WorkerCredential) -> CtResult<()> {
        validate_worker_token(&credential.token)
            .map_err(|_| store_error("the credential holds an invalid token"))?;
        let bytes = serde_json::to_vec(credential).map_err(|_| store_error("encoding failed"))?;
        write_private(&self.dir, &format!("{}.json", credential.target_id), &bytes)
    }

    pub fn inspect(base_url: &str, selector: Option<&str>) -> Result<Selected, StoreFailure> {
        let store = Self::open_at(&config_dir()?.join("worker-state"), base_url)?;
        match selector {
            Some(selector) => store.select(selector),
            None => store.sole().map(Selected::alone),
        }
    }

    pub fn load(&self, selector: &str) -> CtResult<WorkerCredential> {
        Ok(self.select(selector)?.credential)
    }

    pub fn only(&self) -> CtResult<WorkerCredential> {
        Ok(self.sole()?)
    }

    pub fn select(&self, selector: &str) -> Result<Selected, StoreFailure> {
        if let Ok(id) = Uuid::parse_str(selector) {
            return match self.read(id) {
                Ok(credential) => Ok(Selected::alone(credential)),
                Err(ReadFailure::Missing) => Err(missing_credential(selector).into()),
                Err(ReadFailure::Broken(file)) => Err(file.failure(&self.state_root)),
            };
        }
        let stored = self.all()?;
        let mut usable: Vec<_> = stored
            .usable
            .into_iter()
            .filter(|credential| credential.name == selector)
            .collect();
        let (mut namesakes, others): (Vec<_>, Vec<_>) = stored
            .broken
            .into_iter()
            .partition(|file| file.name.as_deref() == Some(selector));
        match (usable.pop(), namesakes.pop()) {
            (Some(credential), None) if usable.is_empty() => Ok(Selected {
                credential,
                skipped: others
                    .iter()
                    .map(|file| file.line(&self.state_root))
                    .collect(),
            }),
            (None, Some(file)) if namesakes.is_empty() => Err(file.failure(&self.state_root)),
            (None, None) if others.is_empty() => Err(missing_credential(selector).into()),
            (None, None) => Err(self.unmatched(selector, &others)),
            _ => Err(CtError::Usage(format!(
                "self-hosted sandbox name is ambiguous; use its id. List ids with `{}`.",
                self.list_command
            ))
            .into()),
        }
    }

    fn sole(&self) -> Result<WorkerCredential, StoreFailure> {
        let StoredCredentials {
            mut usable,
            mut broken,
        } = self.all()?;
        match (usable.len(), broken.len()) {
            (0, 0) => Err(CtError::Usage(
                "no self-hosted sandbox is set up on this machine; run `cloudthinker worker start --register <reference> --workdir <folder>` with a command from Settings > Sandboxes, or create one with `cloudthinker worker outpost create <name>`".into(),
            )
            .into()),
            (1, 0) => Ok(usable.remove(0)),
            (0, 1) => Err(broken.remove(0).failure(&self.state_root)),
            (0, _) => Err(StoreFailure::Problem {
                problem: format!(
                    "none of the saved worker credential files can be used: {}",
                    self.lines(&broken)
                ),
                step: "Repair them, then try again.".into(),
            }),
            (good, bad) => Err(CtError::Usage(format!(
                "this machine holds {} self-hosted sandboxes; pick one with --outpost <name>{}",
                good + bad,
                self.unusable_note(&broken)
            ))
            .into()),
        }
    }

    fn unmatched(&self, selector: &str, files: &[BrokenFile]) -> StoreFailure {
        let lead = if files.iter().any(|file| file.name.is_none()) {
            "It may be one of these saved files, which cannot be used"
        } else {
            "These saved files belong to other names and cannot be used"
        };
        StoreFailure::Unmatched {
            problem: format!(
                "no usable worker credential for self-hosted sandbox `{selector}`. {lead}: {}",
                self.lines(files)
            ),
            step: "Repair the file or check the name, then try again. If the sandbox was never set up here, enroll it with the command from Settings > Sandboxes.".into(),
        }
    }

    fn lines(&self, files: &[BrokenFile]) -> String {
        files
            .iter()
            .map(|file| file.line(&self.state_root))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn unusable_note(&self, files: &[BrokenFile]) -> String {
        if files.is_empty() {
            return String::new();
        }
        format!(
            ". These saved credential files cannot be used: {}",
            self.lines(files)
        )
    }

    fn all(&self) -> Result<StoredCredentials, StoreFailure> {
        let unlisted = |error: std::io::Error| StoreFailure::Problem {
            problem: format!(
                "the saved worker credentials in {} could not be listed ({error})",
                self.state_root.display()
            ),
            step: "Make sure this user can read that directory, then try again.".into(),
        };
        let mut stored = StoredCredentials::default();
        for entry in self.dir.entries().map_err(unlisted)? {
            let name = entry.map_err(unlisted)?.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            match self.read(id) {
                Ok(credential) => stored.usable.push(credential),
                Err(ReadFailure::Broken(file)) => stored.broken.push(file),
                Err(ReadFailure::Missing) => {}
            }
        }
        Ok(stored)
    }

    fn read(&self, id: Uuid) -> Result<WorkerCredential, ReadFailure> {
        let file = format!("{id}.json");
        let broken = |reason: String, repair: Repair| {
            ReadFailure::Broken(BrokenFile {
                name: stored_name(&self.dir, &file),
                file: file.clone(),
                reason,
                repair,
            })
        };
        let bytes = match read_private_inner(&self.dir, &file, CREDENTIAL_LIMIT) {
            Ok(bytes) => bytes,
            Err(FileFault::NotFound(_)) => return Err(ReadFailure::Missing),
            Err(fault) => {
                let repair = match fault {
                    FileFault::Unsafe {
                        command: Some(command),
                        ..
                    } => Repair::Run(command),
                    FileFault::TooLarge => Repair::Replace,
                    _ => Repair::Access,
                };
                return Err(broken(fault.reason(), repair));
            }
        };
        let unusable = |reason: &str| broken(reason.into(), Repair::Replace);
        let credential: WorkerCredential =
            serde_json::from_slice(&bytes).map_err(|_| unusable("it is not valid JSON"))?;
        if credential.target_id != id {
            return Err(unusable("it names a different self-hosted sandbox"));
        }
        validate_worker_token(&credential.token).map_err(|_| {
            unusable(if credential.token.trim().is_empty() {
                "it holds an empty token"
            } else {
                "it holds an invalid token"
            })
        })?;
        Ok(credential)
    }
}

const CREDENTIAL_LIMIT: u64 = 65536;

pub struct Selected {
    pub credential: WorkerCredential,
    pub skipped: Vec<String>,
}

impl Selected {
    fn alone(credential: WorkerCredential) -> Self {
        Self {
            credential,
            skipped: Vec::new(),
        }
    }
}

pub enum StoreFailure {
    Problem { problem: String, step: String },
    Unmatched { problem: String, step: String },
    Refused(CtError),
}

impl From<CtError> for StoreFailure {
    fn from(error: CtError) -> Self {
        Self::Refused(error)
    }
}

impl From<StoreFailure> for CtError {
    fn from(failure: StoreFailure) -> Self {
        match failure {
            StoreFailure::Problem { problem, step } => Self::Store(format!("{problem}. {step}")),
            StoreFailure::Unmatched { problem, step } => Self::Auth(format!("{problem}. {step}")),
            StoreFailure::Refused(error) => error,
        }
    }
}

enum ReadFailure {
    Missing,
    Broken(BrokenFile),
}

enum Repair {
    Run(&'static str),
    Access,
    Replace,
}

struct BrokenFile {
    file: String,
    name: Option<String>,
    reason: String,
    repair: Repair,
}

impl BrokenFile {
    fn path(&self, root: &Path) -> String {
        root.join(&self.file).display().to_string()
    }

    fn line(&self, root: &Path) -> String {
        let path = self.path(root);
        let step = match self.repair {
            Repair::Run(command) => format!("run `{command} {}`", shell_word(&path)),
            Repair::Access => "make it a regular file that only this user can read".into(),
            Repair::Replace => {
                "repair it, or delete it and enroll that self-hosted sandbox again".into()
            }
        };
        format!("{path} ({}; {step})", self.reason)
    }

    fn failure(self, root: &Path) -> StoreFailure {
        StoreFailure::Problem {
            problem: format!(
                "the worker credential file {} in {} cannot be used: {}",
                self.file,
                root.display(),
                self.reason
            ),
            step: match self.repair {
                Repair::Run(command) => {
                    format!("Run `{command} {}`.", shell_word(&self.path(root)))
                }
                Repair::Access => {
                    "Make it a regular file that only this user can read, then try again.".into()
                }
                Repair::Replace => "Repair it and try again. If you cannot, delete it, which removes the saved credential, and enroll this self-hosted sandbox again with a new command from Settings > Sandboxes.".into(),
            },
        }
    }
}

#[derive(Deserialize)]
struct StoredName {
    name: String,
}

fn stored_name(dir: &Dir, file: &str) -> Option<String> {
    let opened = open_unfollowed(dir, file).ok()?;
    if !opened.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    opened.take(CREDENTIAL_LIMIT).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice::<StoredName>(&bytes)
        .ok()
        .map(|stored| stored.name)
}

#[derive(Default)]
struct StoredCredentials {
    usable: Vec<WorkerCredential>,
    broken: Vec<BrokenFile>,
}

pub fn private_directory(path: &Path) -> CtResult<Dir> {
    Ok(open_private_directory(path)?)
}

fn open_private_directory(path: &Path) -> Result<Dir, StoreFailure> {
    #[cfg(unix)]
    {
        private_directory_inner(path).map_err(|fault| StoreFailure::Problem {
            problem: format!(
                "the private directory {} cannot be used: {}",
                path.display(),
                fault.reason()
            ),
            step: match fault {
                FileFault::Unsafe {
                    command: Some(command),
                    ..
                } => format!(
                    "Run `{command} {}`.",
                    shell_word(&path.display().to_string())
                ),
                _ => "Make sure it is a real directory that this user owns and can write to, then try again.".into(),
            },
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(CtError::Usage(
            "the worker is not available on Windows; run it in WSL2 or on a Linux host".into(),
        )
        .into())
    }
}

#[cfg(unix)]
fn private_directory_inner(path: &Path) -> Result<Dir, FileFault> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| FileFault::io("it could not be created", &error))?;
    let inspect = |error: std::io::Error| FileFault::io("it could not be inspected", &error);
    let metadata = std::fs::symlink_metadata(path).map_err(inspect)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(FileFault::refused("it is a symlink or not a directory"));
    }
    let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())
        .map_err(|error| FileFault::io("it could not be opened", &error))?;
    validate_metadata(&dir.dir_metadata().map_err(inspect)?, true)?;
    Ok(dir)
}

enum FileFault {
    NotFound(std::io::Error),
    Unsafe {
        reason: String,
        command: Option<&'static str>,
    },
    TooLarge,
}

impl FileFault {
    fn refused(reason: impl Into<String>) -> Self {
        Self::Unsafe {
            reason: reason.into(),
            command: None,
        }
    }

    fn io(check: &str, error: &std::io::Error) -> Self {
        Self::refused(format!("{check} ({error})"))
    }

    fn reason(&self) -> String {
        match self {
            Self::NotFound(error) => format!("the file could not be opened ({error})"),
            Self::Unsafe { reason, .. } => reason.clone(),
            Self::TooLarge => "the file is larger than expected".into(),
        }
    }
}

fn open_unfollowed(dir: &Dir, name: &str) -> std::io::Result<cap_std::fs::File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits().cast_signed());
    }
    options.read(true);
    dir.open_with(name, &options)
}

fn read_private_inner(dir: &Dir, name: &str, limit: u64) -> Result<Vec<u8>, FileFault> {
    let file = open_unfollowed(dir, name).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            return FileFault::NotFound(error);
        }
        #[cfg(unix)]
        if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return FileFault::refused("the file is a symlink");
        }
        #[cfg(unix)]
        if error.kind() == std::io::ErrorKind::PermissionDenied
            && let Ok(metadata) = dir.symlink_metadata(name)
        {
            return match validate_metadata(&metadata, false) {
                Err(fault) => fault,
                Ok(()) => FileFault::Unsafe {
                    reason: "this user cannot read it".into(),
                    command: Some("chmod 600"),
                },
            };
        }
        FileFault::io("the file could not be opened", &error)
    })?;
    validate_metadata(
        &file
            .metadata()
            .map_err(|error| FileFault::io("the file could not be inspected", &error))?,
        false,
    )?;
    let bounded = limit.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(bounded)
        .read_to_end(&mut bytes)
        .map_err(|error| FileFault::io("the file could not be read", &error))?;
    if bytes.len() as u64 > limit {
        return Err(FileFault::TooLarge);
    }
    Ok(bytes)
}

pub fn read_private(dir: &Dir, name: &str, limit: u64) -> CtResult<Vec<u8>> {
    read_private_inner(dir, name, limit).map_err(|fault| store_error(&fault.reason()))
}

struct TempFileGuard<'a> {
    dir: &'a Dir,
    name: &'a str,
    active: bool,
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.dir.remove_file(self.name);
        }
    }
}

pub fn write_private(dir: &Dir, name: &str, bytes: &[u8]) -> CtResult<()> {
    let temporary = format!(".{}.tmp", Uuid::new_v4());
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.mode(0o600).custom_flags(flags.bits().cast_signed());
    }
    let mut file = dir
        .open_with(&temporary, &options)
        .map_err(|error| io_error("the file could not be created", &error))?;
    let mut guard = TempFileGuard {
        dir,
        name: &temporary,
        active: true,
    };
    file.write_all(bytes)
        .map_err(|error| io_error("the file could not be written", &error))?;
    file.sync_all()
        .map_err(|error| io_error("the file could not be written", &error))?;
    drop(file);
    dir.rename(&temporary, dir, name)
        .map_err(|error| io_error("the file could not be replaced", &error))?;
    guard.active = false;
    dir.open(".")
        .map_err(|error| io_error("the directory could not be synced", &error))?
        .sync_all()
        .map_err(|error| io_error("the directory could not be synced", &error))
}

fn validate_metadata(metadata: &cap_std::fs::Metadata, directory: bool) -> Result<(), FileFault> {
    #[cfg(unix)]
    {
        use cap_std::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(FileFault::Unsafe {
                reason: "it is owned by another user".into(),
                command: Some(if directory {
                    "sudo chown -R $USER"
                } else {
                    "sudo chown $USER"
                }),
            });
        }
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(FileFault::Unsafe {
                reason: format!(
                    "its mode {:o} lets other users read it; expected {}",
                    mode & 0o777,
                    if directory { "700" } else { "600" }
                ),
                command: Some(if directory { "chmod 700" } else { "chmod 600" }),
            });
        }
        if directory && !metadata.is_dir() {
            return Err(FileFault::refused("it is not a directory"));
        }
        if !directory && !metadata.is_file() {
            return Err(FileFault::refused("it is not a regular file"));
        }
        if !directory && metadata.nlink() != 1 {
            return Err(FileFault::refused(format!(
                "it has {} hard links; expected 1",
                metadata.nlink()
            )));
        }
    }
    Ok(())
}

fn store_error(check: &str) -> CtError {
    CtError::Store(format!(
        "worker state could not be accessed securely: {check}"
    ))
}

fn io_error(check: &str, error: &std::io::Error) -> CtError {
    store_error(&format!("{check} ({error})"))
}

fn missing_credential(selector: &str) -> CtError {
    CtError::Auth(format!(
        "no stored worker credential for self-hosted sandbox `{selector}`; enroll it again with the command from Settings > Sandboxes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_wo_31_store_is_private_and_origin_scoped() {
        let root = tempfile::tempdir().unwrap();
        let first = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        let id = Uuid::new_v4();
        first
            .save(&WorkerCredential {
                target_id: id,
                name: "build".into(),
                token: "private-token".into(),
            })
            .unwrap();
        assert_eq!(first.load("build").unwrap().target_id, id);
        assert_eq!(first.load(&id.to_string()).unwrap().token, "private-token");
        let other = WorkerStore::open(&root.path().join("workers"), "https://two.example").unwrap();
        assert!(other.load("build").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(first.state_root.join(format!("{id}.json")))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn ca_wo_31_a_name_two_outposts_share_must_be_resolved_by_id() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        assert!(
            matches!(store.only(), Err(CtError::Usage(message)) if message.contains("no self-hosted sandbox"))
        );
        for id in [first, second] {
            store
                .save(&WorkerCredential {
                    target_id: id,
                    name: "build".into(),
                    token: format!("token-{id}"),
                })
                .unwrap();
            if id == first {
                assert_eq!(store.only().unwrap().target_id, first);
            }
        }
        assert!(
            matches!(store.only(), Err(CtError::Usage(message)) if message.contains("2 self-hosted sandboxes"))
        );

        let Err(error) = store.load("build") else {
            panic!("the name matches two entries");
        };
        assert!(
            matches!(&error, CtError::Usage(message) if message.contains("ambiguous")),
            "got {error:?}"
        );
        assert_eq!(store.load(&first.to_string()).unwrap().target_id, first);
    }

    #[test]
    fn ca_wo_31_read_private_refuses_a_file_over_its_limit() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        write_private(&store.dir, "big.json", &[b'x'; 64]).unwrap();

        assert_eq!(read_private(&store.dir, "big.json", 64).unwrap().len(), 64);
        assert!(read_private(&store.dir, "big.json", 63).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ca_wo_31_reject_symlink_and_public_credentials() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        let id = Uuid::new_v4();
        let path = store.state_root.join(format!("{id}.json"));
        symlink(root.path().join("outside"), &path).unwrap();
        assert!(store.load(&id.to_string()).is_err());
        std::fs::remove_file(&path).unwrap();
        store
            .save(&WorkerCredential {
                target_id: id,
                name: "build".into(),
                token: "private".into(),
            })
            .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let Err(error) = store.load(&id.to_string()) else {
            panic!("a public credential must be refused");
        };
        assert!(
            matches!(&error, CtError::Store(message) if message.contains("mode 644") && message.contains("expected 600")),
            "{error:?}"
        );
    }

    #[test]
    fn a_missing_credential_asks_for_registration_instead_of_reporting_tampering() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        let id = Uuid::new_v4();

        for selector in [id.to_string(), "build".to_string()] {
            let Err(error) = store.load(&selector) else {
                panic!("no credential is stored");
            };
            assert!(
                matches!(&error, CtError::Auth(message) if message.contains(&selector) && message.contains("Settings > Sandboxes")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn read_private_handles_u64_max_limit_without_overflow() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        write_private(&store.dir, "small.json", b"ok").unwrap();
        assert_eq!(
            read_private(&store.dir, "small.json", u64::MAX).unwrap(),
            b"ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_private_refuses_fifo_and_hardlink_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();

        let fifo_path = store.state_root.join("pipe.json");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo_path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let Err(error) = read_private(&store.dir, "pipe.json", 64) else {
            panic!("a FIFO must be rejected without blocking");
        };
        assert!(
            matches!(&error, CtError::Store(message) if message.contains("not a regular file")),
            "{error:?}"
        );

        let first = store.state_root.join("orig.json");
        let second = store.state_root.join("link.json");
        write_private(&store.dir, "orig.json", b"secret").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        let Err(error) = read_private(&store.dir, "link.json", 64) else {
            panic!("a hard-linked file must be rejected");
        };
        assert!(
            matches!(&error, CtError::Store(message) if message.contains("hard links")),
            "{error:?}"
        );
    }

    #[test]
    fn write_private_removes_temp_file_when_rename_fails() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        store.dir.create_dir("blocked").unwrap();

        assert!(write_private(&store.dir, "blocked", b"secret-token").is_err());

        let leftovers: Vec<String> = std::fs::read_dir(&store.state_root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary secret files leaked: {leftovers:?}"
        );
    }

    #[test]
    fn validate_worker_token_rejects_empty_whitespace_and_control_chars() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("workers"), "https://one.example").unwrap();
        let id = Uuid::new_v4();

        for bad in [
            "", "   ", "tok\nen", "tok\ren", "tok\0en", "tok en", "tok-\x7f", "tok-é",
        ] {
            assert!(validate_worker_token(bad).is_err(), "accepted {bad:?}");
            assert!(
                store
                    .save(&WorkerCredential {
                        target_id: id,
                        name: "build".into(),
                        token: bad.into(),
                    })
                    .is_err(),
                "save accepted {bad:?}"
            );
            let raw = serde_json::to_vec(&WorkerCredential {
                target_id: id,
                name: "build".into(),
                token: bad.into(),
            })
            .unwrap();
            write_private(&store.dir, &format!("{id}.json"), &raw).unwrap();
            assert!(
                store.load(&id.to_string()).is_err(),
                "load accepted {bad:?}"
            );
        }
    }
}
