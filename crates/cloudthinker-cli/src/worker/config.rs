use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use cap_std::fs::{Dir, MetadataExt};
use cloudthinker_client::auth::worker_store::{private_directory, read_private, write_private};
use cloudthinker_client::{CtError, CtResult};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryIdentity {
    workdir_id: Uuid,
    device: u64,
    inode: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SavedIdentity {
    Absent,
    Matches,
    Replaced,
}

pub struct WorkdirIdentity {
    pub installation_id: Uuid,
    pub workdir_id: Uuid,
    pub root: Dir,
    pub path: PathBuf,
    pub state: PathBuf,
    pub background_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub output_baseline: std::sync::Arc<super::files::OutputBaseline>,
    process_lock: Option<std::fs::File>,
    served_lock: Option<std::fs::File>,
}

impl Drop for WorkdirIdentity {
    fn drop(&mut self) {
        for lock in [&self.process_lock, &self.served_lock]
            .into_iter()
            .flatten()
        {
            let _ = FileExt::unlock(lock);
        }
    }
}

impl WorkdirIdentity {
    pub fn open(workdir: &Path, state_root: &Path, outpost_id: Uuid) -> CtResult<Self> {
        let path = workdir.canonicalize().map_err(|_| invalid_directory())?;
        let root = Dir::open_ambient_dir(&path, cap_std::ambient_authority())
            .map_err(|_| invalid_directory())?;
        let state_root = state_root.canonicalize().map_err(|_| state_error())?;
        if state_root.starts_with(&path) {
            return Err(CtError::Usage(
                "worker state must be outside the served directory".into(),
            ));
        }
        let state_dir = private_directory(&state_root)?;
        let lock = create_lock(&state_dir, "identity.lock")?;
        lock.lock_exclusive().map_err(|_| state_error())?;
        let registered = installation_id(&state_dir).and_then(|installation| {
            Ok((installation, directory_identity(&state_dir, &root, &path)?))
        });
        FileExt::unlock(&lock).map_err(|_| state_error())?;
        let (installation_id, identity) = registered?;
        let state = state_root
            .join(outpost_id.to_string())
            .join(identity.workdir_id.to_string());
        let served_lock = served_directory_lock(&state_root, &path, &state)?;
        let dir = private_directory(&state)?;
        let process_lock = create_lock(&dir, "worker.lock")?;
        process_lock
            .try_lock_exclusive()
            .map_err(|_| CtError::Usage(already_served(&path, "")))?;
        let output_baseline = std::sync::Arc::new(super::files::output_baseline(&root));
        Ok(Self {
            installation_id,
            workdir_id: identity.workdir_id,
            root,
            path,
            state,
            background_bytes: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            output_baseline,
            process_lock: Some(process_lock),
            served_lock: Some(served_lock),
        })
    }

    pub fn rooted_at(&self, path: &Path) -> CtResult<Self> {
        let path = path.canonicalize().map_err(|_| invalid_directory())?;
        let root = Dir::open_ambient_dir(&path, cap_std::ambient_authority())
            .map_err(|_| invalid_directory())?;
        Ok(Self {
            installation_id: self.installation_id,
            workdir_id: self.workdir_id,
            root,
            path,
            state: self.state.clone(),
            background_bytes: self.background_bytes.clone(),
            output_baseline: std::sync::Arc::default(),
            process_lock: None,
            served_lock: None,
        })
    }

    pub fn saved(workdir: &Path, state_root: &Path) -> CtResult<SavedIdentity> {
        let path = workdir.canonicalize().map_err(|_| invalid_directory())?;
        let root = Dir::open_ambient_dir(&path, cap_std::ambient_authority())
            .map_err(|_| invalid_directory())?;
        let Ok(state_dir) = Dir::open_ambient_dir(state_root, cap_std::ambient_authority()) else {
            return Ok(SavedIdentity::Absent);
        };
        let key = identity_key(&path);
        if !state_dir.try_exists(&key).map_err(|_| state_error())? {
            return Ok(SavedIdentity::Absent);
        }
        let saved: DirectoryIdentity =
            serde_json::from_slice(&read_private(&state_dir, &key, 1024)?)
                .map_err(|_| state_error())?;
        let metadata = root.dir_metadata().map_err(|_| invalid_directory())?;
        Ok(if saved.inode == metadata.ino() {
            SavedIdentity::Matches
        } else {
            SavedIdentity::Replaced
        })
    }

    pub fn forget(workdir: &Path, state_root: &Path) -> CtResult<()> {
        let path = workdir.canonicalize().map_err(|_| invalid_directory())?;
        let state_root = state_root.canonicalize().map_err(|_| state_error())?;
        let state_dir = private_directory(&state_root)?;
        let lock = create_lock(&state_dir, "identity.lock")?;
        lock.lock_exclusive().map_err(|_| state_error())?;
        let removed = match state_dir.remove_file(identity_key(&path)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(state_error()),
        };
        FileExt::unlock(&lock).map_err(|_| state_error())?;
        removed
    }

    pub fn revalidate(&self) -> CtResult<()> {
        let current = Dir::open_ambient_dir(&self.path, cap_std::ambient_authority())
            .map_err(|_| invalid_directory())?;
        let before = self.root.dir_metadata().map_err(|_| invalid_directory())?;
        let after = current.dir_metadata().map_err(|_| invalid_directory())?;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(invalid_directory());
        }
        Ok(())
    }
}

fn installation_id(state_dir: &Dir) -> CtResult<Uuid> {
    if state_dir
        .try_exists("installation.json")
        .map_err(|_| state_error())?
    {
        return serde_json::from_slice(&read_private(state_dir, "installation.json", 256)?)
            .map_err(|_| state_error());
    }
    let id = Uuid::new_v4();
    write_private(
        state_dir,
        "installation.json",
        &serde_json::to_vec(&id).map_err(|_| state_error())?,
    )?;
    Ok(id)
}

fn directory_identity(state_dir: &Dir, root: &Dir, path: &Path) -> CtResult<DirectoryIdentity> {
    let key = identity_key(path);
    let metadata = root.dir_metadata().map_err(|_| invalid_directory())?;
    if state_dir.try_exists(&key).map_err(|_| state_error())? {
        let saved: DirectoryIdentity =
            serde_json::from_slice(&read_private(state_dir, &key, 1024)?)
                .map_err(|_| state_error())?;
        if saved.inode != metadata.ino() {
            return Err(replaced_directory());
        }
        if saved.device == metadata.dev() {
            return Ok(saved);
        }
        let moved = DirectoryIdentity {
            device: metadata.dev(),
            ..saved
        };
        write_private(
            state_dir,
            &key,
            &serde_json::to_vec(&moved).map_err(|_| state_error())?,
        )?;
        return Ok(moved);
    }
    let saved = DirectoryIdentity {
        workdir_id: Uuid::new_v4(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    write_private(
        state_dir,
        &key,
        &serde_json::to_vec(&saved).map_err(|_| state_error())?,
    )?;
    Ok(saved)
}

fn identity_key(path: &Path) -> String {
    format!(
        "directory-{:x}.json",
        Sha256::digest(path.as_os_str().as_encoded_bytes())
    )
}

fn already_served(served: &Path, source: &str) -> String {
    format!(
        "a worker already serves {}{source}. Press Ctrl-C in its terminal, or stop its service with `cloudthinker worker service stop --outpost <name> --workdir <folder>`, then start again.",
        served.display()
    )
}

fn served_directory_lock(
    state_root: &Path,
    served: &Path,
    state: &Path,
) -> CtResult<std::fs::File> {
    let parent = state_root.parent().ok_or_else(state_error)?;
    let dir = private_directory(&parent.join("served"))?;
    let name = format!(
        "{:x}.lock",
        Sha256::digest(served.as_os_str().as_encoded_bytes())
    );
    let mut lock = create_lock(&dir, &name)?;
    if lock.try_lock_exclusive().is_err() {
        let mut holder = String::new();
        let _ = lock.read_to_string(&mut holder);
        let holder = holder.trim();
        let source = if holder.is_empty() {
            String::new()
        } else {
            format!(" from state {holder}")
        };
        return Err(CtError::Usage(already_served(served, &source)));
    }
    lock.set_len(0)
        .and_then(|()| lock.write_all(state.as_os_str().as_encoded_bytes()))
        .map_err(|_| state_error())?;
    Ok(lock)
}

fn create_lock(dir: &Dir, name: &str) -> CtResult<std::fs::File> {
    use cap_std::fs::{OpenOptions, OpenOptionsExt, PermissionsExt};
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    let file = dir.open_with(name, &options).map_err(|_| state_error())?;
    let metadata = file.metadata().map_err(|_| state_error())?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(state_error());
    }
    Ok(file.into_std())
}

fn invalid_directory() -> CtError {
    CtError::Usage(format!(
        "WORKDIR_IDENTITY_CHANGED: the served folder is unavailable or was replaced. {RESET_HINT}"
    ))
}

fn replaced_directory() -> CtError {
    CtError::Usage(format!(
        "WORKDIR_IDENTITY_CHANGED: the served folder was replaced since this outpost last served it. {RESET_HINT}"
    ))
}

const RESET_HINT: &str = "To serve the new folder, run `cloudthinker worker start` once more with the same --outpost and --workdir plus --reset-folder, then restart the worker service if you use one.";

fn state_error() -> CtError {
    CtError::Store("worker identity could not be persisted securely".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_wo_27_restart_preserves_identity_and_28_replacement_rejected() {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let state = temporary.path().join("state");
        private_directory(&state).unwrap();
        let target = Uuid::new_v4();
        let first = WorkdirIdentity::open(&work, &state, target).unwrap();
        let expected = (first.installation_id, first.workdir_id);
        assert!(WorkdirIdentity::open(&work, &state, target).is_err());
        drop(first);
        let second = WorkdirIdentity::open(&work, &state, target).unwrap();
        assert_eq!((second.installation_id, second.workdir_id), expected);
        std::fs::rename(&work, temporary.path().join("old-project")).unwrap();
        std::fs::create_dir(&work).unwrap();
        assert!(second.revalidate().is_err());
        drop(second);
        assert!(matches!(
            WorkdirIdentity::open(&work, &state, target),
            Err(CtError::Usage(message)) if message.contains("--reset-folder")
        ));
        WorkdirIdentity::forget(&work, &state).unwrap();
        let reset = WorkdirIdentity::open(&work, &state, target).unwrap();
        assert_eq!(reset.installation_id, expected.0);
        assert_ne!(reset.workdir_id, expected.1);
    }

    #[test]
    fn renumbered_volume_keeps_the_folder_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let state = temporary.path().join("state");
        private_directory(&state).unwrap();
        let target = Uuid::new_v4();
        let first = WorkdirIdentity::open(&work, &state, target).unwrap();
        let expected = first.workdir_id;
        drop(first);
        let key = state.join(identity_key(&work.canonicalize().unwrap()));
        let mut saved: DirectoryIdentity =
            serde_json::from_slice(&std::fs::read(&key).unwrap()).unwrap();
        let device = saved.device;
        saved.device = device.wrapping_add(4);
        std::fs::write(&key, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(
            WorkdirIdentity::saved(&work, &state).unwrap(),
            SavedIdentity::Matches
        );
        let reopened = WorkdirIdentity::open(&work, &state, target).unwrap();
        assert_eq!(reopened.workdir_id, expected);
        let rewritten: DirectoryIdentity =
            serde_json::from_slice(&std::fs::read(&key).unwrap()).unwrap();
        assert_eq!(rewritten.device, device);
    }

    #[test]
    fn state_root_inside_the_served_directory_is_rejected() {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(work.join("state")).unwrap();
        for state in [work.join("state"), work.clone()] {
            assert!(matches!(
                WorkdirIdentity::open(&work, &state, Uuid::new_v4()),
                Err(CtError::Usage(message))
                    if message.contains("outside the served directory")
            ));
        }
        let outside = temporary.path().join("state");
        private_directory(&outside).unwrap();
        assert!(WorkdirIdentity::open(&work, &outside, Uuid::new_v4()).is_ok());
    }

    #[test]
    fn ca_bg_22_second_state_root_cannot_serve_the_same_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        let other_work = temporary.path().join("other");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&other_work).unwrap();
        let state = temporary.path().join("state-a");
        let other_state = temporary.path().join("state-b");
        private_directory(&state).unwrap();
        private_directory(&other_state).unwrap();
        let first = WorkdirIdentity::open(&work, &state, Uuid::new_v4()).unwrap();
        let refused = WorkdirIdentity::open(&work, &other_state, Uuid::new_v4());
        let served = work.canonicalize().unwrap();
        assert!(matches!(
            refused,
            Err(CtError::Usage(message))
                if message.contains(&served.display().to_string())
                    && message.contains(&first.state.display().to_string())
        ));
        assert!(WorkdirIdentity::open(&work, &state, Uuid::new_v4()).is_err());
        let second = WorkdirIdentity::open(&other_work, &other_state, Uuid::new_v4()).unwrap();
        drop(first);
        drop(second);
        assert!(WorkdirIdentity::open(&work, &other_state, Uuid::new_v4()).is_ok());
    }
}
