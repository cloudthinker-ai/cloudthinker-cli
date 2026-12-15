//! Headless chat submit, continuation, status, and run-list commands.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use cloudthinker_client::{
    ConversationSearchQuery, ConversationSearchStatus, CtClient, CtError, CtResult,
    RunApprovalDecision, RunPendingApproval, RunStatus, RunView,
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
    let interrupted = listen_for_interrupt();
    if !options.json {
        output::progress(&format!(
            "Submitted run {run_id} to your CloudThinker workspace (cloud). It runs there and cannot see your local files."
        ));
    }

    wait_for_run(
        &client,
        run_id,
        options.json,
        options.timeout_secs,
        &format!("cloudthinker chat status {run_id}"),
        interrupted,
        !options.json && confirm::interactive(),
    )
    .await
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

async fn wait_for_run(
    client: &CtClient,
    run_id: Uuid,
    json: bool,
    timeout_secs: u64,
    resume: &str,
    interrupted: Interrupted,
    decide_here: bool,
) -> ExitCode {
    let timeout = Duration::from_secs(timeout_secs);
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(timeout, watch_run(client, run_id, json, decide_here, timeout)) => outcome,
        () = interrupted => {
            output::progress(&format!(
                "Stopped waiting. The run continues server-side — resume with: cloudthinker chat status {run_id} --wait"
            ));
            return ExitCode::Interrupted;
        }
    };

    match outcome {
        Ok(Ok(view)) => finish(&view, json),
        Ok(Err(CtError::Timeout(_))) | Err(_) => {
            output::progress(&format!(
                "Timed out. The run continues server-side — resume with: {resume}"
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
        None => format!(
            "CloudThinker is working ({secs}s). Ctrl-C stops waiting; the run continues"
        ),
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
            run_id,
            json,
            timeout_secs,
            &format!("cloudthinker chat status {run_id} --wait"),
            listen_for_interrupt(),
            false,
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
fn finish(view: &RunView, json: bool) -> ExitCode {
    if json && let Err(err) = output::emit_json(&ChatEnvelope::from_view(view)) {
        output::eprintln_error(&err);
        return ExitCode::JobFailed;
    }

    output::continuation_hint(view.conversation_id, view.web_url.as_deref());

    match view.status {
        RunStatus::Succeeded => {
            if !json {
                // CA-CLI-10: the answer is the ONLY thing on stdout.
                if let Err(err) = output::print_answer(view.answer.as_deref().unwrap_or_default()) {
                    output::eprintln_error(&err);
                    return ExitCode::JobFailed;
                }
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
