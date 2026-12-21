use clap::{Args, Subcommand, ValueEnum};
use cloudthinker_client::{
    CliConfig, CtError, ProjectConfig, VALID_LIST_FORMATS, cli_config_path, origin_of, report,
};
use serde::Serialize;

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker config ls\n  cloudthinker config get reports.auto\n  cloudthinker config set default.format toon\n  cloudthinker config unset default.agent\n  cloudthinker config path\n  cloudthinker config validate\n\nAll writes validate first and replace the config file atomically so agents cannot corrupt settings."
)]
pub struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    #[command(about = "List all CLI settings, their effective values, and where each came from")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show a setting, for example: cloudthinker config get reports.auto")]
    Get {
        #[arg(help = "The setting to show")]
        key: Key,
    },
    #[command(about = "Change a setting safely (validated and written atomically)")]
    Set {
        #[arg(help = "The setting to change")]
        key: Key,
        #[arg(help = "The new value (validated against the key's type)")]
        value: String,
    },
    #[command(about = "Reset a setting back to its built-in default")]
    Unset {
        #[arg(help = "The setting to clear")]
        key: Key,
    },
    #[command(
        about = "Print the global config file path and active project `.cloudthinker.yaml` path (if any)"
    )]
    Path,
    #[command(
        about = "Validate global config and active `.cloudthinker.yaml` (if any); exits 2 on invalid config"
    )]
    Validate,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Key {
    #[value(
        help = "Send a crash report by itself when the CLI crashes (true or false; default true)"
    )]
    #[value(name = "reports.auto")]
    ReportsAuto,
    #[value(help = "Default CloudThinker server URL (for example https://dev.cloudthinker.io)")]
    #[value(name = "default.url")]
    DefaultUrl,
    #[value(help = "Default list output format: table, tsv, csv, json, toon, or id")]
    #[value(name = "default.format")]
    DefaultFormat,
    #[value(help = "Default custom agent alias or UUID for `cloudthinker chat`")]
    #[value(name = "default.agent")]
    DefaultAgent,
}

impl Key {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReportsAuto => "reports.auto",
            Self::DefaultUrl => "default.url",
            Self::DefaultFormat => "default.format",
            Self::DefaultAgent => "default.agent",
        }
    }
}

#[derive(Debug, Serialize)]
struct ConfigRow {
    key: String,
    value: String,
    source: String,
}

pub fn run(args: ConfigArgs) -> ExitCode {
    match args.command {
        ConfigCommand::Ls { json } => run_ls(json),
        ConfigCommand::Get { key } => run_get(key),
        ConfigCommand::Set { key, value } => run_set(key, &value),
        ConfigCommand::Unset { key } => run_unset(key),
        ConfigCommand::Path => run_path(),
        ConfigCommand::Validate => run_validate(),
    }
}

fn run_ls(json: bool) -> ExitCode {
    let global = CliConfig::load_default();
    let project = match ProjectConfig::discover() {
        Ok(loaded) => loaded,
        Err(err) => return exit::report(&err),
    };
    let proj_cfg = project.as_ref().map(|p| &p.config);
    let mut rows = Vec::new();

    let (reports_val, reports_src) = if report::reports_disabled() {
        (
            "false".to_string(),
            format!("env ({})", report::NO_REPORTS_ENV),
        )
    } else if let Some(v) = global.reports_auto {
        (v.to_string(), "global".to_string())
    } else {
        ("true".to_string(), "default".to_string())
    };
    rows.push(ConfigRow {
        key: "reports.auto".into(),
        value: reports_val,
        source: reports_src,
    });

    let env_url = std::env::var(cloudthinker_client::URL_ENV_VAR)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (url_val, url_src) = if let Some(u) = env_url {
        (u, format!("env ({})", cloudthinker_client::URL_ENV_VAR))
    } else if let Some(u) = proj_cfg.and_then(ProjectConfig::trimmed_url) {
        (u.to_string(), "project".to_string())
    } else if let Some(u) = global.saved_url() {
        (u.to_string(), "global".to_string())
    } else {
        (
            cloudthinker_client::DEFAULT_BASE_URL.to_string(),
            "default".to_string(),
        )
    };
    rows.push(ConfigRow {
        key: "default.url".into(),
        value: url_val,
        source: url_src,
    });

    let (fmt_val, fmt_src) = if let Some(f) = proj_cfg.and_then(ProjectConfig::normalized_format) {
        (f, "project".to_string())
    } else if let Some(f) = &global.default_format {
        (f.clone(), "global".to_string())
    } else {
        ("auto (table/tsv)".to_string(), "default".to_string())
    };
    rows.push(ConfigRow {
        key: "default.format".into(),
        value: fmt_val,
        source: fmt_src,
    });

    let (agent_val, agent_src) = if let Some(a) = proj_cfg.and_then(ProjectConfig::trimmed_agent) {
        (a.to_string(), "project".to_string())
    } else if let Some(a) = &global.default_agent {
        (a.clone(), "global".to_string())
    } else {
        ("(workspace default)".to_string(), "default".to_string())
    };
    rows.push(ConfigRow {
        key: "default.agent".into(),
        value: agent_val,
        source: agent_src,
    });

    if let Some(ws) = proj_cfg.and_then(ProjectConfig::trimmed_workspace) {
        rows.push(ConfigRow {
            key: "workspace".into(),
            value: ws.to_string(),
            source: "project".to_string(),
        });
    }

    let spec = crate::engine::render::TableSpec {
        name: "config",
        columns: &["KEY", "VALUE", "SOURCE"],
        rows: rows
            .iter()
            .map(|r| vec![r.key.clone(), r.value.clone(), r.source.clone()])
            .collect(),
        total: None,
        empty_hint: "No settings found.",
    };
    let code = exit::finish_output(crate::engine::render::render_list(&spec, &rows, json));
    if code == ExitCode::Ok
        && !json
        && !crate::engine::render::current().quiet
        && crate::engine::render::current().format.is_none()
        && let Some(loaded) = project
    {
        output::progress(&format!(
            "project config: {}",
            output::terminal_text(&loaded.path.display().to_string())
        ));
    }
    code
}

fn run_get(key: Key) -> ExitCode {
    let config = CliConfig::load_default();
    let project = match ProjectConfig::discover() {
        Ok(loaded) => loaded,
        Err(err) => return exit::report(&err),
    };
    let proj_cfg = project.as_ref().map(|p| &p.config);
    let line = match key {
        Key::ReportsAuto => {
            let mut s = format!("reports.auto {}", config.reports_on());
            if report::reports_disabled() {
                s.push_str(&format!(" (off while {} is set)", report::NO_REPORTS_ENV));
            }
            s
        }
        Key::DefaultUrl => {
            let env_url = std::env::var(cloudthinker_client::URL_ENV_VAR)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let val = env_url
                .or_else(|| {
                    proj_cfg
                        .and_then(ProjectConfig::trimmed_url)
                        .map(str::to_string)
                })
                .or_else(|| config.saved_url().map(str::to_string))
                .unwrap_or_else(|| cloudthinker_client::DEFAULT_BASE_URL.to_string());
            format!("default.url {val}")
        }
        Key::DefaultFormat => {
            let val = proj_cfg
                .and_then(ProjectConfig::normalized_format)
                .or(config.default_format)
                .unwrap_or_else(|| "auto".into());
            format!("default.format {val}")
        }
        Key::DefaultAgent => {
            let val = proj_cfg
                .and_then(ProjectConfig::trimmed_agent)
                .map(str::to_string)
                .or(config.default_agent)
                .unwrap_or_else(|| "(unset)".into());
            format!("default.agent {val}")
        }
    };
    exit::finish_output(output::print_lines(&[line]))
}

fn run_set(key: Key, raw_value: &str) -> ExitCode {
    let path = match cli_config_path() {
        Ok(path) => path,
        Err(err) => return exit::report(&err),
    };
    let mut config = match CliConfig::load_for_edit(&path) {
        Ok(cfg) => cfg,
        Err(err) => return exit::report(&err),
    };
    let trimmed = raw_value.trim();
    let message = match key {
        Key::ReportsAuto => {
            let parsed = match parse_boolish(trimmed) {
                Ok(v) => v,
                Err(msg) => return exit::report(&CtError::Usage(msg)),
            };
            config.reports_auto = Some(parsed);
            if parsed {
                "Crash reports are on. A crash sends a short report with no personal data."
                    .to_string()
            } else {
                "Crash reports are off. To send one yourself, run: cloudthinker doctor --report"
                    .to_string()
            }
        }
        Key::DefaultUrl => {
            if let Err(err) = origin_of(trimmed) {
                return exit::report(&CtError::Usage(format!("Invalid default.url: {err}")));
            }
            let normalized = trimmed.trim_end_matches('/').to_string();
            config.default_url = Some(normalized.clone());
            format!("Set default.url to {normalized}.")
        }
        Key::DefaultFormat => {
            let normalized = trimmed.to_ascii_lowercase();
            if !VALID_LIST_FORMATS.contains(&normalized.as_str()) {
                return exit::report(&CtError::Usage(format!(
                    "Unknown format `{trimmed}`. Expected one of: {}.",
                    VALID_LIST_FORMATS.join(", ")
                )));
            }
            config.default_format = Some(normalized.clone());
            format!("Set default.format to {normalized}.")
        }
        Key::DefaultAgent => {
            if trimmed.is_empty() {
                return exit::report(&CtError::Usage(
                    "default.agent must not be blank. Use `cloudthinker config unset default.agent` to clear it.".into(),
                ));
            }
            config.default_agent = Some(trimmed.to_string());
            format!("Set default.agent to {trimmed}.")
        }
    };
    if let Err(err) = config.save(&path) {
        return exit::report(&err);
    }
    warn_if_shadowed_by_project(key);
    exit::finish_output(output::print_lines(&[message]))
}

fn run_unset(key: Key) -> ExitCode {
    let path = match cli_config_path() {
        Ok(path) => path,
        Err(err) => return exit::report(&err),
    };
    let mut config = match CliConfig::load_for_edit(&path) {
        Ok(cfg) => cfg,
        Err(err) => return exit::report(&err),
    };
    match key {
        Key::ReportsAuto => config.reports_auto = None,
        Key::DefaultUrl => config.default_url = None,
        Key::DefaultFormat => config.default_format = None,
        Key::DefaultAgent => config.default_agent = None,
    }
    if let Err(err) = config.save(&path) {
        return exit::report(&err);
    }
    warn_if_shadowed_by_project(key);
    exit::finish_output(output::print_lines(&[format!(
        "Cleared {} (reverted to built-in default).",
        key.as_str()
    )]))
}

fn warn_if_shadowed_by_project(key: Key) {
    let Ok(Some(loaded)) = ProjectConfig::discover() else {
        return;
    };
    let shadowed = match key {
        Key::ReportsAuto => false,
        Key::DefaultUrl => loaded.config.trimmed_url().is_some(),
        Key::DefaultFormat => loaded.config.normalized_format().is_some(),
        Key::DefaultAgent => loaded.config.trimmed_agent().is_some(),
    };
    if shadowed {
        output::progress(&format!(
            "Note: {} is currently overridden in this folder by {}.",
            key.as_str(),
            output::terminal_text(&loaded.path.display().to_string())
        ));
    }
}

fn run_path() -> ExitCode {
    let global = match cli_config_path() {
        Ok(path) => path,
        Err(err) => return exit::report(&err),
    };
    let mut lines = vec![format!("global:  {}", global.display())];
    match ProjectConfig::discover() {
        Ok(Some(loaded)) => lines.push(format!("project: {}", loaded.path.display())),
        Ok(None) => lines.push("project: (none)".into()),
        Err(err) => return exit::report(&err),
    }
    exit::finish_output(output::print_lines(&lines))
}

fn run_validate() -> ExitCode {
    let global_path = match cli_config_path() {
        Ok(path) => path,
        Err(err) => return exit::report(&err),
    };
    if let Err(err) = CliConfig::load_strict(&global_path) {
        return exit::report(&err);
    }
    let mut lines = vec![format!("ok  global  {}", global_path.display())];
    match ProjectConfig::discover() {
        Ok(Some(loaded)) => lines.push(format!("ok  project {}", loaded.path.display())),
        Ok(None) => lines.push("ok  project (none)".into()),
        Err(err) => return exit::report(&err),
    }
    exit::finish_output(output::print_lines(&lines))
}

fn parse_boolish(value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "yes" | "y" | "on" => Ok(true),
        "false" | "f" | "0" | "no" | "n" | "off" => Ok(false),
        _ => Err(format!(
            "Invalid boolean `{value}` for reports.auto (expected true or false)."
        )),
    }
}
