use std::borrow::Cow;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use cloudthinker_client::PolicyImportReport;

use super::{emit_json, progress, terminal_text, write_line};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyExportFormat {
    Yaml,
    Json,
}

fn render_policy_export(yaml: &str, format: PolicyExportFormat) -> Result<Cow<'_, str>, String> {
    match format {
        PolicyExportFormat::Yaml => Ok(Cow::Borrowed(yaml)),
        PolicyExportFormat::Json => {
            let parsed: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml)
                .map_err(|error| format!("Policy export is not valid YAML: {error}"))?;
            if !parsed.is_mapping() {
                return Err("Policy export is not a YAML mapping".into());
            }
            let mut json = serde_json::to_string_pretty(&parsed)
                .map_err(|error| format!("Could not serialize Policy export as JSON: {error}"))?;
            json.push('\n');
            Ok(Cow::Owned(json))
        }
    }
}

pub fn emit_policy_export(
    yaml: &str,
    path: Option<&Path>,
    format: PolicyExportFormat,
) -> Result<(), String> {
    let payload = render_policy_export(yaml, format)?;
    let Some(path) = path else {
        let mut out = io::stdout().lock();
        return match out.write_all(payload.as_bytes()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    };
    let path_label = terminal_text(&path.display().to_string());
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(format!(
                "Output path already exists: {path_label}. Choose a new path."
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Could not inspect {path_label}: {error}")),
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let failure = |error| format!("Could not write {path_label}: {error}");
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(failure)?;
    staged.write_all(payload.as_bytes()).map_err(failure)?;
    staged.as_file().sync_all().map_err(failure)?;
    staged
        .persist_noclobber(path)
        .map_err(|error| failure(error.error))?;
    progress(&format!("Wrote {path_label}"));
    Ok(())
}

pub fn emit_policy_import(report: &PolicyImportReport, json: bool) -> Result<(), String> {
    if json {
        return emit_json(report);
    }
    let mut out = io::stdout().lock();
    write_line(
        &mut out,
        &format!("mode {} applied={}", report.mode.label(), report.applied),
    )?;
    let counts = &report.counts;
    write_line(
        &mut out,
        &format!(
            "counts created={} changed={} removed={} unchanged={} activated={} invalid={}",
            counts.created,
            counts.changed,
            counts.removed,
            counts.unchanged,
            counts.activated,
            counts.invalid
        ),
    )?;
    for rule in &report.rules {
        write_line(
            &mut out,
            &format!(
                "{} {} [{}]: {} -> {} fields={}",
                terminal_text(&rule.change),
                terminal_text(&rule.slug),
                terminal_text(&rule.effect),
                terminal_text(&rule.sentence),
                terminal_text(&rule.becomes),
                terminal_text(&rule.fields.join(", "))
            ),
        )?;
    }
    for section in &report.sections {
        write_line(
            &mut out,
            &format!(
                "{} {}.{}: {} -> {}",
                terminal_text(&section.change),
                terminal_text(&section.section),
                terminal_text(&section.key),
                optional_text(section.before.as_deref()),
                optional_text(section.after.as_deref())
            ),
        )?;
    }
    for issue in &report.errors {
        let allowed = if issue.allowed_values.is_empty() {
            String::new()
        } else {
            format!(
                " (allowed: {})",
                terminal_text(&issue.allowed_values.join(", "))
            )
        };
        write_line(
            &mut out,
            &format!(
                "error {} path={} line={} column={} slug={}: {}{}",
                terminal_text(&issue.code),
                terminal_text(&issue.path),
                issue
                    .line
                    .map_or_else(|| "-".into(), |value| value.to_string()),
                issue
                    .column
                    .map_or_else(|| "-".into(), |value| value.to_string()),
                optional_text(issue.slug.as_deref()),
                terminal_text(&issue.message),
                allowed
            ),
        )?;
    }
    Ok(())
}

fn optional_text(value: Option<&str>) -> String {
    value.map_or_else(|| "-".into(), terminal_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_YAML: &str =
        "version: 1\nlevel: auto_ai_ask\nrules:\n  - slug: deny-prod\n    effect: deny\n";

    #[test]
    fn yaml_format_preserves_document_verbatim() {
        let rendered = render_policy_export(SAMPLE_YAML, PolicyExportFormat::Yaml).unwrap();
        assert!(matches!(rendered, Cow::Borrowed(_)));
        assert_eq!(rendered, SAMPLE_YAML);
    }

    #[test]
    fn json_format_converts_valid_policy_yaml_to_object() {
        let rendered = render_policy_export(SAMPLE_YAML, PolicyExportFormat::Json).unwrap();
        assert!(rendered.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["level"], "auto_ai_ask");
        assert_eq!(parsed["rules"][0]["slug"], "deny-prod");
        assert_eq!(parsed["rules"][0]["effect"], "deny");
    }

    #[test]
    fn json_format_rejects_invalid_yaml() {
        let err = render_policy_export("version: [unclosed", PolicyExportFormat::Json).unwrap_err();
        assert!(err.contains("not valid YAML"), "{err}");
    }

    #[test]
    fn json_format_rejects_non_mapping_yaml() {
        for sample in ["hello world", "null", "", "- item-one\n"] {
            let err = render_policy_export(sample, PolicyExportFormat::Json).unwrap_err();
            assert!(err.contains("not a YAML mapping"), "{sample:?}: {err}");
        }
    }

    #[test]
    fn json_format_rejects_multi_document_yaml() {
        let multi = "---\nversion: 1\n---\nversion: 2\n";
        let err = render_policy_export(multi, PolicyExportFormat::Json).unwrap_err();
        assert!(err.contains("not valid YAML"), "{err}");
    }

    #[test]
    fn json_format_rejects_unserializable_mapping_keys() {
        let err = render_policy_export("[a, b]: value\n", PolicyExportFormat::Json).unwrap_err();
        assert!(err.contains("serialize Policy export as JSON"), "{err}");
    }

    #[test]
    fn emit_policy_export_writes_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("policy.json");
        emit_policy_export(SAMPLE_YAML, Some(&target), PolicyExportFormat::Json).unwrap();
        let content = fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["level"], "auto_ai_ask");
    }

    #[test]
    fn emit_policy_export_writes_yaml_file_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("policy.yaml");
        emit_policy_export(SAMPLE_YAML, Some(&target), PolicyExportFormat::Yaml).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), SAMPLE_YAML);
    }

    #[test]
    fn emit_policy_export_invalid_yaml_does_not_create_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("policy.json");
        let err = emit_policy_export("version: [broken", Some(&target), PolicyExportFormat::Json)
            .unwrap_err();
        assert!(err.contains("not valid YAML"), "{err}");
        assert!(!target.exists());
    }

    #[test]
    fn emit_policy_export_refuses_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("policy.json");
        fs::write(&target, "existing").unwrap();
        let err =
            emit_policy_export(SAMPLE_YAML, Some(&target), PolicyExportFormat::Json).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "existing");
    }
}
