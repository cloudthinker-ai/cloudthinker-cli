use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use cloudthinker_client::{
    AUTOMATION_MANIFEST_MAX_BYTES, AutomationCreateRequest, AutomationImportPlan,
    AutomationManifest, AutomationPlanEntry, AutomationRunHistory, AutomationRunStatus,
    AutomationSpecItem, AutomationTask, ConversationTrace, CtError,
    automation_manifest_json_schema, load_manifest_from_path, normalize_cron_expression,
    plan_automation_import, slugify_automation_title, validate_action, validate_approval_level,
};
use serde::Serialize;

use crate::commands::chat::listen_for_interrupt;
use crate::engine::confirm;
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::engine::render::{self, TableSpec};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::build_client;

#[derive(Debug, Serialize)]
struct AutomationRunWaitOutput<'a> {
    #[serde(flatten)]
    run: &'a AutomationRunHistory,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct AutomationImportApplyReport {
    applied: bool,
    created: usize,
    updated: usize,
    unchanged: usize,
    deleted: usize,
    failed: usize,
    entries: Vec<AutomationPlanEntry>,
    errors: Vec<String>,
}

pub struct CreateAutomationArgs<'a> {
    pub title: &'a str,
    pub prompt: &'a str,
    pub schedule: Option<&'a str>,
    pub approval_level: Option<&'a str>,
    pub action: Option<&'a str>,
    pub disabled: bool,
    pub json: bool,
}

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
                        let schedule =
                            task.schedule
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
            print_run_summary(&started_run, true, None)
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
            let answer = if let Some(conv_id) = final_run.conversation_id {
                client
                    .conversation_trace(conv_id, 20)
                    .await
                    .ok()
                    .and_then(|trace| extract_final_answer(&trace))
            } else {
                None
            };
            let rendered = if json {
                output::emit_json(&AutomationRunWaitOutput {
                    run: &final_run,
                    answer: answer.as_deref(),
                })
            } else {
                print_run_summary(&final_run, false, answer.as_deref())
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
    trace: bool,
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
            if trace {
                let trace_json = render::wants_json_current(json);
                let Some(conv_id) = list.data.iter().find_map(|run| run.conversation_id) else {
                    if trace_json {
                        return exit::finish_output(output::emit_json(&list));
                    }
                    output::progress("No run with a conversation trace found for this automation.");
                    return ExitCode::Ok;
                };
                return match client.conversation_trace(conv_id, 50).await {
                    Ok(conv_trace) => {
                        exit::finish_output(output::emit_trace(&conv_trace, trace_json))
                    }
                    Err(err) => exit::report(&err),
                };
            }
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

pub async fn run_create(
    base_url: &str,
    workspace: Option<&str>,
    args: CreateAutomationArgs<'_>,
) -> ExitCode {
    let title = args.title.trim();
    if title.is_empty() || title.chars().count() > 255 {
        return exit::report(&CtError::Usage(
            "Title must be between 1 and 255 characters.".into(),
        ));
    }
    let prompt = args.prompt.trim();
    if prompt.is_empty() {
        return exit::report(&CtError::Usage(
            "Prompt must not be blank. Pass --prompt <TEXT> or --prompt-file <PATH>.".into(),
        ));
    }
    let normalized_schedule = match args.schedule {
        Some(schedule) => match normalize_cron_expression(schedule) {
            Ok(norm) => Some(norm),
            Err(msg) => return exit::report(&CtError::Usage(msg)),
        },
        None => None,
    };
    if let Some(level) = args.approval_level
        && let Err(msg) = validate_approval_level(level)
    {
        return exit::report(&CtError::Usage(msg));
    }
    if let Some(action) = args.action
        && let Err(msg) = validate_action(action)
    {
        return exit::report(&CtError::Usage(msg));
    }

    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let req = AutomationCreateRequest {
        title: title.to_string(),
        context: prompt.to_string(),
        schedule: normalized_schedule,
        approval_level: args.approval_level.map(|s| s.trim().to_string()),
        action: args.action.map(|s| s.trim().to_string()),
        executor_cloud_connections: true,
    };
    match client.create_automation(&req, !args.disabled).await {
        Ok(task) => {
            let rendered = if args.json {
                output::emit_json(&task)
            } else {
                let state = if task.enable { "enabled" } else { "paused" };
                println!(
                    "Created automation \"{}\" ({}) [{state}]",
                    task.title, task.id
                );
                if !task.enable {
                    println!(
                        "Resume when ready: cloudthinker automation resume {}",
                        task.id
                    );
                }
                Ok(())
            };
            exit::finish_output(rendered)
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_export(
    base_url: &str,
    workspace: Option<&str>,
    selector: Option<&str>,
    dir_path: Option<&Path>,
    output_path: Option<&Path>,
    force: bool,
) -> ExitCode {
    if let Some(path) = output_path
        && path.exists()
        && !force
    {
        return exit::report(&CtError::Usage(format!(
            "Refusing to overwrite existing file {}. Pass --force to replace it.",
            path.display()
        )));
    }
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let tasks = match selector {
        Some(sel) => {
            let id = match client.resolve_automation_id(sel).await {
                Ok(id) => id,
                Err(err) => return exit::report(&err),
            };
            match client.get_automation(id).await {
                Ok(task) => vec![task],
                Err(err) => return exit::report(&err),
            }
        }
        None => match client.list_all_automations().await {
            Ok(all) => all,
            Err(err) => return exit::report(&err),
        },
    };
    let manifest = AutomationManifest::from_tasks(&tasks);

    if let Some(dir) = dir_path {
        if let Err(err) = std::fs::create_dir_all(dir) {
            return exit::report(&CtError::Store(format!(
                "Could not create {}: {err}",
                dir.display()
            )));
        }
        let mut used_names: HashSet<String> = HashSet::from(["readme.md".to_string()]);
        let mut targets = Vec::with_capacity(manifest.automations.len());
        for item in &manifest.automations {
            let base = export_file_stem(&item.title);
            let mut candidate = format!("{base}.md");
            let mut n = 2usize;
            while !used_names.insert(candidate.clone()) {
                candidate = format!("{base}-{n}.md");
                n += 1;
            }
            let file_path = dir.join(&candidate);
            if file_path.exists() && !force {
                return exit::report(&CtError::Usage(format!(
                    "Refusing to overwrite existing file {}. Pass --force to replace files in {}.",
                    file_path.display(),
                    dir.display()
                )));
            }
            targets.push((file_path, item));
        }
        let mut prepared = Vec::with_capacity(targets.len());
        for (file_path, item) in &targets {
            let md = match item.to_markdown() {
                Ok(md) => md,
                Err(err) => return exit::report(&err),
            };
            if let Err(err) = AutomationSpecItem::parse_markdown(&md) {
                return exit::report(&CtError::Store(format!(
                    "Cannot export \"{}\" to {}: {err}",
                    item.title,
                    file_path.display()
                )));
            }
            prepared.push((file_path, md));
        }
        for (file_path, md) in &prepared {
            if let Err(err) = write_markdown_atomically(file_path, md) {
                return exit::report(&err);
            }
        }
        println!(
            "Exported {} automation(s) as Markdown to {}.",
            targets.len(),
            dir.display()
        );
        return ExitCode::Ok;
    }

    if let Some(path) = output_path {
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if is_md {
            let [single] = manifest.automations.as_slice() else {
                return exit::report(&CtError::Usage(
                    "Exporting multiple automations to Markdown requires `--dir <FOLDER>` (one `.md` file per automation).".into(),
                ));
            };
            let md = match single.to_markdown() {
                Ok(md) => md,
                Err(err) => return exit::report(&err),
            };
            if let Err(err) = write_markdown_atomically(path, &md) {
                return exit::report(&err);
            }
            println!("Exported \"{}\" to {}.", single.title, path.display());
            return ExitCode::Ok;
        }
        let yaml = match manifest.to_yaml() {
            Ok(yaml) => yaml,
            Err(err) => return exit::report(&err),
        };
        if let Err(err) = write_text_atomically(path, &yaml) {
            return exit::report(&err);
        }
        println!(
            "Exported {} automation(s) to {}.",
            manifest.automations.len(),
            path.display()
        );
        return ExitCode::Ok;
    }

    let yaml = match manifest.to_yaml() {
        Ok(yaml) => yaml,
        Err(err) => return exit::report(&err),
    };
    exit::finish_output(output::print_document(&yaml))
}

pub async fn run_test_file(
    base_url: &str,
    workspace: Option<&str>,
    path: &Path,
    agent: Option<&str>,
    stream: bool,
    timeout_secs: u64,
    json: bool,
) -> ExitCode {
    let manifest = match load_manifest_from_path(path) {
        Ok(manifest) => manifest,
        Err(err) => return exit::report(&err),
    };
    let issues = cloudthinker_client::validate_manifest(&manifest);
    if !issues.is_empty() {
        let failed = AutomationImportPlan {
            entries: Vec::new(),
            counts: Default::default(),
            issues,
        };
        if json {
            let _ = output::emit_json(&failed);
        } else {
            print_validation_issues(&failed);
        }
        return exit::report(&CtError::Usage(
            "Automation file validation failed. Fix the reported issues before testing.".into(),
        ));
    }
    let [spec] = manifest.automations.as_slice() else {
        return exit::report(&CtError::Usage(format!(
            "`automation test` runs one automation file at a time; {} contains {} automations.",
            path.display(),
            manifest.automations.len()
        )));
    };
    if !json {
        output::progress(&format!(
            "Testing local automation \"{}\" (one-off dry run, live schedule untouched)…",
            spec.title
        ));
    }
    crate::commands::chat::run_prompt(crate::commands::chat::PromptOptions {
        base_url,
        workspace,
        prompt: &spec.prompt,
        continue_id: None,
        when_busy: cloudthinker_client::WhenBusy::Steer,
        selected_agent_reference: agent,
        no_wait: false,
        stream,
        json,
        timeout_secs,
    })
    .await
}

pub async fn run_import(
    base_url: &str,
    workspace: Option<&str>,
    path: &Path,
    apply: bool,
    prune: bool,
    yes: bool,
    json: bool,
) -> ExitCode {
    let manifest = match load_manifest_from_path(path) {
        Ok(manifest) => manifest,
        Err(err) => return exit::report(&err),
    };
    let offline_issues = cloudthinker_client::validate_manifest(&manifest);
    if !offline_issues.is_empty() {
        let failed_plan = AutomationImportPlan {
            entries: Vec::new(),
            counts: Default::default(),
            issues: offline_issues,
        };
        if json {
            let _ = output::emit_json(&failed_plan);
        } else {
            print_validation_issues(&failed_plan);
        }
        return exit::report(&CtError::Usage(
            "Automation manifest validation failed. Fix the reported issues and preview again."
                .into(),
        ));
    }

    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let existing = match client.list_all_automations().await {
        Ok(all) => all,
        Err(err) => return exit::report(&err),
    };
    let plan = plan_automation_import(&manifest, &existing, prune);
    if !plan.issues.is_empty() {
        if json {
            let _ = output::emit_json(&plan);
        } else {
            print_validation_issues(&plan);
        }
        return exit::report(&CtError::Usage(
            "Automation import validation failed. Resolve the reported issues and preview again."
                .into(),
        ));
    }

    if !apply {
        let rendered = if json {
            output::emit_json(&plan)
        } else {
            print_import_preview(&plan)
        };
        return exit::finish_output(rendered);
    }

    if plan.counts.delete > 0 && !yes {
        if !confirm::interactive() {
            output::eprintln_error(
                "Applying with --prune deletes automations and requires confirmation; pass `--yes` in non-interactive shells.",
            );
            return ExitCode::Usage;
        }
        let prompt = format!(
            "Apply manifest and DELETE {} workspace automation(s) not in {}? [y/N] ",
            plan.counts.delete,
            path.display()
        );
        let mut stdin = std::io::stdin().lock();
        if !confirm::ask(&prompt, "import was cancelled", &mut stdin) {
            output::progress("Cancelled.");
            return ExitCode::Ok;
        }
    }

    let mut created = 0usize;
    let mut updated = 0usize;
    let mut unchanged = 0usize;
    let mut deleted = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();

    for entry in &plan.entries {
        match entry {
            AutomationPlanEntry::Create {
                title,
                enabled,
                spec,
                ..
            } => {
                let req = spec.to_create_request();
                match client.create_automation(&req, *enabled).await {
                    Ok(_) => created += 1,
                    Err(err) => {
                        failed += 1;
                        errors.push(format!("create `{title}`: {err}"));
                    }
                }
            }
            AutomationPlanEntry::Update {
                id,
                title,
                enable_change,
                update,
                ..
            } => {
                let mut ok = true;
                if let Some(put_req) = update
                    && let Err(err) = client.update_automation(*id, put_req).await
                {
                    failed += 1;
                    ok = false;
                    errors.push(format!("update `{title}` ({id}): {err}"));
                }
                if ok
                    && let Some(desired_enable) = enable_change
                    && let Err(err) = client.set_automation_enabled(*id, *desired_enable).await
                {
                    failed += 1;
                    ok = false;
                    errors.push(format!("toggle `{title}` ({id}): {err}"));
                }
                if ok {
                    updated += 1;
                }
            }
            AutomationPlanEntry::Unchanged { .. } => {
                unchanged += 1;
            }
            AutomationPlanEntry::Delete { id, title } => {
                match client.delete_automation(*id, Some(title.clone())).await {
                    Ok(_) => deleted += 1,
                    Err(err) => {
                        failed += 1;
                        errors.push(format!("delete `{title}` ({id}): {err}"));
                    }
                }
            }
        }
    }

    let report = AutomationImportApplyReport {
        applied: failed == 0,
        created,
        updated,
        unchanged,
        deleted,
        failed,
        entries: plan.entries,
        errors,
    };
    let rendered = if json {
        output::emit_json(&report)
    } else {
        println!(
            "Applied automations: {} created, {} updated, {} unchanged, {} deleted{}.",
            report.created,
            report.updated,
            report.unchanged,
            report.deleted,
            if report.failed > 0 {
                format!(", {} failed", report.failed)
            } else {
                String::new()
            }
        );
        for err in &report.errors {
            output::eprintln_error(err);
        }
        Ok(())
    };
    let code = exit::finish_output(rendered);
    if code != ExitCode::Ok {
        return code;
    }
    if report.failed > 0 {
        ExitCode::JobFailed
    } else {
        ExitCode::Ok
    }
}

pub fn run_schema() -> ExitCode {
    let schema = automation_manifest_json_schema();
    exit::finish_output(output::emit_json(&schema))
}

pub fn read_prompt_file(path: &Path) -> Result<String, CtError> {
    read_utf8_file(path, AUTOMATION_MANIFEST_MAX_BYTES, "Prompt file")
}

fn read_utf8_file(path: &Path, max_bytes: usize, label: &str) -> Result<String, CtError> {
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
            "{label} must be a regular UTF-8 file: {path_label}"
        )));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(CtError::Usage(format!(
            "{label} exceeds {max_bytes} bytes: {path_label}"
        )));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(failure)?;
    if bytes.len() > max_bytes {
        return Err(CtError::Usage(format!(
            "{label} exceeds {max_bytes} bytes: {path_label}"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| CtError::Usage(format!("{label} must be valid UTF-8: {path_label}")))
}

fn write_text_atomically(path: &Path, content: &str) -> Result<(), CtError> {
    write_validated_atomically(path, content, "automations.yaml", |written| {
        AutomationManifest::parse_yaml(written).map(|_| ())
    })
}

fn export_file_stem(title: &str) -> String {
    let slug = slugify_automation_title(title);
    let reserved = matches!(slug.as_str(), "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|prefix| {
            slug.strip_prefix(prefix)
                .is_some_and(|digit| matches!(digit.as_bytes(), [b'1'..=b'9']))
        });
    if reserved {
        format!("automation-{slug}")
    } else {
        slug
    }
}

fn write_markdown_atomically(path: &Path, content: &str) -> Result<(), CtError> {
    write_validated_atomically(path, content, "automation.md", |written| {
        AutomationSpecItem::parse_markdown(written).map(|_| ())
    })
}

fn write_validated_atomically<F>(
    path: &Path,
    content: &str,
    fallback_name: &str,
    validator: F,
) -> Result<(), CtError>
where
    F: FnOnce(&str) -> Result<(), CtError>,
{
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|err| {
            CtError::Store(format!("Could not create {}: {err}", parent.display()))
        })?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback_name);
    let mut tmp = None;
    for _ in 0..8 {
        let candidate = parent.join(format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(err) = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(CtError::Store(format!(
                        "Could not write temporary file {}: {err}",
                        candidate.display()
                    )));
                }
                tmp = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(CtError::Store(format!(
                    "Could not create temporary file {}: {err}",
                    candidate.display()
                )));
            }
        }
    }
    let Some(tmp) = tmp else {
        return Err(CtError::Store(format!(
            "Could not allocate temporary file for {}",
            path.display()
        )));
    };
    let written = std::fs::read_to_string(&tmp).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        CtError::Store(format!("Could not verify {}: {err}", tmp.display()))
    })?;
    if let Err(err) = validator(&written) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CtError::Store(format!(
            "Exported file failed self-check: {err}"
        )));
    }
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        CtError::Store(format!("Could not save {}: {err}", path.display()))
    })
}

fn print_validation_issues(plan: &AutomationImportPlan) {
    for issue in &plan.issues {
        let target = match (&issue.index, &issue.title) {
            (Some(idx), Some(title)) => format!("automations[{idx}] \"{title}\" ({})", issue.field),
            (Some(idx), None) => format!("automations[{idx}] ({})", issue.field),
            (None, _) => issue.field.clone(),
        };
        output::eprintln_error(&format!("{target}: {}", issue.message));
    }
}

fn print_import_preview(plan: &AutomationImportPlan) -> Result<(), String> {
    for entry in &plan.entries {
        match entry {
            AutomationPlanEntry::Create {
                title,
                enabled,
                schedule,
                ..
            } => {
                let state = if *enabled { "enabled" } else { "paused" };
                let sched = schedule.as_deref().unwrap_or("manual");
                println!("  + create    \"{title}\" [{state}, {sched}]");
            }
            AutomationPlanEntry::Update { title, changes, .. } => {
                let fields: Vec<String> = changes
                    .iter()
                    .map(|c| format!("{}: {} -> {}", c.field, c.from, c.to))
                    .collect();
                println!("  ~ update    \"{title}\" ({})", fields.join("; "));
            }
            AutomationPlanEntry::Unchanged { title, .. } => {
                println!("  = unchanged \"{title}\"");
            }
            AutomationPlanEntry::Delete { title, id } => {
                println!("  - delete    \"{title}\" ({id})");
            }
        }
    }
    println!(
        "\nPreview: {} to create, {} to update, {} unchanged, {} to delete.",
        plan.counts.create, plan.counts.update, plan.counts.unchanged, plan.counts.delete
    );
    if plan.has_changes() {
        println!("No changes written. Re-run with `--apply` to apply these changes.");
    } else {
        println!("Workspace already matches the manifest.");
    }
    Ok(())
}

fn extract_final_answer(trace: &ConversationTrace) -> Option<String> {
    trace
        .messages
        .iter()
        .rev()
        .find(|m| m.role.eq_ignore_ascii_case("assistant") && !m.text.trim().is_empty())
        .map(|m| m.text.trim().to_string())
}

fn print_run_summary(
    run: &AutomationRunHistory,
    triggered: bool,
    answer: Option<&str>,
) -> Result<(), String> {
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
    if let Some(text) = answer {
        println!("\nAnswer:\n{text}");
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
