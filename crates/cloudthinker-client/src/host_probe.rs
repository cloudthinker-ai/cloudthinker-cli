//! Facts about the machine and the path to the server that `doctor` reports.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use crate::net_error::Why;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OsSupport {
    Current,
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            dead_code,
            reason = "only a Linux kernel can need the compatibility fallback"
        )
    )]
    Fallback {
        note: &'static str,
    },
    Unsupported {
        reason: &'static str,
        fix: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Os {
    pub(crate) summary: String,
    pub(crate) version: Option<String>,
    pub(crate) support: OsSupport,
}

fn parse_version_pair(text: &str) -> Option<(u32, u32)> {
    let mut numbers = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u32>());
    let major = numbers.next()?.ok()?;
    let minor = numbers.next()?.ok()?;
    Some((major, minor))
}

#[cfg(target_os = "linux")]
fn parse_linux_kernel(release: &str) -> Option<(String, OsSupport)> {
    let (major, minor) = parse_version_pair(release)?;
    let support = match (major, minor) {
        (major, _) if major > 3 => OsSupport::Current,
        (3, minor) if minor >= 17 => OsSupport::Current,
        (3, minor) if minor >= 2 => OsSupport::Fallback {
            note: "older than 3.17, supported through a compatibility fallback.",
        },
        _ => OsSupport::Unsupported {
            reason: "is too old; CloudThinker needs Linux 3.2 or newer.",
            fix: "Run the CLI on a host with Linux 3.2 or newer.",
        },
    };
    Some((release.trim().to_owned(), support))
}

#[cfg(target_os = "linux")]
fn detect_wsl(kernel_release: Option<&str>) -> Option<&'static str> {
    if let Some(release) = kernel_release {
        let lower = release.to_ascii_lowercase();
        if lower.contains("wsl2") || lower.contains("microsoft-standard") {
            return Some("WSL 2");
        }
        if lower.contains("microsoft") {
            return Some("WSL 1");
        }
    }
    if std::env::var_os("WSL_INTEROP").is_some_and(|v| !v.is_empty()) {
        return Some("WSL 2");
    }
    if std::env::var_os("WSL_DISTRO_NAME").is_some_and(|v| !v.is_empty()) {
        return Some("WSL");
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_distro_name() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/os-release")
        && let Some(pretty) = text
            .lines()
            .find_map(|line| line.strip_prefix("PRETTY_NAME="))
            .map(|value| value.trim().trim_matches('"'))
            .filter(|value| !value.is_empty())
    {
        return pretty.to_owned();
    }
    for path in ["/etc/redhat-release", "/etc/SuSE-release"] {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty())
        {
            return line.to_owned();
        }
    }
    "Linux".to_owned()
}

#[cfg(target_os = "macos")]
fn macos_version() -> Option<String> {
    if let Ok(output) = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return Some(text);
        }
    }
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    let after = plist.split("<key>ProductVersion</key>").nth(1)?;
    let start = after.find("<string>")? + "<string>".len();
    let end = after[start..].find("</string>")?;
    let version = after[start..start + end].trim();
    (!version.is_empty()).then(|| version.to_owned())
}

#[cfg(target_os = "macos")]
fn macos_os() -> Os {
    let arch = std::env::consts::ARCH;
    let Some(version) = macos_version() else {
        return Os {
            summary: format!("macOS ({arch})"),
            version: None,
            support: OsSupport::Current,
        };
    };
    let support = match parse_version_pair(&version) {
        Some((major, _)) if arch == "aarch64" && major < 11 => OsSupport::Unsupported {
            reason: "is too old; CloudThinker needs macOS 11 (Big Sur) or newer on Apple Silicon.",
            fix: "Upgrade macOS to 11 (Big Sur) or newer.",
        },
        Some((major, minor))
            if arch != "aarch64" && (major < 10 || (major == 10 && minor < 12)) =>
        {
            OsSupport::Unsupported {
                reason: "is too old; CloudThinker needs macOS 10.12 or newer on Intel Macs.",
                fix: "Upgrade macOS to a supported version (macOS 11 or newer recommended).",
            }
        }
        _ => OsSupport::Current,
    };
    Os {
        summary: format!("macOS {version} ({arch})"),
        version: Some(version),
        support,
    }
}

#[cfg(target_os = "windows")]
fn parse_windows_version(text: &str) -> Option<(u32, u32, u32, String)> {
    let start = text.find('[')?;
    let end = text[start..].find(']')?;
    let inside = &text[start + 1..start + end];
    let version_str = inside
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut parts = version_str.split('.').map(str::parse::<u32>);
    let major = parts.next()?.ok()?;
    let minor = parts.next()?.ok()?;
    let build = parts.next().and_then(Result::ok).unwrap_or(0);
    Some((major, minor, build, version_str.to_owned()))
}

#[cfg(target_os = "windows")]
fn windows_os() -> Os {
    let arch = std::env::consts::ARCH;
    let ver = std::process::Command::new("cmd")
        .args(["/C", "ver"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_windows_version(&String::from_utf8_lossy(&out.stdout)));
    let Some((major, _minor, build, version_str)) = ver else {
        return Os {
            summary: format!("Windows ({arch})"),
            version: None,
            support: OsSupport::Current,
        };
    };
    let label = if major < 10 {
        "Windows"
    } else if build >= 22000 {
        "Windows 11"
    } else {
        "Windows 10 / Server"
    };
    let support = if major < 10 {
        OsSupport::Unsupported {
            reason: "is too old; CloudThinker needs Windows 10, Windows 11, or Windows Server 2016 or newer.",
            fix: "Run the CLI on Windows 10, Windows 11, or Windows Server 2016 or newer.",
        }
    } else {
        OsSupport::Current
    };
    Os {
        summary: format!("{label} ({version_str}, {arch})"),
        version: Some(version_str),
        support,
    }
}

pub(crate) fn os() -> Os {
    #[cfg(target_os = "linux")]
    {
        let raw_kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        let parsed = raw_kernel.as_deref().and_then(parse_linux_kernel);
        let wsl = detect_wsl(raw_kernel.as_deref());
        let name = linux_distro_name();
        let wsl_suffix = wsl.map_or(String::new(), |tag| format!(" ({tag})"));
        match parsed {
            Some((release, support)) => Os {
                summary: format!("{name}{wsl_suffix}, kernel {release}"),
                version: Some(release),
                support,
            },
            None => Os {
                summary: format!("{name}{wsl_suffix}"),
                version: None,
                support: OsSupport::Current,
            },
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos_os()
    }
    #[cfg(target_os = "windows")]
    {
        windows_os()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Os {
            summary: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
            version: None,
            support: OsSupport::Current,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Libc {
    StaticMusl,
    Musl,
    Glibc(String),
    AppleLibSystem,
    WindowsMsvc,
    Unknown,
}

pub(crate) fn libc() -> Libc {
    if cfg!(target_os = "macos") {
        return Libc::AppleLibSystem;
    }
    if cfg!(target_os = "windows") {
        return Libc::WindowsMsvc;
    }
    if cfg!(target_env = "musl") {
        return Libc::StaticMusl;
    }
    let Ok(output) = std::process::Command::new("ldd").arg("--version").output() else {
        return Libc::Unknown;
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let first = text.lines().next().unwrap_or_default();
    if first.to_ascii_lowercase().contains("musl") {
        return Libc::Musl;
    }
    match first.split_whitespace().last() {
        Some(version) if version.starts_with(|c: char| c.is_ascii_digit()) => {
            Libc::Glibc(version.to_owned())
        }
        _ => Libc::Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReachFailure {
    Dns,
    Connect(Why),
}

pub(crate) async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, ReachFailure> {
    match tokio::net::lookup_host((host, port)).await {
        Ok(found) => {
            let addrs: Vec<SocketAddr> = found.collect();
            if addrs.is_empty() {
                Err(ReachFailure::Dns)
            } else {
                Ok(addrs)
            }
        }
        Err(_) => Err(ReachFailure::Dns),
    }
}

/// Try each address in turn, IPv4 first, so one unroutable IPv6 address does
/// not hide a working IPv4 route.
pub(crate) async fn connect(addrs: &[SocketAddr], each: Duration) -> Result<(), ReachFailure> {
    let mut ordered: Vec<&SocketAddr> = addrs.iter().collect();
    ordered.sort_by_key(|addr| addr.is_ipv6());
    let mut last = Why::TimedOut;
    for addr in ordered {
        match tokio::time::timeout(each, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(error)) => {
                last = match error.kind() {
                    ErrorKind::ConnectionRefused => Why::Refused,
                    ErrorKind::TimedOut => Why::TimedOut,
                    _ => Why::NoRoute,
                }
            }
            Err(_) => last = Why::TimedOut,
        }
    }
    Err(ReachFailure::Connect(last))
}
