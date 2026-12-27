use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::time::{Duration, Instant};

use cloudthinker_client::{
    ChatStreamEvent, Continuation, ConversationSearchQuery, ConversationSearchStatus, CtClient,
    CtError, CtResult, RunApprovalDecision, RunPendingApproval, RunStatus, RunView, StreamOutcome,
    SubmittedRun, WhenBusy,
};
use uuid::Uuid;

use crate::engine::confirm;
use crate::engine::exit::{self, ExitCode};
use crate::engine::output::{self, ChatEnvelope, ChatSubmittedEnvelope};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::build_client;

const WRONG_WORKSPACE_HINT: &str = "It may belong to another workspace. Check the active one with `cloudthinker whoami`, then switch with `cloudthinker workspace use <workspace>`.";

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
    pub when_busy: WhenBusy,
    pub selected_agent_reference: Option<&'a str>,
    pub no_wait: bool,
    pub stream: bool,
    pub json: bool,
    pub timeout_secs: u64,
}

pub async fn run_prompt(options: PromptOptions<'_>) -> ExitCode {
    if let Err(error) = CtClient::validate_prompt(options.prompt) {
        return exit::report(&error);
    }
    let client = match build_client(options.base_url, options.workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };

    let continuation = match options.continue_id {
        Some(id) => match client.resolve_conversation_id(id).await {
            Ok(conversation_id) => Some(Continuation {
                conversation_id,
                when_busy: options.when_busy,
            }),
            Err(err) => return exit::report(&err),
        },
        None => None,
    };
    let submitted = match client
        .submit_run(
            options.prompt,
            continuation,
            options.selected_agent_reference,
        )
        .await
    {
        Ok(submitted) => submitted,
        Err(CtError::Api { status: 404, .. }) if options.continue_id.is_some() => {
            output::eprintln_error("conversation or run not found");
            output::progress(WRONG_WORKSPACE_HINT);
            return ExitCode::JobFailed;
        }
        Err(err) if err.has_code("conversation_busy") => {
            if let CtError::Api {
                detail: Some(reason),
                ..
            } = &err
            {
                output::eprintln_error(reason);
            }
            return ExitCode::JobFailed;
        }
        Err(err) => return exit::report(&err),
    };
    let Some(run_id) = submitted.run_id else {
        output::progress(&format!(
            "Your message was added to the reply already running in this conversation. The CLI has no run to follow for it. Read the answer at {}",
            submitted.web_url
        ));
        if options.json {
            let printed = emit_submitted(&submitted, true);
            if printed != ExitCode::Ok {
                return printed;
            }
        }
        return ExitCode::DeliveredElsewhere;
    };
    if options.no_wait {
        return emit_submitted(&submitted, options.json);
    }

    let conversation_id = submitted.conversation_id;
    let interrupted = listen_for_interrupt();
    if !options.json {
        output::progress(&if submitted.delivered.is_some() {
            format!(
                "Delivered to run {run_id}, which is already working in this conversation. It reads your message at its next step."
            )
        } else {
            format!(
                "Submitted run {run_id} to your CloudThinker workspace (cloud). It runs there and cannot see your local files."
            )
        });
    }

    if options.stream {
        if submitted.delivered.is_some() {
            output::progress(
                "The stream starts with what this reply already wrote before your message.",
            );
        }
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
            timeout_secs: options.timeout_secs,
            resume: &format!("cloudthinker chat status {run_id}"),
            decide_here: !options.json && confirm::interactive(),
            finish: FinishOptions::plain(options.json),
        },
        interrupted,
    )
    .await
}

fn emit_submitted(submitted: &SubmittedRun, json: bool) -> ExitCode {
    exit::finish_output(if json {
        output::emit_json(&ChatSubmittedEnvelope::from(submitted))
    } else {
        output::print_submitted(submitted)
    })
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
    let mut stream_errors: Vec<String> = Vec::new();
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
                            stream_errors.push(output::terminal_text(&message));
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

    let finish = FinishOptions {
        json,
        suppress_answer_stdout: streamed_any_text,
        compact_ndjson: json,
        reported_errors: &stream_errors,
    };
    match outcome {
        Some(Ok(Ok(StreamOutcome::Completed | StreamOutcome::Failed))) => {
            if streamed_any_text && !json {
                let _ = output::print_text("\n");
            }
            match client.get_run(run_id).await {
                Ok(view) if view.status.is_terminal() => finish_run(&view, finish),
                Ok(_) => {
                    let remaining = timeout_secs
                        .saturating_sub(started.elapsed().as_secs())
                        .max(1);
                    wait_for_run(
                        client,
                        WaitOptions {
                            run_id,
                            timeout_secs: remaining,
                            resume: &format!("cloudthinker chat status {run_id}"),
                            decide_here: !json && confirm::interactive(),
                            finish,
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
                    timeout_secs: remaining,
                    resume: &format!("cloudthinker chat status {run_id}"),
                    decide_here: !json && confirm::interactive(),
                    finish,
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
    timeout_secs: u64,
    resume: &'a str,
    decide_here: bool,
    finish: FinishOptions<'a>,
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
            watch_run(
                client,
                options.run_id,
                options.finish.json,
                options.decide_here,
                timeout,
            ),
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
        Ok(Ok(view)) => finish_run(&view, options.finish),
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
                    Err(
                        CtError::Api {
                            status: 403 | 404, ..
                        }
                        | CtError::WorkspaceAccess(_),
                    ) => {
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
        let Some((tool_call_id, (decision, message))) = ask_run_decision(pending).await else {
            return Ok(view);
        };
        let accepted = match client
            .decide_run_approval(run_id, &tool_call_id, decision, message.as_deref())
            .await
        {
            Ok(()) => true,
            Err(CtError::Api {
                status: 409,
                detail,
            }) => {
                if let Some(line) = detail.filter(|_| message.is_some()) {
                    output::progress(&line);
                }
                false
            }
            Err(CtError::Api {
                status: 422,
                detail: Some(line),
            }) => {
                output::progress(&line);
                continue;
            }
            Err(CtError::WorkspaceAccess(line)) => {
                output::progress(&line);
                return Ok(view);
            }
            Err(CtError::Api {
                status: 403,
                detail,
            }) => {
                if let Some(line) = detail {
                    output::progress(&line);
                }
                output::progress("Ask someone with approval access to open the run.");
                return Ok(view);
            }
            Err(CtError::Api {
                status: 400..=499,
                detail: Some(line),
            }) => {
                output::progress(&line);
                output::progress("Check the request in your browser.");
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

async fn ask_run_decision(pending: RunPendingApproval) -> Option<(String, output::RunAnswer)> {
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let choice = output::prompt_run_approval(&pending);
            if let Ok(Some(answer)) = choice {
                let _ = send.send((pending.tool_call_id, answer));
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
                timeout_secs,
                resume: &format!("cloudthinker chat status {run_id} --wait"),
                decide_here: false,
                finish: FinishOptions::plain(json),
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
            ExitCode::Ok
        }
        Err(CtError::Api { status: 404, .. }) => {
            output::eprintln_error(&format!("run not found: {run_id}"));
            output::progress(WRONG_WORKSPACE_HINT);
            ExitCode::JobFailed
        }
        Err(err) => exit::report(&err),
    }
}

pub async fn run_decline(
    base_url: &str,
    workspace: Option<&str>,
    run_id: Uuid,
    reason: Option<&str>,
    json: bool,
) -> ExitCode {
    let message = reason.map(str::trim);
    if message == Some("") {
        return exit::report(&CtError::Usage("--reason needs some text.".into()));
    }
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let approval = match client.get_run_approval(run_id).await {
        Ok(approval) => approval,
        Err(CtError::Api { status: 404, .. }) => {
            output::eprintln_error(&format!("run not found: {run_id}"));
            output::progress(WRONG_WORKSPACE_HINT);
            return ExitCode::JobFailed;
        }
        Err(err) => return exit::report(&err),
    };
    let Some(pending) = approval.pending else {
        output::eprintln_error(&format!("run {run_id} is not waiting on an approval"));
        return ExitCode::JobFailed;
    };
    if !pending.decidable {
        output::eprintln_error(&format!(
            "run {run_id} can only be decided in the browser. `cloudthinker chat status {run_id}` prints its link"
        ));
        return ExitCode::ApprovalRequired;
    }
    if let Err(err) = client
        .decide_run_approval(
            run_id,
            &pending.tool_call_id,
            RunApprovalDecision::Decline,
            message,
        )
        .await
    {
        return exit::report(&err);
    }
    if json {
        return exit::finish_output(output::emit_json(&serde_json::json!({
            "run_id": run_id,
            "decision": "decline",
            "tool_name": pending.tool_name,
        })));
    }
    println!("Declined. Run {run_id} continues.");
    output::progress(&format!(
        "Follow it with `cloudthinker chat status {run_id} --wait`."
    ));
    ExitCode::Ok
}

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

#[derive(Clone, Copy)]
struct FinishOptions<'a> {
    json: bool,
    suppress_answer_stdout: bool,
    compact_ndjson: bool,
    reported_errors: &'a [String],
}

impl FinishOptions<'_> {
    fn plain(json: bool) -> Self {
        Self {
            json,
            suppress_answer_stdout: false,
            compact_ndjson: false,
            reported_errors: &[],
        }
    }

    fn already_reported(&self, reason: &str) -> bool {
        !self.reported_errors.is_empty()
            && (reason == "the run failed"
                || self.reported_errors.iter().any(|error| error == reason))
    }
}

fn finish_run(view: &RunView, options: FinishOptions<'_>) -> ExitCode {
    let FinishOptions {
        json,
        suppress_answer_stdout,
        compact_ndjson,
        ..
    } = options;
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
                let reason = output::run_failure_message(view);
                if !options.already_reported(&reason) {
                    output::eprintln_error(&reason);
                }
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
        RunStatus::Pending | RunStatus::Running => ExitCode::JobFailed,
    }
}
