use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CtError, CtResult};

const CACHE_FILE_NAME: &str = "update-check.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCache {
    pub channel: Option<String>,
    pub latest_version: Option<String>,
    pub checked_at_unix: u64,
    pub failed_at_unix: u64,
    pub dismissed_version: Option<String>,
}

pub fn update_cache_path() -> CtResult<PathBuf> {
    Ok(cloudthinker_home()?.join(CACHE_FILE_NAME))
}

pub(crate) fn cloudthinker_home() -> CtResult<PathBuf> {
    let home = dirs::home_dir()
        .ok_or_else(|| CtError::Store("could not resolve the home directory".to_string()))?;
    Ok(home.join(".cloudthinker"))
}

impl UpdateCache {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> CtResult<()> {
        write_json_file(path, self)
    }

    pub fn latest_for(&self, channel: &str) -> Option<&str> {
        (self.channel.as_deref() == Some(channel))
            .then_some(self.latest_version.as_deref())
            .flatten()
    }

    pub fn is_fresh(
        &self,
        channel: &str,
        now_unix: u64,
        max_age_secs: u64,
        retry_after_secs: u64,
    ) -> bool {
        self.channel.as_deref() == Some(channel)
            && (younger_than(self.checked_at_unix, now_unix, max_age_secs)
                || younger_than(self.failed_at_unix, now_unix, retry_after_secs))
    }

    pub fn record_check(&mut self, channel: &str, latest: Option<String>, now_unix: u64) {
        if self.channel.as_deref() != Some(channel) {
            self.latest_version = None;
            self.checked_at_unix = 0;
            self.failed_at_unix = 0;
        }
        self.channel = Some(channel.to_string());
        match latest {
            Some(version) => {
                self.latest_version = Some(version);
                self.checked_at_unix = now_unix;
                self.failed_at_unix = 0;
            }
            None => self.failed_at_unix = now_unix,
        }
    }

    pub fn is_dismissed(&self, version: &str) -> bool {
        self.dismissed_version.as_deref() == Some(version)
    }
}

fn younger_than(stamp_unix: u64, now_unix: u64, max_age_secs: u64) -> bool {
    stamp_unix > 0
        && now_unix
            .checked_sub(stamp_unix)
            .is_some_and(|age| age < max_age_secs)
}

pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T) -> CtResult<()> {
    let body = serde_json::to_vec_pretty(value).map_err(|e| CtError::Store(e.to_string()))?;
    write_file(path, &body)
}

pub(crate) fn write_file(path: &Path, body: &[u8]) -> CtResult<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| CtError::Store(format!("no parent for {}", path.display())))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(CACHE_FILE_NAME);
    std::fs::create_dir_all(parent).map_err(|e| store_error("create", parent, &e))?;
    let mut tmp = None;
    for _ in 0..8 {
        let candidate = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(body).and_then(|()| file.sync_all()) {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(store_error("write", &candidate, &err));
                }
                tmp = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(store_error("write", &candidate, &err)),
        }
    }
    let Some(tmp) = tmp else {
        return Err(CtError::Store(format!(
            "could not allocate temporary file for {}",
            path.display()
        )));
    };
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        store_error("replace", path, &e)
    })
}

fn store_error(action: &str, path: &Path, error: &std::io::Error) -> CtError {
    CtError::Store(format!("could not {action} {}: {error}", path.display()))
}
