//! Repo-scoped `.cloudthinker.yaml` / `.cloudthinker.yml` discovery and validation.
//!
//! Lets engineers set folder-level defaults (`workspace`, `agent`, `format`, `url`)
//! without mutating global auth or affecting other terminals.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::client::origin_of;
use crate::error::{CtError, CtResult};

pub const PROJECT_CONFIG_FILES: &[&str] = &[".cloudthinker.yaml", ".cloudthinker.yml"];
pub const VALID_LIST_FORMATS: &[&str] = &["table", "tsv", "csv", "json", "toon", "id"];
const PROJECT_CONFIG_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedProjectConfig {
    pub path: PathBuf,
    pub config: ProjectConfig,
}

impl ProjectConfig {
    /// Discover `.cloudthinker.yaml` (or `.cloudthinker.yml`) walking up from `start_dir`.
    /// Stops after checking the repository root (a directory containing `.git`) and never
    /// climbs into `$HOME` from a descendant directory so project overrides never leak
    /// from unrelated parent folders.
    pub fn discover_from(start_dir: &Path) -> CtResult<Option<LoadedProjectConfig>> {
        let start_canon =
            std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
        let home_canon = dirs::home_dir().map(|h| std::fs::canonicalize(&h).unwrap_or(h));
        let mut dir = Some(start_dir);
        while let Some(current) = dir {
            let current_canon =
                std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
            if current_canon != start_canon
                && home_canon
                    .as_deref()
                    .is_some_and(|home| current_canon == home)
            {
                break;
            }
            for name in PROJECT_CONFIG_FILES {
                let candidate = current.join(name);
                if candidate.is_file() {
                    let config = Self::load_strict(&candidate)?;
                    return Ok(Some(LoadedProjectConfig {
                        path: candidate,
                        config,
                    }));
                }
            }
            if current.join(".git").exists() {
                break;
            }
            dir = current.parent();
        }
        Ok(None)
    }

    pub fn discover() -> CtResult<Option<LoadedProjectConfig>> {
        let Ok(cwd) = std::env::current_dir() else {
            return Ok(None);
        };
        Self::discover_from(&cwd)
    }

    pub fn load_strict(path: &Path) -> CtResult<Self> {
        let meta = std::fs::metadata(path).map_err(|err| {
            CtError::Usage(format!(
                "Could not read project config {}: {err}",
                path.display()
            ))
        })?;
        if meta.len() > PROJECT_CONFIG_MAX_BYTES {
            return Err(CtError::Usage(format!(
                "Project config {} exceeds {PROJECT_CONFIG_MAX_BYTES} bytes.",
                path.display()
            )));
        }
        let raw = std::fs::read_to_string(path).map_err(|err| {
            CtError::Usage(format!(
                "Could not read project config {}: {err}",
                path.display()
            ))
        })?;
        let parsed: Self = serde_yaml_ng::from_str(&raw).map_err(|err| {
            CtError::Usage(format!("Invalid project config {}: {err}", path.display()))
        })?;
        parsed.validate(path)?;
        Ok(parsed)
    }

    pub fn validate(&self, path: &Path) -> CtResult<()> {
        if let Some(ws) = &self.workspace
            && ws.trim().is_empty()
        {
            return Err(CtError::Usage(format!(
                "Invalid project config {}: `workspace` must not be blank.",
                path.display()
            )));
        }
        if let Some(agent) = &self.agent
            && agent.trim().is_empty()
        {
            return Err(CtError::Usage(format!(
                "Invalid project config {}: `agent` must not be blank.",
                path.display()
            )));
        }
        if let Some(fmt) = &self.format {
            let normalized = fmt.trim().to_ascii_lowercase();
            if !VALID_LIST_FORMATS.contains(&normalized.as_str()) {
                return Err(CtError::Usage(format!(
                    "Invalid project config {}: unknown `format` `{fmt}` (expected one of: {}).",
                    path.display(),
                    VALID_LIST_FORMATS.join(", ")
                )));
            }
        }
        if let Some(url) = &self.url {
            origin_of(url).map_err(|err| {
                CtError::Usage(format!(
                    "Invalid project config {}: invalid `url`: {err}",
                    path.display()
                ))
            })?;
        }
        Ok(())
    }

    pub fn trimmed_workspace(&self) -> Option<&str> {
        self.workspace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn trimmed_agent(&self) -> Option<&str> {
        self.agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn trimmed_url(&self) -> Option<&str> {
        self.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn normalized_format(&self) -> Option<String> {
        self.format
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_project_config_and_stops_at_git_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".cloudthinker.yaml"),
            "workspace: parent-ws\n",
        )
        .unwrap();

        let repo = root.path().join("my-repo");
        let sub = repo.join("services").join("api");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        assert!(ProjectConfig::discover_from(&sub).unwrap().is_none());

        std::fs::write(
            repo.join(".cloudthinker.yaml"),
            "workspace: \"CloudThinker Dev\"\nagent: sre\nformat: toon\n",
        )
        .unwrap();
        let loaded = ProjectConfig::discover_from(&sub).unwrap().unwrap();
        assert_eq!(loaded.path, repo.join(".cloudthinker.yaml"));
        assert_eq!(loaded.config.trimmed_workspace(), Some("CloudThinker Dev"));
        assert_eq!(loaded.config.trimmed_agent(), Some("sre"));
        assert_eq!(loaded.config.normalized_format().as_deref(), Some("toon"));
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_format() {
        let dir = tempfile::tempdir().unwrap();
        let bad_key = dir.path().join(".cloudthinker.yaml");
        std::fs::write(&bad_key, "unknown_key: true\n").unwrap();
        assert!(ProjectConfig::load_strict(&bad_key).is_err());

        std::fs::write(&bad_key, "format: xml\n").unwrap();
        assert!(ProjectConfig::load_strict(&bad_key).is_err());
    }
}
