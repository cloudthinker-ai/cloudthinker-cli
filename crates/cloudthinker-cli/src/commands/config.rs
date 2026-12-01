use clap::{Args, Subcommand, ValueEnum};
use cloudthinker_client::{CliConfig, cli_config_path, report};

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Show a setting, for example: cloudthinker config get reports.auto
    Get {
        /// The setting to show.
        key: Key,
    },
    /// Change a setting, for example: cloudthinker config set reports.auto false
    Set {
        /// The setting to change.
        key: Key,
        /// The new value: true or false.
        #[arg(action = clap::ArgAction::Set, value_parser = clap::builder::BoolishValueParser::new())]
        value: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Key {
    /// Send a crash report by itself when the CLI crashes (default true).
    #[value(name = "reports.auto")]
    ReportsAuto,
}

pub fn run(args: ConfigArgs) -> ExitCode {
    match args.command {
        ConfigCommand::Get {
            key: Key::ReportsAuto,
        } => {
            let config = CliConfig::load_default();
            let mut line = format!("reports.auto {}", config.reports_on());
            if report::reports_disabled() {
                line.push_str(&format!(" (off while {} is set)", report::NO_REPORTS_ENV));
            }
            exit::finish_output(output::print_lines(&[line]))
        }
        ConfigCommand::Set {
            key: Key::ReportsAuto,
            value,
        } => {
            let mut config = CliConfig::load_default();
            config.reports_auto = Some(value);
            if let Err(error) = cli_config_path().and_then(|path| config.save(&path)) {
                return exit::report(&error);
            }
            let line = if value {
                "Crash reports are on. A crash sends a short report with no personal data."
            } else {
                "Crash reports are off. To send one yourself, run: cloudthinker doctor --report"
            };
            exit::finish_output(output::print_lines(&[line.to_owned()]))
        }
    }
}
