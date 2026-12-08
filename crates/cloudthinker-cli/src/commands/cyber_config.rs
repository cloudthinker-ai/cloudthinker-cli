//! Cyber's local setup facts inside the shared CLI project config.
//!
//! The file is `.cloudthinker/config.toml` (project) or `~/.cloudthinker/config.toml`
//! (user), and Cyber owns the `[cyber]` and `[cyber.auth]` tables inside it. The
//! `cyber config` surface and `CyberConfigSnapshot` speak leaf keys (`app`,
//! `auth.primary`); the `cyber.` prefix is added on write and stripped on read,
//! so the file can carry other features' tables beside Cyber's.
//!
//! `[cyber.auth]` maps a test identity's role to the environment variable that
//! holds its auth header (`primary = "CYBER_PRIMARY_AUTH"`), so an authorization
//! test drives several identities from one line each. Every value under `auth.`
//! is an env-var name, never a secret; the header's shape stays in the env. A
//! project file comes from the repository, so its identities must name a
//! `CYBER_<ROLE>_AUTH` variable; only the user file may name any variable.
//!
//! This is intentionally a small line-oriented TOML editor. Preserving the
//! original lines keeps comments and unrelated keys intact without introducing a
//! second configuration parser.
//!
//! A fact resolves by precedence: an explicit config value wins over an
//! auto-derived default (see `effective_values`), so the file stays one line in
//! the common case yet every derived value stays overridable.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use cloudthinker_client::CyberMode;
use serde::Serialize;
use uuid::Uuid;

use super::render_fetched;
use crate::engine::exit::ExitCode;
use crate::engine::{output, private_fs};

const CYBER_PREFIX: &str = "cyber";
const AUTH_PREFIX: &str = "auth.";
const CONTEXT_PREFIX: &str = "context.";
const INVALID_KEY: &str = "config key must contain only letters, digits, `_`, `.`, or `-`";

pub const BOLA_MIN_IDENTITIES: usize = 2;

#[derive(Debug, Clone)]
pub struct CyberConfigSnapshot {
    project_file: PathBuf,
    user_file: PathBuf,
    explicit: BTreeMap<String, String>,
    derived: BTreeMap<String, String>,
}

impl CyberConfigSnapshot {
    pub fn load() -> Self {
        let (project_file, user_file) = (project_path(), user_path());
        let mut explicit = read_values(&user_file);
        explicit.extend(trusted_project_values(read_values(&project_file)));
        let explicit = strip_cyber(&explicit);
        let derived = if explicit.contains_key("repo_path") {
            BTreeMap::new()
        } else {
            git_root()
                .map(|root| BTreeMap::from([("repo_path".to_string(), root)]))
                .unwrap_or_default()
        };
        Self {
            project_file,
            user_file,
            explicit,
            derived,
        }
    }

    pub fn project_config_path(&self) -> String {
        self.project_file.display().to_string()
    }

    pub fn resolved_values(&self) -> &BTreeMap<String, String> {
        &self.explicit
    }

    pub fn effective_values(&self) -> BTreeMap<String, String> {
        let mut effective = self.derived.clone();
        effective.extend(self.explicit.clone());
        effective
    }

    pub fn derived_mode(&self) -> (CyberMode, &'static str) {
        let has_source = self
            .effective_values()
            .get("repo_path")
            .is_some_and(|path| Path::new(path).is_dir());
        mode_for(has_source, !self.auth_identities().is_empty())
    }

    pub fn auth_identities(&self) -> Vec<(String, String)> {
        self.items(AUTH_PREFIX)
    }

    pub fn context_items(&self) -> Vec<(String, String)> {
        self.items(CONTEXT_PREFIX)
    }

    fn items(&self, prefix: &str) -> Vec<(String, String)> {
        self.explicit
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.trim_start_matches(prefix).to_string(), value.clone()))
            .collect()
    }

    pub fn missing_secret_env_vars(&self) -> Vec<String> {
        self.explicit
            .iter()
            .filter(|(key, env)| {
                is_auth_key(key) && std::env::var_os(env).is_none_or(|value| value.is_empty())
            })
            .map(|(key, env)| format!("{key}={env}"))
            .collect()
    }

    pub fn probe_auth_header(
        &self,
        identity: Option<&str>,
    ) -> Result<Option<(String, String)>, String> {
        if identity == Some("anonymous") {
            return Ok(None);
        }
        let identities = self.auth_identities();
        let chosen = match identity {
            Some(role) => Some(
                identities
                    .iter()
                    .find(|(name, _)| name == role)
                    .ok_or_else(|| format!("Cyber identity `{role}` is not configured"))?,
            ),
            None => ["owner", "primary"]
                .iter()
                .find_map(|role| identities.iter().find(|(name, _)| name == role))
                .or_else(|| identities.first()),
        };
        let Some((role, env)) = chosen else {
            return Ok(None);
        };
        configured_probe_header(role, std::env::var(env).ok())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberConfigView {
    pub project_file: String,
    pub user_file: String,
    pub values: BTreeMap<String, String>,
    pub derived: BTreeMap<String, String>,
}

pub fn show(json: bool) -> ExitCode {
    let snapshot = CyberConfigSnapshot::load();
    let derived = snapshot
        .derived
        .into_iter()
        .filter(|(key, _)| !snapshot.explicit.contains_key(key))
        .collect();
    let view = CyberConfigView {
        project_file: snapshot.project_file.display().to_string(),
        user_file: snapshot.user_file.display().to_string(),
        derived,
        values: snapshot.explicit,
    };
    render_fetched(Ok(view), json, print_view)
}

pub fn get(key: &str, json: bool) -> ExitCode {
    let Some(leaf) = leaf_key(key) else {
        return usage(INVALID_KEY);
    };
    let value = CyberConfigSnapshot::load().effective_values().remove(leaf);
    let Some(text) = value.as_deref().or(json.then_some("")) else {
        output::eprintln_error(&format!("config key `{leaf}` is not set"));
        return ExitCode::JobFailed;
    };
    render_fetched(
        Ok(serde_json::json!({"key": leaf, "value": value})),
        json,
        |_| output::print_config_value(leaf, text),
    )
}

pub fn set(key: &str, value: &str, user: bool, json: bool) -> ExitCode {
    let Some(leaf) = leaf_key(key) else {
        return usage(INVALID_KEY);
    };
    if is_auth_key(leaf) && !valid_env_name(value) {
        return usage(
            "an identity under [cyber.auth] stores an environment-variable name, not a secret",
        );
    }
    if is_auth_key(leaf) && !user && !project_auth_env(value) {
        return usage(
            "a project identity must name a CYBER_<ROLE>_AUTH environment variable; use --user to save another name",
        );
    }
    let path = if user { user_path() } else { project_path() };
    let written = if user {
        write_user_key(&path, leaf, value)
    } else {
        write_key(&path, leaf, value)
    };
    if let Err(error) = written {
        output::eprintln_error(&error);
        return ExitCode::JobFailed;
    }
    let receipt = serde_json::json!({
        "key": leaf,
        "value": value,
        "scope": if user { "user" } else { "project" },
        "file": path,
    });
    render_fetched(Ok(receipt), json, |_| {
        output::print_config_value(leaf, value)
    })
}

pub fn set_project_key(key: &str, value: &str) -> Result<(), String> {
    write_key(&project_path(), strip_prefix(key), value)
}

fn usage(message: &str) -> ExitCode {
    output::eprintln_error(message);
    ExitCode::Usage
}

fn leaf_key(key: &str) -> Option<&str> {
    valid_key(key).then(|| strip_prefix(key))
}

fn write_user_key(path: &Path, leaf: &str, value: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        && let Ok(metadata) = fs::symlink_metadata(parent)
    {
        check_parent(parent, path, &metadata)?;
    }
    reject_non_regular_target(path)?;
    let content = read_existing_nofollow(path)?;
    let updated = upsert_line(&content, &format!("{CYBER_PREFIX}.{leaf}"), value);
    private_fs::write_private_file_atomic(path, updated.as_bytes())
}

fn write_key(path: &Path, leaf: &str, value: &str) -> Result<(), String> {
    write_project_file_atomic(path, &format!("{CYBER_PREFIX}.{leaf}"), value)
}

fn check_parent(parent: &Path, target: &Path, metadata: &fs::Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() {
        Err(format!(
            "refusing to write through symlink {}",
            parent.display()
        ))
    } else if !metadata.is_dir() {
        Err(format!(
            "refusing to write {}: parent is not a directory",
            target.display()
        ))
    } else {
        Ok(())
    }
}

fn ensure_project_dir(parent: &Path, target: &Path) -> Result<(), String> {
    let inspect = |error: std::io::Error| format!("cannot inspect {}: {error}", parent.display());
    match fs::symlink_metadata(parent) {
        Ok(metadata) => check_parent(parent, target, &metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            check_parent(
                parent,
                target,
                &fs::symlink_metadata(parent).map_err(inspect)?,
            )
        }
        Err(error) => Err(inspect(error)),
    }
}

fn not_regular(path: &Path) -> String {
    format!(
        "refusing to write {}: it is not a regular file",
        path.display()
    )
}

fn reject_non_regular_target(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => Err(not_regular(path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn read_regular(mut file: fs::File, path: &Path) -> Result<String, String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(not_regular(path));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(content)
}

fn read_existing_nofollow(path: &Path) -> Result<String, String> {
    match private_fs::open_nofollow(fs::OpenOptions::new().read(true), path) {
        Ok(file) => read_regular(file, path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

#[cfg(unix)]
fn check_target_entry(
    dir_fd: &std::os::fd::OwnedFd,
    file_name: &std::ffi::OsStr,
    path: &Path,
) -> Result<(), String> {
    use rustix::fs::{AtFlags, FileType, statat};

    match statat(dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => {
            Err(not_regular(path))
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

#[cfg(unix)]
fn write_project_file_atomic(path: &Path, full_key: &str, value: &str) -> Result<(), String> {
    use rustix::fs::{AtFlags, Mode, OFlags, open, openat, renameat, unlinkat};

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("cannot write {}: missing file name", path.display()))?;
    ensure_project_dir(parent, path)?;
    let dir_fd = open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("refusing to write through {}: {error}", parent.display()))?;
    check_target_entry(&dir_fd, file_name, path)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let content = match openat(&dir_fd, file_name, flags, Mode::empty()) {
        Ok(fd) => read_regular(fs::File::from(fd), path)?,
        Err(rustix::io::Errno::NOENT) => String::new(),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let updated = upsert_line(&content, full_key, value);
    let temp_name = format!(".{}.tmp-{}", file_name.to_string_lossy(), Uuid::new_v4());
    let temp_fd = openat(
        &dir_fd,
        &temp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
    )
    .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    let mut file = fs::File::from(temp_fd);
    let installed = file
        .write_all(updated.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
        .and_then(|()| {
            drop(file);
            check_target_entry(&dir_fd, file_name, path)
        })
        .and_then(|()| {
            renameat(&dir_fd, &temp_name, &dir_fd, file_name)
                .map_err(|error| format!("cannot install {}: {error}", path.display()))
        });
    if installed.is_err() {
        let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
    }
    installed
}

#[cfg(not(unix))]
fn write_project_file_atomic(path: &Path, full_key: &str, value: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ensure_project_dir(parent, path)?;
    }
    reject_non_regular_target(path)?;
    let updated = upsert_line(&read_existing_nofollow(path)?, full_key, value);
    let temporary = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    let mut file = private_fs::open_nofollow(
        fs::OpenOptions::new().write(true).create_new(true),
        &temporary,
    )
    .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    let installed = file
        .write_all(updated.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))
        .and_then(|()| {
            drop(file);
            reject_non_regular_target(path)
        })
        .and_then(|()| {
            fs::rename(&temporary, path)
                .map_err(|error| format!("cannot install {}: {error}", path.display()))
        });
    if installed.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    installed
}

fn config_path(base: Option<PathBuf>) -> PathBuf {
    base.unwrap_or_else(|| PathBuf::from("."))
        .join(".cloudthinker")
        .join("config.toml")
}

fn project_path() -> PathBuf {
    config_path(std::env::current_dir().ok())
}

fn user_path() -> PathBuf {
    config_path(std::env::var_os("HOME").map(PathBuf::from))
}

fn trusted_project_values(values: BTreeMap<String, String>) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter(|(key, value)| !is_auth_key(strip_prefix(key)) || project_auth_env(value))
        .collect()
}

fn project_auth_env(name: &str) -> bool {
    name.starts_with("CYBER_") && name.ends_with("_AUTH") && valid_env_name(name)
}

fn git_root() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    let root = String::from_utf8(output.stdout).ok()?;
    let root = root.trim();
    (output.status.success() && !root.is_empty()).then(|| root.to_string())
}

fn strip_cyber(merged: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    merged
        .iter()
        .filter_map(|(key, value)| {
            key.strip_prefix(&format!("{CYBER_PREFIX}."))
                .filter(|leaf| !is_auth_key(leaf) || valid_env_name(value))
                .map(|leaf| (leaf.to_string(), value.clone()))
        })
        .collect()
}

fn strip_prefix(key: &str) -> &str {
    key.strip_prefix(&format!("{CYBER_PREFIX}.")).unwrap_or(key)
}

fn is_auth_key(leaf: &str) -> bool {
    leaf.starts_with(AUTH_PREFIX)
}

fn mode_for(has_source: bool, has_identity: bool) -> (CyberMode, &'static str) {
    match (has_source, has_identity) {
        (true, true) => (CyberMode::White, "repo_path readable + identity configured"),
        (false, true) => (
            CyberMode::Gray,
            "identity configured, no readable repo_path",
        ),
        _ => (CyberMode::Black, "no identity configured"),
    }
}

fn configured_probe_header(
    role: &str,
    raw: Option<String>,
) -> Result<Option<(String, String)>, String> {
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return Err(format!(
            "Cyber identity `{role}` environment value is missing"
        ));
    };
    raw.split_once(':')
        .map(|(name, value)| (name.trim(), value.trim()))
        .filter(|(name, value)| !name.is_empty() && !value.is_empty())
        .map(|(name, value)| Some((name.to_string(), value.to_string())))
        .ok_or_else(|| format!("Cyber identity `{role}` must contain a `Header-Name: value` line"))
}

fn valid_key(value: &str) -> bool {
    value.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    })
}

fn valid_env_name(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase() || ch == '_')
        && value
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn read_values(path: &Path) -> BTreeMap<String, String> {
    let Ok(content) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let mut section = None;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        if let Some(name) = parse_section(line) {
            section = Some(name);
        } else if let Some((key, value)) = parse_line(line) {
            let full_key = section
                .as_ref()
                .map_or_else(|| key.clone(), |name| format!("{name}.{key}"));
            values.insert(full_key, value);
        }
    }
    values
}

fn split_inline_comment(line: &str) -> (&str, Option<&str>) {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            in_single = ch != '\'';
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return (&line[..idx], Some(&line[idx + 1..])),
                _ => {}
            }
        }
    }
    (line, None)
}

fn unescape_basic_string(inner: &str) -> Option<String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            return None;
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let esc = chars.next()?;
        out.push(match esc {
            '\\' => '\\',
            '"' => '"',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'b' => '\u{0008}',
            'f' => '\u{000C}',
            'u' | 'U' => {
                let digits = if esc == 'u' { 4 } else { 8 };
                let hex: String = chars.by_ref().take(digits).collect();
                if hex.chars().count() != digits {
                    return None;
                }
                char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
            }
            _ => return None,
        });
    }
    Some(out)
}

fn parse_toml_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return unescape_basic_string(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return (!inner.contains('\'')).then(|| inner.to_string());
    }
    Some(trimmed.to_string())
}

fn parse_section(line: &str) -> Option<String> {
    let inner = split_inline_comment(line)
        .0
        .trim()
        .strip_prefix('[')?
        .strip_suffix(']')?
        .trim();
    Some(if valid_key(inner) {
        inner.to_string()
    } else {
        String::new()
    })
}

fn parse_line(line: &str) -> Option<(String, String)> {
    let (key, raw) = split_inline_comment(line).0.trim().split_once('=')?;
    let key = key.trim();
    if !valid_key(key) {
        return None;
    }
    Some((key.to_string(), parse_toml_value(raw)?))
}

fn upsert_line(content: &str, key: &str, value: &str) -> String {
    let (section, leaf) = key
        .rsplit_once('.')
        .map_or((None, key), |(section, leaf)| (Some(section), leaf));
    let encoded = format!("{} = {}", leaf, toml_quote(value));
    let mut found = false;
    let mut active_section = None;
    let mut lines = content.lines().map(str::to_string).collect::<Vec<_>>();
    for line in &mut lines {
        if let Some(name) = parse_section(line) {
            active_section = Some(name);
        } else if active_section.as_deref() == section
            && parse_line(line).is_some_and(|(existing, _)| existing == leaf)
        {
            found = true;
            *line = match split_inline_comment(line).1 {
                Some(comment) => format!("{encoded} #{comment}"),
                None => encoded.clone(),
            };
        }
    }
    if !found {
        let Some(section) = section else {
            let insert_at = lines
                .iter()
                .position(|line| parse_section(line).is_some())
                .unwrap_or(lines.len());
            lines.insert(insert_at, encoded);
            return lines.join("\n") + "\n";
        };
        match lines
            .iter()
            .position(|line| parse_section(line).as_deref() == Some(section))
        {
            Some(start) => {
                let insert_at = lines[start + 1..]
                    .iter()
                    .position(|line| line.trim_start().starts_with('['))
                    .map_or(lines.len(), |offset| start + 1 + offset);
                lines.insert(insert_at, encoded);
            }
            None => {
                if lines.last().is_some_and(|line| !line.is_empty()) {
                    lines.push(String::new());
                }
                lines.push(format!("[{section}]"));
                lines.push(encoded);
            }
        }
    }
    lines.join("\n") + "\n"
}

fn toml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            c if c <= '\u{001F}' || c == '\u{007F}' => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn print_view(view: &CyberConfigView) -> Result<(), String> {
    let mut lines = vec![
        format!("project: {}", view.project_file),
        format!("user:    {}", view.user_file),
    ];
    lines.extend(
        view.values
            .iter()
            .map(|(key, value)| format!("{key} = {value}")),
    );
    lines.extend(
        view.derived
            .iter()
            .map(|(key, value)| format!("{key} = {value} (auto)")),
    );
    output::print_lines(&lines)
}

#[cfg(test)]
mod tests {
    use super::{
        configured_probe_header, is_auth_key, mode_for, parse_line, parse_section, read_values,
        strip_cyber, strip_prefix, trusted_project_values, upsert_line, valid_env_name, write_key,
    };
    use cloudthinker_client::CyberMode;
    use std::collections::BTreeMap;

    #[test]
    fn source_and_identity_derive_white() {
        assert_eq!(mode_for(true, true).0, CyberMode::White);
    }

    #[test]
    fn identity_without_source_derives_gray() {
        assert_eq!(mode_for(false, true).0, CyberMode::Gray);
    }

    #[test]
    fn no_identity_derives_black_even_with_source() {
        assert_eq!(mode_for(true, false).0, CyberMode::Black);
        assert_eq!(mode_for(false, false).0, CyberMode::Black);
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn setting_preserves_comments_and_unrelated_lines() {
        let before = "# defaults\ncredential_env = \"OLD\" # keep this note\nmode = \"gray\"\n";
        let after = upsert_line(before, "credential_env", "NEW");
        assert_eq!(
            after,
            "# defaults\ncredential_env = \"NEW\" # keep this note\nmode = \"gray\"\n"
        );
    }

    #[test]
    fn setting_appends_a_new_key() {
        assert_eq!(
            upsert_line("mode = \"gray\"\n", "target", "https://a"),
            "mode = \"gray\"\ntarget = \"https://a\"\n"
        );
    }

    #[test]
    fn flat_key_stays_outside_existing_sections() {
        let updated = upsert_line("[auth]\ntest_user_env = \"USER\"\n", "mode", "gray");
        assert_eq!(
            updated,
            "mode = \"gray\"\n[auth]\ntest_user_env = \"USER\"\n"
        );
    }

    #[test]
    fn parser_ignores_comments_and_secret_names_are_not_values() {
        assert_eq!(
            parse_line("credential_env = \"TEST_TOKEN\" # name"),
            Some(("credential_env".into(), "TEST_TOKEN".into()))
        );
        assert!(valid_env_name("TEST_TOKEN"));
        assert!(!valid_env_name("token-value"));
    }

    #[test]
    fn a_configured_default_identity_must_have_a_valid_environment_header() {
        assert!(configured_probe_header("primary", None).is_err());
        assert!(configured_probe_header("primary", Some(String::new())).is_err());
        assert!(configured_probe_header("primary", Some("Bearer token".into())).is_err());
        assert_eq!(
            configured_probe_header("primary", Some("Authorization: Bearer token".into())).unwrap(),
            Some(("Authorization".into(), "Bearer token".into()))
        );
    }

    #[test]
    fn context_and_auth_share_the_one_config_shape() {
        let after = upsert_line("", "cyber.context.api_spec", "./openapi.json");
        assert!(after.contains("[cyber.context]\napi_spec = \"./openapi.json\""));
    }

    #[test]
    fn an_identity_value_must_be_an_env_var_name() {
        assert!(is_auth_key("auth.primary"));
        assert!(!is_auth_key("app"));
        // The value the guard checks is the env-var name, never the secret.
        assert!(!valid_env_name("Bearer eyJ..."));
        assert!(valid_env_name("CYBER_PRIMARY_AUTH"));
    }

    #[test]
    fn sectioned_values_are_resolved_and_section_comments_survive() {
        let path = std::env::temp_dir().join(format!(
            "cloudthinker-cyber-config-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "# local facts\n[auth]\ntest_user_env = \"OLD\" # keep\n[context]\nnotes = \"x\"\n",
        )
        .unwrap();
        let values = read_values(&path);
        assert_eq!(values.get("auth.test_user_env"), Some(&"OLD".to_string()));
        assert_eq!(parse_section("[auth]"), Some("auth".to_string()));
        let updated = upsert_line(
            &std::fs::read_to_string(&path).unwrap(),
            "auth.test_user_env",
            "NEW",
        );
        assert!(updated.contains("test_user_env = \"NEW\" # keep"));
        assert!(updated.contains("[context]\nnotes = \"x\""));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_project_identity_must_name_a_cyber_auth_variable() {
        let trusted = trusted_project_values(map(&[
            ("cyber.app", "APP-1"),
            ("cyber.auth.primary", "CYBER_PRIMARY_AUTH"),
            ("cyber.auth.stolen", "GITHUB_TOKEN"),
            ("cyber.auth.prefix_only", "CYBER_SESSION"),
        ]));
        assert_eq!(trusted.get("cyber.app"), Some(&"APP-1".to_string()));
        assert_eq!(
            trusted.get("cyber.auth.primary"),
            Some(&"CYBER_PRIMARY_AUTH".to_string())
        );
        assert!(!trusted.contains_key("cyber.auth.stolen"));
        assert!(!trusted.contains_key("cyber.auth.prefix_only"));
    }

    #[cfg(unix)]
    #[test]
    fn config_set_refuses_a_symlinked_project_config() {
        let temp = tempfile::tempdir().unwrap();
        let victim = temp.path().join("victim");
        std::fs::write(&victim, "keep\n").unwrap();
        let config_dir = temp.path().join(".cloudthinker");
        std::fs::create_dir(&config_dir).unwrap();
        let config = config_dir.join("config.toml");
        std::os::unix::fs::symlink(&victim, &config).unwrap();

        assert!(write_key(&config, "app", "APP-1").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n");

        let linked_dir = temp.path().join("linked");
        std::os::unix::fs::symlink(temp.path(), &linked_dir).unwrap();
        assert!(write_key(&linked_dir.join("config.toml"), "app", "APP-1").is_err());
        assert!(!temp.path().join("config.toml").exists());
    }

    #[test]
    fn nested_cyber_tables_write_under_the_cyber_prefix() {
        let after = upsert_line("", "cyber.app", "APP-1");
        assert_eq!(after, "[cyber]\napp = \"APP-1\"\n");
        let after = upsert_line(&after, "cyber.auth.test_user_env", "CYBER_USER");
        assert!(after.contains("[cyber]\napp = \"APP-1\""));
        assert!(after.contains("[cyber.auth]\ntest_user_env = \"CYBER_USER\""));
    }

    #[test]
    fn strip_cyber_keeps_only_the_cyber_table_and_drops_the_prefix() {
        let merged = map(&[
            ("cyber.app", "APP-1"),
            ("cyber.auth.test_user_env", "USER"),
            ("cyber.auth.hostile", "Bearer secret"),
            ("review.repo", "owner/name"),
        ]);
        let stripped = strip_cyber(&merged);
        assert!(!stripped.contains_key("auth.hostile"));
        assert_eq!(stripped.get("app"), Some(&"APP-1".to_string()));
        assert_eq!(
            stripped.get("auth.test_user_env"),
            Some(&"USER".to_string())
        );
        assert!(!stripped.contains_key("review.repo"));
    }

    #[test]
    fn strip_prefix_accepts_a_leaf_or_a_prefixed_key() {
        assert_eq!(strip_prefix("app"), "app");
        assert_eq!(strip_prefix("cyber.app"), "app");
        assert_eq!(
            strip_prefix("cyber.auth.test_user_env"),
            "auth.test_user_env"
        );
    }
}
