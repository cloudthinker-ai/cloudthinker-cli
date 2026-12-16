//! Automation-as-Code YAML manifest, offline validator, lossless diff planner,
//! and JSON Schema generator.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::client::{AutomationCreateRequest, AutomationTask, AutomationUpdateRequest};
use crate::error::{CtError, CtResult};

pub const AUTOMATION_MANIFEST_VERSION: u32 = 1;
pub const AUTOMATION_MANIFEST_MAX_BYTES: usize = 512 * 1024;

const VALID_APPROVAL_LEVELS: &[&str] = &[
    "manual",
    "auto_rules_ask",
    "auto_rules_refuse",
    "auto_ai_ask",
    "auto_ai_refuse",
    "approve_each",
    "approve_exceptions",
    "pre_approved_only",
    "auto",
];

const VALID_ACTIONS: &[&str] = &["start_session", "message_session"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationManifest {
    pub version: u32,
    #[serde(default)]
    pub automations: Vec<AutomationSpecItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationSpecItem {
    pub title: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_cloud_connections: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationValidationIssue {
    pub index: Option<usize>,
    pub title: Option<String>,
    pub field: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationFieldDiff {
    pub field: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AutomationPlanEntry {
    Create {
        title: String,
        enabled: bool,
        schedule: Option<String>,
        spec: AutomationSpecItem,
    },
    Update {
        id: Uuid,
        title: String,
        changes: Vec<AutomationFieldDiff>,
        enable_change: Option<bool>,
        update: Option<AutomationUpdateRequest>,
    },
    Unchanged {
        id: Uuid,
        title: String,
    },
    Delete {
        id: Uuid,
        title: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AutomationPlanCounts {
    pub create: usize,
    pub update: usize,
    pub unchanged: usize,
    pub delete: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationImportPlan {
    pub entries: Vec<AutomationPlanEntry>,
    pub counts: AutomationPlanCounts,
    pub issues: Vec<AutomationValidationIssue>,
}

impl AutomationImportPlan {
    pub fn has_changes(&self) -> bool {
        self.counts.create > 0 || self.counts.update > 0 || self.counts.delete > 0
    }
}

impl AutomationManifest {
    pub fn parse_yaml(yaml: &str) -> CtResult<Self> {
        serde_yaml_ng::from_str(yaml)
            .map_err(|err| CtError::Usage(format!("Invalid automation YAML: {err}")))
    }

    pub fn to_yaml(&self) -> CtResult<String> {
        serde_yaml_ng::to_string(self)
            .map_err(|err| CtError::Protocol(format!("Failed serializing automation YAML: {err}")))
    }

    pub fn from_tasks(tasks: &[AutomationTask]) -> Self {
        let mut sorted: Vec<&AutomationTask> = tasks.iter().collect();
        sorted.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        let automations = sorted
            .into_iter()
            .map(|task| AutomationSpecItem {
                title: task.title.clone(),
                prompt: task.context.clone(),
                enabled: Some(task.enable),
                schedule: task.schedule.clone(),
                approval_level: task.approval_level.clone(),
                action: task.action.clone(),
                executor_cloud_connections: None,
            })
            .collect();
        Self {
            version: AUTOMATION_MANIFEST_VERSION,
            automations,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutomationFrontmatter {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_cloud_connections: Option<bool>,
}

impl AutomationSpecItem {
    pub fn parse_markdown(content: &str) -> CtResult<Self> {
        let normalized = content.replace("\r\n", "\n");
        let trimmed_start = normalized.trim_start_matches('\u{feff}');
        let Some(after_open) = trimmed_start.strip_prefix("---\n") else {
            return Err(CtError::Usage(
                "Automation Markdown file must start with YAML frontmatter (`---`).".into(),
            ));
        };
        let Some((frontmatter_raw, body)) = split_frontmatter_body(after_open) else {
            return Err(CtError::Usage(
                "Automation Markdown file is missing closing `---` frontmatter delimiter.".into(),
            ));
        };
        let fm: AutomationFrontmatter = serde_yaml_ng::from_str(frontmatter_raw)
            .map_err(|err| CtError::Usage(format!("Invalid automation frontmatter YAML: {err}")))?;
        let prompt = body.trim().to_string();
        if prompt.is_empty() {
            return Err(CtError::Usage(format!(
                "Automation `{}` has an empty Markdown body (prompt must not be blank).",
                fm.title.trim()
            )));
        }
        Ok(Self {
            title: fm.title,
            prompt,
            enabled: fm.enabled,
            schedule: fm.schedule,
            approval_level: fm.approval_level,
            action: fm.action,
            executor_cloud_connections: fm.executor_cloud_connections,
        })
    }

    pub fn to_markdown(&self) -> CtResult<String> {
        let fm = AutomationFrontmatter {
            title: self.title.clone(),
            enabled: self.enabled,
            schedule: self.schedule.clone(),
            approval_level: self.approval_level.clone(),
            action: self.action.clone(),
            executor_cloud_connections: self.executor_cloud_connections,
        };
        let yaml = serde_yaml_ng::to_string(&fm).map_err(|err| {
            CtError::Protocol(format!("Failed serializing automation frontmatter: {err}"))
        })?;
        let yaml_trimmed = yaml.trim_end();
        let body = self.prompt.trim();
        Ok(format!("---\n{yaml_trimmed}\n---\n\n{body}\n"))
    }

    pub fn to_create_request(&self) -> AutomationCreateRequest {
        AutomationCreateRequest {
            title: self.title.trim().to_string(),
            context: self.prompt.trim().to_string(),
            schedule: self
                .schedule
                .as_deref()
                .map(|s| normalize_cron_expression(s).unwrap_or_else(|_| s.trim().to_string())),
            approval_level: self.approval_level.as_deref().map(|s| s.trim().to_string()),
            action: self.action.as_deref().map(|s| s.trim().to_string()),
            executor_cloud_connections: self.executor_cloud_connections.unwrap_or(true),
        }
    }
}

pub fn validate_manifest(manifest: &AutomationManifest) -> Vec<AutomationValidationIssue> {
    let mut issues = Vec::new();
    if manifest.version != AUTOMATION_MANIFEST_VERSION {
        issues.push(AutomationValidationIssue {
            index: None,
            title: None,
            field: "version".into(),
            message: format!(
                "Unsupported manifest version {}; expected {AUTOMATION_MANIFEST_VERSION}.",
                manifest.version
            ),
        });
    }

    let mut seen_titles: HashSet<String> = HashSet::new();
    for (idx, item) in manifest.automations.iter().enumerate() {
        let trimmed_title = item.title.trim();
        let title_opt = (!trimmed_title.is_empty()).then(|| trimmed_title.to_string());

        if trimmed_title.is_empty() {
            issues.push(AutomationValidationIssue {
                index: Some(idx),
                title: None,
                field: "title".into(),
                message: "Title must not be blank.".into(),
            });
        } else {
            if trimmed_title.chars().count() > 255 {
                issues.push(AutomationValidationIssue {
                    index: Some(idx),
                    title: title_opt.clone(),
                    field: "title".into(),
                    message: "Title must be at most 255 characters.".into(),
                });
            }
            let key = trimmed_title.to_lowercase();
            if !seen_titles.insert(key) {
                issues.push(AutomationValidationIssue {
                    index: Some(idx),
                    title: title_opt.clone(),
                    field: "title".into(),
                    message: format!("Duplicate automation title `{trimmed_title}` in manifest."),
                });
            }
        }

        if item.prompt.trim().is_empty() {
            issues.push(AutomationValidationIssue {
                index: Some(idx),
                title: title_opt.clone(),
                field: "prompt".into(),
                message: "Prompt must not be blank.".into(),
            });
        }

        if let Some(schedule) = &item.schedule
            && let Err(msg) = validate_cron_expression(schedule)
        {
            issues.push(AutomationValidationIssue {
                index: Some(idx),
                title: title_opt.clone(),
                field: "schedule".into(),
                message: msg,
            });
        }

        if let Some(level) = &item.approval_level {
            let trimmed = level.trim();
            if !VALID_APPROVAL_LEVELS.contains(&trimmed) {
                issues.push(AutomationValidationIssue {
                    index: Some(idx),
                    title: title_opt.clone(),
                    field: "approval_level".into(),
                    message: format!(
                        "Unknown approval_level `{trimmed}`. Expected one of: manual, auto_rules_ask, auto_rules_refuse, auto_ai_ask, auto_ai_refuse."
                    ),
                });
            }
        }

        if let Some(action) = &item.action {
            let trimmed = action.trim();
            if !VALID_ACTIONS.contains(&trimmed) {
                issues.push(AutomationValidationIssue {
                    index: Some(idx),
                    title: title_opt.clone(),
                    field: "action".into(),
                    message: format!(
                        "Unknown action `{trimmed}`. Expected one of: start_session, message_session."
                    ),
                });
            }
        }
    }

    issues
}

pub fn validate_approval_level(level: &str) -> Result<(), String> {
    let trimmed = level.trim();
    if VALID_APPROVAL_LEVELS.contains(&trimmed) {
        Ok(())
    } else {
        Err(format!(
            "Unknown approval level `{trimmed}`. Expected one of: manual, auto_rules_ask, auto_rules_refuse, auto_ai_ask, auto_ai_refuse."
        ))
    }
}

pub fn validate_action(action: &str) -> Result<(), String> {
    let trimmed = action.trim();
    if VALID_ACTIONS.contains(&trimmed) {
        Ok(())
    } else {
        Err(format!(
            "Unknown action `{trimmed}`. Expected one of: start_session, message_session."
        ))
    }
}

/// Normalizes and validates a standard 5-field cron expression (`min hour dom month dow`)
/// or standard macro (`@hourly`, `@daily`, `@midnight`, `@weekly`, `@monthly`, `@yearly`, `@annually`)
/// into the canonical 5-field cron format accepted by the backend.
pub fn normalize_cron_expression(expr: &str) -> Result<String, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(
            "Schedule must not be blank (omit `schedule` for manual/event-only automations)."
                .into(),
        );
    }
    let expanded = match trimmed {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        other => other,
    };
    let fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression `{trimmed}`: expected 5 fields (minute hour day-of-month month day-of-week), found {}.",
            fields.len()
        ));
    }
    let specs: [(&str, u32, u32, &[&str]); 5] = [
        ("minute", 0, 59, &[]),
        ("hour", 0, 23, &[]),
        ("day-of-month", 1, 31, &[]),
        (
            "month",
            1,
            12,
            &[
                "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
            ],
        ),
        (
            "day-of-week",
            0,
            7,
            &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
        ),
    ];
    for (field_val, (name, min, max, aliases)) in fields.iter().zip(specs.iter()) {
        validate_cron_field(field_val, name, *min, *max, aliases)?;
    }
    Ok(fields.join(" "))
}

pub fn validate_cron_expression(expr: &str) -> Result<(), String> {
    normalize_cron_expression(expr).map(|_| ())
}

fn validate_cron_field(
    field: &str,
    name: &str,
    min: u32,
    max: u32,
    aliases: &[&str],
) -> Result<(), String> {
    for part in field.split(',') {
        if part.is_empty() {
            return Err(format!("Empty item in cron {name} field `{field}`."));
        }
        let mut slash_parts = part.split('/');
        let base = slash_parts.next().unwrap_or("");
        let step = slash_parts.next();
        if slash_parts.next().is_some() {
            return Err(format!(
                "Invalid step syntax `{part}` in cron {name} field."
            ));
        }
        if let Some(step_str) = step {
            let step_val: u32 = step_str.parse().map_err(|_| {
                format!("Invalid step `{step_str}` in cron {name} field `{field}`.")
            })?;
            if step_val == 0 || step_val > max.max(1) {
                return Err(format!(
                    "Step `{step_val}` out of range in cron {name} field `{field}`."
                ));
            }
        }
        if base == "*" {
            continue;
        }
        if let Some((start_s, end_s)) = base.split_once('-') {
            let start = parse_cron_atom(start_s, name, min, max, aliases)?;
            let end = parse_cron_atom(end_s, name, min, max, aliases)?;
            if start > end {
                return Err(format!(
                    "Reversed range `{base}` in cron {name} field `{field}`."
                ));
            }
        } else {
            let _ = parse_cron_atom(base, name, min, max, aliases)?;
        }
    }
    Ok(())
}

fn parse_cron_atom(
    token: &str,
    name: &str,
    min: u32,
    max: u32,
    aliases: &[&str],
) -> Result<u32, String> {
    if token.is_empty() {
        return Err(format!("Empty value in cron {name} field."));
    }
    if let Ok(num) = token.parse::<u32>() {
        if num < min || num > max {
            return Err(format!(
                "Value `{num}` out of range ({min}-{max}) in cron {name} field."
            ));
        }
        return Ok(num);
    }
    let upper = token.to_ascii_uppercase();
    if let Some(pos) = aliases.iter().position(|alias| *alias == upper) {
        return Ok(min + pos as u32);
    }
    Err(format!(
        "Invalid value `{token}` in cron {name} field (expected {min}-{max})."
    ))
}

fn normalize_approval_level(level: Option<&str>) -> Option<&'static str> {
    match level.map(str::trim) {
        Some("manual" | "approve_each") => Some("manual"),
        Some("auto_rules_ask" | "approve_exceptions") => Some("auto_rules_ask"),
        Some("auto_rules_refuse" | "pre_approved_only") => Some("auto_rules_refuse"),
        Some("auto_ai_ask" | "auto") => Some("auto_ai_ask"),
        Some("auto_ai_refuse") => Some("auto_ai_refuse"),
        _ => None,
    }
}

pub fn plan_automation_import(
    manifest: &AutomationManifest,
    existing: &[AutomationTask],
    prune: bool,
) -> AutomationImportPlan {
    let mut issues = validate_manifest(manifest);
    if !issues.is_empty() {
        return AutomationImportPlan {
            entries: Vec::new(),
            counts: AutomationPlanCounts::default(),
            issues,
        };
    }

    let mut by_title: HashMap<String, Vec<&AutomationTask>> = HashMap::new();
    for task in existing {
        by_title
            .entry(task.title.trim().to_lowercase())
            .or_default()
            .push(task);
    }

    let mut entries = Vec::new();
    let mut counts = AutomationPlanCounts::default();
    let mut matched_ids: HashSet<Uuid> = HashSet::new();

    for (idx, item) in manifest.automations.iter().enumerate() {
        let key = item.title.trim().to_lowercase();
        let matches = by_title.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        match matches {
            [] => {
                counts.create += 1;
                entries.push(AutomationPlanEntry::Create {
                    title: item.title.trim().to_string(),
                    enabled: item.enabled.unwrap_or(true),
                    schedule: item.schedule.as_deref().map(|s| s.trim().to_string()),
                    spec: item.clone(),
                });
            }
            [remote] => {
                matched_ids.insert(remote.id);
                let mut changes = Vec::new();
                let mut update = AutomationUpdateRequest::default();
                let mut has_put_changes = false;

                let desired_prompt = item.prompt.trim();
                if remote.context.trim() != desired_prompt {
                    changes.push(AutomationFieldDiff {
                        field: "prompt".into(),
                        from: summarize_diff_val(remote.context.trim()),
                        to: summarize_diff_val(desired_prompt),
                    });
                    update.context = Some(desired_prompt.to_string());
                    has_put_changes = true;
                }

                if let Some(raw_schedule) = item.schedule.as_deref() {
                    let desired_schedule = normalize_cron_expression(raw_schedule)
                        .unwrap_or_else(|_| raw_schedule.trim().to_string());
                    if remote.schedule.as_deref().map(str::trim) != Some(desired_schedule.as_str())
                    {
                        changes.push(AutomationFieldDiff {
                            field: "schedule".into(),
                            from: remote.schedule.clone().unwrap_or_else(|| "none".into()),
                            to: desired_schedule.clone(),
                        });
                        update.schedule = Some(desired_schedule);
                        has_put_changes = true;
                    }
                }

                if let Some(desired_level) = item.approval_level.as_deref().map(str::trim) {
                    let remote_norm = normalize_approval_level(remote.approval_level.as_deref());
                    let desired_norm = normalize_approval_level(Some(desired_level));
                    if remote_norm != desired_norm {
                        changes.push(AutomationFieldDiff {
                            field: "approval_level".into(),
                            from: remote
                                .approval_level
                                .clone()
                                .unwrap_or_else(|| "inherit".into()),
                            to: desired_level.to_string(),
                        });
                        update.approval_level = Some(desired_level.to_string());
                        has_put_changes = true;
                    }
                }

                if let Some(desired_action) = item.action.as_deref().map(str::trim)
                    && remote.action.as_deref().map(str::trim) != Some(desired_action)
                {
                    changes.push(AutomationFieldDiff {
                        field: "action".into(),
                        from: remote
                            .action
                            .clone()
                            .unwrap_or_else(|| "start_session".into()),
                        to: desired_action.to_string(),
                    });
                    update.action = Some(desired_action.to_string());
                    has_put_changes = true;
                }

                if let Some(desired_cloud) = item.executor_cloud_connections
                    && remote.executor_cloud_connections != Some(desired_cloud)
                {
                    changes.push(AutomationFieldDiff {
                        field: "executor_cloud_connections".into(),
                        from: remote
                            .executor_cloud_connections
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        to: desired_cloud.to_string(),
                    });
                    update.executor_cloud_connections = Some(desired_cloud);
                    has_put_changes = true;
                }

                let enable_change = item.enabled.filter(|desired| *desired != remote.enable);
                if let Some(desired_enabled) = enable_change {
                    changes.push(AutomationFieldDiff {
                        field: "enabled".into(),
                        from: remote.enable.to_string(),
                        to: desired_enabled.to_string(),
                    });
                }

                if changes.is_empty() && !has_put_changes {
                    counts.unchanged += 1;
                    entries.push(AutomationPlanEntry::Unchanged {
                        id: remote.id,
                        title: remote.title.clone(),
                    });
                } else {
                    counts.update += 1;
                    entries.push(AutomationPlanEntry::Update {
                        id: remote.id,
                        title: remote.title.clone(),
                        changes,
                        enable_change,
                        update: has_put_changes.then_some(update),
                    });
                }
            }
            many => {
                let ids: Vec<String> = many.iter().map(|t| t.id.to_string()).collect();
                issues.push(AutomationValidationIssue {
                    index: Some(idx),
                    title: Some(item.title.trim().to_string()),
                    field: "title".into(),
                    message: format!(
                        "Workspace has {} automations named `{}` ({}). Rename or delete duplicates before importing.",
                        many.len(),
                        item.title.trim(),
                        ids.join(", ")
                    ),
                });
            }
        }
    }

    if prune {
        let mut to_delete: BTreeMap<(String, Uuid), String> = BTreeMap::new();
        for task in existing {
            if !matched_ids.contains(&task.id) {
                to_delete.insert((task.title.to_lowercase(), task.id), task.title.clone());
            }
        }
        for ((_, id), title) in to_delete {
            counts.delete += 1;
            entries.push(AutomationPlanEntry::Delete { id, title });
        }
    }

    AutomationImportPlan {
        entries,
        counts,
        issues,
    }
}

fn split_frontmatter_body(after_open: &str) -> Option<(&str, &str)> {
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n').trim_end();
        if trimmed == "---" {
            let frontmatter = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return Some((frontmatter, body));
        }
        offset += line.len();
    }
    None
}

/// Converts an automation title into a clean, deterministic filename slug
/// (e.g. `"Nightly cost audit"` -> `"nightly-cost-audit"`).
pub fn slugify_automation_title(title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "automation".to_string()
    } else if slug.len() > 80 {
        slug[..80].trim_end_matches('-').to_string()
    } else {
        slug
    }
}

/// Loads an `AutomationManifest` from:
/// - a directory of `*.md` files (skipping `README.md`), sorted deterministically
/// - a single `.md` file with YAML frontmatter + Markdown prompt body
/// - a `.yaml` / `.yml` multi-automation manifest file
pub fn load_manifest_from_path(path: &Path) -> CtResult<AutomationManifest> {
    let meta = std::fs::metadata(path)
        .map_err(|err| CtError::Usage(format!("Could not read {}: {err}", path.display())))?;
    if meta.is_dir() {
        let mut md_files = Vec::new();
        let entries = std::fs::read_dir(path)
            .map_err(|err| CtError::Usage(format!("Could not list {}: {err}", path.display())))?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                CtError::Usage(format!("Could not read entry in {}: {err}", path.display()))
            })?;
            let child = entry.path();
            let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case("README.md") {
                continue;
            }
            if !child
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                continue;
            }
            let sym_meta = std::fs::symlink_metadata(&child).map_err(|err| {
                CtError::Usage(format!("Could not inspect {}: {err}", child.display()))
            })?;
            if sym_meta.file_type().is_symlink() && !child.exists() {
                return Err(CtError::Usage(format!(
                    "Broken symlink in automation directory: {}",
                    child.display()
                )));
            }
            if child.is_file() {
                md_files.push(child);
            }
        }
        md_files.sort();
        if md_files.is_empty() {
            return Err(CtError::Usage(format!(
                "No automation `.md` files found in {}. Export with `cloudthinker automation export --dir {}`.",
                path.display(),
                path.display()
            )));
        }
        let mut automations = Vec::with_capacity(md_files.len());
        for file in md_files {
            let raw = read_manifest_file(&file)?;
            let item = AutomationSpecItem::parse_markdown(&raw)
                .map_err(|err| CtError::Usage(format!("{}: {err}", file.display())))?;
            automations.push(item);
        }
        return Ok(AutomationManifest {
            version: AUTOMATION_MANIFEST_VERSION,
            automations,
        });
    }

    let raw = read_manifest_file(path)?;
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
    {
        let item = AutomationSpecItem::parse_markdown(&raw)?;
        return Ok(AutomationManifest {
            version: AUTOMATION_MANIFEST_VERSION,
            automations: vec![item],
        });
    }
    AutomationManifest::parse_yaml(&raw)
}

fn read_manifest_file(path: &Path) -> CtResult<String> {
    let meta = std::fs::metadata(path)
        .map_err(|err| CtError::Usage(format!("Could not read {}: {err}", path.display())))?;
    if !meta.is_file() {
        return Err(CtError::Usage(format!(
            "Automation input must be a regular UTF-8 file: {}",
            path.display()
        )));
    }
    if meta.len() > AUTOMATION_MANIFEST_MAX_BYTES as u64 {
        return Err(CtError::Usage(format!(
            "Automation input exceeds {AUTOMATION_MANIFEST_MAX_BYTES} bytes: {}",
            path.display()
        )));
    }
    std::fs::read_to_string(path)
        .map_err(|err| CtError::Usage(format!("Could not read {}: {err}", path.display())))
}

fn summarize_diff_val(value: &str) -> String {
    let single_line = value.replace('\n', "\\n");
    if single_line.chars().count() <= 60 {
        single_line
    } else {
        let prefix: String = single_line.chars().take(59).collect();
        format!("{prefix}…")
    }
}

pub fn automation_manifest_json_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://cloudthinker.io/schemas/automations.v1.json",
        "title": "CloudThinker Automations Manifest",
        "description": "Declarative GitOps definition for workspace Automations managed via `cloudthinker automation export / import`.",
        "type": "object",
        "additionalProperties": false,
        "required": ["version", "automations"],
        "properties": {
            "version": {
                "type": "integer",
                "const": 1,
                "description": "Manifest schema version (must be 1)."
            },
            "automations": {
                "type": "array",
                "description": "List of workspace Automations. Matched by exact title (case-insensitive).",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["title", "prompt"],
                    "properties": {
                        "title": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 255,
                            "description": "Unique automation name in the workspace."
                        },
                        "prompt": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Instructions the agent runs when this automation triggers."
                        },
                        "enabled": {
                            "type": "boolean",
                            "default": true,
                            "description": "Whether scheduled triggers are active. Set false to create paused."
                        },
                        "schedule": {
                            "type": "string",
                            "description": "5-field cron expression (e.g. `0 2 * * *`) or macro (`@hourly`, `@daily`, `@weekly`, `@monthly`). Omit for manual or event-triggered automations."
                        },
                        "approval_level": {
                            "type": "string",
                            "enum": [
                                "manual",
                                "auto_rules_ask",
                                "auto_rules_refuse",
                                "auto_ai_ask",
                                "auto_ai_refuse"
                            ],
                            "description": "Per-automation approval policy. Omit to inherit the workspace policy."
                        },
                        "action": {
                            "type": "string",
                            "enum": ["start_session", "message_session"],
                            "description": "`start_session` opens a new conversation per run; `message_session` continues one conversation."
                        },
                        "executor_cloud_connections": {
                            "type": "boolean",
                            "description": "Whether runs may use workspace cloud Connections (default true)."
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(
        id: Uuid,
        title: &str,
        prompt: &str,
        schedule: Option<&str>,
        enable: bool,
    ) -> AutomationTask {
        AutomationTask {
            id,
            title: title.into(),
            context: prompt.into(),
            enable,
            schedule: schedule.map(str::to_string),
            next_run: None,
            expires_at: None,
            last_run_time: None,
            average_run_time: None,
            latest_status: None,
            trigger_kinds: vec!["schedule".into()],
            disabled_reason: None,
            approval_level: Some("auto_rules_ask".into()),
            action: Some("start_session".into()),
            target_conversation_id: None,
            executor_cloud_connections: Some(true),
        }
    }

    #[test]
    fn cron_validator_accepts_valid_and_rejects_broken() {
        assert!(validate_cron_expression("0 2 * * *").is_ok());
        assert!(validate_cron_expression("*/15 8-18 * * MON-FRI").is_ok());
        assert!(validate_cron_expression("0 0 1 JAN,JUL *").is_ok());
        assert!(validate_cron_expression("@daily").is_ok());

        assert!(validate_cron_expression("").is_err());
        assert!(validate_cron_expression("0 2 * *").is_err());
        assert!(validate_cron_expression("60 2 * * *").is_err());
        assert!(validate_cron_expression("0 25 * * *").is_err());
        assert!(validate_cron_expression("0 10-5 * * *").is_err());
        assert!(validate_cron_expression("*/0 * * * *").is_err());
        assert!(validate_cron_expression("every day").is_err());
    }

    #[test]
    fn manifest_rejects_unknown_fields_and_duplicate_titles() {
        let bad_yaml =
            "version: 1\nautomations:\n  - title: Test\n    prompt: Hi\n    cron: '0 2 * * *'\n";
        assert!(AutomationManifest::parse_yaml(bad_yaml).is_err());

        let dup_yaml = "version: 1\nautomations:\n  - title: Audit\n    prompt: A\n  - title: audit\n    prompt: B\n";
        let parsed = AutomationManifest::parse_yaml(dup_yaml).unwrap();
        let issues = validate_manifest(&parsed);
        assert!(
            issues
                .iter()
                .any(|i| i.field == "title" && i.message.contains("Duplicate"))
        );
    }

    #[test]
    fn plan_computes_lossless_create_update_unchanged_and_prune() {
        let id_keep = Uuid::new_v4();
        let id_edit = Uuid::new_v4();
        let id_extra = Uuid::new_v4();
        let existing = vec![
            sample_task(id_keep, "Keep Me", "Check health", Some("0 2 * * *"), true),
            sample_task(id_edit, "Edit Me", "Old prompt", Some("0 3 * * *"), true),
            sample_task(id_extra, "Orphan", "Old job", None, false),
        ];
        let manifest = AutomationManifest {
            version: 1,
            automations: vec![
                AutomationSpecItem {
                    title: "Keep Me".into(),
                    prompt: "Check health".into(),
                    enabled: Some(true),
                    schedule: Some("0 2 * * *".into()),
                    approval_level: None, // omitted -> lossless, no change!
                    action: None,
                    executor_cloud_connections: None,
                },
                AutomationSpecItem {
                    title: "Edit Me".into(),
                    prompt: "New prompt".into(),
                    enabled: Some(false),
                    schedule: Some("0 3 * * *".into()),
                    approval_level: None,
                    action: None,
                    executor_cloud_connections: None,
                },
                AutomationSpecItem {
                    title: "Brand New".into(),
                    prompt: "Run audit".into(),
                    enabled: Some(false),
                    schedule: Some("0 9 * * MON".into()),
                    approval_level: Some("manual".into()),
                    action: None,
                    executor_cloud_connections: None,
                },
            ],
        };

        let plan_no_prune = plan_automation_import(&manifest, &existing, false);
        assert!(plan_no_prune.issues.is_empty());
        assert_eq!(plan_no_prune.counts.unchanged, 1);
        assert_eq!(plan_no_prune.counts.update, 1);
        assert_eq!(plan_no_prune.counts.create, 1);
        assert_eq!(plan_no_prune.counts.delete, 0);

        let plan_prune = plan_automation_import(&manifest, &existing, true);
        assert_eq!(plan_prune.counts.delete, 1);
    }

    #[test]
    fn yaml_round_trip_and_schema_are_valid() {
        let task = sample_task(
            Uuid::new_v4(),
            "Cost Audit",
            "Check GCP spend",
            Some("0 2 * * *"),
            true,
        );
        let manifest = AutomationManifest::from_tasks(&[task]);
        let yaml = manifest.to_yaml().unwrap();
        let reparsed = AutomationManifest::parse_yaml(&yaml).unwrap();
        assert_eq!(reparsed, manifest);

        let schema = automation_manifest_json_schema();
        assert_eq!(schema["properties"]["version"]["const"], 1);
    }

    #[test]
    fn markdown_frontmatter_round_trips_and_loads_directory() {
        let item = AutomationSpecItem {
            title: "Nightly Cost Audit".into(),
            prompt: "Compare yesterday's cloud spend.\nFlag spikes >20%.".into(),
            enabled: Some(true),
            schedule: Some("0 2 * * *".into()),
            approval_level: Some("auto_rules_ask".into()),
            action: Some("start_session".into()),
            executor_cloud_connections: None,
        };
        let md = item.to_markdown().unwrap();
        assert!(md.starts_with("---\n"));
        let reparsed = AutomationSpecItem::parse_markdown(&md).unwrap();
        assert_eq!(reparsed, item);
        assert_eq!(slugify_automation_title(&item.title), "nightly-cost-audit");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("README.md"), "# Ignored docs\n").unwrap();
        std::fs::write(dir.path().join("nightly-cost-audit.md"), &md).unwrap();
        let loaded = load_manifest_from_path(dir.path()).unwrap();
        assert_eq!(loaded.automations.len(), 1);
        assert_eq!(loaded.automations[0], item);
    }

    #[test]
    fn markdown_rejects_missing_frontmatter_and_unknown_keys() {
        assert!(AutomationSpecItem::parse_markdown("# No frontmatter").is_err());
        assert!(
            AutomationSpecItem::parse_markdown("---\ntitle: X\ncron: '0 2 * * *'\n---\nHello\n")
                .is_err()
        );
        assert!(AutomationSpecItem::parse_markdown("---\ntitle: X\n---\n   \n").is_err());
    }
}
