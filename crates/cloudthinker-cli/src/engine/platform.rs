use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
use std::process::Stdio;
#[cfg(windows)]
use std::sync::OnceLock;

#[derive(Clone, Copy)]
struct PythonCandidate {
    program: &'static str,
    prefix: &'static [&'static str],
}

impl PythonCandidate {
    fn command(self) -> Command {
        let mut command = Command::new(self.program);
        command.args(self.prefix);
        command
    }

    #[cfg(windows)]
    fn is_ready(self) -> bool {
        self.command()
            .args([
                "-I",
                "-c",
                "import sys; raise SystemExit(sys.version_info < (3, 10))",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(windows)]
const PYTHON_CANDIDATES: [PythonCandidate; 3] = [
    PythonCandidate {
        program: "py",
        prefix: &["-3"],
    },
    PythonCandidate {
        program: "python",
        prefix: &[],
    },
    PythonCandidate {
        program: "python3",
        prefix: &[],
    },
];

#[cfg(windows)]
fn python_candidate() -> PythonCandidate {
    static RESOLVED: OnceLock<PythonCandidate> = OnceLock::new();
    *RESOLVED.get_or_init(|| {
        PYTHON_CANDIDATES
            .into_iter()
            .find(|candidate| candidate.is_ready())
            .unwrap_or(PythonCandidate {
                program: "python3",
                prefix: &[],
            })
    })
}

#[cfg(not(windows))]
fn python_candidate() -> PythonCandidate {
    PythonCandidate {
        program: "python3",
        prefix: &[],
    }
}

pub fn python_command() -> Command {
    python_candidate().command()
}

pub fn home_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()));
    home.map(PathBuf::from)
}

#[cfg(windows)]
const PASSTHROUGH_ENV: &[&str] = &[
    "HOME",
    "LANG",
    "TMPDIR",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "PATHEXT",
    "COMSPEC",
];

#[cfg(not(windows))]
const PASSTHROUGH_ENV: &[&str] = &["HOME", "LANG", "TMPDIR"];

pub fn passthrough_env_names() -> &'static [&'static str] {
    PASSTHROUGH_ENV
}

pub async fn kill_process_tree(process_id: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = process_id {
        let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let taskkill = PathBuf::from(system_root)
            .join("System32")
            .join("taskkill.exe");
        let _ = tokio::process::Command::new(taskkill)
            .args(["/T", "/F", "/PID"])
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    let _ = process_id;
}

pub(crate) fn rename_dir(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for _ in 0..40 {
        match std::fs::rename(from, to) {
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32)) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            result => return result,
        }
    }
    std::fs::rename(from, to)
}
