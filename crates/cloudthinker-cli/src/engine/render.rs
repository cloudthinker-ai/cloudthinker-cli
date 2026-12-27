use std::io::{IsTerminal, Write};
use std::sync::OnceLock;

use serde::Serialize;

use crate::engine::output;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Table,
    Tsv,
    Csv,
    Json,
    Toon,
    Id,
}

impl OutputFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Tsv => "tsv",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Toon => "toon",
            Self::Id => "id",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "table" => Some(Self::Table),
            "tsv" => Some(Self::Tsv),
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "toon" => Some(Self::Toon),
            "id" => Some(Self::Id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderConfig {
    pub format: Option<OutputFormat>,
    pub default_format: Option<OutputFormat>,
    pub no_header: bool,
    pub quiet: bool,
}

impl RenderConfig {
    pub fn resolve(self, legacy_json: bool, is_tty: bool) -> OutputFormat {
        if self.quiet {
            return OutputFormat::Id;
        }
        if let Some(format) = self.format {
            return format;
        }
        if legacy_json {
            return OutputFormat::Json;
        }
        if let Some(format) = self.default_format {
            return format;
        }
        if is_tty {
            OutputFormat::Table
        } else {
            OutputFormat::Tsv
        }
    }
}

static GLOBAL_RENDER: OnceLock<RenderConfig> = OnceLock::new();

pub fn set_global(config: RenderConfig) {
    let _ = GLOBAL_RENDER.set(config);
}

pub fn current() -> RenderConfig {
    GLOBAL_RENDER.get().copied().unwrap_or(RenderConfig {
        format: None,
        default_format: None,
        no_header: false,
        quiet: false,
    })
}
pub fn wants_json(local_json: bool, format: Option<OutputFormat>) -> bool {
    local_json || format == Some(OutputFormat::Json)
}
pub fn wants_json_current(local_json: bool) -> bool {
    wants_json(local_json, current().format)
}

pub struct TableSpec<'a> {
    pub name: &'a str,
    pub columns: &'a [&'a str],
    pub rows: Vec<Vec<String>>,
    pub total: Option<u64>,
    pub empty_hint: &'a str,
}

pub fn render_list<T: Serialize>(
    spec: &TableSpec<'_>,
    json_payload: &T,
    legacy_json: bool,
) -> Result<(), String> {
    let config = current();
    let is_tty = std::io::stdout().is_terminal();
    let format = config.resolve(legacy_json, is_tty);
    if format == OutputFormat::Json {
        return output::emit_json(json_payload);
    }
    if spec.rows.is_empty() && format != OutputFormat::Toon {
        if format != OutputFormat::Id && !spec.empty_hint.is_empty() {
            output::progress(spec.empty_hint);
        }
        return Ok(());
    }
    let rendered = format_table(spec, format, config.no_header);
    let mut out = std::io::stdout().lock();
    if let Err(err) = out.write_all(rendered.as_bytes()) {
        if err.kind() == std::io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(format!("failed writing output: {err}"));
    }
    if format == OutputFormat::Table
        && let Some(total) = spec.total
        && total > spec.rows.len() as u64
    {
        output::progress(&format!(
            "Showing {} of {total} {}.",
            spec.rows.len(),
            spec.name
        ));
    }
    Ok(())
}

pub fn format_table(spec: &TableSpec<'_>, format: OutputFormat, no_header: bool) -> String {
    match format {
        OutputFormat::Table => format_aligned_table(spec, no_header),
        OutputFormat::Tsv => format_tsv(spec, no_header),
        OutputFormat::Csv => format_csv(spec, no_header),
        OutputFormat::Toon => format_toon(spec),
        OutputFormat::Id => format_ids(spec),
        OutputFormat::Json => String::new(),
    }
}

fn sanitize_cell(value: &str) -> String {
    let flattened = value.replace(['\t', '\r', '\n'], " ");
    output::terminal_text(&flattened).trim().to_string()
}

fn format_aligned_table(spec: &TableSpec<'_>, no_header: bool) -> String {
    let col_count = spec.columns.len();
    let mut widths: Vec<usize> = spec.columns.iter().map(|c| c.chars().count()).collect();
    for row in &spec.rows {
        for (idx, cell) in row.iter().take(col_count).enumerate() {
            let clean = sanitize_cell(cell);
            let len = clean.chars().count();
            if len > widths[idx] {
                widths[idx] = len;
            }
        }
    }
    let mut out = String::new();
    if !no_header && col_count > 0 {
        for (idx, col) in spec.columns.iter().enumerate() {
            if idx + 1 == col_count {
                out.push_str(col);
            } else {
                out.push_str(&pad_right(col, widths[idx]));
                out.push_str("  ");
            }
        }
        out.push('\n');
    }
    for row in &spec.rows {
        for (idx, &width) in widths.iter().enumerate().take(col_count) {
            let cell = row.get(idx).map(|s| sanitize_cell(s)).unwrap_or_default();
            if idx + 1 == col_count {
                out.push_str(&cell);
            } else {
                out.push_str(&pad_right(&cell, width));
                out.push_str("  ");
            }
        }
        out.push('\n');
    }
    out
}

fn pad_right(value: &str, width: usize) -> String {
    let count = value.chars().count();
    if count >= width {
        return value.to_string();
    }
    let mut padded = String::with_capacity(value.len() + (width - count));
    padded.push_str(value);
    for _ in 0..(width - count) {
        padded.push(' ');
    }
    padded
}

fn format_tsv(spec: &TableSpec<'_>, no_header: bool) -> String {
    let col_count = spec.columns.len();
    let mut out = String::new();
    if !no_header && col_count > 0 {
        out.push_str(&spec.columns.join("\t"));
        out.push('\n');
    }
    for row in &spec.rows {
        for idx in 0..col_count {
            if idx > 0 {
                out.push('\t');
            }
            let cell = row.get(idx).map(|s| sanitize_cell(s)).unwrap_or_default();
            out.push_str(&cell);
        }
        out.push('\n');
    }
    out
}

fn format_csv(spec: &TableSpec<'_>, no_header: bool) -> String {
    let col_count = spec.columns.len();
    let mut out = String::new();
    if !no_header && col_count > 0 {
        for (idx, col) in spec.columns.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(&csv_escape(col));
        }
        out.push('\n');
    }
    for row in &spec.rows {
        for idx in 0..col_count {
            if idx > 0 {
                out.push(',');
            }
            let cell = row.get(idx).map(String::as_str).unwrap_or("");
            out.push_str(&csv_escape(cell));
        }
        out.push('\n');
    }
    out
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn format_toon(spec: &TableSpec<'_>) -> String {
    let cols: Vec<String> = spec
        .columns
        .iter()
        .map(|c| c.to_lowercase().replace([' ', '/'], "_"))
        .collect();
    let mut out = format!(
        "{}[{}]{{{}}}:\n",
        spec.name,
        spec.rows.len(),
        cols.join(",")
    );
    for row in &spec.rows {
        out.push_str("  ");
        for idx in 0..spec.columns.len() {
            if idx > 0 {
                out.push(',');
            }
            let cell = row.get(idx).map(String::as_str).unwrap_or("");
            out.push_str(&toon_escape(cell));
        }
        out.push('\n');
    }
    out
}

fn toon_escape(value: &str) -> String {
    let clean = value.replace(['\r', '\n'], " ");
    let needs_quotes = clean.is_empty()
        || clean.contains([',', '"', ':', '\\', '\t'])
        || clean.starts_with(' ')
        || clean.ends_with(' ');
    if needs_quotes {
        let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        clean
    }
}

fn format_ids(spec: &TableSpec<'_>) -> String {
    let mut out = String::new();
    for row in &spec.rows {
        if let Some(first) = row.first() {
            let clean = sanitize_cell(first);
            if !clean.is_empty() {
                out.push_str(&clean);
                out.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wants_json_honors_local_flag_and_explicit_format_json() {
        assert!(!wants_json(false, None));
        assert!(wants_json(true, None));
        assert!(wants_json(false, Some(OutputFormat::Json)));
        assert!(wants_json(true, Some(OutputFormat::Json)));
    }

    #[test]
    fn wants_json_preserves_default_for_non_json_formats() {
        for format in [
            OutputFormat::Table,
            OutputFormat::Tsv,
            OutputFormat::Csv,
            OutputFormat::Toon,
            OutputFormat::Id,
        ] {
            assert!(
                !wants_json(false, Some(format)),
                "format {} should not imply json",
                format.as_str()
            );
            assert!(
                wants_json(true, Some(format)),
                "explicit --json should win over format {}",
                format.as_str()
            );
        }
    }

    #[test]
    fn render_config_default_format_does_not_force_wants_json() {
        let cfg = RenderConfig {
            format: None,
            default_format: Some(OutputFormat::Json),
            no_header: false,
            quiet: false,
        };
        assert!(!wants_json(false, cfg.format));
        assert_eq!(cfg.resolve(false, false), OutputFormat::Json);
    }

    #[test]
    fn list_render_config_honors_format_json_and_quiet_precedence() {
        let format_json = RenderConfig {
            format: Some(OutputFormat::Json),
            default_format: None,
            no_header: false,
            quiet: false,
        };
        assert_eq!(format_json.resolve(false, true), OutputFormat::Json);
        assert_eq!(format_json.resolve(false, false), OutputFormat::Json);

        let quiet_and_json = RenderConfig {
            format: Some(OutputFormat::Json),
            default_format: None,
            no_header: false,
            quiet: true,
        };
        assert_eq!(quiet_and_json.resolve(false, true), OutputFormat::Id);
        assert_eq!(quiet_and_json.resolve(true, false), OutputFormat::Id);
    }
}
