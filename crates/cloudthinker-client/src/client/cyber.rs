use std::num::NonZeroU64;
use std::time::Duration;

use chrono::{DateTime, Utc};
use cloudthinker_api::types as api;
use serde::Serialize;
use uuid::Uuid;

use super::CtClient;
use crate::error::{CtError, CtResult};

pub use cloudthinker_api::types::{
    AgentCliEntryPublic as CyberSessionEntry, CoveragePublic as Coverage,
    CyberDiscoveryTargetPublic as CyberDiscoveryTarget, EvidenceReceiptPublic as EvidenceReceipt,
    EvidenceSkippedFile as EvidenceSkipped, FilePdfDownloadResponse as CyberExport,
    FindingStatus as CyberFindingStatus, Intensity as CyberIntensity, Mode as CyberMode,
    PartitionPublic as Partition, RunExecutionHost as CyberExecutionHost,
    RunResult as CyberRunResult, SettleLocalRunResult as SettleResult, Severity as CyberSeverity,
    ShardPublic as Shard, SurfacePublic as Surface, TriageState as CyberTriageState,
};

const MAX_OBSERVATIONS_PER_BATCH: usize = 500;
const PROBE_TIMEOUT_SECS: u64 = 20;
const MAX_SESSION_PAGES: usize = 200;

pub(super) fn observation_batches<T>(observations: &[T]) -> impl Iterator<Item = &[T]> {
    observations.chunks(MAX_OBSERVATIONS_PER_BATCH)
}

fn parse_as<T>(value: &str, what: &str) -> CtResult<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|error| CtError::Usage(format!("{what}: {error}")))
}

fn observation_to_api(o: &Observation) -> CtResult<api::ObservationIn> {
    let too_long = |field: &str, error: api::error::ConversionError| {
        CtError::Usage(format!("observation `{}` {field} is {error}", o.row_id))
    };
    Ok(api::ObservationIn {
        row_id: o.row_id.clone(),
        status: o.status.to_api(),
        reason: o.reason.parse().map_err(|e| too_long("reason", e))?,
        evidence_ref: o
            .evidence_ref
            .parse()
            .map_err(|e| too_long("evidence ref", e))?,
        worker: o.worker.parse().map_err(|e| too_long("worker", e))?,
    })
}

pub(super) fn validate_observation_ids(observations: &[Observation]) -> CtResult<()> {
    let mut row_ids = std::collections::HashSet::with_capacity(observations.len());
    for observation in observations {
        if observation.row_id.is_empty() {
            return Err(CtError::Usage(
                "observation row id must not be empty".to_string(),
            ));
        }
        if !row_ids.insert(observation.row_id.as_str()) {
            return Err(CtError::Usage(format!(
                "duplicate observation row id `{}`",
                observation.row_id
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberRun {
    pub run_id: Uuid,
    pub app_id: Uuid,
    pub result: CyberRunResult,
    pub execution_host: CyberExecutionHost,
    pub conversation_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub findings_discovered: i64,
    pub findings_resolved: i64,
    pub findings_critical: i64,
    pub findings_confirmed: i64,
    pub findings_confirmed_critical: i64,
}

impl CyberRun {
    fn from_api(api: api::RunPublic) -> Self {
        Self {
            run_id: api.id,
            app_id: api.app_id,
            result: api.result,
            execution_host: api.execution_host.unwrap_or(CyberExecutionHost::Cloud),
            conversation_id: api.conversation_id,
            started_at: api.started_at,
            finished_at: api.finished_at,
            findings_discovered: api.findings_discovered,
            findings_resolved: api
                .findings_fixed
                .or(api.findings_resolved)
                .unwrap_or_default(),
            findings_critical: api.findings_critical,
            findings_confirmed: api.findings_confirmed,
            findings_confirmed_critical: api.findings_confirmed_critical,
        }
    }

    pub fn is_terminal(&self) -> bool {
        !matches!(self.result, CyberRunResult::Running)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FindingFilter {
    pub status: Option<CyberFindingStatus>,
    pub triage_state: Option<CyberTriageState>,
    pub severity: Option<CyberSeverity>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberApp {
    pub app_id: Uuid,
    pub name: String,
    pub target_ref: String,
    pub setup_status: String,
    pub domain_status: String,
    pub domain_id: Option<Uuid>,
    pub open_findings_count: i64,
}

impl CyberApp {
    fn from_api(api: api::AppPublic) -> Self {
        Self {
            app_id: api.id,
            name: api.name,
            target_ref: api.target_ref,
            setup_status: api.setup_status.to_string(),
            domain_status: api.domain_verification.status.to_string(),
            domain_id: api.domain_verification.domain_id,
            open_findings_count: api.open_findings_count,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberFinding {
    pub finding_id: Uuid,
    pub display_id: Option<String>,
    pub app_id: Uuid,
    pub title: String,
    pub finding_type: String,
    pub severity: String,
    pub status: String,
    pub triage_state: String,
    pub description: String,
    pub owasp: Option<String>,
    pub cwe: Option<String>,
    pub cve: Option<String>,
    pub evidence: Vec<String>,
}

impl CyberFinding {
    fn from_api(api: api::FindingPublic) -> Self {
        Self {
            finding_id: api.id,
            display_id: api.display_id,
            app_id: api.app_id,
            title: api.title,
            finding_type: api.finding_type,
            severity: api.severity.to_string(),
            status: api.status.to_string(),
            triage_state: api
                .triage_state
                .map_or_else(|| "none".to_string(), |state| state.to_string()),
            description: api.description_md,
            owasp: api.owasp,
            cwe: api.cwe,
            cve: api.cve,
            evidence: api.evidence.into_iter().map(|item| item.file).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberFindingPage {
    pub data: Vec<CyberFinding>,
    pub page: i64,
    pub take: i64,
    pub total: i64,
    pub pages: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberDomain {
    pub domain_id: Uuid,
    pub domain: String,
    pub status: String,
    pub dns_record_name: Option<String>,
    pub dns_record_value: Option<String>,
}

impl CyberDomain {
    fn from_api(value: api::CyberDomainPublic) -> Self {
        Self {
            domain_id: value.id,
            domain: value.domain,
            status: value.status.to_string(),
            dns_record_name: value.dns_record_name,
            dns_record_value: value.dns_record_value,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberSessionTranscript {
    pub entries: Vec<CyberSessionEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CyberRunBrief {
    pub run_id: Uuid,
    pub app_id: Uuid,
    pub app_name: String,
    pub conversation_id: Option<Uuid>,
    pub result: CyberRunResult,
    pub execution_host: CyberExecutionHost,
    pub target: String,
    pub frameworks: Vec<String>,
    pub mode: String,
    pub intensity: String,
    pub scan_mode: String,
    pub report_preferences: api::CyberReportPreferences,
    pub report_reference: Option<api::LocalRunReportReferencePublic>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub targets: Vec<CyberDiscoveryTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_workspace: Option<LocalCyberWorkspace>,
    pub checkpoint: Option<api::LocalCheckpointResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalCyberWorkspace {
    pub workspace_root: String,
    pub evidence_root: String,
    pub workflow_root: String,
    pub manifest: String,
}

impl CyberRunBrief {
    fn from_api(api: api::LocalRunBriefPublic) -> Self {
        Self {
            checkpoint: api.checkpoint,
            run_id: api.run_id,
            app_id: api.app_id,
            app_name: api.app_name,
            conversation_id: api.conversation_id,
            result: api.result,
            execution_host: api.execution_host,
            target: api.target,
            frameworks: api.frameworks.iter().map(ToString::to_string).collect(),
            mode: api.mode.to_string(),
            intensity: api.intensity,
            scan_mode: api.scan_mode.to_string(),
            report_preferences: api.report_preferences,
            report_reference: api.report_reference,
            started_at: api.started_at,
            finished_at: api.finished_at,
            targets: api.targets,
            local_workspace: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvidenceFile {
    pub path: String,
    pub content: Option<String>,
    pub content_base64: Option<String>,
    pub mime_type: Option<String>,
    pub size_bytes: u64,
}

impl EvidenceFile {
    fn into_api(self) -> CtResult<api::EvidenceFileUpload> {
        Ok(api::EvidenceFileUpload {
            path: parse_as(&self.path, "evidence path")?,
            content: self.content,
            content_base64: self
                .content_base64
                .as_deref()
                .map(|value| parse_as(value, "evidence base64"))
                .transpose()?,
            mime_type: self
                .mime_type
                .as_deref()
                .map(|value| parse_as(value, "evidence MIME type"))
                .transpose()?,
            size_bytes: Some(
                i64::try_from(self.size_bytes)
                    .map_err(|_| CtError::Usage("evidence is too large".into()))?,
            ),
        })
    }
}

macro_rules! coverage_status {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum CoverageStatus {
            $($variant),+
        }

        impl CoverageStatus {
            fn to_api(self) -> api::CoverageStatus {
                match self {
                    $(Self::$variant => api::CoverageStatus::$variant),+
                }
            }

            fn from_api(status: api::CoverageStatus) -> Self {
                match status {
                    $(api::CoverageStatus::$variant => Self::$variant),+
                }
            }
        }
    };
}

coverage_status!(
    Untested,
    Assigned,
    Covered,
    Candidate,
    CandidatePromoted,
    CandidateDismissed,
    CandidateNeedsVerification,
    Blocked,
    SkippedWithReason,
);

impl CoverageStatus {
    pub fn from_wire(value: &str) -> Option<Self> {
        value.parse().ok().map(Self::from_api)
    }

    pub fn requires_reason(self) -> bool {
        matches!(
            self,
            Self::Candidate | Self::Blocked | Self::SkippedWithReason
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanCheck {
    pub row_id: String,
    pub asset_type: String,
    pub locator: String,
    pub method: String,
    pub url: String,
    pub executable: bool,
    pub note: String,
}

impl PlanCheck {
    pub fn targets_origin_of(&self, target_ref: &str) -> bool {
        let trimmed = target_ref.trim();
        if trimmed.is_empty() {
            return false;
        }
        let target = if trimmed.contains("://") {
            url::Url::parse(trimmed)
        } else {
            url::Url::parse(&format!("https://{trimmed}"))
        };
        let Ok(target) = target else {
            return false;
        };
        url::Url::parse(&self.url).is_ok_and(|row| {
            row.scheme() == target.scheme()
                && row.host_str() == target.host_str()
                && row.port_or_known_default() == target.port_or_known_default()
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkPlan {
    pub plan_id: String,
    pub run_id: Uuid,
    pub target_ref: String,
    pub schema_version: i64,
    pub rows: Vec<PlanCheck>,
}

impl WorkPlan {
    fn from_api(api: api::WorkPlanPublic) -> Self {
        Self {
            plan_id: api.plan_id,
            run_id: api.run_id,
            target_ref: api.target_ref,
            schema_version: api.schema_version,
            rows: api
                .rows
                .into_iter()
                .map(|row| PlanCheck {
                    row_id: row.row_id,
                    asset_type: row.asset_type,
                    locator: row.locator,
                    method: row.method,
                    url: row.url,
                    executable: row.executable,
                    note: row.note,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageRow {
    pub row_id: String,
    pub asset_type: String,
    pub locator: String,
    pub method: String,
    pub url: String,
    pub executable: bool,
    pub status: CoverageStatus,
    pub worker: String,
    pub reason: String,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageReport {
    pub coverage: Coverage,
    pub rows: Vec<CoverageRow>,
}

impl CoverageReport {
    fn from_api(api: api::CoverageReportPublic) -> Self {
        Self {
            coverage: api.coverage,
            rows: api
                .rows
                .into_iter()
                .map(|row| CoverageRow {
                    row_id: row.row_id,
                    asset_type: row.asset_type,
                    locator: row.locator,
                    method: row.method,
                    url: row.url,
                    executable: row.executable,
                    status: CoverageStatus::from_api(row.status),
                    worker: row.worker,
                    reason: row.reason,
                    evidence_ref: row.evidence_ref,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub row_id: String,
    pub status: CoverageStatus,
    pub reason: String,
    pub evidence_ref: String,
    pub worker: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeOutcome {
    pub status: Option<u16>,
    pub error: Option<String>,
}

impl ProbeOutcome {
    pub fn to_observation(&self, row_id: &str, worker: &str, evidence_ref: &str) -> Observation {
        let (status, reason) = match (self.status, &self.error) {
            (Some(_), _) => (CoverageStatus::Covered, String::new()),
            (None, error) => (
                CoverageStatus::Blocked,
                error
                    .clone()
                    .unwrap_or_else(|| "request failed".to_string()),
            ),
        };
        Observation {
            row_id: row_id.to_string(),
            status,
            reason,
            evidence_ref: evidence_ref.to_string(),
            worker: worker.to_string(),
        }
    }
}

impl CtClient {
    pub async fn cyber_launch_local_run(
        &self,
        app_id: Uuid,
        mode: Option<CyberMode>,
        intensity: Option<CyberIntensity>,
        run_scope: Option<api::ScopeSpec>,
    ) -> CtResult<CyberRun> {
        let body = api::RunLaunchRequest {
            execution_host: Some(CyberExecutionHost::Local),
            intensity,
            mode,
            run_scope,
            ..Default::default()
        };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_launch_run(&app_id, None, &body).await
        })
        .await
        .map(CyberRun::from_api)
    }

    pub async fn cyber_get_run(&self, run_id: Uuid) -> CtResult<CyberRun> {
        self.authed(async |c: cloudthinker_api::Client| c.cyber_get_run(&run_id, None).await)
            .await
            .map(CyberRun::from_api)
    }

    pub async fn cyber_list_apps(&self) -> CtResult<Vec<CyberApp>> {
        let response = self
            .authed(async |c: cloudthinker_api::Client| {
                c.cyber_list_apps(
                    None, None, None, None, None, None, None, None, None, None, None,
                )
                .await
            })
            .await?;
        Ok(response.data.into_iter().map(CyberApp::from_api).collect())
    }

    pub async fn cyber_create_app(
        &self,
        name: &str,
        target_ref: &str,
        api_coverage: bool,
    ) -> CtResult<CyberApp> {
        let framework = if api_coverage {
            api::OwaspFramework::OwaspApi
        } else {
            api::OwaspFramework::OwaspWeb
        };
        let body = api::AppCreate {
            default_intensity: None,
            default_jev_enabled: None,
            default_pentest_mode: None,
            default_safety_level: None,
            default_selection: None,
            frameworks: vec![framework],
            name: name.to_string(),
            setup_step: Some(api::AppSetupStep::Targets),
            target_ref: parse_as(target_ref, "target")?,
        };
        self.authed(async |c: cloudthinker_api::Client| c.cyber_create_app(None, &body).await)
            .await
            .map(CyberApp::from_api)
    }

    pub async fn cyber_complete_app_setup(&self, app_id: Uuid) -> CtResult<CyberApp> {
        let body = api::AppUpdate {
            complete_setup: Some(true),
            ..Default::default()
        };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_update_app(&app_id, None, &body).await
        })
        .await
        .map(CyberApp::from_api)
    }

    pub async fn cyber_domain_verification(
        &self,
        app_id: Uuid,
    ) -> CtResult<api::AppDomainVerificationPublic> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_get_domain_verification(&app_id, None).await
        })
        .await
    }

    pub async fn cyber_list_domains(&self) -> CtResult<Vec<CyberDomain>> {
        let response = self
            .authed(async |c: cloudthinker_api::Client| c.cyber_list_domains(None).await)
            .await?;
        Ok(response
            .data
            .into_iter()
            .map(CyberDomain::from_api)
            .collect())
    }

    pub async fn cyber_create_domain(&self, domain: &str) -> CtResult<CyberDomain> {
        let body = api::CyberDomainCreate {
            domain: parse_as(domain, "domain")?,
        };
        self.authed(async |c: cloudthinker_api::Client| c.cyber_create_domain(None, &body).await)
            .await
            .map(CyberDomain::from_api)
    }

    pub async fn cyber_check_domain(&self, domain_id: Uuid) -> CtResult<CyberDomain> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_check_domain(&domain_id, None).await
        })
        .await
        .map(CyberDomain::from_api)
    }

    pub async fn cyber_list_findings(
        &self,
        app_id: Uuid,
        page: u64,
        take: u64,
        filter: FindingFilter,
    ) -> CtResult<CyberFindingPage> {
        let page = NonZeroU64::new(page)
            .ok_or_else(|| CtError::Usage("--page must be at least 1".into()))?;
        let take = NonZeroU64::new(take)
            .ok_or_else(|| CtError::Usage("--take must be at least 1".into()))?;
        let status = filter.status.map(|value| vec![value]).unwrap_or_default();
        let response = self
            .authed(async |c: cloudthinker_api::Client| {
                c.cyber_list_findings(
                    &app_id,
                    None,
                    None,
                    Some(page),
                    None,
                    None,
                    filter.severity,
                    Some(api::FindingSort::Severity),
                    Some(api::SortOrder::Asc),
                    (!status.is_empty()).then_some(&status),
                    None,
                    Some(take),
                    filter.triage_state,
                    None,
                )
                .await
            })
            .await?;
        Ok(CyberFindingPage {
            data: response
                .data
                .into_iter()
                .map(CyberFinding::from_api)
                .collect(),
            page: response.meta.page,
            take: response.meta.take,
            total: response.meta.total_items,
            pages: response.meta.total_pages,
        })
    }

    pub async fn cyber_get_finding(&self, finding_id: Uuid) -> CtResult<CyberFinding> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_get_finding(&finding_id, None).await
        })
        .await
        .map(CyberFinding::from_api)
    }

    pub async fn cyber_export_findings(&self, app_id: Uuid) -> CtResult<CyberExport> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_export_findings_pdf(
                &app_id,
                None,
                None,
                None,
                None,
                Some(api::FindingSort::Severity),
                Some(api::SortOrder::Asc),
                None,
                None,
                None,
            )
            .await
        })
        .await
    }

    pub async fn cyber_export_finding(&self, finding_id: Uuid) -> CtResult<CyberExport> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_download_finding_pdf(&finding_id, None).await
        })
        .await
    }

    pub async fn cyber_cancel(&self, run_id: Uuid) -> CtResult<CyberRun> {
        self.authed(async |c: cloudthinker_api::Client| c.cyber_cancel_run(&run_id, None).await)
            .await
            .map(CyberRun::from_api)
    }

    pub async fn cyber_session_entries(
        &self,
        conversation_id: Uuid,
    ) -> CtResult<Vec<CyberSessionEntry>> {
        Ok(self
            .cyber_session_transcript(conversation_id)
            .await?
            .entries)
    }

    pub async fn cyber_session_transcript(
        &self,
        conversation_id: Uuid,
    ) -> CtResult<CyberSessionTranscript> {
        let mut entries = Vec::new();
        let mut after_seq: u64 = 0;
        for _ in 0..MAX_SESSION_PAGES {
            let page = self
                .authed(async |c: cloudthinker_api::Client| {
                    c.agent_cli_list_agent_cli_session_entries(
                        &conversation_id,
                        Some(after_seq),
                        None,
                        None,
                    )
                    .await
                })
                .await?;
            let last_seq = u64::try_from(page.last_seq).unwrap_or(after_seq);
            let done = page.entries.is_empty() || last_seq <= after_seq;
            entries.extend(page.entries);
            if done {
                return Ok(CyberSessionTranscript {
                    entries,
                    truncated: false,
                });
            }
            after_seq = last_seq;
        }
        Ok(CyberSessionTranscript {
            entries,
            truncated: true,
        })
    }

    pub async fn cyber_bind_run(
        &self,
        run_id: Uuid,
        conversation_id: Uuid,
    ) -> CtResult<CyberRunBrief> {
        let body = api::RunBindRequest { conversation_id };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_bind_local_run(&run_id, None, &body).await
        })
        .await
        .map(CyberRunBrief::from_api)
    }

    pub async fn cyber_checkpoint(
        &self,
        run_id: Uuid,
        input: &str,
    ) -> CtResult<api::LocalCheckpointResult> {
        let body: api::LocalCheckpointRequest = serde_json::from_str(input).map_err(|_| {
            CtError::Usage(
                "Invalid checkpoint JSON. Read the checkpoint request schema and retry."
                    .to_string(),
            )
        })?;
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_checkpoint_local_run_api(&run_id, None, &body).await
        })
        .await
    }

    pub async fn cyber_submit_evidence(
        &self,
        run_id: Uuid,
        files: Vec<EvidenceFile>,
    ) -> CtResult<EvidenceReceipt> {
        let body = api::EvidenceSubmitRequest {
            files: files
                .into_iter()
                .map(EvidenceFile::into_api)
                .collect::<CtResult<_>>()?,
        };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_submit_local_evidence(&run_id, None, &body).await
        })
        .await
    }

    pub async fn cyber_settle(
        &self,
        run_id: Uuid,
        agent_succeeded: bool,
        result_message: Option<String>,
    ) -> CtResult<SettleResult> {
        let body = api::SettleLocalRunRequest {
            agent_succeeded,
            result_message: result_message
                .as_deref()
                .map(|message| parse_as(message, "--message"))
                .transpose()?,
        };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_settle_local_run(&run_id, None, &body).await
        })
        .await
    }

    pub async fn cyber_issue_work_plan(&self, run_id: Uuid) -> CtResult<WorkPlan> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_issue_work_plan(&run_id, None).await
        })
        .await
        .map(WorkPlan::from_api)
    }

    pub async fn cyber_ingest_observations(
        &self,
        run_id: Uuid,
        plan_id: &str,
        observations: Vec<Observation>,
    ) -> CtResult<CoverageReport> {
        validate_observation_ids(&observations)?;
        let observations = observations
            .iter()
            .map(observation_to_api)
            .collect::<CtResult<Vec<_>>>()?;
        let mut latest_report = None;
        for batch in observation_batches(&observations) {
            let body = api::ObservationsIngestRequest {
                observations: batch.to_vec(),
            };
            let report = self
                .authed(async |c: cloudthinker_api::Client| {
                    c.cyber_ingest_observations(&run_id, plan_id, None, &body)
                        .await
                })
                .await?;
            latest_report = Some(CoverageReport::from_api(report));
        }
        match latest_report {
            Some(report) => Ok(report),
            None => self.cyber_get_coverage(run_id).await,
        }
    }

    pub async fn cyber_get_coverage(&self, run_id: Uuid) -> CtResult<CoverageReport> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_get_run_coverage(&run_id, None).await
        })
        .await
        .map(CoverageReport::from_api)
    }

    pub async fn cyber_surface(&self, run_id: Uuid) -> CtResult<Surface> {
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_get_run_surface(&run_id, None).await
        })
        .await
    }

    pub async fn cyber_partition(
        &self,
        run_id: Uuid,
        themes_json: Option<&str>,
        max_rows_per_shard: Option<i64>,
        only_status: Option<String>,
    ) -> CtResult<Partition> {
        let themes = match themes_json.map(serde_json::from_str::<serde_json::Value>) {
            None => None,
            Some(Ok(serde_json::Value::Object(map))) => Some(map),
            Some(Ok(_)) => {
                return Err(CtError::Usage(
                    "--themes must be a JSON object with a 'themes' list".to_string(),
                ));
            }
            Some(Err(e)) => {
                return Err(CtError::Usage(format!("--themes is not valid JSON: {e}")));
            }
        };
        let body = api::PartitionRequest {
            themes,
            max_rows_per_shard,
            only_status,
        };
        self.authed(async |c: cloudthinker_api::Client| {
            c.cyber_partition_work_plan(&run_id, None, &body).await
        })
        .await
    }

    pub async fn cyber_probe(
        &self,
        method: &str,
        url: &str,
        auth_header: Option<(&str, &str)>,
    ) -> CtResult<ProbeOutcome> {
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| CtError::Usage(format!("unsupported method {method}")))?;
        let mut request = self
            .probe_http()?
            .request(method, url)
            .timeout(Duration::from_secs(PROBE_TIMEOUT_SECS));
        if let Some((name, value)) = auth_header {
            request = request.header(name, value);
        }
        Ok(match request.send().await {
            Ok(response) => ProbeOutcome {
                status: Some(response.status().as_u16()),
                error: None,
            },
            Err(error) => ProbeOutcome {
                status: None,
                error: Some(error.to_string()),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run_with_counts(counts: serde_json::Value) -> CyberRun {
        let mut body = json!({
            "id": "11111111-1111-4111-8111-111111111111",
            "app_id": "22222222-2222-4222-8222-222222222222",
            "frameworks": ["owasp_api"],
            "mode": "white",
            "intensity": "full",
            "run_scope": {"include": [], "exclude": []},
            "scan_mode": "full",
            "selection": {"option_id": "default", "thinking_effort": null},
            "result": "success",
            "auth_status": "not_required",
            "counts": {},
            "surface_delta": {},
            "started_at": "2026-09-27T00:00:00Z",
            "finished_at": null,
            "created_at": "2026-09-27T00:00:00Z"
        });
        body.as_object_mut()
            .unwrap()
            .extend(counts.as_object().unwrap().clone());
        CyberRun::from_api(serde_json::from_value(body).unwrap())
    }

    #[test]
    fn run_fixed_count_reads_the_new_field_and_falls_back_to_the_old_one() {
        assert_eq!(
            run_with_counts(json!({"findings_fixed": 3})).findings_resolved,
            3
        );
        assert_eq!(
            run_with_counts(json!({"findings_resolved": 2})).findings_resolved,
            2
        );
        assert_eq!(run_with_counts(json!({})).findings_resolved, 0);
    }

    #[test]
    fn shared_response_models_ignore_additive_fields_and_require_union_tags() {
        let _prefs: api::CyberReportPreferences =
            serde_json::from_value(json!({"future_optional_field": 123})).unwrap();
        let _selection: api::SavedSelection =
            serde_json::from_value(json!({"option_id": "mode:pro", "future_optional_field": 123}))
                .unwrap();
        let _scope: api::ScopeSpec =
            serde_json::from_value(json!({"include": [], "future_optional_field": 123})).unwrap();

        let completion: api::InvestigationStopRule =
            serde_json::from_value(json!({"kind": "completion", "future_optional_field": 123}))
                .unwrap();
        assert!(matches!(
            completion,
            api::InvestigationStopRule::CompletionStopRule(_)
        ));

        let duration: api::InvestigationStopRule = serde_json::from_value(json!({
            "kind": "duration",
            "hours": 4,
            "future_optional_field": 123
        }))
        .unwrap();
        assert!(matches!(
            duration,
            api::InvestigationStopRule::DurationStopRule(_)
        ));

        assert!(
            serde_json::from_value::<api::InvestigationStopRule>(json!({"hours": 4})).is_err(),
            "missing discriminator tag must not silently match CompletionStopRule"
        );
        assert!(
            serde_json::from_value::<api::InvestigationStopRule>(json!({"kind": "duration"}))
                .is_err(),
            "missing required hours field must still be rejected"
        );
        assert!(
            serde_json::from_value::<api::SavedSelection>(json!({"future_optional_field": 123}))
                .is_err(),
            "missing required option_id field must still be rejected"
        );
    }
}
