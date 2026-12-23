use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Local};
use owo_colors::{AnsiColors, OwoColorize};
use uuid::Uuid;

use super::terminal_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerActivity {
    Command,
    FileRead,
    FileEdit,
    Internal,
}

#[derive(Debug, Clone, Copy)]
pub enum ConsoleEvent<'a> {
    Online,
    ConnectionLost {
        detail: &'a str,
    },
    RunStarted {
        run: Uuid,
    },
    OperationStarted {
        run: Uuid,
        operation: Option<Uuid>,
        kind: &'a str,
    },
    OperationFinished {
        run: Uuid,
        operation: Option<Uuid>,
        kind: &'a str,
        activity: WorkerActivity,
        outcome: &'a str,
        code: Option<&'a str>,
        duration_ms: u128,
    },
    RunFinished {
        run: Uuid,
    },
    CheckStarted {
        run: Uuid,
    },
    CheckFinished {
        run: Uuid,
        result: CheckResult<'a>,
    },
    RunStopped {
        run: Uuid,
        reason: &'a str,
    },
    Stopping {
        running: usize,
    },
    Cancelling,
    Stopped,
    Note {
        text: &'a str,
    },
    Warning {
        text: &'a str,
    },
    Detail {
        text: &'a str,
    },
    Silent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult<'a> {
    Verified,
    Failed { code: &'a str },
    Unknown,
}

const NEW_COMMAND: &str = "Stop the worker, then run a new command from CloudThinker.";

fn check_failure(code: &str) -> String {
    match code {
        "FILE_SCAN_LIMIT_EXCEEDED" => "The folder was too large to check.".to_owned(),
        "EXECUTOR_ARTIFACT_LIMIT_EXCEEDED" => {
            "Files in output/ are over the upload limit (64 files, 16 MB).".to_owned()
        }
        code => format!(
            "The worker could not finish its checks ({}).",
            terminal_text(code)
        ),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ConsoleStyle {
    pub color: bool,
    pub terminal: bool,
}

#[derive(Default)]
struct Count {
    total: u32,
    failed: u32,
    timed_out: u32,
    cancelled: u32,
}

impl Count {
    fn add(&mut self, outcome: &str, code: Option<&str>) {
        self.total += 1;
        match (outcome, code) {
            ("cancelled", _) => self.cancelled += 1,
            ("failed", Some("TIMEOUT")) => self.timed_out += 1,
            ("failed", _) => self.failed += 1,
            _ => {}
        }
    }

    fn render(&self, singular: &str, plural: &str) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let noun = if self.total == 1 { singular } else { plural };
        let problems: Vec<String> = [
            (self.failed, "failed"),
            (self.timed_out, "timed out"),
            (self.cancelled, "cancelled"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect();
        Some(if problems.is_empty() {
            format!("{} {noun}", self.total)
        } else {
            format!("{} {noun} ({})", self.total, problems.join(", "))
        })
    }

    fn problems(&self) -> u32 {
        self.failed + self.timed_out
    }
}

struct Tally {
    started: DateTime<Local>,
    commands: Count,
    reads: Count,
    edits: Count,
    other_failed: u32,
}

impl Tally {
    fn new(started: DateTime<Local>) -> Self {
        Self {
            started,
            commands: Count::default(),
            reads: Count::default(),
            edits: Count::default(),
            other_failed: 0,
        }
    }

    fn summary(&self) -> String {
        let mut parts: Vec<String> = [
            self.commands.render("command", "commands"),
            self.reads.render("file read", "file reads"),
            self.edits.render("file edit", "file edits"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if self.other_failed > 0 {
            let noun = if self.other_failed == 1 {
                "other step"
            } else {
                "other steps"
            };
            parts.push(format!("{} {noun} failed", self.other_failed));
        }
        parts.join(", ")
    }

    fn has_problems(&self) -> bool {
        self.commands.problems() + self.reads.problems() + self.edits.problems() + self.other_failed
            > 0
    }
}

#[derive(Clone, Copy)]
enum Mark {
    None,
    Done,
    Failed,
    Warn,
    Start,
    Online,
    Detail,
}

pub struct WorkerConsole {
    style: ConsoleStyle,
    verbose: bool,
    offline: bool,
    online_once: bool,
    runs: HashMap<Uuid, Tally>,
    checks: HashMap<Uuid, CheckRun>,
}

struct CheckRun {
    started: DateTime<Local>,
    held: Vec<String>,
}

pub struct WorkerHeader<'a> {
    pub name: &'a str,
    pub folder: &'a Path,
    pub label: Option<&'a str>,
    pub server: &'a str,
    pub concurrency: u16,
    pub version: &'a str,
}

pub fn short_id(id: Uuid) -> String {
    id.simple().to_string()[..8].to_owned()
}

pub fn human_duration(ms: u128) -> String {
    match ms {
        0..1_000 => format!("{ms} ms"),
        1_000..10_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        10_000..60_000 => format!("{}s", ms / 1_000),
        60_000..3_600_000 => format!("{}m {:02}s", ms / 60_000, (ms / 1_000) % 60),
        _ => format!("{}h {:02}m", ms / 3_600_000, (ms / 60_000) % 60),
    }
}

fn display_folder(folder: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let shown = match home
        .as_deref()
        .and_then(|home| folder.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => folder.display().to_string(),
    };
    terminal_text(&shown)
}

pub fn worker_header_lines(header: &WorkerHeader<'_>, style: ConsoleStyle) -> Vec<String> {
    let title = if style.color {
        format!(
            "{} {}",
            "CloudThinker Worker".bold(),
            format!("· CLI {}", header.version).dimmed()
        )
    } else {
        format!("CloudThinker Worker · CLI {}", header.version)
    };
    let folder = match header.label {
        Some(label) => format!(
            "{} ({})",
            display_folder(header.folder),
            terminal_text(label)
        ),
        None => display_folder(header.folder),
    };
    let row = |key: &str, value: String| {
        if style.color {
            format!("  {}  {value}", format!("{key:<6}").dimmed())
        } else {
            format!("  {key:<6}  {value}")
        }
    };
    let warning =
        "Shell commands run as your user, with no sandbox. File tools stay in this folder.";
    let warning = if style.color {
        format!("  {} {warning}", "!".color(AnsiColors::Yellow).bold())
    } else {
        format!("  ! {warning}")
    };
    let stop = if style.color {
        format!("  Press {} to stop.", "Ctrl-C".bold())
    } else {
        "  Press Ctrl-C to stop.".to_owned()
    };
    let background = if style.color {
        format!(
            "  To keep it running after you close this terminal, add {}.",
            "--background".bold()
        )
    } else {
        "  To keep it running after you close this terminal, add --background.".to_owned()
    };
    vec![
        title,
        row("Name", terminal_text(header.name)),
        row("Folder", folder),
        row("Server", terminal_text(header.server)),
        row("Runs", format!("up to {} at once", header.concurrency)),
        String::new(),
        warning,
        stop,
        background,
        String::new(),
    ]
}

fn command_noun(activity: WorkerActivity) -> &'static str {
    match activity {
        WorkerActivity::Command => "a shell command",
        WorkerActivity::FileEdit => "a file edit",
        WorkerActivity::FileRead => "a file read",
        WorkerActivity::Internal => "a step",
    }
}

pub(super) fn plural(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {plural}")
    }
}

impl WorkerConsole {
    pub fn new(style: ConsoleStyle, verbose: bool) -> Self {
        Self {
            style,
            verbose,
            offline: false,
            online_once: false,
            runs: HashMap::new(),
            checks: HashMap::new(),
        }
    }

    fn line(&self, now: DateTime<Local>, mark: Mark, text: &str) -> String {
        let time = if self.style.terminal {
            now.format("%H:%M:%S").to_string()
        } else {
            now.format("%Y-%m-%d %H:%M:%S").to_string()
        };
        let (symbol, color) = match mark {
            Mark::None => (" ", None),
            Mark::Done => ("✓", Some(AnsiColors::Green)),
            Mark::Failed => ("✗", Some(AnsiColors::Red)),
            Mark::Warn => ("!", Some(AnsiColors::Yellow)),
            Mark::Start => ("→", Some(AnsiColors::Cyan)),
            Mark::Online => ("●", Some(AnsiColors::Green)),
            Mark::Detail => ("·", None),
        };
        if !self.style.color {
            return format!("{time}  {symbol} {text}");
        }
        let symbol = match color {
            Some(color) => symbol.color(color).bold().to_string(),
            None => symbol.dimmed().to_string(),
        };
        if matches!(mark, Mark::Detail) {
            format!("{}  {symbol} {}", time.dimmed(), text.dimmed())
        } else {
            format!("{}  {symbol} {text}", time.dimmed())
        }
    }

    fn push_idle(&self, now: DateTime<Local>, lines: &mut Vec<String>) {
        if self.runs.is_empty() && self.checks.is_empty() && !self.offline {
            lines.push(self.line(now, Mark::Online, "Waiting for work."));
        }
    }

    fn after_interrupt(&self, mut lines: Vec<String>) -> Vec<String> {
        if self.style.terminal {
            lines.insert(0, String::new());
        }
        lines
    }

    pub fn handle(&mut self, now: DateTime<Local>, event: ConsoleEvent<'_>) -> Vec<String> {
        let mut lines = Vec::new();
        match event {
            ConsoleEvent::Online => {
                let text = if self.offline {
                    "Reconnected."
                } else if self.online_once {
                    "Online again."
                } else {
                    "Online. Waiting for work."
                };
                self.offline = false;
                self.online_once = true;
                lines.push(self.line(now, Mark::Online, text));
            }
            ConsoleEvent::ConnectionLost { detail } => {
                if !self.offline {
                    self.offline = true;
                    lines.push(self.line(now, Mark::Warn, "Connection lost, reconnecting…"));
                }
                if self.verbose {
                    lines.push(self.line(now, Mark::Detail, &terminal_text(detail)));
                }
            }
            ConsoleEvent::CheckStarted { run } => {
                self.checks.insert(
                    run,
                    CheckRun {
                        started: now,
                        held: Vec::new(),
                    },
                );
                lines.push(self.line(
                    now,
                    Mark::Start,
                    "Checking that agents can work in this folder…",
                ));
            }
            ConsoleEvent::CheckFinished { run, result } => {
                let Some(check) = self.checks.remove(&run) else {
                    return lines;
                };
                let elapsed = (now - check.started).num_milliseconds().max(0);
                let duration = human_duration(u128::try_from(elapsed).unwrap_or(0));
                lines.push(match result {
                    CheckResult::Verified => self.line(
                        now,
                        Mark::Done,
                        &format!(
                            "Folder verified in {duration}. Start a chat in CloudThinker to work here."
                        ),
                    ),
                    CheckResult::Failed { code } => self.line(
                        now,
                        Mark::Failed,
                        &format!("Folder check failed: {} {NEW_COMMAND}", check_failure(code)),
                    ),
                    CheckResult::Unknown => self.line(
                        now,
                        Mark::Warn,
                        "The folder check finished, but its result could not be read. See the worker in CloudThinker.",
                    ),
                });
                if matches!(result, CheckResult::Unknown) {
                    lines.extend(check.held);
                }
                if matches!(result, CheckResult::Verified) {
                    self.push_idle(now, &mut lines);
                }
            }
            ConsoleEvent::RunStarted { run } => {
                self.runs.insert(run, Tally::new(now));
                if self.checks.contains_key(&run) {
                    return lines;
                }
                lines.push(self.line(now, Mark::Start, &format!("Run {} started", short_id(run))));
            }
            ConsoleEvent::OperationStarted {
                run,
                operation,
                kind,
            } => {
                if self.verbose {
                    lines.push(self.line(
                        now,
                        Mark::Detail,
                        &format!("{} {kind} {} started", short_id(run), op_id(operation)),
                    ));
                }
            }
            ConsoleEvent::OperationFinished {
                run,
                operation,
                kind,
                activity,
                outcome,
                code,
                duration_ms,
            } => {
                if let Some(tally) = self.runs.get_mut(&run) {
                    match activity {
                        WorkerActivity::Command => tally.commands.add(outcome, code),
                        WorkerActivity::FileRead => tally.reads.add(outcome, code),
                        WorkerActivity::FileEdit => tally.edits.add(outcome, code),
                        WorkerActivity::Internal if outcome == "failed" => tally.other_failed += 1,
                        WorkerActivity::Internal => {}
                    }
                }
                let shown = matches!(activity, WorkerActivity::Command | WorkerActivity::FileEdit);
                if shown && outcome == "failed" {
                    let noun = command_noun(activity);
                    let duration = human_duration(duration_ms);
                    let text = match code {
                        Some("TIMEOUT") => format!("{noun} timed out after {duration}"),
                        Some(code) => {
                            format!("{noun} failed after {duration} ({})", terminal_text(code))
                        }
                        None => format!("{noun} failed after {duration}"),
                    };
                    let line =
                        self.line(now, Mark::Failed, &format!("Run {}: {text}", short_id(run)));
                    match self.checks.get_mut(&run) {
                        Some(check) => check.held.push(line),
                        None => lines.push(line),
                    }
                }
                if self.verbose {
                    let result = match code {
                        Some(code) => terminal_text(code),
                        None => "done".to_owned(),
                    };
                    lines.push(self.line(
                        now,
                        Mark::Detail,
                        &format!(
                            "{} {kind} {} {result} in {}",
                            short_id(run),
                            op_id(operation),
                            human_duration(duration_ms)
                        ),
                    ));
                }
            }
            ConsoleEvent::RunFinished { run } => {
                let tally = self.runs.remove(&run).unwrap_or_else(|| Tally::new(now));
                let elapsed = (now - tally.started).num_milliseconds().max(0);
                let mut text = format!(
                    "Run {} done in {}",
                    short_id(run),
                    human_duration(u128::try_from(elapsed).unwrap_or(0))
                );
                let summary = tally.summary();
                if !summary.is_empty() {
                    text.push_str(" · ");
                    text.push_str(&summary);
                }
                let mark = if tally.has_problems() {
                    Mark::Warn
                } else {
                    Mark::Done
                };
                let line = self.line(now, mark, &text);
                match self.checks.get_mut(&run) {
                    Some(check) => check.held.push(line),
                    None => {
                        lines.push(line);
                        self.push_idle(now, &mut lines);
                    }
                }
            }
            ConsoleEvent::RunStopped { run, reason } => {
                self.runs.remove(&run);
                if self.checks.remove(&run).is_some() {
                    lines.push(self.line(
                        now,
                        Mark::Failed,
                        &format!(
                            "The folder check stopped: {}. {NEW_COMMAND}",
                            terminal_text(reason)
                        ),
                    ));
                    return lines;
                }
                lines.push(self.line(
                    now,
                    Mark::Failed,
                    &format!(
                        "Run {} stopped: {}. Check the conversation in CloudThinker.",
                        short_id(run),
                        terminal_text(reason)
                    ),
                ));
                self.push_idle(now, &mut lines);
            }
            ConsoleEvent::Stopping { running } => {
                let text = if running == 0 {
                    "Stopping… nothing running.".to_owned()
                } else {
                    format!(
                        "Stopping. Waiting for {} to finish; press Ctrl-C again to cancel.",
                        plural(running, "task", "tasks")
                    )
                };
                lines = self.after_interrupt(vec![self.line(now, Mark::None, &text)]);
            }
            ConsoleEvent::Cancelling => {
                lines = self.after_interrupt(vec![self.line(
                    now,
                    Mark::Warn,
                    "Cancelling running tasks.",
                )]);
            }
            ConsoleEvent::Stopped => lines.push(self.line(now, Mark::None, "Stopped.")),
            ConsoleEvent::Note { text } => {
                lines.push(self.line(now, Mark::None, &terminal_text(text)));
            }
            ConsoleEvent::Warning { text } => {
                lines.push(self.line(now, Mark::Warn, &terminal_text(text)));
            }
            ConsoleEvent::Detail { text } => {
                if self.verbose {
                    lines.push(self.line(now, Mark::Detail, &terminal_text(text)));
                }
            }
            ConsoleEvent::Silent => {}
        }
        lines
    }
}

fn op_id(operation: Option<Uuid>) -> String {
    operation.map_or_else(|| "-".to_owned(), short_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: ConsoleStyle = ConsoleStyle {
        color: false,
        terminal: true,
    };

    #[test]
    fn worker_header_names_the_worker_folder_server_and_how_to_stop() {
        let header = WorkerHeader {
            name: "outpost\u{1b}]0;x",
            folder: Path::new("/srv/projects/outpost"),
            label: Some("api"),
            server: "https://app.cloudthinker.io",
            concurrency: 4,
            version: "0.9.0",
        };
        assert_eq!(
            worker_header_lines(&header, PLAIN).join("\n"),
            "CloudThinker Worker · CLI 0.9.0
  Name    outpost]0;x
  Folder  /srv/projects/outpost (api)
  Server  https://app.cloudthinker.io
  Runs    up to 4 at once

  ! Shell commands run as your user, with no sandbox. File tools stay in this folder.
  Press Ctrl-C to stop.
  To keep it running after you close this terminal, add --background.
"
        );
    }

}
