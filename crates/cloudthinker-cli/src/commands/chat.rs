//! Headless chat submit, continuation, status, and run-list commands.

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::time::{Duration, Instant};

use cloudthinker_client::{
    ChatStreamEvent, ConversationSearchQuery, ConversationSearchStatus, CtClient, CtError,
    CtResult, RunApprovalDecision, RunPendingApproval, RunStatus, RunView, StreamOutcome,
};
use uuid::Uuid;

use crate::engine::confirm;
use crate::engine::exit::{self, ExitCode};
use crate::engine::output::{self, ChatEnvelope, ChatSubmittedEnvelope};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::build_client;

pub async fn run_trace(
    base_url: &str,
    workspace: Option<&str>,
    conversation_id: Uuid,
    limit: u64,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    match client.conversation_trace(conversation_id, limit).await {
        Ok(trace) => exit::finish_output(output::emit_trace(&trace, json)),
        Err(error) => exit::report(&error),
    }
}

pub async fn run_search(
    base_url: &str,
    workspace: Option<&str>,
    query: &ConversationSearchQuery<'_>,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    match client.search_conversations(query).await {
        Ok(search) => {
            let rendered = exit::finish_output(output::emit_conversation_search(&search, json));
            if rendered == ExitCode::Ok
                && search.coverage.status == ConversationSearchStatus::Partial
                && search.hits.is_empty()
            {
                ExitCode::JobFailed
            } else {
                rendered
            }
        }
        Err(error) => exit::report(&error),
    }
}

pub struct PromptOptions<'a> {
    pub base_url: &'a str,
    pub workspace: Option<&'a str>,
    pub prompt: &'a str,
    pub continue_id: Option<Uuid>,
    pub selected_agent_reference: Option<&'a str>,
    pub no_wait: bool,
    pub stream: bool,
    pub json: bool,
    pub timeout_secs: u64,
}

/// Submit a prompt, watch to a terminal state, print the result.
pub async fn run_prompt(options: PromptOptions<'_>) -> ExitCode {
    if let Err(error) = CtClient::validate_prompt(options.prompt) {
        return exit::report(&error);
    }
    let client = match build_client(options.base_url, options.workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };

    let conversation_id = match options.continue_id {
        Some(id) => match client.resolve_conversation_id(id).await {
            Ok(conversation_id) => Some(conversation_id),
            Err(err) => return exit::report(&err),
        },
        None => None,
    };
    let submitted = match client
        .submit_run(
            options.prompt,
            conversation_id,
            options.selected_agent_reference,
        )
        .await
    {
        Ok(submitted) => submitted,
        Err(CtError::Api { status: 404, .. }) if options.continue_id.is_some() => {
            output::eprintln_error("conversation or run not found");
            return ExitCode::JobFailed;
        }
        Err(err) => return exit::report(&err),
    };
    if options.no_wait {
        let result = if options.json {
            output::emit_json(&ChatSubmittedEnvelope::from(&submitted))
        } else {
            output::print_submitted(&submitted)
        };
        return match result {
            Ok(()) => ExitCode::Ok,
            Err(err) => {
                output::eprintln_error(&err);
                ExitCode::JobFailed
            }
        };
    }

    let run_id = submitted.run_id;
    let conversation_id = submitted.conversation_id;
    let interrupted = listen_for_interrupt();
    if !options.json {
        output::progress(&format!(
            "Submitted run {run_id} to your CloudThinker workspace (cloud). It runs there and cannot see your local files."
        ));
    }

    if options.stream {
        return stream_and_finish(
            &client,
            run_id,
            conversation_id,
            options.json,
            options.timeout_secs,
            interrupted,
        )
        .await;
    }

    wait_for_run(
        &client,
        WaitOptions {
            run_id,
            json: options.json,
            timeout_secs: options.timeout_secs,
            resume: &format!("cloudthinker chat status {run_id}"),
            decide_here: !options.json && confirm::interactive(),
            suppress_answer_stdout: false,
        },
        interrupted,
    )
    .await
}

async fn stream_and_finish(
    client: &CtClient,
    run_id: Uuid,
    conversation_id: Uuid,
    json: bool,
    timeout_secs: u64,
    interrupted: Interrupted,
) -> ExitCode {
    let started = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut streamed_any_text = false;
    let mut interrupted_signal = false;

    let stream_fut = async {
        let mut last_event_id: Option<String> = None;
        let mut not_active_attempts = 0u8;
        let mut reconnect_attempts = 0u8;
        loop {
            let outcome = client
                .stream_conversation_events(conversation_id, last_event_id.as_deref(), |event| {
                    if json {
                        if let Ok(line) = serde_json::to_string(&event) {
                            let _ = output::print_text(&format!("{line}\n"));
                        }
                        return;
                    }
                    match event {
                        ChatStreamEvent::Text { content } => {
                            streamed_any_text = true;
                            let safe = output::terminal_lines(&content);
                            let _ = std::io::stdout().write_all(safe.as_bytes());
                            let _ = std::io::stdout().flush();
                        }
                        ChatStreamEvent::ToolStart { name } => {
                            if streamed_any_text {
                                let _ = std::io::stdout().write_all(b"\n");
                                let _ = std::io::stdout().flush();
                            }
                            output::progress(&format!("Running {name}…"));
                        }
                        ChatStreamEvent::Error { message } => {
                            output::eprintln_error(&message);
                        }
                        ChatStreamEvent::Interrupt | ChatStreamEvent::Complete => {}
                    }
                })
                .await;
            match outcome {
                Ok((StreamOutcome::NotActive, cursor)) if not_active_attempts < 4 => {
                    not_active_attempts += 1;
                    last_event_id = cursor;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                Ok((StreamOutcome::Disconnected, Some(cursor))) if reconnect_attempts < 2 => {
                    reconnect_attempts += 1;
                    last_event_id = Some(cursor);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                Ok((state, _)) => return Ok(state),
                Err(err) => return Err(err),
            }
        }
    };

    let outcome = tokio::select! {
        res = tokio::time::timeout(timeout, stream_fut) => Some(res),
        () = interrupted => {
            interrupted_signal = true;
            None
        }
    };

    if interrupted_signal {
        if streamed_any_text && !json {
            let _ = output::print_text("\n");
        }
        output::progress(&format!(
            "Stopped waiting. The run continues server-side — resume with: cloudthinker chat status {run_id} --wait"
        ));
        return ExitCode::Interrupted;
    }

    match outcome {
        Some(Ok(Ok(StreamOutcome::Completed))) => {
            if streamed_any_text && !json {
                let _ = output::print_text("\n");
            }
            match client.get_run(run_id).await {
                Ok(view) if view.status.is_terminal() => {
                    finish_with_mode(&view, json, streamed_any_text, json)
                }
                Ok(_) => {
                    let remaining = timeout_secs
                        .saturating_sub(started.elapsed().as_secs())
                        .max(1);
                    wait_for_run(
                        client,
                        WaitOptions {
                            run_id,
                            json,
                            timeout_secs: remaining,
                            resume: &format!("cloudthinker chat status {run_id}"),
                            decide_here: !json && confirm::interactive(),
                            suppress_answer_stdout: streamed_any_text,
                        },
                        listen_for_interrupt(),
                    )
                    .await
                }
                Err(err) => exit::report(&err),
            }
        }
        Some(Err(_)) => {
            if streamed_any_text && !json {
                let _ = output::print_text("\n");
            }
            output::progress(&format!(
                "Timed out. The run continues server-side — resume with: cloudthinker chat status {run_id}"
            ));
            ExitCode::Timeout
        }
        Some(Ok(Ok(
            StreamOutcome::Interrupted | StreamOutcome::NotActive | StreamOutcome::Disconnected,
        )))
        | Some(Ok(Err(_)))
        | None => {
            if streamed_any_text && !json {
                let _ = output::print_text("\n");
            }
            let remaining = timeout_secs
                .saturating_sub(started.elapsed().as_secs())
                .max(1);
            wait_for_run(
                client,
                WaitOptions {
                    run_id,
                    json,
                    timeout_secs: remaining,
                    resume: &format!("cloudthinker chat status {run_id}"),
                    decide_here: !json && confirm::interactive(),
                    suppress_answer_stdout: streamed_any_text,
                },
                listen_for_interrupt(),
            )
            .await
        }
    }
}

pub(crate) type Interrupted = Pin<Box<dyn Future<Output = ()> + Send>>;

#[cfg(unix)]
pub(crate) fn listen_for_interrupt() -> Interrupted {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::interrupt()) {
        Ok(mut interrupt) => Box::pin(async move {
            interrupt.recv().await;
        }),
        Err(error) => {
            output::warn(&format!(
                "could not listen for Ctrl-C before the wait: {error}"
            ));
            Box::pin(async {
                let _ = tokio::signal::ctrl_c().await;
            })
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn listen_for_interrupt() -> Interrupted {
    Box::pin(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

struct WaitOptions<'a> {
    run_id: Uuid,
    json: bool,
    timeout_secs: u64,
    resume: &'a str,
    decide_here: bool,
    suppress_answer_stdout: bool,
}

async fn wait_for_run(
    client: &CtClient,
    options: WaitOptions<'_>,
    interrupted: Interrupted,
) -> ExitCode {
    let timeout = Duration::from_secs(options.timeout_secs);
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(
            timeout,
            watch_run(client, options.run_id, options.json, options.decide_here, timeout),
        ) => outcome,
        () = interrupted => {
            output::progress(&format!(
                "Stopped waiting. The run continues server-side — resume with: cloudthinker chat status {} --wait",
                options.run_id
            ));
            return ExitCode::Interrupted;
        }
    };

    match outcome {
        Ok(Ok(view)) => finish_with_options(&view, options.json, options.suppress_answer_stdout),
        Ok(Err(CtError::Timeout(_))) | Err(_) => {
            output::progress(&format!(
                "Timed out. The run continues server-side — resume with: {}",
                options.resume
            ));
            ExitCode::Timeout
        }
        Ok(Err(err)) => exit::report(&err),
    }
}

struct ApprovalAttempt {
    tool_call_id: String,
    accepted: bool,
}

async fn watch_run(
    client: &CtClient,
    run_id: Uuid,
    json: bool,
    decide_here: bool,
    timeout: Duration,
) -> CtResult<RunView> {
    let started = Instant::now();
    let mut previous: Option<ApprovalAttempt> = None;
    loop {
        let live = (!json).then(|| output::live_status(&waiting_line(None, started.elapsed())));
        let cfg = WatchConfig::for_run(timeout.saturating_sub(started.elapsed()));
        let (view, pending) = watch(
            async || {
                let view = client.get_run(run_id).await?;
                if let Some(live) = &live {
                    live.set_message(waiting_line(Some(view.status), started.elapsed()));
                }
                if !view.status.is_terminal() {
                    return Ok(Poll::Pending);
                }
                if view.status != RunStatus::RequiredApproval || !decide_here {
                    return Ok(Poll::Terminal((view, None)));
                }
                let approval = match client.get_run_approval(run_id).await {
                    Ok(approval) => approval,
                    Err(CtError::Api {
                        status: 403 | 404, ..
                    }) => {
                        return Ok(Poll::Terminal((view, None)));
                    }
                    Err(error) => return Err(error),
                };
                if approval.status != RunStatus::RequiredApproval {
                    return Ok(Poll::Pending);
                }
                if let Some(previous) = &previous
                    && approval
                        .pending
                        .as_ref()
                        .is_none_or(|pending| pending.tool_call_id == previous.tool_call_id)
                {
                    return if previous.accepted {
                        Ok(Poll::Pending)
                    } else {
                        Ok(Poll::Terminal((view, None)))
                    };
                }
                Ok(Poll::Terminal((
                    view,
                    approval.pending.filter(|pending| pending.decidable),
                )))
            },
            &cfg,
        )
        .await?;
        drop(live);

        let Some(pending) = pending else {
            return Ok(view);
        };
        let Some((tool_call_id, decision)) = ask_run_decision(pending).await else {
            return Ok(view);
        };
        let accepted = match client
            .decide_run_approval(run_id, &tool_call_id, decision)
            .await
        {
            Ok(()) => true,
            Err(CtError::Api { status: 409, .. }) => false,
            Err(CtError::Api { status: 403, .. }) => {
                output::progress("Ask someone with approval access to open the run.");
                return Ok(view);
            }
            Err(_) => {
                output::progress(
                    "Could not confirm your choice. Check the request in your browser.",
                );
                return Ok(view);
            }
        };
        previous = Some(ApprovalAttempt {
            tool_call_id,
            accepted,
        });
    }
}

async fn ask_run_decision(pending: RunPendingApproval) -> Option<(String, RunApprovalDecision)> {
    let (send, receive) = tokio::sync::oneshot::channel();
    // An input read can outlive the wait. Keep it off Tokio's blocking pool so
    // a timeout or Ctrl-C can exit without waiting for another line of input.
    std::thread::Builder::new()
        .spawn(move || {
            let choice = output::prompt_run_approval(&pending);
            if let Ok(Some(decision)) = choice {
                let _ = send.send((pending.tool_call_id, decision));
            }
        })
        .ok()?;
    receive.await.ok()
}

fn waiting_line(status: Option<RunStatus>, elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match status {
        Some(status) => format!(
            "CloudThinker is working — {} ({secs}s). Ctrl-C stops waiting; the run continues",
            output::status_label(status)
        ),
        None => {
            format!("CloudThinker is working ({secs}s). Ctrl-C stops waiting; the run continues")
        }
    }
}

/// Show a single run's current status.
pub async fn run_status(
    base_url: &str,
    workspace: Option<&str>,
    run_id: Uuid,
    json: bool,
    wait: bool,
    timeout_secs: u64,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };

    if wait {
        return wait_for_run(
            &client,
            WaitOptions {
                run_id,
                json,
                timeout_secs,
                resume: &format!("cloudthinker chat status {run_id} --wait"),
                decide_here: false,
                suppress_answer_stdout: false,
            },
            listen_for_interrupt(),
        )
        .await;
    }

    match client.get_run(run_id).await {
        Ok(view) => {
            let result = if json {
                output::emit_json(&ChatEnvelope::from_view(&view))
            } else {
                output::print_status_summary(&view)
            };
            if let Err(err) = result {
                output::eprintln_error(&err);
                return ExitCode::JobFailed;
            }
            if view.status.is_terminal() {
                output::continuation_hint(view.conversation_id, view.web_url.as_deref());
            }
            // `chat status` is a read: a successful fetch exits 0 regardless of
            // the run's own status (CA-CLI-16).
            ExitCode::Ok
        }
        Err(CtError::Api { status: 404, .. }) => {
            output::eprintln_error(&format!("run not found: {run_id}"));
            ExitCode::JobFailed
        }
        Err(err) => exit::report(&err),
    }
}

/// List recent headless runs, optionally within one conversation.
pub async fn run_list(
    base_url: &str,
    workspace: Option<&str>,
    conversation_id: Option<Uuid>,
    limit: u64,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let runs = match client.list_runs(limit, conversation_id).await {
        Ok(runs) => runs,
        Err(err) => return exit::report(&err),
    };
    let result = if json {
        output::emit_json(&runs)
    } else {
        output::print_run_list(&runs)
    };
    match result {
        Ok(()) => ExitCode::Ok,
        Err(err) => {
            output::eprintln_error(&err);
            ExitCode::JobFailed
        }
    }
}

/// Render a terminal run and pick its exit code.
fn finish_with_options(view: &RunView, json: bool, suppress_answer_stdout: bool) -> ExitCode {
    finish_with_mode(view, json, suppress_answer_stdout, false)
}

fn finish_with_mode(
    view: &RunView,
    json: bool,
    suppress_answer_stdout: bool,
    compact_ndjson: bool,
) -> ExitCode {
    if json {
        let emitted = if compact_ndjson {
            serde_json::to_string(&ChatEnvelope::from_view(view))
                .map_err(|e| format!("failed encoding JSON: {e}"))
                .and_then(|line| output::print_text(&format!("{line}\n")))
        } else {
            output::emit_json(&ChatEnvelope::from_view(view))
        };
        if let Err(err) = emitted {
            output::eprintln_error(&err);
            return ExitCode::JobFailed;
        }
    }

    output::continuation_hint(view.conversation_id, view.web_url.as_deref());

    match view.status {
        RunStatus::Succeeded => {
            if !json
                && !suppress_answer_stdout
                && let Err(err) = output::print_answer(view.answer.as_deref().unwrap_or_default())
            {
                output::eprintln_error(&err);
                return ExitCode::JobFailed;
            }
            ExitCode::Ok
        }
        RunStatus::Failed => {
            if !json {
                let kind = view.failure_kind.as_deref();
                let line = match kind.and_then(output::failure_reason) {
                    Some(reason) => reason.to_owned(),
                    None => {
                        let detail = view.message.as_deref().unwrap_or("the run failed");
                        let suffix = kind.map(|k| format!(" ({k})")).unwrap_or_default();
                        format!("{detail}{suffix}")
                    }
                };
                output::eprintln_error(&line);
            }
            ExitCode::JobFailed
        }
        RunStatus::RequiredApproval => {
            if !json {
                match &view.web_url {
                    Some(url) => {
                        output::progress(&format!("Open the run in your browser to decide: {url}"))
                    }
                    None => output::progress("Open the run in CloudThinker to decide."),
                }
            }
            ExitCode::ApprovalRequired
        }
        RunStatus::Cancelled => {
            if !json {
                output::eprintln_error(view.message.as_deref().unwrap_or("the run was cancelled"));
            }
            ExitCode::JobFailed
        }
        // Non-terminal states never reach `finish` (watch only yields terminal).
        RunStatus::Pending | RunStatus::Running => ExitCode::JobFailed,
    }
}
