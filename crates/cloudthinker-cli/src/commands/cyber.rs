use std::collections::HashSet;
use std::convert::identity;
use std::fmt::Display;
use std::future::Future;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};

use base64::Engine;
use cloudthinker_client::worker_types::ScopeSpec;
use cloudthinker_client::{
    CoverageStatus, CtClient, CtError, CtResult, CyberApp, CyberDomain, CyberIntensity,
    CyberRunBrief, CyberRunResult, EvidenceFile, FindingFilter, Observation, PlanCheck,
    while_run_running,
};
use serde::Serialize;
use uuid::Uuid;

use super::cyber_config::{self, CyberConfigSnapshot};
use super::{build_client, render_fetched};
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::{CyberAppSub, CyberDomainSub, CyberFindingSub, CyberProbeSub, CyberRunSub};

#[derive(Debug, clap::Args)]
pub(crate) struct RunOpenArgs {
    #[arg(help = "Existing App UUID or exact App name")]
    #[arg(long)]
    pub(crate) app: Option<String>,
    #[arg(help = "Create an App when --app does not resolve")]
    #[arg(long)]
    pub(crate) name: Option<String>,
    #[arg(help = "Target used when creating an App")]
    #[arg(long)]
    pub(crate) target: Option<String>,
    #[arg(help = "Select OWASP API coverage when creating an App")]
    #[arg(long)]
    pub(crate) api: bool,
    #[arg(help = "How far a probe may push. Mode and scan-focus are derived, not set")]
    #[arg(long, value_enum)]
    pub(crate) intensity: Option<crate::IntensityArg>,
    #[arg(help = "The agent session's conversation to attach the run to")]
    #[arg(long, env = "CLOUDTHINKER_CONVERSATION_ID")]
    pub(crate) conversation_id: Option<Uuid>,
    #[command(flatten)]
    pub(crate) scope: RunScopeOptions,
    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Default, clap::Args)]
pub(crate) struct RunScopeOptions {
    #[arg(
        long = "include",
        help = "Include a path or host pattern. May be repeated."
    )]
    pub(crate) include: Vec<String>,
    #[arg(
        long = "exclude",
        help = "Exclude a path or host pattern. May be repeated."
    )]
    pub(crate) exclude: Vec<String>,
}

impl RunScopeOptions {
    fn into_api_scope(self) -> Result<Option<ScopeSpec>, String> {
        fn parse<T: FromStr<Err: Display>>(
            values: Vec<String>,
            flag: &str,
        ) -> Result<Vec<T>, String> {
            values
                .into_iter()
                .map(|value| {
                    value.parse().map_err(|error| {
                        format!("invalid --{flag} scope pattern `{value}`: {error}")
                    })
                })
                .collect()
        }
        if self.include.is_empty() && self.exclude.is_empty() {
            return Ok(None);
        }
        Ok(Some(ScopeSpec {
            browser_resource_origins: Vec::new(),
            include: parse(self.include, "include")?,
            exclude: parse(self.exclude, "exclude")?,
        }))
    }
}

#[derive(Clone, Copy)]
struct Ctx<'a>(&'a str, Option<&'a str>);

impl Ctx<'_> {
    fn client(self) -> Result<CtClient, ExitCode> {
        build_client(self.0, self.1).map_err(report)
    }

    async fn with<T, Fut>(
        self,
        call: impl FnOnce(CtClient) -> Fut,
        then: impl FnOnce(T) -> ExitCode,
    ) -> ExitCode
    where
        Fut: Future<Output = CtResult<T>>,
    {
        match self.client() {
            Ok(client) => call(client).await.map_or_else(report, then),
            Err(code) => code,
        }
    }

    async fn fetch<T, Fut>(
        self,
        json: bool,
        call: impl FnOnce(CtClient) -> Fut,
        print: impl FnOnce(&T) -> Result<(), String>,
    ) -> ExitCode
    where
        T: Serialize,
        Fut: Future<Output = CtResult<T>>,
    {
        self.with(call, |value| render_fetched(Ok(value), json, print))
            .await
    }
}

fn report(err: CtError) -> ExitCode {
    exit::report(&err)
}

fn usage(message: &str) -> ExitCode {
    output::eprintln_error(message);
    ExitCode::Usage
}

macro_rules! fetch {
    ($ctx:ident, $json:expr, $print:expr, $c:ident => $call:expr) => {
        $ctx.fetch($json, |$c| async move { $call.await }, $print)
            .await
    };
}

fn print_domain_line(value: &CyberDomain) -> Result<(), String> {
    output::print_lines(&[format!(
        "{}  {}  {}",
        value.domain_id, value.status, value.domain
    )])
}

pub(crate) async fn app(base_url: &str, workspace: Option<&str>, command: CyberAppSub) -> ExitCode {
    let ctx = Ctx(base_url, workspace);
    match command {
        CyberAppSub::Ls { json } => {
            fetch!(ctx, json, |apps| output::print_cyber_apps(apps), c => c.cyber_list_apps())
        }
    }
}

pub(crate) async fn domain(
    base_url: &str,
    workspace: Option<&str>,
    command: CyberDomainSub,
) -> ExitCode {
    let ctx = Ctx(base_url, workspace);
    match command {
        CyberDomainSub::Ls { json } => {
            fetch!(ctx, json, |domains| output::print_cyber_domains(domains), c =>
                c.cyber_list_domains())
        }
        CyberDomainSub::Add { domain, json } => {
            fetch!(ctx, json, print_domain_line, c => c.cyber_create_domain(&domain))
        }
        CyberDomainSub::Verify { domain_id, json } => {
            fetch!(ctx, json, print_domain_line, c => c.cyber_check_domain(domain_id))
        }
    }
}

pub(crate) async fn run(base_url: &str, workspace: Option<&str>, command: CyberRunSub) -> ExitCode {
    let ctx = Ctx(base_url, workspace);
    match command {
        CyberRunSub::Open(args) => open_run(ctx, args).await.unwrap_or_else(identity),
        CyberRunSub::Launch {
            app_id,
            intensity,
            scope,
            json,
        } => {
            let run_scope = match scope.into_api_scope() {
                Ok(scope) => scope,
                Err(error) => return usage(&error),
            };
            let config = CyberConfigSnapshot::load();
            let missing = config.missing_secret_env_vars();
            if !missing.is_empty() {
                return usage(&format!(
                    "Configured local Cyber credentials are missing: {}. Set all listed environment variables or clear their config entries; local Cyber refuses to degrade to black-box mode.",
                    missing.join(", ")
                ));
            }
            let (mode, _) = config.derived_mode();
            let intensity: Option<CyberIntensity> = intensity.map(Into::into);
            fetch!(ctx, json, output::print_cyber_run, c =>
                c.cyber_launch_local_run(app_id, Some(mode), intensity, run_scope))
        }
        CyberRunSub::Bind {
            run_id,
            conversation_id,
            json,
        } => {
            ctx.with(
                |c| async move { c.cyber_bind_run(run_id, conversation_id).await },
                |brief| render_bound_brief(brief, json),
            )
            .await
        }
        CyberRunSub::Status {
            run_id,
            wait: true,
            timeout,
            json,
        } => watch(ctx, run_id, timeout, json)
            .await
            .unwrap_or_else(identity),
        CyberRunSub::Status { run_id, json, .. } => {
            fetch!(ctx, json, output::print_cyber_run, c => c.cyber_get_run(run_id))
        }
        CyberRunSub::Cancel { run_id, json } => {
            fetch!(ctx, json, output::print_cyber_run, c => c.cyber_cancel(run_id))
        }
        CyberRunSub::Checkpoint {
            run_id,
            input,
            json,
        } => {
            let Ok(request) = std::fs::read_to_string(&input) else {
                return report(CtError::Usage(
                    "Cannot read the checkpoint input file.".to_string(),
                ));
            };
            fetch!(ctx, json, |result| output::print_lines(&[
                format!("Pass {}: {} ({})", result.generation, result.outcome, result.reason),
                format!(
                    "Report ready: {}. Repair gaps: {}.",
                    result.report_ready,
                    result.gaps.len()
                ),
            ]), c => c.cyber_checkpoint(run_id, &request))
        }
        CyberRunSub::Settle {
            run_id,
            failed,
            message,
            json,
        } => {
            fetch!(ctx, json, output::print_settle_result, c =>
                c.cyber_settle(run_id, !failed, message))
        }
        CyberRunSub::Session { run_id, json } => run_session(ctx, run_id, json)
            .await
            .unwrap_or_else(identity),
        CyberRunSub::Evidence {
            run_id,
            paths,
            json,
        } => {
            let files = match paths
                .iter()
                .map(|path| read_evidence_file(Path::new(path)))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(files) => files,
                Err(error) => return usage(&error),
            };
            fetch!(ctx, json, output::print_evidence_receipt, c =>
                c.cyber_submit_evidence(run_id, files))
        }
    }
}

pub(crate) async fn probe(
    base_url: &str,
    workspace: Option<&str>,
    command: CyberProbeSub,
) -> ExitCode {
    let ctx = Ctx(base_url, workspace);
    match command {
        CyberProbeSub::Plan { run_id, json } => {
            fetch!(ctx, json, output::print_work_plan, c => c.cyber_issue_work_plan(run_id))
        }
        CyberProbeSub::Exec {
            run_id,
            rows,
            identity: role,
            json,
        } => scan(ctx, run_id, &rows, role.as_deref(), json)
            .await
            .unwrap_or_else(identity),
        CyberProbeSub::Coverage { run_id, json } => {
            fetch!(ctx, json, output::print_coverage_report, c => c.cyber_get_coverage(run_id))
        }
        CyberProbeSub::Surface { run_id, json } => {
            fetch!(ctx, json, output::print_surface, c => c.cyber_surface(run_id))
        }
        CyberProbeSub::Partition {
            run_id,
            themes,
            max_rows_per_shard,
            only_status,
            json,
        } => {
            let themes = match themes.as_deref().map(read_themes_arg).transpose() {
                Ok(themes) => themes,
                Err(err) => return report(err),
            };
            fetch!(ctx, json, output::print_partition, c =>
                c.cyber_partition(run_id, themes.as_deref(), max_rows_per_shard, only_status))
        }
        CyberProbeSub::Ingest {
            run_id,
            plan_id,
            rows,
            status,
            reason,
            evidence,
            worker,
            json,
        } => {
            let status = match validate_ingest(&status, &rows, &reason) {
                Ok(status) => status,
                Err(error) => return report(CtError::Usage(error)),
            };
            let observations: Vec<Observation> = rows
                .into_iter()
                .map(|row_id| Observation {
                    row_id,
                    status,
                    reason: reason.clone(),
                    evidence_ref: evidence.clone(),
                    worker: worker.clone(),
                })
                .collect();
            fetch!(ctx, json, output::print_coverage_report, c =>
                c.cyber_ingest_observations(run_id, &plan_id, observations))
        }
    }
}

pub(crate) async fn finding(
    base_url: &str,
    workspace: Option<&str>,
    command: CyberFindingSub,
) -> ExitCode {
    let ctx = Ctx(base_url, workspace);
    match command {
        CyberFindingSub::Ls {
            app_id,
            page,
            take,
            status,
            triage,
            severity,
            json,
        } => {
            let filter = FindingFilter {
                status: status.map(Into::into),
                triage_state: triage.map(Into::into),
                severity: severity.map(Into::into),
            };
            fetch!(ctx, json, |found| output::print_cyber_findings(&found.data), c =>
                c.cyber_list_findings(app_id, page, take, filter))
        }
        CyberFindingSub::Get { finding_id, json } => {
            fetch!(ctx, json, output::print_cyber_finding, c => c.cyber_get_finding(finding_id))
        }
        CyberFindingSub::Export {
            app_id,
            finding_id,
            json,
        } => {
            ctx.fetch(
                json,
                |c| async move {
                    match finding_id {
                        Some(id) => c.cyber_export_finding(id).await,
                        None => c.cyber_export_findings(app_id).await,
                    }
                },
                output::print_cyber_export,
            )
            .await
        }
    }
}

async fn open_run(ctx: Ctx<'_>, args: RunOpenArgs) -> Result<ExitCode, ExitCode> {
    let run_scope = args.scope.into_api_scope().map_err(|error| usage(&error))?;
    let config = CyberConfigSnapshot::load();
    let mut missing = config.missing_secret_env_vars();
    if args.conversation_id.is_none() {
        missing.push(
            "conversation_id (run inside `cloudthinker agent` or pass --conversation-id)"
                .to_string(),
        );
    }
    let (Some(conversation_id), true) = (args.conversation_id, missing.is_empty()) else {
        return Err(usage(&format!(
            "Missing local Cyber facts: {}. Set them once in `cyber config` or provide the session value, then retry.",
            missing.join(", ")
        )));
    };
    let client = ctx.client()?;
    let apps = client.cyber_list_apps().await.map_err(report)?;
    let saved_app = config.resolved_values().get("app");
    let app_ref = args.app.as_ref().or(saved_app);
    let selected = app_ref.and_then(|reference| resolve_app(&apps, reference));
    if let (Some(reference), None) = (app_ref, &selected) {
        return Err(usage(&format!(
            "App `{}` was not found. Check `cyber app ls` or select a valid App.",
            output::terminal_text(reference)
        )));
    }
    if let (Some(app), Some(target)) = (&selected, args.target.as_deref())
        && !app_target_matches(app, target)
    {
        return Err(usage(&format!(
            "App `{}` targets `{}`; the requested target is `{}`. Select the matching App or create an App for the requested target.",
            output::terminal_text(&app.name),
            output::terminal_text(&app.target_ref),
            output::terminal_text(target)
        )));
    }
    let app = match (selected, args.name.as_deref(), args.target.as_deref()) {
        (Some(app), _, _) if app.setup_status != "complete" => {
            return Err(usage(&format!(
                "App `{}` is still in setup ({}). Complete the App setup in Cyber, then retry.",
                app.name, app.setup_status
            )));
        }
        (Some(app), _, _) => app,
        (None, Some(name), Some(target)) => {
            let app = client
                .cyber_create_app(name, target, args.api)
                .await
                .map_err(report)?;
            if app.setup_status == "complete" {
                app
            } else {
                output::progress(&format!("Completing setup for App `{}`", app.name));
                client
                    .cyber_complete_app_setup(app.app_id)
                    .await
                    .map_err(report)?
            }
        }
        (None, _, _) => {
            return Err(usage(
                "App setup is incomplete. Use `cyber app ls`, set `cyber config set app <id>`, or provide `cyber run open --name NAME --target TARGET`.",
            ));
        }
    };
    let verification = client
        .cyber_domain_verification(app.app_id)
        .await
        .map_err(report)?;
    let status = verification.status.to_string();
    if status != "not_required" && status != "verified" {
        return Err(usage(&format!(
            "Domain proof is `{status}` for `{}`. Claim and verify the domain, or target a loopback IP for a local run, before launching.",
            app.target_ref
        )));
    }
    let (mode, _) = config.derived_mode();
    let intensity: Option<CyberIntensity> = args.intensity.map(Into::into);
    let run = client
        .cyber_launch_local_run(app.app_id, Some(mode), intensity, run_scope)
        .await
        .map_err(report)?;
    let brief = match client.cyber_bind_run(run.run_id, conversation_id).await {
        Ok(brief) => brief,
        Err(err) => {
            if let Err(cancel_err) = client.cyber_cancel(run.run_id).await {
                output::progress(&format!(
                    "warning: could not cancel unbound run {}: {cancel_err}",
                    run.run_id
                ));
            }
            return Err(report(err));
        }
    };
    let app_id = app.app_id.to_string();
    if saved_app != Some(&app_id)
        && let Err(err) = cyber_config::set_project_key("app", &app_id)
    {
        output::progress(&format!(
            "warning: could not save the App to .cloudthinker/config.toml: {err}"
        ));
    }
    Ok(render_bound_brief(brief, args.json))
}

fn resolve_app(apps: &[CyberApp], reference: &str) -> Option<CyberApp> {
    let id = reference.parse::<Uuid>().ok();
    apps.iter()
        .find(|app| match id {
            Some(id) => app.app_id == id,
            None => app.name == reference,
        })
        .cloned()
}

fn app_target_matches(app: &CyberApp, target: &str) -> bool {
    comparable_target_ref(&app.target_ref) == comparable_target_ref(target)
}

fn comparable_target_ref(target: &str) -> String {
    let target = target.trim();
    let Some((scheme, rest)) = target.split_once("://") else {
        return target.to_string();
    };
    let boundary = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(boundary);
    let suffix_boundary = suffix.find(['?', '#']).unwrap_or(suffix.len());
    let (path, query_or_fragment) = suffix.split_at(suffix_boundary);
    let path = path.trim_end_matches('/');
    format!("{scheme}://{authority}{path}{query_or_fragment}")
}

fn render_bound_brief(mut brief: CyberRunBrief, json: bool) -> ExitCode {
    let workspace = brief
        .conversation_id
        .ok_or_else(|| "the bound run brief did not include a conversation id".to_string())
        .and_then(|conversation_id| {
            super::cyber_discovery::prepare_local_workspace(
                brief.run_id,
                brief.app_id,
                conversation_id,
            )
        });
    match workspace {
        Ok(workspace) => {
            brief.local_workspace = Some(workspace);
            render_fetched(Ok(brief), json, output::print_run_brief)
        }
        Err(error) => {
            output::eprintln_error(&format!(
                "run {} is bound; rerun `cyber run bind` to restore its local workspace: {error}",
                brief.run_id
            ));
            ExitCode::JobFailed
        }
    }
}

async fn watch(
    ctx: Ctx<'_>,
    run_id: Uuid,
    timeout_secs: u64,
    json: bool,
) -> Result<ExitCode, ExitCode> {
    let client = ctx.client()?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let run = client.cyber_get_run(run_id).await.map_err(report)?;
        if run.is_terminal() {
            let succeeded = run.result == CyberRunResult::Success;
            let code = render_fetched(Ok(run), json, output::print_cyber_run);
            return Ok(if succeeded { code } else { ExitCode::JobFailed });
        }
        if Instant::now() >= deadline {
            output::eprintln_error(&format!(
                "Timed out. The run continues server-side; resume with `cloudthinker cyber run status {run_id}`"
            ));
            return Ok(ExitCode::Timeout);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run_session(ctx: Ctx<'_>, run_id: Uuid, json: bool) -> Result<ExitCode, ExitCode> {
    let client = ctx.client()?;
    let run = client.cyber_get_run(run_id).await.map_err(report)?;
    let Some(conversation_id) = run.conversation_id else {
        output::eprintln_error(
            "run has no bound conversation yet; run `cloudthinker cyber run bind` first",
        );
        return Err(ExitCode::JobFailed);
    };
    let transcript = client
        .cyber_session_transcript(conversation_id)
        .await
        .map_err(report)?;
    if transcript.truncated {
        output::eprintln_error(
            "transcript truncated: the session has more entries than one read returns",
        );
    }
    let entries = transcript.entries;
    let envelope = output::CyberSessionEnvelope {
        run_id: run.run_id,
        conversation_id: run.conversation_id,
        entries: &entries,
        truncated: transcript.truncated,
    };
    Ok(render_fetched(Ok(envelope), json, |_| {
        output::print_cyber_session(&run, &entries)
    }))
}

async fn scan(
    ctx: Ctx<'_>,
    run_id: Uuid,
    rows: &[String],
    identity: Option<&str>,
    json: bool,
) -> Result<ExitCode, ExitCode> {
    let client = ctx.client()?;
    let plan = client.cyber_issue_work_plan(run_id).await.map_err(report)?;
    if plan.rows.is_empty() {
        output::eprintln_error("The probe plan has no rows; there is nothing to scan.");
        return Err(ExitCode::JobFailed);
    }
    let lane = select_plan_rows(rows, &plan.rows).map_err(|unknown_rows| {
        usage(&format!(
            "Unknown probe plan row(s): {}. Use `cyber probe plan` to list valid rows.",
            unknown_rows.join(", ")
        ))
    })?;
    let auth_header = CyberConfigSnapshot::load()
        .probe_auth_header(identity)
        .map_err(|error| usage(&error))?;
    let worker = "cloudthinker-cli";
    let observations = while_run_running(&client, run_id, async {
        let mut observations = Vec::with_capacity(plan.rows.len());
        for row in &plan.rows {
            if !lane.is_empty() && !lane.contains(row.row_id.as_str()) {
                continue;
            }
            if !row.executable {
                observations.push(Observation {
                    row_id: row.row_id.clone(),
                    status: CoverageStatus::SkippedWithReason,
                    reason: if row.note.is_empty() {
                        "not executable".to_string()
                    } else {
                        row.note.clone()
                    },
                    evidence_ref: String::new(),
                    worker: worker.to_string(),
                });
                continue;
            }
            let header = auth_header
                .as_ref()
                .filter(|_| row.targets_origin_of(&plan.target_ref))
                .map(|(name, value)| (name.as_str(), value.as_str()));
            let probe = client.cyber_probe(&row.method, &row.url, header).await?;
            observations.push(probe.to_observation(&row.row_id, worker, &row.url));
        }
        Ok::<_, CtError>(observations)
    })
    .await
    .map_err(report)?;
    Ok(render_fetched(
        client
            .cyber_ingest_observations(run_id, &plan.plan_id, observations)
            .await,
        json,
        output::print_coverage_report,
    ))
}

fn select_plan_rows<'a>(
    requested: &'a [String],
    plan_rows: &'a [PlanCheck],
) -> Result<HashSet<&'a str>, Vec<&'a str>> {
    let available: HashSet<&str> = plan_rows.iter().map(|row| row.row_id.as_str()).collect();
    let unknown: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .filter(|row| !available.contains(row))
        .collect();
    if !unknown.is_empty() {
        return Err(unknown);
    }
    Ok(requested.iter().map(String::as_str).collect())
}

fn validate_ingest(status: &str, rows: &[String], reason: &str) -> Result<CoverageStatus, String> {
    let Some(parsed) = CoverageStatus::from_wire(status) else {
        return Err(format!("--status {status} is not a coverage status"));
    };
    if rows.is_empty() {
        return Err("at least one --row is required".to_string());
    }
    if parsed.requires_reason() && reason.trim().is_empty() {
        return Err(format!("--reason is required when --status {status}"));
    }
    Ok(parsed)
}

fn read_themes_arg(raw: &str) -> CtResult<String> {
    match raw.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| CtError::Usage(format!("--themes @{path}: {e}"))),
        None => Ok(raw.to_string()),
    }
}

fn read_evidence_file(path: &Path) -> Result<EvidenceFile, String> {
    if path.is_dir() {
        return Err(format!(
            "{} is a directory; evidence files must be regular files",
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() > 16_000_000 {
        return Err(format!(
            "{} exceeds the 16 MiB evidence limit",
            path.display()
        ));
    }
    let relative = path
        .strip_prefix(std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf()))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let relative = relative.strip_prefix("./").unwrap_or(&relative).to_string();
    let size_bytes = bytes.len() as u64;
    Ok(match String::from_utf8(bytes) {
        Ok(content) => EvidenceFile {
            path: relative,
            content: Some(content),
            content_base64: None,
            mime_type: Some("text/plain".to_string()),
            size_bytes,
        },
        Err(error) => EvidenceFile {
            path: relative,
            content: None,
            content_base64: Some(
                base64::engine::general_purpose::STANDARD.encode(error.into_bytes()),
            ),
            mime_type: mime_type(path),
            size_bytes,
        },
    })
}

fn mime_type(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pcap" => "application/vnd.tcpdump.pcap",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    };
    Some(mime.to_string())
}

#[cfg(test)]
mod tests {
    use super::{RunScopeOptions, app_target_matches, select_plan_rows, validate_ingest};
    use cloudthinker_client::{CyberApp, PlanCheck};
    use uuid::Uuid;

    #[test]
    fn empty_run_scope_is_omitted_and_patterns_map_to_the_wire_scope() {
        assert!(
            RunScopeOptions::default()
                .into_api_scope()
                .unwrap()
                .is_none()
        );
        let scope = RunScopeOptions {
            include: vec!["/health".into()],
            exclude: vec!["/admin".into()],
        }
        .into_api_scope()
        .unwrap()
        .unwrap();
        assert_eq!(&*scope.include[0], "/health");
        assert_eq!(&*scope.exclude[0], "/admin");
    }

    #[test]
    fn an_explicit_target_must_match_the_selected_app() {
        let app = CyberApp {
            app_id: Uuid::from_u128(1),
            name: "CT32".into(),
            target_ref: "http://ct32.localhost:8088".into(),
            setup_status: "complete".into(),
            domain_status: "not_required".into(),
            domain_id: None,
            open_findings_count: 0,
        };
        assert!(app_target_matches(&app, " http://ct32.localhost:8088/ "));
        assert!(!app_target_matches(&app, "http://127.0.0.1:8088"));
        let path_app = CyberApp {
            target_ref: "http://ct32.localhost:8088/Security".into(),
            ..app
        };
        let normalized_path_app = CyberApp {
            target_ref: "http://ct32.localhost:8088/api/v1/utils/health-check".into(),
            ..path_app.clone()
        };
        assert!(app_target_matches(
            &normalized_path_app,
            "http://ct32.localhost:8088/api/v1/utils/health-check/"
        ));
        assert!(!app_target_matches(
            &normalized_path_app,
            "http://ct32.localhost:8089/api/v1/utils/health-check/"
        ));
        assert!(!app_target_matches(
            &normalized_path_app,
            "http://ct32.localhost:8088/api/v1/utils/Health-check/"
        ));
        let query_app = CyberApp {
            target_ref: "http://ct32.localhost:8088/api/v1/utils/health-check?next=/".into(),
            ..normalized_path_app.clone()
        };
        assert!(app_target_matches(
            &query_app,
            "http://ct32.localhost:8088/api/v1/utils/health-check/?next=/"
        ));
        assert!(!app_target_matches(
            &query_app,
            "http://ct32.localhost:8088/api/v1/utils/health-check?next="
        ));
        let fragment_app = CyberApp {
            target_ref: "http://ct32.localhost:8088/api/v1/utils/health-check#section".into(),
            ..normalized_path_app.clone()
        };
        assert!(app_target_matches(
            &fragment_app,
            "http://ct32.localhost:8088/api/v1/utils/health-check/#section"
        ));
        assert!(!app_target_matches(
            &path_app,
            "http://ct32.localhost:8088/security"
        ));
    }

    #[test]
    fn a_probe_row_must_target_the_frozen_target_origin() {
        let row = |url: &str| PlanCheck {
            row_id: "row-a".into(),
            asset_type: "endpoint".into(),
            method: "GET".into(),
            url: url.into(),
            locator: "GET /".into(),
            executable: true,
            note: String::new(),
        };
        assert!(row("https://app.example.test/v1").targets_origin_of("app.example.test"));
        assert!(
            row("https://app.example.test:443/").targets_origin_of("https://APP.example.test/")
        );
        assert!(row("http://localhost:3000/a").targets_origin_of("http://localhost:3000"));
        assert!(!row("https://evil.test/").targets_origin_of("app.example.test"));
        assert!(!row("https://app.example.test.evil.test/").targets_origin_of("app.example.test"));
        assert!(!row("https://app.example.test@evil.test/").targets_origin_of("app.example.test"));
        assert!(!row("http://app.example.test/").targets_origin_of("app.example.test"));
        assert!(!row("https://app.example.test:8443/").targets_origin_of("app.example.test"));
        assert!(!row("http://169.254.169.254/").targets_origin_of(""));
    }

    #[test]
    fn probe_row_selection_rejects_unknown_rows_before_scanning() {
        let plan = vec![PlanCheck {
            row_id: "row-a".into(),
            asset_type: "endpoint".into(),
            method: "GET".into(),
            url: "https://example.test/".into(),
            locator: "GET /".into(),
            executable: true,
            note: String::new(),
        }];
        assert_eq!(
            select_plan_rows(&["missing".into()], &plan).unwrap_err(),
            vec!["missing"]
        );
        assert_eq!(select_plan_rows(&["row-a".into()], &plan).unwrap().len(), 1);
    }

    #[test]
    fn probe_ingest_validates_required_reason_before_client_creation() {
        assert_eq!(
            validate_ingest("candidate", &["row-a".into()], "  ").unwrap_err(),
            "--reason is required when --status candidate"
        );
        assert!(validate_ingest("covered", &["row-a".into()], "").is_ok());
    }
}
