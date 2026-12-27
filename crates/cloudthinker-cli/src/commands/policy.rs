use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;

use cloudthinker_client::{
    CtError, POLICY_DOCUMENT_MAX_BYTES, PolicyImportMode, PolicyImportOptions,
};

use crate::engine::exit::{self, ExitCode};
use crate::engine::output::{self, PolicyExportFormat};
use crate::engine::render::{self, OutputFormat, RenderConfig};

use super::build_client;

pub fn resolve_export_format(
    config: RenderConfig,
    json: bool,
) -> Result<PolicyExportFormat, CtError> {
    if config.quiet && matches!(config.format, None | Some(OutputFormat::Json)) {
        return Err(CtError::Usage("policy export does not support --quiet. Remove --quiet. For JSON, use --format json instead of --quiet.".into()));
    }
    match config.format {
        Some(OutputFormat::Json) => Ok(PolicyExportFormat::Json),
        Some(other) if config.quiet => Err(CtError::Usage(format!(
            "policy export does not support --format {} or --quiet. Remove both, or use only --format json.",
            other.as_str()
        ))),
        Some(other) => Err(CtError::Usage(format!(
            "policy export does not support --format {}. Omit --format for YAML, or use --format json.",
            other.as_str()
        ))),
        None if json => Ok(PolicyExportFormat::Json),
        None => Ok(PolicyExportFormat::Yaml),
    }
}

pub async fn run_export(
    base_url: &str,
    workspace: Option<&str>,
    path: Option<&Path>,
    json: bool,
) -> ExitCode {
    let format = match resolve_export_format(render::current(), json) {
        Ok(format) => format,
        Err(error) => return exit::report(&error),
    };
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    match client.export_policy().await {
        Ok(yaml) => exit::finish_output(output::emit_policy_export(&yaml, path, format)),
        Err(error) => exit::report(&error),
    }
}

pub async fn run_import(
    base_url: &str,
    workspace: Option<&str>,
    path: &Path,
    options: PolicyImportOptions,
    json: bool,
) -> ExitCode {
    let content = match read_policy(path) {
        Ok(content) => content,
        Err(error) => return exit::report(&error),
    };
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let report = match client.import_policy(&content, options).await {
        Ok(report) => report,
        Err(error) => {
            if options.mode == PolicyImportMode::Apply
                && matches!(
                    &error,
                    CtError::Transport(_)
                        | CtError::Redirect(_)
                        | CtError::Protocol(_)
                        | CtError::Timeout(_)
                )
            {
                output::progress(
                    "Apply outcome may be unknown. Export the Policy and preview again before applying.",
                );
            }
            return exit::report(&error);
        }
    };
    if let Err(error) = output::emit_policy_import(&report, json) {
        if report.applied {
            output::progress("The Policy was applied, but its report could not be written.");
        }
        output::eprintln_error(&error);
        return ExitCode::JobFailed;
    }
    if !report.errors.is_empty() || report.counts.invalid > 0 {
        return exit::report(&CtError::Usage(
            "Policy import validation failed. Fix the reported issues and preview again.".into(),
        ));
    }
    if options.mode == PolicyImportMode::Apply && !report.applied {
        return exit::report(&CtError::Protocol(
            "the server did not apply the Policy; preview again before applying".into(),
        ));
    }
    ExitCode::Ok
}

fn read_policy(path: &Path) -> Result<String, CtError> {
    let path_label = output::terminal_text(&path.display().to_string());
    let failure = |error| CtError::Usage(format!("Could not read {path_label}: {error}"));
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options.open(path).map_err(failure)?;
    let metadata = file.metadata().map_err(failure)?;
    if !metadata.is_file() {
        return Err(CtError::Usage(format!(
            "Policy input must be a regular UTF-8 file: {path_label}"
        )));
    }
    let oversized = || {
        CtError::Usage(format!(
            "Policy input exceeds {POLICY_DOCUMENT_MAX_BYTES} bytes: {path_label}"
        ))
    };
    if metadata.len() > POLICY_DOCUMENT_MAX_BYTES as u64 {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    file.take(POLICY_DOCUMENT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(failure)?;
    if bytes.len() > POLICY_DOCUMENT_MAX_BYTES {
        return Err(oversized());
    }
    cloudthinker_client::text_file::decode_text(bytes)
        .map_err(|error| CtError::Usage(format!("Could not read {path_label}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(
        format: Option<OutputFormat>,
        default_format: Option<OutputFormat>,
        quiet: bool,
    ) -> RenderConfig {
        RenderConfig {
            format,
            default_format,
            no_header: false,
            quiet,
        }
    }

    #[test]
    fn resolve_export_format_defaults_to_yaml_even_with_list_default_format() {
        for default_format in [
            None,
            Some(OutputFormat::Table),
            Some(OutputFormat::Tsv),
            Some(OutputFormat::Json),
        ] {
            let resolved = resolve_export_format(cfg(None, default_format, false), false).unwrap();
            assert_eq!(resolved, PolicyExportFormat::Yaml);
        }
    }

    #[test]
    fn resolve_export_format_honors_json_flag_and_format_json() {
        assert_eq!(
            resolve_export_format(cfg(Some(OutputFormat::Json), None, false), false).unwrap(),
            PolicyExportFormat::Json
        );
        assert_eq!(
            resolve_export_format(cfg(None, None, false), true).unwrap(),
            PolicyExportFormat::Json
        );
        assert_eq!(
            resolve_export_format(cfg(Some(OutputFormat::Json), None, false), true).unwrap(),
            PolicyExportFormat::Json
        );
    }

    #[test]
    fn resolve_export_format_rejects_unsupported_formats_and_quiet() {
        for format in [
            OutputFormat::Table,
            OutputFormat::Tsv,
            OutputFormat::Csv,
            OutputFormat::Toon,
            OutputFormat::Id,
        ] {
            let err = resolve_export_format(cfg(Some(format), None, false), false).unwrap_err();
            assert!(matches!(err, CtError::Usage(_)), "{format:?}: {err}");
            assert!(err.to_string().contains(format.as_str()), "{err}");

            let conflict = resolve_export_format(cfg(Some(format), None, false), true).unwrap_err();
            assert!(
                matches!(conflict, CtError::Usage(_)),
                "{format:?}: {conflict}"
            );
        }
        let quiet = resolve_export_format(cfg(None, None, true), false).unwrap_err();
        assert!(matches!(quiet, CtError::Usage(_)), "{quiet}");
        let quiet_json =
            resolve_export_format(cfg(Some(OutputFormat::Json), None, true), true).unwrap_err();
        assert!(matches!(quiet_json, CtError::Usage(_)), "{quiet_json}");
    }
}
