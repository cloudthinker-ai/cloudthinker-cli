use std::io::IsTerminal;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cloudthinker_api::types as wire;

use crate::host_probe::{self, Libc};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const GB: u64 = 1024 * 1024 * 1024;
const KNOWN_SHELLS: &[&str] = &[
    "bash", "zsh", "fish", "sh", "dash", "ksh", "tcsh", "csh", "nu", "elvish", "xonsh",
];
const CI_SYSTEMS: &[(&str, &str)] = &[
    ("GITHUB_ACTIONS", "github actions"),
    ("GITLAB_CI", "gitlab ci"),
    ("CIRCLECI", "circleci"),
    ("JENKINS_URL", "jenkins"),
    ("BUILDKITE", "buildkite"),
    ("TF_BUILD", "azure pipelines"),
    ("BITBUCKET_BUILD_NUMBER", "bitbucket pipelines"),
    ("TEAMCITY_VERSION", "teamcity"),
    ("CODEBUILD_BUILD_ID", "aws codebuild"),
    ("TRAVIS", "travis ci"),
    ("DRONE", "drone"),
];
const PROXY_VARS: &[&str] = &["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];
const CA_VARS: &[&str] = &["SSL_CERT_FILE", "SSL_CERT_DIR"];
const NAMED_ENV: &[&str] = &[
    "CI",
    "NO_COLOR",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];
const ENV_PREFIX: &str = "CLOUDTHINKER_";
const MAX_ENV_NAMES: usize = 40;

fn fit<T: std::str::FromStr>(text: &str) -> Option<T> {
    text.parse().ok()
}

fn env_set(name: &str) -> bool {
    [name.to_owned(), name.to_ascii_lowercase()]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

fn probe(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                child.kill().ok();
                child.wait().ok();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn version_in(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|part| part.contains('.') && part.starts_with(|c: char| c.is_ascii_digit()))
        .map(|part| part.trim_end_matches('.').to_owned())
}

pub(super) fn install() -> wire::CliBuildInstall {
    let exe = std::env::current_exe()
        .ok()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if exe.is_empty() {
        wire::CliBuildInstall::Unknown
    } else if exe.contains("/.local/bin/") {
        wire::CliBuildInstall::Installer
    } else if ["/Cellar/", "/homebrew/", "/linuxbrew/"]
        .iter()
        .any(|part| exe.contains(part))
    {
        wire::CliBuildInstall::Brew
    } else if exe.contains("/.cargo/bin/") || exe.contains("/target/") {
        wire::CliBuildInstall::Cargo
    } else {
        wire::CliBuildInstall::Zip
    }
}

fn libc_label(libc: &Libc) -> Option<String> {
    match libc {
        Libc::StaticMusl => Some("musl (static)".to_owned()),
        Libc::Musl => Some("musl".to_owned()),
        Libc::Glibc(version) => Some(format!("glibc {version}")),
        Libc::AppleLibSystem => Some("Apple libSystem".to_owned()),
        Libc::WindowsMsvc => Some("MSVC".to_owned()),
        Libc::Unknown => None,
    }
}

fn os_and_kernel() -> (Option<String>, Option<String>) {
    if cfg!(target_os = "linux") {
        let os = host_probe::os();
        let name = os.summary.split(", kernel ").next().unwrap_or(&os.summary);
        (Some(name.to_owned()), os.version)
    } else if cfg!(target_os = "macos") {
        let version = probe("sw_vers", &["-productVersion"]);
        (
            Some(version.map_or_else(|| "macOS".to_owned(), |v| format!("macOS {v}"))),
            probe("uname", &["-r"]),
        )
    } else if cfg!(windows) {
        let version = probe("cmd", &["/C", "ver"]).and_then(|text| version_in(&text));
        (
            Some(version.map_or_else(|| "Windows".to_owned(), |v| format!("Windows {v}"))),
            None,
        )
    } else {
        (Some(std::env::consts::OS.to_owned()), None)
    }
}

fn memory_bytes() -> Option<u64> {
    if cfg!(target_os = "linux") {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    } else if cfg!(target_os = "macos") {
        probe("sysctl", &["-n", "hw.memsize"])?.parse().ok()
    } else {
        None
    }
}

fn memory_band(bytes: u64) -> wire::CliMachineMemory {
    match bytes / GB {
        0..2 => wire::CliMachineMemory::X2Gb,
        2..4 => wire::CliMachineMemory::X24Gb,
        4..8 => wire::CliMachineMemory::X48Gb,
        8..16 => wire::CliMachineMemory::X816Gb,
        16..32 => wire::CliMachineMemory::X1632Gb,
        32..64 => wire::CliMachineMemory::X3264Gb,
        _ => wire::CliMachineMemory::X64Gb,
    }
}

fn disk_band(bytes: u64) -> wire::CliMachineDiskFree {
    match bytes / GB {
        0..1 => wire::CliMachineDiskFree::X1Gb,
        1..5 => wire::CliMachineDiskFree::X15Gb,
        5..20 => wire::CliMachineDiskFree::X520Gb,
        20..100 => wire::CliMachineDiskFree::X20100Gb,
        _ => wire::CliMachineDiskFree::X100Gb,
    }
}

fn disk_free(state_dir: Option<&Path>) -> Option<wire::CliMachineDiskFree> {
    let dir = state_dir?
        .ancestors()
        .find(|dir| dir.exists())?
        .to_path_buf();
    fs2::available_space(dir).ok().map(disk_band)
}

pub(super) fn machine(state_dir: Option<&Path>) -> wire::CliMachine {
    let (os, kernel) = os_and_kernel();
    wire::CliMachine {
        os: os.and_then(|os| fit(&os)),
        kernel: kernel.and_then(|kernel| fit(&kernel)),
        libc: libc_label(&host_probe::libc()).and_then(|libc| fit(&libc)),
        arch: fit(std::env::consts::ARCH),
        cpus: std::thread::available_parallelism()
            .ok()
            .map(|count| i64::try_from(count.get()).unwrap_or(i64::MAX)),
        memory: memory_bytes().map(memory_band),
        disk_free: disk_free(state_dir),
    }
}

fn unix_shell() -> Option<String> {
    let path = std::env::var("SHELL")
        .ok()
        .filter(|path| !path.is_empty())?;
    let name = Path::new(&path).file_name()?.to_str()?.to_ascii_lowercase();
    if !KNOWN_SHELLS.contains(&name.as_str()) {
        return Some("other".to_owned());
    }
    let version = probe(&path, &["--version"]).and_then(|text| version_in(&text));
    Some(version.map_or_else(|| name.clone(), |version| format!("{name} {version}")))
}

fn windows_shell() -> String {
    let modules = std::env::var("PSModulePath").unwrap_or_default();
    let first = modules
        .split(';')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if first.contains("\\documents\\powershell") || first.contains("\\powershell\\7") {
        "pwsh 7".to_owned()
    } else if first.contains("\\documents\\windowspowershell") {
        "powershell 5.1".to_owned()
    } else {
        "cmd".to_owned()
    }
}

fn locale() -> Option<String> {
    let value = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))?;
    Some(
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
            .take(40)
            .collect(),
    )
}

fn in_container() -> bool {
    Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|text| {
            ["docker", "kubepods", "containerd", "libpod"]
                .iter()
                .any(|marker| text.contains(marker))
        })
}

fn in_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"))
}

fn ci() -> Option<&'static str> {
    CI_SYSTEMS
        .iter()
        .find(|(name, _)| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        .map(|(_, label)| *label)
        .or_else(|| {
            std::env::var("CI")
                .ok()
                .filter(|value| !value.is_empty() && value != "false" && value != "0")
                .map(|_| "other")
        })
}

pub(super) fn setup() -> wire::CliSetup {
    let shell = if cfg!(windows) {
        Some(windows_shell())
    } else {
        unix_shell()
    };
    wire::CliSetup {
        shell: shell.and_then(|shell| fit(&shell)),
        tty: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        locale: locale().and_then(|locale| fit(&locale)),
        docker: in_container(),
        wsl: in_wsl(),
        ci: ci().and_then(fit),
        proxy_set: PROXY_VARS.iter().any(|name| env_set(name)),
        custom_ca: CA_VARS.iter().any(|name| env_set(name)),
    }
}

pub(super) fn set(config_keys: &[&str]) -> wire::CliSet {
    let mut env: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with(ENV_PREFIX))
        .chain(
            NAMED_ENV
                .iter()
                .filter(|name| env_set(name))
                .map(|name| (*name).to_owned()),
        )
        .collect();
    env.sort();
    env.dedup();
    wire::CliSet {
        config: config_keys.iter().filter_map(|key| fit(key)).collect(),
        env: env
            .iter()
            .filter_map(|name| fit(name))
            .take(MAX_ENV_NAMES)
            .collect(),
    }
}
