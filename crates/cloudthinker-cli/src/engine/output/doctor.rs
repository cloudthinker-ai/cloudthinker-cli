use cloudthinker_client::doctor::{Area, Check, Fix, Report, Status};
use owo_colors::{AnsiColors, OwoColorize};
use serde::Serialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{emit_json, print_lines, terminal_text};

const WIDTH: usize = 80;

fn columns(text: &str) -> usize {
    text.width()
}

fn fit(text: &str, room: usize) -> String {
    if columns(text) <= room {
        return text.to_string();
    }
    let mut used = 0;
    let mut kept = String::new();
    for character in text.chars() {
        let size = character.width().unwrap_or(0);
        if used + size + 1 > room {
            break;
        }
        used += size;
        kept.push(character);
    }
    format!("{}…", kept.trim_end())
}

fn wrap(text: &str, room: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && columns(&line) + 1 + columns(word) > room {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(line);
    lines.into_iter().map(|line| fit(&line, room)).collect()
}

pub fn emit_doctor<E, W: Serialize>(
    mut report: Report<E>,
    json: bool,
    wire: impl FnOnce(Report<E>) -> W,
) -> Result<(), String> {
    report.map_text(terminal_text);
    if json {
        return emit_json(&wire(report));
    }
    let color = supports_color::on(supports_color::Stream::Stdout).is_some();
    print_lines(&doctor_lines(&report, color))
}

fn doctor_lines<E>(report: &Report<E>, color: bool) -> Vec<String> {
    let paint = Paint(color);
    let mut rows: Vec<&Check<E>> = report
        .checks
        .iter()
        .filter(|check| matches!(check.status, Status::Fail | Status::Unknown | Status::Warn))
        .filter(|check| check.subject.is_some() || !has_items(report, check.area))
        .collect();
    rows.sort_by_key(|check| check.status);
    if rows.is_empty() {
        let line = fit(
            &format!("{} · {} · all checks passed", report.title, report.version),
            WIDTH - 2,
        );
        return vec![format!("{} {line}", paint.mark(Status::Pass))];
    }
    let mut header = format!("{} · {}", report.title, report.version);
    if let Some(server) = &report.server {
        header.push_str(&format!(" · {server}"));
    }
    let mut lines = vec![paint.bold(&fit(&header, WIDTH))];
    let mut healthy = healthy_names(report);
    if let Some(tally) = &report.tally {
        healthy.push(tally.clone());
    }
    if !healthy.is_empty() {
        lines.push(format!(
            "{} {}",
            paint.mark(Status::Pass),
            healthy.join(" · ")
        ));
    }
    let names: Vec<String> = rows
        .iter()
        .map(|check| fit(check.subject.as_deref().unwrap_or(check.label), 24))
        .collect();
    let width = names.iter().map(|name| columns(name)).max().unwrap_or(0);
    for (check, name) in rows.iter().zip(names) {
        let head = format!(
            "{} {name}{}  ",
            paint.mark(check.status),
            " ".repeat(width - columns(&name))
        );
        if check.area == Area::Host {
            let fix = check
                .fix_text()
                .map(|text| format!(" {text}"))
                .unwrap_or_default();
            lines.push(format!("{head}{}{}", check.summary, paint.dim(&fix)));
            continue;
        }
        let room = WIDTH.saturating_sub(width + 4);
        let indent = " ".repeat(width + 4);
        let summary = &check.summary;
        match check.fix.as_ref().and_then(Fix::command) {
            Some(command) if columns(summary) + columns(&command) + 3 <= room => lines.push(
                format!("{head}{summary}{}", paint.dim(&format!(" · {command}"))),
            ),
            fix => {
                for (index, part) in wrap(summary, room).into_iter().enumerate() {
                    let lead = if index == 0 {
                        head.as_str()
                    } else {
                        indent.as_str()
                    };
                    lines.push(format!("{lead}{part}"));
                }
                if let Some(command) = fix {
                    lines.push(format!("{indent}{}", paint.dim(&format!("→ {command}"))));
                }
            }
        }
    }
    lines
}

fn has_items<E>(report: &Report<E>, area: Area) -> bool {
    report
        .checks
        .iter()
        .any(|check| check.area == area && check.subject.is_some())
}

fn healthy_names<E>(report: &Report<E>) -> Vec<String> {
    let checks: Vec<&Check<E>> = report
        .checks
        .iter()
        .filter(|check| check.subject.is_none() && check.status != Status::Skipped)
        .collect();
    let mut areas: Vec<Area> = Vec::new();
    for check in &checks {
        if !areas.contains(&check.area) {
            areas.push(check.area);
        }
    }
    if areas.len() < 2 {
        let mut names: Vec<String> = Vec::new();
        for check in &checks {
            let clean = checks
                .iter()
                .filter(|other| other.label == check.label)
                .all(|other| other.status == Status::Pass);
            if clean && !names.iter().any(|name| name == check.label) {
                names.push(check.label.to_string());
            }
        }
        return names;
    }
    areas
        .into_iter()
        .filter(|area| report.tally.is_none() || *area != Area::Connections)
        .filter(|area| {
            checks
                .iter()
                .filter(|check| check.area == *area)
                .all(|check| check.status == Status::Pass)
                && !report.checks.iter().any(|check| {
                    check.area == *area && check.subject.is_some() && check.status != Status::Pass
                })
        })
        .map(|area| area.label().to_string())
        .collect()
}

#[derive(Clone, Copy)]
struct Paint(bool);

impl Paint {
    fn mark(self, status: Status) -> String {
        let (symbol, color) = match status {
            Status::Pass => ("✓", AnsiColors::Green),
            Status::Warn => ("!", AnsiColors::Yellow),
            Status::Fail => ("✗", AnsiColors::Red),
            Status::Unknown => ("?", AnsiColors::Yellow),
            Status::Skipped => ("-", AnsiColors::BrightBlack),
        };
        if self.0 {
            symbol.color(color).bold().to_string()
        } else {
            symbol.to_string()
        }
    }

    fn dim(self, text: &str) -> String {
        if self.0 {
            text.dimmed().to_string()
        } else {
            text.to_string()
        }
    }

    fn bold(self, text: &str) -> String {
        if self.0 {
            text.bold().to_string()
        } else {
            text.to_string()
        }
    }
}
