use std::time::Duration;

use cloudthinker_client::doctor::{Area, Cause, Check, Fix, Report, Status};
use cloudthinker_client::{
    CtClient, CtError, LocalReviewContext, LocalReviewContextRequest, LocalReviewFindingIn,
    LocalReviewSeverity, LocalReviewUpload, LoupeReadiness, LoupeReadinessCheckName,
    LoupeReadinessState, LoupeSetupScope, ReviewSeverityCounts, ReviewStatus, ReviewView,
    parse_mr_url, valid_setup_web_url,
    worker_types::{ExecutorChoiceKind, ExecutorScope},
};
use serde::Serialize;

use crate::engine::exit::{self, ExitCode};
use crate::engine::local_review::{
    self, AgentAnswer, FindingSeverity, LocalFinding, LocalReviewResult, RepositoryIdentity,
    ReviewScope, ReviewSnapshot, ServerGuidance,
};
use crate::engine::output::{self, ReviewEnvelope};
use crate::engine::render::{self, OutputFormat, RenderConfig};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::build_client;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewOutputFormat {
    Text,
    Json,
}

pub fn resolve_output_format(
    config: RenderConfig,
    json: bool,
    command: &str,
) -> Result<ReviewOutputFormat, CtError> {
    if config.quiet && matches!(config.format, None | Some(OutputFormat::Json)) {
        return Err(CtError::Usage(format!(
            "{command} does not support --quiet. Remove --quiet. For JSON, use --format json instead of --quiet."
        )));
    }
    match config.format {
        Some(OutputFormat::Json) => Ok(ReviewOutputFormat::Json),
        Some(other) if config.quiet => Err(CtError::Usage(format!(
            "{command} does not support --format {} or --quiet. Remove both, or use only --format json.",
            other.as_str()
        ))),
        Some(other) => Err(CtError::Usage(format!(
            "{command} does not support --format {}. Omit --format for default output, or use --format json.",
            other.as_str()
        ))),
        None if json => Ok(ReviewOutputFormat::Json),
        None => Ok(ReviewOutputFormat::Text),
    }
}

pub async fn run_setup(base_url: &str, workspace: Option<&str>, worker: Option<&str>) -> ExitCode {
    let client = match setup_client(base_url, workspace).await {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let target = match setup_worker(&client, worker).await {
        Ok(target) => target,
        Err(error) => return exit::report(&error),
    };
    let conversation = match client.start_loupe_setup_conversation(target).await {
        Ok(conversation) => conversation,
        Err(error) => return exit::report(&error),
    };
    if !valid_setup_web_url(&conversation.web_url) {
        output::eprintln_error(
            "The frontend link is unavailable. Ask an install administrator to set FRONTEND_HOST, then retry. On CloudThinker Cloud, contact support@cloudthinker.io.",
        );
        return ExitCode::JobFailed;
    }
    let conversation_url = output::terminal_text(&conversation.web_url);
    output::progress(&format!("Setup conversation: {conversation_url}"));
    match output::print_text(&format!(
        "Continue setup and answer any questions: {conversation_url}\n"
    )) {
        Ok(()) => ExitCode::Ok,
        Err(error) => exit::report(&CtError::Transport(error)),
    }
}

async fn setup_client(base_url: &str, workspace: Option<&str>) -> Result<CtClient, CtError> {
    if !super::env_token_is_set() || workspace.is_none() {
        return build_client(base_url, workspace);
    }
    let expected = workspace
        .and_then(|value| value.parse::<uuid::Uuid>().ok())
        .ok_or_else(|| {
            CtError::Usage("With CLOUDTHINKER_TOKEN, --workspace must be a workspace ID.".into())
        })?;
    let client = build_client(base_url, None)?;
    let identity = client.whoami().await?;
    if identity.workspace_id != expected {
        return Err(CtError::Usage(
            "CLOUDTHINKER_TOKEN belongs to a different workspace. Use the matching workspace or token."
                .into(),
        ));
    }
    Ok(client)
}

async fn setup_worker(client: &CtClient, selector: Option<&str>) -> Result<uuid::Uuid, CtError> {
    if let Some(id) = selector.and_then(|value| value.parse::<uuid::Uuid>().ok()) {
        return Ok(id);
    }
    let choices = client.list_outposts().await?;
    let shared: Vec<_> = choices
        .iter()
        .filter(|choice| {
            choice.kind == ExecutorChoiceKind::Outpost
                && choice.scope == ExecutorScope::Workspace
                && choice.target_id.is_some()
        })
        .filter(|choice| selector.is_none_or(|name| choice.name == name))
        .collect();
    match shared.as_slice() {
        [choice] => choice.target_id.ok_or_else(|| CtError::Usage("Worker has no ID".into())),
        [] => Err(CtError::Usage(
            "No matching shared self-hosted sandbox. List self-hosted sandboxes with `cloudthinker worker outpost ls`, or create one with `cloudthinker worker outpost create <name> --shared`.".into(),
        )),
        _ => Err(CtError::Usage(
            "Choose a shared self-hosted sandbox with --worker <name-or-id>; list them with `cloudthinker worker outpost ls`.".into(),
        )),
    }
}

const DOCTOR_LIMIT: &str = "These are prerequisite checks only. App startup, sign-in, browser journeys, and base comparison were not verified.";

#[derive(Serialize)]
struct DoctorReport {
    prerequisites: LoupeReadiness,
    loupe_readiness: String,
    coverage: &'static str,
}

pub struct DoctorOptions<'a> {
    pub base_url: &'a str,
    pub workspace: Option<&'a str>,
    pub json: bool,
    pub worker: Option<uuid::Uuid>,
    pub connection: Option<uuid::Uuid>,
    pub provider: Option<&'a str>,
    pub repository: Option<&'a str>,
}

fn check_name(name: LoupeReadinessCheckName) -> &'static str {
    match name {
        LoupeReadinessCheckName::Checkout => "App checkout",
        LoupeReadinessCheckName::Node => "Node.js",
        LoupeReadinessCheckName::Bun => "Bun",
        LoupeReadinessCheckName::Playwright => "Playwright",
        LoupeReadinessCheckName::Chromium => "Chromium",
        LoupeReadinessCheckName::SignIn => "Saved sign-in file",
        LoupeReadinessCheckName::DevEnv => "Development environment file",
        LoupeReadinessCheckName::AppRuntime => "App runtime",
        LoupeReadinessCheckName::Sandbox => "Worker sandbox",
    }
}

fn state_label(state: LoupeReadinessState) -> &'static str {
    match state {
        LoupeReadinessState::Off => "No Worker is selected",
        LoupeReadinessState::Ready => "Required prerequisites passed",
        LoupeReadinessState::NeedsSetup => "Worker needs setup",
        LoupeReadinessState::Busy => "Worker is busy",
        LoupeReadinessState::Offline => "Worker is offline",
        LoupeReadinessState::NoAnswer => "Worker did not answer",
        LoupeReadinessState::Unavailable => "Worker is unavailable",
    }
}

fn setup_state_label(state: cloudthinker_client::LoupeSetupState) -> &'static str {
    match state {
        cloudthinker_client::LoupeSetupState::NotChecked => "not checked",
        cloudthinker_client::LoupeSetupState::Partial => "partial",
        cloudthinker_client::LoupeSetupState::Full => "full",
    }
}

pub async fn run_doctor(options: DoctorOptions<'_>) -> ExitCode {
    let format = match resolve_output_format(render::current(), options.json, "review doctor") {
        Ok(format) => format,
        Err(error) => return exit::report(&error),
    };
    let client = match build_client(options.base_url, options.workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let scope = match (
        options.worker,
        options.connection,
        options.provider,
        options.repository,
    ) {
        (Some(worker), Some(connection), Some(provider), Some(repository)) => {
            Some(LoupeSetupScope {
                worker,
                connection,
                provider,
                repository,
            })
        }
        (_, None, None, None) => None,
        _ => {
            output::eprintln_error(
                "Provide --worker, --connection, --provider and --repository together.",
            );
            return ExitCode::Usage;
        }
    };
    let prerequisites = match client
        .check_loupe_readiness(options.worker, scope.as_ref())
        .await
    {
        Ok(prerequisites) => prerequisites,
        Err(error) => return exit::report(&error),
    };
    let report = DoctorReport {
        loupe_readiness: prerequisites
            .observed
            .as_ref()
            .map_or_else(|| "not_checked".to_string(), |view| view.state.to_string()),
        coverage: if prerequisites.observed.is_some() {
            "Stored setup observations; app journeys were not rechecked by this command."
        } else {
            DOCTOR_LIMIT
        },
        prerequisites,
    };
    let checks = doctor_checks(&report);
    let code = exit::for_doctor(checks.outcome());
    match output::emit_doctor(checks, format == ReviewOutputFormat::Json, move |_| report) {
        Ok(()) => code,
        Err(error) => {
            output::eprintln_error(&error);
            ExitCode::JobFailed
        }
    }
}

fn doctor_checks(report: &DoctorReport) -> Report {
    let readiness = &report.prerequisites;
    let mut checks = Report::new("review doctor", env!("CARGO_PKG_VERSION"));
    checks.server = readiness.repository.clone();
    let state = match &readiness.detail {
        Some(detail) => format!("{}: {detail}", state_label(readiness.state)),
        None => state_label(readiness.state).to_string(),
    };
    checks.push(if matches!(readiness.state, LoupeReadinessState::Ready) {
        Check::new(Area::Review, "prerequisites", Status::Pass, state).label("Worker")
    } else {
        Check::new(Area::Review, "prerequisites", Status::Fail, state)
            .label("Worker")
            .cause(Cause::Failure)
            .fix(Fix::Run("cloudthinker review setup".into()))
    });
    for check in &readiness.checks {
        let detail = check
            .detail
            .as_ref()
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        let (status, result) = if check.passed {
            (Status::Pass, "passed")
        } else if check.required {
            (Status::Warn, "needs setup")
        } else {
            (Status::Skipped, "optional, missing")
        };
        checks.push(
            Check::new(
                Area::Review,
                "prerequisite",
                status,
                format!("{result}{detail}"),
            )
            .label(check_name(check.name)),
        );
    }
    let setup = match &readiness.observed {
        Some(observed)
            if matches!(observed.state, cloudthinker_client::LoupeSetupState::Full)
                && observed.enabled
                && observed.generation.is_some()
                && !observed.check_pending =>
        {
            Check::new(Area::Review, "setup", Status::Pass, "Full and enabled")
        }
        Some(observed) => {
            let mut summary = format!("Setup {}", setup_state_label(observed.state));
            if !observed.enabled {
                summary.push_str(", not enabled");
            }
            if observed.check_pending {
                summary.push_str("; a new setup check is in progress");
            }
            Check::new(Area::Review, "setup", Status::Fail, summary)
                .cause(Cause::Failure)
                .fix(Fix::Run("cloudthinker review setup".into()))
        }
        None => Check::new(
            Area::Review,
            "setup",
            Status::Fail,
            "Not checked: app startup, sign-in, and browser journeys were not verified",
        )
        .cause(Cause::Failure)
        .fix(Fix::Run("cloudthinker review setup".into())),
    };
    checks.push(setup.label("Setup"));
    checks
}

pub struct LocalReviewOptions<'a> {
    pub base_url: &'a str,
    pub workspace: Option<&'a str>,
    pub base_ref: Option<&'a str>,
    pub json: bool,
    pub timeout_secs: u64,
    pub fail_on: Option<FailOn>,
    pub upload: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum FailOn {
    Low,
    Medium,
    High,
    Critical,
}

impl FailOn {
    fn of(severity: &FindingSeverity) -> Self {
        match severity {
            FindingSeverity::Critical => FailOn::Critical,
            FindingSeverity::High => FailOn::High,
            FindingSeverity::Medium => FailOn::Medium,
            FindingSeverity::Low => FailOn::Low,
        }
    }

    fn local_hits(self, findings: &[LocalFinding]) -> i64 {
        findings
            .iter()
            .filter(|finding| FailOn::of(&finding.severity) >= self)
            .count()
            .try_into()
            .unwrap_or(i64::MAX)
    }

    fn remote_hits(self, counts: &ReviewSeverityCounts) -> i64 {
        [
            (FailOn::Critical, counts.critical),
            (FailOn::High, counts.high),
            (FailOn::Medium, counts.medium),
            (FailOn::Low, counts.low),
        ]
        .into_iter()
        .filter(|(severity, _)| *severity >= self)
        .map(|(_, count)| count.max(0))
        .fold(0, i64::saturating_add)
    }

    fn name(self) -> &'static str {
        match self {
            FailOn::Low => "low",
            FailOn::Medium => "medium",
            FailOn::High => "high",
            FailOn::Critical => "critical",
        }
    }
}

fn threshold_code(fail_on: Option<FailOn>, hits: impl FnOnce(FailOn) -> i64) -> ExitCode {
    let Some(threshold) = fail_on else {
        return ExitCode::Ok;
    };
    match hits(threshold) {
        0 => ExitCode::Ok,
        count => {
            output::eprintln_error(&format!(
                "{count} finding(s) at {} severity or worse (--fail-on {})",
                threshold.name(),
                threshold.name()
            ));
            ExitCode::ReviewFindings
        }
    }
}

pub async fn run_local(options: LocalReviewOptions<'_>) -> ExitCode {
    let format = match resolve_output_format(render::current(), options.json, "review") {
        Ok(format) => format,
        Err(error) => return exit::report(&error),
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            output::eprintln_error(&format!(
                "could not determine the current directory: {error}"
            ));
            return ExitCode::JobFailed;
        }
    };
    let review_scope = ReviewScope {
        base_ref: options.base_ref.map(str::to_string),
    };
    let snapshot = match local_review::collect_snapshot(&cwd, &review_scope) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            output::eprintln_error(&error.to_string());
            return if error.is_usage() {
                ExitCode::Usage
            } else {
                ExitCode::JobFailed
            };
        }
    };
    if !snapshot.skipped_files.is_empty() {
        output::warn(&format!(
            "Local review {}.",
            local_review::skipped_summary(&snapshot.skipped_files)
        ));
    }
    let agent = match super::agent::prepare_local_review(options.base_url, options.workspace).await
    {
        Ok(agent) => agent,
        Err(code) => return code,
    };
    let identity = local_review::repository_identity(&snapshot.repository);
    let client = build_client(options.base_url, options.workspace);
    let guidance = match (&client, &identity) {
        (Ok(client), Some(identity)) => fetch_guidance(client, identity, &snapshot).await,
        (Err(error), Some(_)) => {
            warn_guidance(&error.to_string());
            Guidance::Unavailable
        }
        (_, None) => Guidance::Unavailable,
    };
    let chunks = local_review::diff_chunks(&snapshot.diff);
    let scope = options.base_ref.map_or_else(
        || "the worktree delta against HEAD".to_string(),
        |base| format!("the merge-base with {base}"),
    );
    let parts = if chunks.len() > 1 {
        format!(" in {} parts", chunks.len())
    } else {
        String::new()
    };
    output::progress(&format!(
        "Reviewing {} changed file(s) from {scope}{parts} with a local read-only agent; CloudThinker provides inference.",
        snapshot.changed_files.len()
    ));
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_secs(options.timeout_secs);
    let mut answer = AgentAnswer::default();
    for (index, chunk) in chunks.iter().enumerate() {
        let part = (index + 1, chunks.len());
        if let Err(code) = check_part_timeout(deadline, options.timeout_secs, part) {
            return code;
        }
        if chunks.len() > 1 {
            output::progress(&format!("Reviewing part {} of {}…", part.0, part.1));
        }
        let server = match &guidance {
            Guidance::Server(context) => Some(ServerGuidance {
                instructions: &context.instructions,
                context: &context.context,
            }),
            Guidance::Unknown | Guidance::Unavailable => None,
        };
        let prompt = local_review::build_review_prompt(&snapshot, chunk, part, server);
        match review_chunk(&agent, options.base_url, &snapshot, &prompt, deadline).await {
            Ok(parsed) => answer.merge(parsed),
            Err(code) => return code,
        }
    }
    let stale_worktree = snapshot_is_stale(&cwd, &review_scope, &snapshot);
    let mut result = local_review::validate_result(&snapshot, answer);
    if result.dropped_findings > 0 {
        output::progress(&format!(
            "Dropped {} finding(s) that did not point at a changed line or were incomplete.",
            result.dropped_findings
        ));
    }
    if stale_worktree {
        output::warn(
            "The worktree changed while the review was running; showing findings from the original snapshot and skipping upload. Rerun the review for the latest changes.",
        );
    }
    let known = !matches!(guidance, Guidance::Unknown);
    if let (true, true, false, Ok(client), Some(identity)) =
        (options.upload, known, stale_worktree, &client, &identity)
    {
        result.uploaded = upload(client, identity, &snapshot, &result, started).await;
    }
    let rendered = match format {
        ReviewOutputFormat::Json => output::emit_json(&result),
        ReviewOutputFormat::Text => output::print_local_review(&result),
    };
    if let Err(error) = rendered {
        output::eprintln_error(&error);
        return ExitCode::JobFailed;
    }
    threshold_code(options.fail_on, |threshold| {
        threshold.local_hits(&result.findings)
    })
}

fn snapshot_is_stale(
    cwd: &std::path::Path,
    review_scope: &ReviewScope,
    original: &ReviewSnapshot,
) -> bool {
    match local_review::collect_snapshot(cwd, review_scope) {
        Ok(current) => {
            current.base_sha != original.base_sha
                || current.head_sha != original.head_sha
                || current.diff != original.diff
        }
        Err(_) => true,
    }
}

fn check_part_timeout(
    deadline: std::time::Instant,
    timeout_secs: u64,
    part: (usize, usize),
) -> Result<Duration, ExitCode> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        output::eprintln_error(&format!(
            "the review reached its {timeout_secs} s limit before part {} of {}; rerun the review with a longer --timeout",
            part.0, part.1
        ));
        return Err(ExitCode::Timeout);
    }
    Ok(remaining)
}

fn remaining_chunk_timeout(deadline: std::time::Instant) -> Result<Duration, ExitCode> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        output::eprintln_error(
            "timed out waiting for the local CloudThinker Agent; rerun the review with a longer --timeout",
        );
        return Err(ExitCode::Timeout);
    }
    Ok(remaining)
}

async fn review_chunk(
    agent: &super::agent::LocalReviewAgent,
    base_url: &str,
    snapshot: &ReviewSnapshot,
    prompt: &str,
    deadline: std::time::Instant,
) -> Result<AgentAnswer, ExitCode> {
    let timeout = remaining_chunk_timeout(deadline)?;
    let answer =
        super::agent::run_local_review(agent, base_url, &snapshot.repository, prompt, timeout)
            .await?;
    if let Ok(parsed) = local_review::parse_agent_answer(&answer) {
        return Ok(parsed);
    }
    let timeout = remaining_chunk_timeout(deadline)?;
    output::warn("The review answer was not valid JSON; asking the agent once more.");
    let retry = local_review::retry_prompt(prompt);
    let answer =
        super::agent::run_local_review(agent, base_url, &snapshot.repository, &retry, timeout)
            .await?;
    local_review::parse_agent_answer(&answer).map_err(|error| {
        output::eprintln_error(&error);
        ExitCode::JobFailed
    })
}

enum Guidance {
    Server(LocalReviewContext),
    Unknown,
    Unavailable,
}

async fn fetch_guidance(
    client: &CtClient,
    identity: &RepositoryIdentity,
    snapshot: &ReviewSnapshot,
) -> Guidance {
    let request = LocalReviewContextRequest {
        remote_url: &identity.remote_url,
        branch: identity.branch.as_deref(),
        base_sha: &snapshot.base_sha,
        head_sha: &snapshot.head_sha,
        changed_paths: &snapshot.changed_files,
    };
    match client.local_review_context(&request).await {
        Ok(context) if context.repository_known => Guidance::Server(context),
        Ok(_) => {
            output::warn(
                "CloudThinker does not know this repository yet, so the review uses the built-in instructions and the findings stay on this machine.",
            );
            Guidance::Unknown
        }
        Err(error) => {
            warn_guidance(&error.to_string());
            Guidance::Unavailable
        }
    }
}

fn warn_guidance(reason: &str) {
    output::warn(&format!(
        "Could not load this repository's review guidance from CloudThinker ({reason}); the review uses the built-in instructions."
    ));
}

fn severity(severity: FindingSeverity) -> LocalReviewSeverity {
    match severity {
        FindingSeverity::Critical => LocalReviewSeverity::Critical,
        FindingSeverity::High => LocalReviewSeverity::High,
        FindingSeverity::Medium => LocalReviewSeverity::Medium,
        FindingSeverity::Low => LocalReviewSeverity::Low,
    }
}

async fn upload(
    client: &CtClient,
    identity: &RepositoryIdentity,
    snapshot: &ReviewSnapshot,
    result: &LocalReviewResult,
    started: std::time::Instant,
) -> bool {
    let line_texts = local_review::line_texts(
        &snapshot.repository,
        result
            .findings
            .iter()
            .map(|finding| (finding.file.as_str(), finding.line)),
    );
    let findings = result
        .findings
        .iter()
        .zip(&line_texts)
        .map(|(finding, line_text)| LocalReviewFindingIn {
            severity: severity(finding.severity),
            file: &finding.file,
            line: finding.line,
            title: &finding.title,
            explanation: &finding.explanation,
            suggested_fix: &finding.suggested_fix,
            line_text,
        })
        .collect::<Vec<_>>();
    let upload = LocalReviewUpload {
        remote_url: &identity.remote_url,
        branch: identity.branch.as_deref(),
        base_sha: &snapshot.base_sha,
        head_sha: &snapshot.head_sha,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        findings: &findings,
    };
    match client.upload_local_review(&upload).await {
        Ok(stored) if stored.repository_known && stored.id.is_some() => {
            if identity.branch.is_some() {
                output::progress("Sent to CloudThinker: the PR review will credit these findings.");
            } else {
                output::warn(
                    "Sent to CloudThinker from a detached HEAD; PR round-1 credit requires a branch.",
                );
            }
            true
        }
        Ok(_) => {
            output::warn(
                "CloudThinker does not know this repository yet, so these findings were not saved.",
            );
            false
        }
        Err(error) => {
            output::warn(&format!(
                "Could not send the findings to CloudThinker ({error}); they are printed here only."
            ));
            false
        }
    }
}

pub async fn run_status(
    base_url: &str,
    workspace: Option<&str>,
    url: &str,
    json: bool,
) -> ExitCode {
    fetch_and_render(
        base_url,
        workspace,
        url,
        json,
        "review status",
        true,
        output::print_review_status_summary,
    )
    .await
}

pub async fn run_findings(
    base_url: &str,
    workspace: Option<&str>,
    url: &str,
    json: bool,
) -> ExitCode {
    fetch_and_render(
        base_url,
        workspace,
        url,
        json,
        "review findings",
        false,
        output::print_review_findings,
    )
    .await
}

pub async fn run_watch(
    base_url: &str,
    workspace: Option<&str>,
    url: &str,
    json: bool,
    timeout_secs: u64,
    fail_on: Option<FailOn>,
) -> ExitCode {
    let format = match resolve_output_format(render::current(), json, "review watch") {
        Ok(format) => format,
        Err(err) => return exit::report(&err),
    };
    let coords = match parse_mr_url(url) {
        Ok(coords) => coords,
        Err(err) => return exit::report(&err),
    };
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };

    if format == ReviewOutputFormat::Text {
        output::progress(&format!("Watching review for {url}…"));
    }

    let cfg = WatchConfig::for_run(Duration::from_secs(timeout_secs));
    let interrupted = super::chat::listen_for_interrupt();
    let outcome = tokio::select! {
        res = watch(
            async || {
                let view = client.lookup_review(&coords).await?;
                if view.status.is_terminal() {
                    Ok(Poll::Terminal(view))
                } else {
                    Ok(Poll::Pending)
                }
            },
            &cfg,
        ) => Some(res),
        () = interrupted => None,
    };

    match outcome {
        None => {
            output::progress(&format!(
                "Stopped waiting. The review continues server-side — resume with: cloudthinker review status {url}"
            ));
            ExitCode::Interrupted
        }
        Some(Ok(view)) => finish_watch(&view, format, fail_on),
        Some(Err(CtError::Timeout(_))) => {
            output::progress(&format!(
                "Timed out. The review continues server-side — resume with: cloudthinker review status {url}"
            ));
            ExitCode::Timeout
        }
        Some(Err(err)) => report_lookup_error(&err, url),
    }
}

async fn fetch_and_render(
    base_url: &str,
    workspace: Option<&str>,
    url: &str,
    json: bool,
    command: &str,
    include_attempt_history: bool,
    human: fn(&ReviewView) -> Result<(), String>,
) -> ExitCode {
    let format = match resolve_output_format(render::current(), json, command) {
        Ok(format) => format,
        Err(err) => return exit::report(&err),
    };
    let coords = match parse_mr_url(url) {
        Ok(coords) => coords,
        Err(err) => return exit::report(&err),
    };
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };

    let review = if include_attempt_history {
        client.lookup_review_with_attempts(&coords).await
    } else {
        client.lookup_review(&coords).await
    };
    match review {
        Ok(view) => render(&view, format, human),
        Err(err) => report_lookup_error(&err, url),
    }
}

fn render(
    view: &ReviewView,
    format: ReviewOutputFormat,
    human: fn(&ReviewView) -> Result<(), String>,
) -> ExitCode {
    let result = match format {
        ReviewOutputFormat::Json => output::emit_json(&ReviewEnvelope::from_view(view)),
        ReviewOutputFormat::Text => human(view),
    };
    if let Err(err) = result {
        output::eprintln_error(&err);
        return ExitCode::JobFailed;
    }
    ExitCode::Ok
}

fn finish_watch(
    view: &ReviewView,
    format: ReviewOutputFormat,
    fail_on: Option<FailOn>,
) -> ExitCode {
    let result = match format {
        ReviewOutputFormat::Json => output::emit_json(&ReviewEnvelope::from_view(view)),
        ReviewOutputFormat::Text => output::print_review_status_summary(view),
    };
    if let Err(err) = result {
        output::eprintln_error(&err);
        return ExitCode::JobFailed;
    }
    match view.status {
        ReviewStatus::Failed => ExitCode::JobFailed,
        _ => threshold_code(fail_on, |threshold| {
            threshold.remote_hits(&view.severity_counts)
        }),
    }
}

fn report_lookup_error(err: &CtError, url: &str) -> ExitCode {
    match err {
        CtError::Api { status: 404, .. } => {
            output::eprintln_error(&format!("no code review found for {url}"));
            ExitCode::JobFailed
        }
        other => exit::report(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(
        format: Option<OutputFormat>,
        default_format: Option<OutputFormat>,
        quiet: bool,
    ) -> RenderConfig {
        RenderConfig {
            format,
            default_format,
            no_header: false,
            quiet,
        }
    }

    #[test]
    fn resolve_output_format_defaults_to_text_even_with_list_default_format() {
        for default_format in [
            None,
            Some(OutputFormat::Table),
            Some(OutputFormat::Tsv),
            Some(OutputFormat::Csv),
            Some(OutputFormat::Json),
        ] {
            let resolved =
                resolve_output_format(cfg(None, default_format, false), false, "review status")
                    .unwrap();
            assert_eq!(resolved, ReviewOutputFormat::Text);
        }
    }

    #[test]
    fn resolve_output_format_honors_json_flag_and_format_json() {
        assert_eq!(
            resolve_output_format(cfg(Some(OutputFormat::Json), None, false), false, "review")
                .unwrap(),
            ReviewOutputFormat::Json
        );
        assert_eq!(
            resolve_output_format(cfg(None, None, false), true, "review").unwrap(),
            ReviewOutputFormat::Json
        );
        assert_eq!(
            resolve_output_format(cfg(Some(OutputFormat::Json), None, false), true, "review")
                .unwrap(),
            ReviewOutputFormat::Json
        );
    }

    #[test]
    fn resolve_output_format_rejects_unsupported_formats_and_quiet() {
        for format in [
            OutputFormat::Table,
            OutputFormat::Tsv,
            OutputFormat::Csv,
            OutputFormat::Toon,
            OutputFormat::Id,
        ] {
            let err =
                resolve_output_format(cfg(Some(format), None, false), false, "review findings")
                    .unwrap_err();
            assert!(matches!(err, CtError::Usage(_)), "{format:?}: {err}");
            assert!(err.to_string().contains("review findings"), "{err}");
            assert!(err.to_string().contains(format.as_str()), "{err}");

            let conflict =
                resolve_output_format(cfg(Some(format), None, false), true, "review findings")
                    .unwrap_err();
            assert!(
                matches!(conflict, CtError::Usage(_)),
                "{format:?}: {conflict}"
            );
        }
        let quiet =
            resolve_output_format(cfg(None, None, true), false, "review watch").unwrap_err();
        assert!(matches!(quiet, CtError::Usage(_)), "{quiet}");
        assert!(quiet.to_string().contains("review watch"), "{quiet}");
        assert!(
            quiet
                .to_string()
                .contains("Remove --quiet. For JSON, use --format json instead of --quiet."),
            "{quiet}"
        );
        let quiet_json = resolve_output_format(
            cfg(Some(OutputFormat::Json), None, true),
            true,
            "review watch",
        )
        .unwrap_err();
        assert!(matches!(quiet_json, CtError::Usage(_)), "{quiet_json}");
        assert!(
            quiet_json
                .to_string()
                .contains("Remove --quiet. For JSON, use --format json instead of --quiet."),
            "{quiet_json}"
        );
    }

    #[test]
    fn snapshot_is_stale_detects_modified_and_reverted_worktrees() {
        let temp = tempfile::tempdir().expect("tempdir");
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(temp.path())
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "local-review@example.test"]);
        run_git(&["config", "user.name", "Local Review"]);
        std::fs::write(temp.path().join("src.rs"), "fn value() { 1 }\n").expect("init");
        run_git(&["add", "src.rs"]);
        run_git(&["commit", "-qm", "initial"]);

        std::fs::write(temp.path().join("src.rs"), "fn value() { 2 }\n").expect("modify");
        let scope = ReviewScope { base_ref: None };
        let snapshot = local_review::collect_snapshot(temp.path(), &scope).expect("snapshot");
        assert!(!snapshot_is_stale(temp.path(), &scope, &snapshot));

        std::fs::write(temp.path().join("src.rs"), "fn value() { 3 }\n").expect("touch");
        assert!(snapshot_is_stale(temp.path(), &scope, &snapshot));

        std::fs::write(temp.path().join("src.rs"), "fn value() { 1 }\n").expect("revert");
        assert!(snapshot_is_stale(temp.path(), &scope, &snapshot));
    }
}
