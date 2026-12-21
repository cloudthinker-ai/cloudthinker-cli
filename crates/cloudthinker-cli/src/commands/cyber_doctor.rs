use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use cloudthinker_client::doctor::{Area, Cause, Check, Fix, Report, Status};
use cloudthinker_client::{install_tool, installed_tool_binary, tools_bin_root};
use serde::Deserialize;
use serde_json::{Value, json};

use super::cyber_config::{BOLA_MIN_IDENTITIES, CyberConfigSnapshot};
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

const MANIFEST_JSON: &str = include_str!("toolpack.json");
const FLOOR_TOOLS: &[&str] = &["curl"];

#[derive(Debug, Deserialize)]
struct Manifest {
    tools: Vec<ToolSpec>,
}

#[derive(Debug, Deserialize)]
struct ToolSpec {
    name: String,
    version: String,
    platforms: BTreeMap<String, PlatformSpec>,
}

#[derive(Debug, Deserialize)]
struct PlatformSpec {
    url: String,
    sha256: String,
}

#[derive(Debug, PartialEq)]
enum ToolStatus {
    Present,
    Outdated,
    Missing,
    Unsupported,
}

impl ToolStatus {
    fn label(&self) -> &'static str {
        match self {
            ToolStatus::Present => "present",
            ToolStatus::Outdated => "outdated",
            ToolStatus::Missing => "missing",
            ToolStatus::Unsupported => "unsupported",
        }
    }
}

pub async fn doctor(fix: bool, json_output: bool) -> ExitCode {
    let setup = parse_manifest().and_then(|manifest| {
        Ok((
            manifest,
            tools_bin_root().map_err(|error| error.to_string())?,
        ))
    });
    let (manifest, bin_root) = match setup {
        Ok(setup) => setup,
        Err(error) => return exit::finish_output(Err(error)),
    };
    let platform = current_platform();
    let fix_failed = fix && fix_toolpack(&manifest, &bin_root, platform.as_deref()).await;
    let (report, wire) = collect_report(&manifest, &bin_root, platform, fix_failed);
    let code = exit::for_doctor(report.outcome());
    match output::emit_doctor(report, json_output, move |_| wire) {
        Ok(()) => code,
        Err(error) => exit::finish_output(Err(error)),
    }
}

async fn fix_toolpack(manifest: &Manifest, bin_root: &Path, platform: Option<&str>) -> bool {
    let Some(platform) = platform else {
        output::warn("no toolpack build for this platform; nothing to fetch");
        return false;
    };
    let mut failed = false;
    for spec in &manifest.tools {
        let (status, _) = resolve_tool(bin_root, spec, Some(platform));
        let Some(pin) = spec.platforms.get(platform) else {
            continue;
        };
        if matches!(status, ToolStatus::Present | ToolStatus::Unsupported) {
            continue;
        }
        output::progress(&format!("fetching {} {}", spec.name, spec.version));
        let member = member_name(&spec.name);
        if let Err(error) = install_tool(
            &pin.url,
            &pin.sha256,
            bin_root,
            &spec.name,
            &spec.version,
            &member,
        )
        .await
        {
            output::eprintln_error(&error.to_string());
            failed = true;
        }
    }
    failed
}

fn context_resolves(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://") || Path::new(source).exists()
}

fn row(id: &'static str, label: &'static str, status: Status, summary: impl Into<String>) -> Check {
    Check::new(Area::Cyber, id, status, summary).label(label)
}

fn pass_or_warn(id: &'static str, label: &'static str, pass: bool, summary: String) -> Check {
    row(
        id,
        label,
        if pass { Status::Pass } else { Status::Warn },
        summary,
    )
}

fn collect_report(
    manifest: &Manifest,
    bin_root: &Path,
    platform: Option<String>,
    fix_failed: bool,
) -> (Report, Value) {
    let mut report = Report::new("cyber doctor", env!("CARGO_PKG_VERSION"));
    report.push(match &platform {
        Some(value) => row("platform", "Platform", Status::Pass, value.clone()),
        None => row(
            "platform",
            "Platform",
            Status::Warn,
            "No toolpack build for this platform",
        ),
    });

    let snapshot = CyberConfigSnapshot::load();
    let config_file = snapshot.project_config_path();
    report.push(row("config", "Config", Status::Pass, config_file.clone()));

    let (mode, mode_reason) = snapshot.derived_mode();
    let mode = mode.to_string();
    report.push(row(
        "mode",
        "Mode",
        Status::Pass,
        format!("{mode} ({mode_reason})"),
    ));

    let raw_identities = snapshot.auth_identities();
    let bola_ready = raw_identities.len() >= BOLA_MIN_IDENTITIES;
    let identities: Vec<Value> = raw_identities
        .into_iter()
        .map(|(role, env)| {
            let set = std::env::var_os(&env).is_some_and(|value| !value.is_empty());
            report.push(if set {
                row("auth", "Auth", Status::Pass, format!("{role} from {env}"))
            } else {
                row(
                    "auth",
                    "Auth",
                    Status::Warn,
                    format!("{env} is not set for {role}"),
                )
                .fix(Fix::Step(format!("Set {env} in your shell.")))
            });
            json!({ "role": role, "env": env, "set": set })
        })
        .collect();
    if !bola_ready {
        report.push(
            row(
                "authz",
                "Authz",
                Status::Warn,
                format!(
                    "Fewer than {BOLA_MIN_IDENTITIES} identities; an authorization test (BOLA) needs two roles"
                ),
            )
            .fix(Fix::Run("cloudthinker cyber config set auth.<role> <ENV_VAR>".into())),
        );
    }

    let config: BTreeMap<String, String> = snapshot
        .effective_values()
        .into_iter()
        .filter(|(key, _)| !key.starts_with("auth.") && !key.starts_with("context."))
        .collect();
    let context: Vec<Value> = snapshot
        .context_items()
        .into_iter()
        .map(|(label, source)| {
            let resolves = context_resolves(&source);
            let missing = if resolves { "" } else { " not found" };
            report.push(pass_or_warn(
                "context",
                "Context",
                resolves,
                format!("{label} {source}{missing}"),
            ));
            json!({ "label": label, "source": source, "resolves": resolves })
        })
        .collect();

    let mut floor_entries: Vec<(&str, bool)> = FLOOR_TOOLS
        .iter()
        .map(|&name| (name, on_path(name)))
        .collect();
    floor_entries.push(("python3 >= 3.10", discovery_python_ready()));
    floor_entries.push((
        "discovery runtime",
        super::cyber_discovery::RUNTIME_BYTES.starts_with(b"PK"),
    ));
    let floor: Vec<Value> = floor_entries
        .into_iter()
        .map(|(name, present)| {
            let missing = if present { "" } else { " not found" };
            report.push(pass_or_warn(
                "floor",
                "Tools",
                present,
                format!("{name}{missing}"),
            ));
            json!({ "name": name, "present": present })
        })
        .collect();

    let toolpack: Vec<Value> = manifest
        .tools
        .iter()
        .map(|spec| {
            let (status, path) = resolve_tool(bin_root, spec, platform.as_deref());
            let name = format!("{} {}", spec.name, spec.version);
            report.push(match status {
                ToolStatus::Present => row("toolpack", "Toolpack", Status::Pass, name),
                ToolStatus::Missing | ToolStatus::Outdated => row(
                    "toolpack",
                    "Toolpack",
                    Status::Warn,
                    format!("{name} {}", status.label()),
                )
                .fix(Fix::Run("cloudthinker cyber doctor --fix".into())),
                ToolStatus::Unsupported => row(
                    "toolpack",
                    "Toolpack",
                    Status::Skipped,
                    format!("{name}: no build for this platform"),
                ),
            });
            json!({
                "name": spec.name,
                "version": spec.version,
                "status": status.label(),
                "path": path.map(|p| p.display().to_string()),
            })
        })
        .collect();

    if fix_failed {
        report.push(
            row("fix", "Fix", Status::Fail, "Some tools did not install")
                .cause(Cause::Failure)
                .fix(Fix::Run("cloudthinker cyber doctor --fix".into())),
        );
    }

    let wire = json!({
        "platform": platform,
        "config_file": config_file,
        "config": config,
        "mode": mode,
        "mode_reason": mode_reason,
        "identities": identities,
        "bola_ready": bola_ready,
        "context": context,
        "floor": floor,
        "toolpack": toolpack,
    });
    (report, wire)
}

fn parse_manifest() -> Result<Manifest, String> {
    serde_json::from_str(MANIFEST_JSON)
        .map_err(|error| format!("toolpack manifest is invalid: {error}"))
}

fn current_platform() -> Option<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os @ ("linux" | "windows") => os,
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(format!("{os}-{arch}"))
}

fn member_name(tool: &str) -> String {
    if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_string()
    }
}

fn resolve_tool(
    bin_root: &Path,
    spec: &ToolSpec,
    platform: Option<&str>,
) -> (ToolStatus, Option<PathBuf>) {
    if !platform.is_some_and(|platform| spec.platforms.contains_key(platform)) {
        return (ToolStatus::Unsupported, None);
    }
    let member = member_name(&spec.name);
    if let Some(path) = installed_tool_binary(bin_root, &spec.name, &spec.version, &member) {
        return (ToolStatus::Present, Some(path));
    }
    if has_other_version(bin_root, &spec.name, &spec.version, &member) {
        return (ToolStatus::Outdated, None);
    }
    (ToolStatus::Missing, None)
}

fn discovery_python_ready() -> bool {
    crate::engine::platform::python_command()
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

pub(super) fn installed_tool_directories() -> Result<Vec<PathBuf>, String> {
    let manifest = parse_manifest()?;
    let root = tools_bin_root().map_err(|error| error.to_string())?;
    let platform = current_platform();
    Ok(manifest
        .tools
        .iter()
        .filter_map(|spec| resolve_tool(&root, spec, platform.as_deref()).1)
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect())
}

fn has_other_version(bin_root: &Path, tool: &str, version: &str, member: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(bin_root.join(tool)) else {
        return false;
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name() != *version)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .any(|entry| entry.path().join(member).is_file())
}

fn on_path(name: &str) -> bool {
    crate::engine::which::find(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn the_shipped_manifest_parses() {
        let manifest = parse_manifest().unwrap();
        assert!(manifest.tools.iter().any(|tool| tool.name == "httpx"));
        assert!(manifest.tools.iter().any(|tool| tool.name == "katana"));
    }

    #[test]
    fn every_tool_pins_the_five_common_platforms() {
        let manifest = parse_manifest().unwrap();
        for tool in &manifest.tools {
            for platform in [
                "darwin-arm64",
                "darwin-amd64",
                "linux-amd64",
                "linux-arm64",
                "windows-amd64",
            ] {
                let pin = tool.platforms.get(platform).unwrap_or_else(|| {
                    panic!("{} has no pin for {platform}", tool.name);
                });
                assert_eq!(pin.sha256.len(), 64, "{} {platform} sha256", tool.name);
            }
        }
    }

    #[test]
    fn a_platform_with_no_pin_is_unsupported() {
        let manifest = parse_manifest().unwrap();
        let root = std::env::temp_dir();
        let (status, _) = resolve_tool(&root, &manifest.tools[0], Some("solaris-sparc"));
        assert_eq!(status, ToolStatus::Unsupported);
    }

    #[test]
    fn a_missing_platform_argument_is_unsupported() {
        let manifest = parse_manifest().unwrap();
        let root = std::env::temp_dir();
        let (status, _) = resolve_tool(&root, &manifest.tools[0], None);
        assert_eq!(status, ToolStatus::Unsupported);
    }

    #[test]
    fn an_absent_binary_is_missing() {
        let manifest = parse_manifest().unwrap();
        let root = unique_root();
        let (status, path) = resolve_tool(&root, &manifest.tools[0], Some("linux-amd64"));
        assert_eq!(status, ToolStatus::Missing);
        assert!(path.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installed_pinned_binary_is_present() {
        let manifest = parse_manifest().unwrap();
        let spec = &manifest.tools[0];
        let root = unique_root();
        let member = member_name(&spec.name);
        let dir = root.join(&spec.name).join(&spec.version);
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join(&member);
        std::fs::write(&binary, b"binary").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let digest = format!("{:x}", sha2::Sha256::digest(b"binary"));
        std::fs::write(binary.with_file_name(format!("{member}.sha256")), digest).unwrap();
        let (status, path) = resolve_tool(&root, spec, Some("linux-amd64"));
        assert_eq!(status, ToolStatus::Present);
        assert!(path.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installed_binary_without_verified_integrity_is_missing() {
        let manifest = parse_manifest().unwrap();
        let spec = &manifest.tools[0];
        let root = unique_root();
        let dir = root.join(&spec.name).join(&spec.version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(member_name(&spec.name)), b"binary").unwrap();
        let (status, path) = resolve_tool(&root, spec, Some("linux-amd64"));
        assert_eq!(status, ToolStatus::Missing);
        assert!(path.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_different_installed_version_is_outdated() {
        let manifest = parse_manifest().unwrap();
        let spec = &manifest.tools[0];
        let root = unique_root();
        let member = member_name(&spec.name);
        let dir = root.join(&spec.name).join("0.0.1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&member), b"binary").unwrap();
        let (status, _) = resolve_tool(&root, spec, Some("linux-amd64"));
        assert_eq!(status, ToolStatus::Outdated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_url_context_source_resolves_without_a_fetch() {
        assert!(context_resolves("https://api.example.com/openapi.json"));
        assert!(context_resolves("http://localhost:8000/openapi.json"));
    }

    #[test]
    fn a_missing_context_path_does_not_resolve() {
        let root = unique_root();
        let absent = root.join("openapi.json");
        assert!(!context_resolves(&absent.display().to_string()));
        let present = root.join("present.json");
        std::fs::write(&present, b"{}").unwrap();
        assert!(context_resolves(&present.display().to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn unique_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ct-doctor-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }
}
