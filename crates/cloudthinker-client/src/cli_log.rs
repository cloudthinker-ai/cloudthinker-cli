use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::auth::store::config_dir;
use crate::redact::Redactor;

const LOG_FILE: &str = "cli.log";
const ROTATE_BYTES: u64 = 1024 * 1024;
const KEEP_OLD: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
}

struct Logger {
    path: PathBuf,
    verbose: AtomicBool,
    redactor: Redactor,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

pub fn log_path() -> Option<PathBuf> {
    config_dir().ok().map(|dir| dir.join(LOG_FILE))
}

pub fn init(verbose: bool) {
    if let Some(logger) = LOGGER.get() {
        if verbose {
            logger.verbose.store(true, Ordering::Relaxed);
        }
        return;
    }
    if let Some(path) = log_path() {
        LOGGER
            .set(Logger {
                path,
                verbose: AtomicBool::new(verbose),
                redactor: Redactor::new(false),
            })
            .ok();
    }
}

pub fn set_verbose(verbose: bool) {
    if let Some(logger) = LOGGER.get() {
        logger.verbose.store(verbose, Ordering::Relaxed);
    } else if verbose {
        init(true);
    }
}

pub fn info(message: &str) {
    write(Level::Info, message);
}

pub fn warn(message: &str) {
    write(Level::Warn, message);
}

fn write(level: Level, message: &str) {
    let Some(logger) = LOGGER.get() else {
        return;
    };
    let label = match level {
        Level::Info => "INFO",
        Level::Warn => "WARN",
    };
    let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let line = format!(
        "{stamp} {label} {}",
        logger.redactor.apply(message).replace('\n', " ")
    );
    if logger.verbose.load(Ordering::Relaxed) {
        writeln!(std::io::stderr(), "{line}").ok();
    }
    append(&logger.path, &line).ok();
}

fn append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(parent)?;
        }
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() >= ROTATE_BYTES) {
        rotate(path)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    }
    let mut file = opts.open(path)?;
    writeln!(file, "{line}")
}

fn numbered(path: &Path, index: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn rotate(path: &Path) -> std::io::Result<()> {
    fs::remove_file(numbered(path, KEEP_OLD)).ok();
    for index in (1..KEEP_OLD).rev() {
        let from = numbered(path, index);
        if from.exists() {
            fs::rename(&from, numbered(path, index + 1))?;
        }
    }
    fs::rename(path, numbered(path, 1))
}

pub fn tail(max_chars: usize) -> String {
    let Some(path) = log_path() else {
        return String::new();
    };
    read_tail(&path, max_chars).unwrap_or_default()
}

fn read_tail(path: &Path, max_chars: usize) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let window = (max_chars as u64).saturating_mul(4).min(len);
    file.seek(SeekFrom::Start(len - window))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let skip = text.chars().count().saturating_sub(max_chars);
    let kept: String = text.chars().skip(skip).collect();
    Ok(if skip > 0 || window < len {
        kept.split_once('\n')
            .map_or(kept.clone(), |(_, rest)| rest.to_owned())
    } else {
        kept
    })
}
