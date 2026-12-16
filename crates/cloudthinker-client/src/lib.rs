//! `cloudthinker-client` — the only hand-written crate that knows the wire.
//!
//! Everything the CLI needs to talk to CloudThinker: the typed `CtClient`, PKCE
//! login, token storage/refresh, and the `CtError` taxonomy. Future TUI/MCP
//! surfaces reuse this crate unchanged.

mod agent_release;
pub mod auth;
pub mod automation_spec;
mod cli_config;
pub mod cli_log;
pub mod cli_release;
mod client;
mod cloud;
mod project_config;
pub mod release_advisory;
mod release_signature;
pub use cloud::{CloudExecutionInput, CloudOutcome, CloudResult};
pub mod cyber_run_guard;
mod discovery;
pub mod doctor;
mod error;
mod host_probe;
mod net_error;
mod outposts;
mod redact;
pub use redact::Redactor;
pub mod report;
pub use outposts::OutpostStatus;
mod retry;
mod review_url;
mod tls;
pub use cloudthinker_api::types::{RetryBookingOperation, ReviewAttemptHistory};
pub use tls::{https_client, install_crypto_provider, trusted_roots_pem};
mod toolpack;
pub mod worker_api;
pub use cloudthinker_api::types as worker_types;
pub use cloudthinker_api::types as cloud_types;
mod update_cache;

#[cfg(test)]
mod test_support;

pub use agent_release::{
    CLI_BINARY_NAME, DEFAULT_RELEASE_BASE_URL, InstalledAgent, LinuxLibc, LinuxTargets,
    RELEASE_URL_ENV_VAR, ReleaseFile, agent_bin_root, any_agent_installed, cli_asset_name,
    fetch_host_release, host_target_triple, install_agent, installed_agent_binary, linux_targets,
    release_base,
};
pub use auth::device::wait_for_device_token;
pub use auth::pkce::{Loopback, PkceChallenge, consent_url, consent_url_with_scopes};
pub use auth::refresh::{PROACTIVE_REFRESH_SKEW_SECS, RefreshCoordinator};
pub use auth::store::{
    CONFIG_DIR_ENV_VAR, CredentialProvenance, CredentialSource, EnvTokenStore, FileStore,
    StoredToken, StoredWorkspace, TOKEN_ENV_VAR, TokenStore, WorkspaceSelector, config_dir,
};
pub use automation_spec::{
    AUTOMATION_MANIFEST_MAX_BYTES, AUTOMATION_MANIFEST_VERSION, AutomationFieldDiff,
    AutomationImportPlan, AutomationManifest, AutomationPlanCounts, AutomationPlanEntry,
    AutomationSpecItem, AutomationValidationIssue, automation_manifest_json_schema,
    load_manifest_from_path, normalize_cron_expression, plan_automation_import,
    slugify_automation_title, validate_action, validate_approval_level, validate_cron_expression,
    validate_manifest,
};
pub use cli_config::{
    CliConfig, URL_ENV_VAR, cli_config_path, effective_default_url, resolve_base_url,
};
pub use client::{
    APPROVALS_DEFAULT_LIMIT, APPROVALS_MAX_LIMIT, ApprovalKind, ApprovalListQuery, ApprovalObject,
    ApprovalPage, ApprovalPerson, ApprovalSourceStatus, ApprovalState, ApprovalView, Unreported,
};
pub use client::{
    AgentChatSelection, AgentKind, AgentMatch, AgentView, Agents, CliIdentity, ConnectionDetail,
    ConnectionDisconnect, ConnectionDisconnectPhase, ConnectionKind, ConnectionLocation,
    ConnectionMatch, ConnectionStatus, ConnectionTest, ConnectionTestPhase, ConnectionView,
    Connections, Coverage, CoverageReport, CoverageRow, CoverageStatus, CtClient, CyberApp,
    CyberDiscoveryTarget, CyberDomain, CyberExecutionHost, CyberExport, CyberFinding,
    CyberFindingPage, CyberFindingStatus, CyberIntensity, CyberMemoryContextSource,
    CyberMemoryFile, CyberMemorySnapshot, CyberMode, CyberRun, CyberRunBrief, CyberRunResult,
    CyberSessionEntry, CyberSessionTranscript, CyberSeverity, CyberTriageState, DEFAULT_BASE_URL,
    DeviceAuthorization, DeviceTokenPoll, EvidenceFile, EvidenceReceipt, EvidenceSkipped,
    FindingFilter, IncidentStatus, IncidentView, LocalCyberWorkspace, LogoutOutcome,
    LoupeReadiness, LoupeReadinessCheck, LoupeReadinessCheckName, LoupeReadinessState,
    LoupeSetupConversation, LoupeSetupObservation, LoupeSetupScope, LoupeSetupState, Observation,
    Partition, PlanCheck, ProbeOutcome, RecommendationStatus, RecommendationView, ReviewFinding,
    ReviewSeverityCounts, ReviewStatus, ReviewVerdict, ReviewView, RunApproval,
    RunApprovalDecision, RunListItem, RunPendingApproval, RunStatus, RunView, SettleResult, Shard,
    SubmittedRun, Surface, VaultDeleteOutcome, VaultKeyList, VaultKeyView, VaultListScope,
    VaultScope, VaultSetOutcome, WebPage, WorkPlan, WorkspaceView, Workspaces, build_web_url,
    display_origin, explicit_url, login_command, origin_of, other_origin, persistent_store,
    resolve_store, valid_setup_web_url, validate_connect_prefix, validate_vault_key,
};
pub use client::{AutomationCreateRequest, AutomationUpdateRequest};
pub use client::{
    AutomationDeleteOutcome, AutomationPagination, AutomationRunFeed, AutomationRunFeedItem,
    AutomationRunHistory, AutomationRunHistoryList, AutomationRunStatus, AutomationTask,
    AutomationTaskList, ChatStreamEvent, StreamOutcome, parse_sse_data_line,
};
pub use client::{
    BodyField, BodyInput, JsonDocument, PublicCall, PublicReply, PublicSpec, QueryValue,
    SpecFreshness, TokenView, cached_public_spec, check_access_token, operation_summary,
    read_public_spec_file,
};
pub use client::{
    CONVERSATION_SEARCH_DEFAULT_LIMIT, CONVERSATION_SEARCH_FUZZY_DEFAULT_SCORE,
    CONVERSATION_SEARCH_FUZZY_MAX_SCORE, CONVERSATION_SEARCH_FUZZY_MIN_SCORE,
    CONVERSATION_SEARCH_MAX_LIMIT, CONVERSATION_SEARCH_MAX_QUERY_CHARS, ConversationSearch,
    ConversationSearchCoverage, ConversationSearchEvidence, ConversationSearchHit,
    ConversationSearchMatchMode, ConversationSearchQuery, ConversationSearchScope,
    ConversationSearchStatus, ConversationSearchTimeField,
};
pub use client::{
    ConnectionEvidence, Diagnosis, DoctorCoverage, DoctorWire, DoctorWireCheck, OriginSource,
    ServerCheck, ServerEvidence, diagnose,
};
pub use client::{ConversationTrace, TRACE_MAX_MESSAGES};
pub use client::{
    LocalReviewContext, LocalReviewContextRequest, LocalReviewFindingIn, LocalReviewSeverity,
    LocalReviewStored, LocalReviewUpload,
};
pub use client::{
    POLICY_DOCUMENT_MAX_BYTES, PolicyImportCounts, PolicyImportIssue, PolicyImportMode,
    PolicyImportOptions, PolicyImportReport, PolicyImportRule, PolicyImportSection,
};
pub use cloudthinker_spec as spec;
pub use cyber_run_guard::{ensure_run_running, wait_for_run_stop, while_run_running};
pub use discovery::{
    CyberDiscoveryArtifacts, CyberDiscoveryCollectorHealth, CyberDiscoveryHealth,
    CyberDiscoveryManifest, cyber_discovery_artifacts, cyber_discovery_auth_value,
    cyber_discovery_identity_manifest, cyber_discovery_redact,
};
pub use error::{CtError, CtResult, is_retryable_status};
pub use project_config::{
    LoadedProjectConfig, PROJECT_CONFIG_FILES, ProjectConfig, VALID_LIST_FORMATS,
};
pub use review_url::{MrCoordinates, MrProvider, parse_mr_url};
pub use toolpack::{install_tool, installed_tool_binary, tool_install_dir, tools_bin_root};
pub use update_cache::{UpdateCache, update_cache_path};
