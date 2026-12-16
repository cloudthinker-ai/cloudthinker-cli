use std::time::{Duration, Instant};

use cloudthinker_client::{AutomationRunHistory, AutomationRunStatus, AutomationTask, CtError};

use crate::commands::chat::listen_for_interrupt;
use crate::engine::confirm;
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::engine::render::{self, TableSpec};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::build_client;

pub async fn run_list(
    base_url: &str,
    workspace: Option<&str>,
    search: Option<&str>,
    enabled_only: bool,
    paused_only: bool,
    limit: u64,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let enable = if enabled_only {
        Some(true)
    } else if paused_only {
        Some(false)
    } else {
        None
    };
    match client.list_automations(search, enable, limit).await {
        Ok(list) => {
            let spec = TableSpec {
                name: "automations",
                columns: &["ID", "STATE", "LAST", "SCHEDULE", "TITLE"],
                rows: list
                    .data
                    .iter()
                    .map(|task| {
                        let state = if task.enable { "enabled" } else { "paused" };
                        let last = task
                            .latest_status
                            .map(AutomationRunStatus::label)
                            .unwrap_or("-");
                        let schedule = task
                            .schedule
                            .as_deref()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                if task.trigger_kinds.is_empty() {
                                    "manual".into()
                                } else {
                                    task.trigger_kinds.join(",")
                                }
                            });
                        vec![
                            task.id.to_string(),
                            state.into(),
                            last.into(),
                            truncate(&schedule, 18),
                            task.title.clone(),
                        ]
                    })
                    .collect(),
                total: Some(list.meta.total_items),
                empty_hint: "No automations found.",
            };
            exit::finish_output(render::render_list(&spec, &list, json))
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_runs(
    base_url: &str,
    workspace: Option<&str>,
    limit: u64,
    status: Option<&str>,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    match client.list_automation_runs(limit, status).await {
        Ok(feed) => {
            let spec = TableSpec {
                name: "runs",
                columns: &["RUN ID", "STATUS", "DURATION", "STARTED", "AUTOMATION"],
                rows: feed
                    .data
                    .iter()
                    .map(|run| {
                        let duration = run
                            .run_time
                            .map(|s| format!("{s:.0}s"))
                            .unwrap_or_else(|| "-".into());
                        let started = run
                            .start_time
                            .unwrap_or(run.created_at)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string();
                        let name = run
                            .automation_title
                            .as_deref()
                            .or(run.conversation_title.as_deref())
                            .unwrap_or("(unnamed)");
                        vec![
                            run.run_id.to_string(),
                            run.status.label().into(),
                            duration,
                            started,
                            truncate(name, 48),
                        ]
                    })
                    .collect(),
                total: Some(feed.meta.total_items),
                empty_hint: "No automation runs recorded.",
            };
            exit::finish_output(render::render_list(&spec, &feed, json))
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_show(
    base_url: &str,
    workspace: Option<&str>,
    selector: &str,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let task_id = match client.resolve_automation_id(selector).await {
        Ok(id) => id,
        Err(err) => return exit::report(&err),
    };
    match client.get_automation(task_id).await {
        Ok(task) => {
            let rendered = if json {
                output::emit_json(&task)
            } else {
                print_task_detail(&task)
            };
            exit::finish_output(rendered)
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_trigger(
    base_url: &str,
    workspace: Option<&str>,
    selector: &str,
    wait: bool,
    timeout_secs: u64,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let task_id = match client.resolve_automation_id(selector).await {
        Ok(id) => id,
        Err(err) => return exit::report(&err),
    };
    let started_run = match client.run_automation_now(task_id).await {
        Ok(run) => run,
        Err(err) => return exit::report(&err),
    };
    if !wait {
        let rendered = if json {
            output::emit_json(&started_run)
        } else {
            print_run_summary(&started_run, true)
        };
        return exit::finish_output(rendered);
    }

    let run_id = started_run.id;
    let started = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let interrupted = listen_for_interrupt();
    if !json {
        output::progress(&format!(
            "Triggered automation run {run_id}. Waiting for completion…"
        ));
    }
    let live = (!json).then(|| output::live_status("Automation run pending…"));
    let cfg = WatchConfig::for_run(timeout);
    let outcome = tokio::select! {
        res = tokio::time::timeout(timeout, watch(async || {
            let page = client.list_automation_histories(task_id, 20, None).await?;
            let Some(found) = page.data.into_iter().find(|item| item.id == run_id) else {
                return Ok(Poll::Pending);
            };
            if let Some(live) = &live {
                live.set_message(format!(
                    "Automation run {} ({}s)…",
                    found.status.label(),
                    started.elapsed().as_secs()
                ));
            }
            if found.status.is_terminal() || found.status == AutomationRunStatus::Unknown {
                Ok(Poll::Terminal(found))
            } else {
                Ok(Poll::Pending)
            }
        }, &cfg)) => res,
        () = interrupted => {
            drop(live);
            output::progress(&format!(
                "Stopped waiting. The automation run continues server-side — check with: cloudthinker automation logs {task_id}"
            ));
            return ExitCode::Interrupted;
        }
    };
    drop(live);

    match outcome {
        Ok(Ok(final_run)) => {
            let rendered = if json {
                output::emit_json(&final_run)
            } else {
                print_run_summary(&final_run, false)
            };
            let code = exit::finish_output(rendered);
            if code != ExitCode::Ok {
                return code;
            }
            exit_code_for_run_status(final_run.status)
        }
        Ok(Err(CtError::Timeout(_))) | Err(_) => {
            output::progress(&format!(
                "Timed out waiting for run {run_id}. Check progress with: cloudthinker automation logs {task_id}"
            ));
            ExitCode::Timeout
        }
        Ok(Err(err)) => exit::report(&err),
    }
}

pub async fn run_logs(
    base_url: &str,
    workspace: Option<&str>,
    selector: &str,
    limit: u64,
    status: Option<&str>,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let task_id = match client.resolve_automation_id(selector).await {
        Ok(id) => id,
        Err(err) => return exit::report(&err),
    };
    match client
        .list_automation_histories(task_id, limit, status)
        .await
    {
        Ok(list) => {
            let spec = TableSpec {
                name: "runs",
                columns: &["RUN ID", "STATUS", "DURATION", "STARTED", "MESSAGE"],
                rows: list
                    .data
                    .iter()
                    .map(|run| {
                        let duration = run
                            .run_time
                            .map(|s| format!("{s:.1}s"))
                            .unwrap_or_else(|| "-".into());
                        let started = run
                            .start_time
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|| "-".into());
                        let msg = run
                            .message
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("-");
                        vec![
                            run.id.to_string(),
                            run.status.label().into(),
                            duration,
                            started,
                            truncate(msg, 60),
                        ]
                    })
                    .collect(),
                total: Some(list.meta.total_items),
                empty_hint: "No runs recorded for this automation.",
            };
            let code = exit::finish_output(render::render_list(&spec, &list, json));
            if code == ExitCode::Ok
                && !json
                && !render::current().quiet
                && render::current().format.is_none()
                && let Some(latest_conv) = list.data.iter().find_map(|r| r.conversation_id)
            {
                output::progress(&format!(
                    "Inspect latest trace: cloudthinker chat trace {latest_conv}"
                ));
            }
            code
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_set_enabled(
    base_url: &str,
    workspace: Option<&str>,
    selector: &str,
    enable: bool,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let task_id = match client.resolve_automation_id(selector).await {
        Ok(id) => id,
        Err(err) => return exit::report(&err),
    };
    match client.set_automation_enabled(task_id, enable).await {
        Ok(task) => {
            let rendered = if json {
                output::emit_json(&task)
            } else {
                let verb = if task.enable { "Resumed" } else { "Paused" };
                println!("{verb} automation \"{}\" ({})", task.title, task.id);
                Ok(())
            };
            exit::finish_output(rendered)
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_delete(
    base_url: &str,
    workspace: Option<&str>,
    selector: &str,
    yes: bool,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let task_id = match client.resolve_automation_id(selector).await {
        Ok(id) => id,
        Err(err) => return exit::report(&err),
    };
    let title = client
        .get_automation(task_id)
        .await
        .ok()
        .map(|task| task.title);
    let label = title
        .as_deref()
        .map(|t| format!("\"{t}\" ({task_id})"))
        .unwrap_or_else(|| task_id.to_string());
    if !yes {
        if !confirm::interactive() {
            output::eprintln_error(
                "Deleting an automation requires confirmation; pass `--yes` in non-interactive shells.",
            );
            return ExitCode::Usage;
        }
        let prompt = format!("Delete automation {label}? [y/N] ");
        let mut stdin = std::io::stdin().lock();
        if !confirm::ask(&prompt, "automation was not deleted", &mut stdin) {
            output::progress("Cancelled.");
            return ExitCode::Ok;
        }
    }
    match client.delete_automation(task_id, title).await {
        Ok(outcome) => {
            let rendered = if json {
                output::emit_json(&outcome)
            } else {
                println!("Deleted automation {label}.");
                Ok(())
            };
            exit::finish_output(rendered)
        }
        Err(err) => exit::report(&err),
    }
}

fn print_task_detail(task: &AutomationTask) -> Result<(), String> {
    println!("Title:    {}", task.title);
    println!("ID:       {}", task.id);
    println!(
        "State:    {}",
        if task.enable { "enabled" } else { "paused" }
    );
    if let Some(reason) = &task.disabled_reason {
        println!("Disabled: {reason}");
    }
    if !task.trigger_kinds.is_empty() {
        println!("Triggers: {}", task.trigger_kinds.join(", "));
    }
    if let Some(schedule) = &task.schedule {
        println!("Schedule: {schedule}");
    }
    if let Some(next_run) = task.next_run {
        println!("Next run: {}", next_run.to_rfc3339());
    }
    if let Some(level) = &task.approval_level {
        println!("Approval: {level}");
    }
    if let Some(session_id) = task.target_conversation_id {
        println!("Session:  {session_id} (continues this conversation)");
    } else if let Some(action) = &task.action {
        println!("Session:  {action}");
    }
    if let Some(status) = task.latest_status {
        println!("Latest:   {}", status.label());
    }
    if let Some(last) = task.last_run_time {
        println!("Last run: {last:.1}s");
    }
    println!("\nPrompt:\n{}", task.context);
    Ok(())
}

fn print_run_summary(run: &AutomationRunHistory, triggered: bool) -> Result<(), String> {
    let header = if triggered {
        "Triggered automation run"
    } else {
        "Automation run finished"
    };
    println!("{header}: {}", run.id);
    println!("Status:       {}", run.status.label());
    if let Some(conversation_id) = run.conversation_id {
        println!("Conversation: {conversation_id}");
    }
    if let Some(secs) = run.run_time {
        println!("Duration:     {secs:.1}s");
    }
    if let Some(message) = &run.message
        && !message.trim().is_empty()
    {
        println!("Message:      {}", message.trim());
    }
    if run.status == AutomationRunStatus::RequiredApproval {
        println!("Next step:    cloudthinker approvals ls");
    } else if let Some(conversation_id) = run.conversation_id {
        println!("Trace:        cloudthinker chat trace {conversation_id}");
    }
    Ok(())
}

fn exit_code_for_run_status(status: AutomationRunStatus) -> ExitCode {
    match status {
        AutomationRunStatus::Succeeded => ExitCode::Ok,
        AutomationRunStatus::RequiredApproval => ExitCode::ApprovalRequired,
        AutomationRunStatus::Failed
        | AutomationRunStatus::Cancelled
        | AutomationRunStatus::Unknown
        | AutomationRunStatus::Pending
        | AutomationRunStatus::Running => ExitCode::JobFailed,
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    let count = value.chars().count();
    if count <= max_chars {
        return value.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = value.chars().take(keep).collect();
    format!("{prefix}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_required_approval_to_exit_code_5_and_unknown_to_failure() {
        assert_eq!(
            exit_code_for_run_status(AutomationRunStatus::Succeeded),
            ExitCode::Ok
        );
        assert_eq!(
            exit_code_for_run_status(AutomationRunStatus::RequiredApproval),
            ExitCode::ApprovalRequired
        );
        assert_eq!(
            exit_code_for_run_status(AutomationRunStatus::Failed),
            ExitCode::JobFailed
        );
        assert_eq!(
            exit_code_for_run_status(AutomationRunStatus::Unknown),
            ExitCode::JobFailed
        );
    }
}
