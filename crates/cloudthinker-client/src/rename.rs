use std::path::Path;
use std::time::{Duration, Instant};

const WINDOWS_LOCK_WAIT: Duration = Duration::from_secs(10);

pub fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let deadline = Instant::now() + WINDOWS_LOCK_WAIT;
    loop {
        match std::fs::rename(from, to) {
            Err(error)
                if cfg!(windows) && is_transient_lock(&error) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn is_transient_lock(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}
