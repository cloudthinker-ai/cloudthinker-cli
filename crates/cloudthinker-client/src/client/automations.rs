use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CtClient, login_command};
use crate::error::{CtError, CtResult, reply_error, transport_error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    RequiredApproval,
    Cancelled,
    #[serde(other)]
    Unknown,
}

impl AutomationRunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::RequiredApproval | Self::Cancelled
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::RequiredApproval => "required_approval",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationTask {
    pub id: Uuid,
    pub title: String,
    pub context: String,
    pub enable: bool,
    pub schedule: Option<String>,
    pub next_run: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_run_time: Option<f64>,
    pub average_run_time: Option<f64>,
    pub latest_status: Option<AutomationRunStatus>,
    #[serde(default)]
    pub trigger_kinds: Vec<String>,
    pub disabled_reason: Option<String>,
    pub approval_level: Option<String>,
    pub action: Option<String>,
    pub target_conversation_id: Option<Uuid>,
    #[serde(default)]
    pub executor_cloud_connections: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationPagination {
    #[serde(alias = "total")]
    pub total_items: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationTaskList {
    pub data: Vec<AutomationTask>,
    pub meta: AutomationPagination,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRunHistory {
    pub id: Uuid,
    pub task_id: Uuid,
    pub status: AutomationRunStatus,
    pub trigger_source: Option<String>,
    pub conversation_id: Option<Uuid>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub run_time: Option<f64>,
    pub message: Option<String>,
    pub result_posted_to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRunHistoryList {
    pub data: Vec<AutomationRunHistory>,
    pub meta: AutomationPagination,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRunFeedItem {
    pub run_id: Uuid,
    pub automation_id: Option<Uuid>,
    pub automation_title: Option<String>,
    pub origin: String,
    pub trigger_source: Option<String>,
    pub status: AutomationRunStatus,
    pub conversation_id: Option<Uuid>,
    pub conversation_title: Option<String>,
    pub message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub run_time: Option<f64>,
    pub result_posted_to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRunFeed {
    pub data: Vec<AutomationRunFeedItem>,
    pub meta: AutomationPagination,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationDeleteOutcome {
    pub id: Uuid,
    pub title: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationCreateRequest {
    pub title: String,
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub executor_cloud_connections: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AutomationUpdateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor_cloud_connections: Option<bool>,
}

#[derive(Debug, Serialize)]
struct EnableBody {
    enable: bool,
}

#[derive(Debug, Deserialize)]
struct DeleteWire {
    status: String,
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    detail: Option<String>,
    message: Option<String>,
}

fn parse_error_message(body: &str) -> Option<String> {
    if let Some(message) = crate::error::parse_error_message(body) {
        return Some(message);
    }
    let parsed: ErrorEnvelope = serde_json::from_str(body).ok()?;
    parsed.detail.or(parsed.message)
}

impl CtClient {
    async fn automation_request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> CtResult<(u16, String)> {
        let access = self.access_token().await?;
        let (status, headers, text) = self
            .automation_attempt(&access, method.clone(), path, query, body.as_deref())
            .await?;
        if status != 401 || !self.store.refresh_enabled() {
            return self.automation_accept(&access, status, &headers, text);
        }
        let rotated = self.rotate(&access).await?;
        let (status, headers, text) = self
            .automation_attempt(&rotated.access_token, method, path, query, body.as_deref())
            .await?;
        self.automation_accept(&rotated.access_token, status, &headers, text)
    }

    async fn automation_attempt(
        &self,
        access: &str,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> CtResult<(u16, reqwest::header::HeaderMap, String)> {
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {access}"))
            .map_err(|e| CtError::Auth(format!("invalid token header: {e}")))?;
        bearer.set_sensitive(true);
        let mut req = self
            .probe_http()?
            .request(method, format!("{}{path}", self.base_url))
            .query(query)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(bytes) = body {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes.to_vec());
        }
        let resp = req.send().await.map_err(|e| transport_error(&e))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let text = resp.text().await.map_err(|e| transport_error(&e))?;
        Ok((status, headers, text))
    }

    fn automation_accept(
        &self,
        access: &str,
        status: u16,
        headers: &reqwest::header::HeaderMap,
        text: String,
    ) -> CtResult<(u16, String)> {
        if status == 401 {
            return Err(self.record_auth_failure(
                access,
                CtError::Auth(format!(
                    "the API did not accept this sign-in; run `{}` to sign in again",
                    login_command(&self.base_url)
                )),
            ));
        }
        self.accept_credential(access);
        if status == 400 || status == 404 || status == 409 || status == 422 {
            let msg = parse_error_message(&text)
                .unwrap_or_else(|| format!("Automation request rejected (HTTP {status})"));
            return Err(CtError::Usage(msg));
        }
        if status >= 400 {
            return Err(self.reclassify(reply_error(
                status,
                headers,
                text.as_bytes(),
                &self.base_url,
            )));
        }
        Ok((status, text))
    }

    pub async fn list_automations_page(
        &self,
        search: Option<&str>,
        enable: Option<bool>,
        skip: u64,
        limit: u64,
    ) -> CtResult<AutomationTaskList> {
        let skip_str = skip.to_string();
        let limit_str = limit.to_string();
        let mut query: Vec<(&str, &str)> = vec![("skip", &skip_str), ("limit", &limit_str)];
        if let Some(search) = search {
            query.push(("search", search));
        }
        let enable_str = enable.map(|flag| if flag { "true" } else { "false" });
        if let Some(enable_str) = enable_str {
            query.push(("enable", enable_str));
        }
        let (_, body) = self
            .automation_request(reqwest::Method::GET, "/api/v1/automations/", &query, None)
            .await?;
        serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Automation list response: {e}")))
    }

    pub async fn list_automations(
        &self,
        search: Option<&str>,
        enable: Option<bool>,
        limit: u64,
    ) -> CtResult<AutomationTaskList> {
        self.list_automations_page(search, enable, 0, limit).await
    }

    pub async fn list_all_automations(&self) -> CtResult<Vec<AutomationTask>> {
        const MAX_PAGES: usize = 100;
        let page_size: u64 = 200;
        let mut all = Vec::new();
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
        let mut skip: u64 = 0;
        for _ in 0..MAX_PAGES {
            let page = self
                .list_automations_page(None, None, skip, page_size)
                .await?;
            let count = page.data.len() as u64;
            if count == 0 {
                break;
            }
            let mut added = 0u64;
            for task in page.data {
                if seen.insert(task.id) {
                    all.push(task);
                    added += 1;
                }
            }
            if added == 0 || all.len() as u64 >= page.meta.total_items {
                break;
            }
            skip = skip.saturating_add(count);
        }
        Ok(all)
    }

    pub async fn create_automation(
        &self,
        req: &AutomationCreateRequest,
        enable: bool,
    ) -> CtResult<AutomationTask> {
        let body = serde_json::to_vec(req)
            .map_err(|e| CtError::Protocol(format!("failed encoding Automation request: {e}")))?;
        let (_, resp) = self
            .automation_request(
                reqwest::Method::POST,
                "/api/v1/automations/",
                &[],
                Some(body),
            )
            .await?;
        let created: AutomationTask = serde_json::from_str(&resp)
            .map_err(|e| CtError::Protocol(format!("invalid Automation create response: {e}")))?;
        if !enable && created.enable {
            return self
                .set_automation_enabled(created.id, false)
                .await
                .map_err(|err| {
                    CtError::Protocol(format!(
                        "automation \"{}\" ({}) was created enabled, but pausing it failed: {err}. Pause manually with `cloudthinker automation pause {}`.",
                        created.title, created.id, created.id
                    ))
                });
        }
        Ok(created)
    }

    pub async fn update_automation(
        &self,
        task_id: Uuid,
        req: &AutomationUpdateRequest,
    ) -> CtResult<AutomationTask> {
        let path = format!("/api/v1/automations/{task_id}");
        let body = serde_json::to_vec(req)
            .map_err(|e| CtError::Protocol(format!("failed encoding Automation update: {e}")))?;
        let (_, resp) = self
            .automation_request(reqwest::Method::PUT, &path, &[], Some(body))
            .await?;
        serde_json::from_str(&resp)
            .map_err(|e| CtError::Protocol(format!("invalid Automation update response: {e}")))
    }

    pub async fn list_automation_runs(
        &self,
        limit: u64,
        status: Option<&str>,
    ) -> CtResult<AutomationRunFeed> {
        let limit_str = limit.to_string();
        let mut query: Vec<(&str, &str)> = vec![("page", "1"), ("limit", &limit_str)];
        if let Some(status) = status {
            query.push(("statuses", status));
        }
        let (_, body) = self
            .automation_request(
                reqwest::Method::GET,
                "/api/v1/automations/runs",
                &query,
                None,
            )
            .await?;
        serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Automation runs response: {e}")))
    }

    pub async fn resolve_automation_id(&self, selector: &str) -> CtResult<Uuid> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return Err(CtError::Usage(
                "Pass an automation UUID or exact title. Run `cloudthinker automation ls` to see them.".into(),
            ));
        }
        if let Ok(id) = Uuid::parse_str(trimmed) {
            return Ok(id);
        }
        let list = self.list_automations(Some(trimmed), None, 100).await?;
        let needle = trimmed.to_lowercase();
        let exact: Vec<&AutomationTask> = list
            .data
            .iter()
            .filter(|task| task.title.trim().to_lowercase() == needle)
            .collect();
        match exact.as_slice() {
            [only] => Ok(only.id),
            [] => Err(CtError::Usage(format!(
                "No automation named `{trimmed}` found. Run `cloudthinker automation ls` to list automations."
            ))),
            many => {
                let ids: Vec<String> = many.iter().map(|t| t.id.to_string()).collect();
                Err(CtError::Usage(format!(
                    "Multiple automations match `{trimmed}` ({}). Pass the UUID instead.",
                    ids.join(", ")
                )))
            }
        }
    }

    pub async fn get_automation(&self, task_id: Uuid) -> CtResult<AutomationTask> {
        let path = format!("/api/v1/automations/{task_id}");
        let (_, body) = self
            .automation_request(reqwest::Method::GET, &path, &[], None)
            .await?;
        serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Automation response: {e}")))
    }

    pub async fn run_automation_now(&self, task_id: Uuid) -> CtResult<AutomationRunHistory> {
        let path = format!("/api/v1/automations/{task_id}/run-now");
        let (_, body) = self
            .automation_request(reqwest::Method::POST, &path, &[], None)
            .await?;
        serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Automation run response: {e}")))
    }

    pub async fn list_automation_histories(
        &self,
        task_id: Uuid,
        limit: u64,
        status: Option<&str>,
    ) -> CtResult<AutomationRunHistoryList> {
        let path = format!("/api/v1/automations/{task_id}/histories");
        let limit_str = limit.to_string();
        let mut query: Vec<(&str, &str)> = vec![("page", "1"), ("limit", &limit_str)];
        if let Some(status) = status {
            query.push(("status", status));
        }
        let (_, body) = self
            .automation_request(reqwest::Method::GET, &path, &query, None)
            .await?;
        serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Automation history response: {e}")))
    }

    pub async fn set_automation_enabled(
        &self,
        task_id: Uuid,
        enable: bool,
    ) -> CtResult<AutomationTask> {
        let path = format!("/api/v1/automations/{task_id}/enable");
        let body = serde_json::to_vec(&EnableBody { enable })
            .map_err(|e| CtError::Protocol(format!("failed encoding Automation request: {e}")))?;
        let (_, resp) = self
            .automation_request(reqwest::Method::PATCH, &path, &[], Some(body))
            .await?;
        serde_json::from_str(&resp)
            .map_err(|e| CtError::Protocol(format!("invalid Automation response: {e}")))
    }

    pub async fn delete_automation(
        &self,
        task_id: Uuid,
        title: Option<String>,
    ) -> CtResult<AutomationDeleteOutcome> {
        let path = format!("/api/v1/automations/{task_id}");
        let (_, resp) = self
            .automation_request(reqwest::Method::DELETE, &path, &[], None)
            .await?;
        let parsed: DeleteWire = serde_json::from_str(&resp)
            .map_err(|e| CtError::Protocol(format!("invalid Automation delete response: {e}")))?;
        Ok(AutomationDeleteOutcome {
            id: task_id,
            title,
            status: parsed.status,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::{MockTokenStore, stored};

    #[test]
    fn automation_run_status_terminal_states() {
        assert!(!AutomationRunStatus::Pending.is_terminal());
        assert!(!AutomationRunStatus::Running.is_terminal());
        assert!(AutomationRunStatus::Succeeded.is_terminal());
        assert!(AutomationRunStatus::Failed.is_terminal());
        assert!(AutomationRunStatus::RequiredApproval.is_terminal());
        assert!(AutomationRunStatus::Cancelled.is_terminal());
        assert!(!AutomationRunStatus::Unknown.is_terminal());
    }

    #[test]
    fn parses_automation_task_history_and_runs_wire_shapes() {
        let list_json = r#"{
            "data": [{
                "id": "11111111-2222-3333-4444-555555555555",
                "title": "Nightly audit",
                "context": "Check cluster health",
                "enable": true,
                "schedule": "0 2 * * *",
                "next_run": "2026-12-17T02:00:00Z",
                "expires_at": null,
                "last_run_time": 12.5,
                "average_run_time": 14.0,
                "latest_status": "succeeded",
                "trigger_kinds": ["schedule"],
                "disabled_reason": null,
                "approval_level": "ask",
                "action": "message_session",
                "target_conversation_id": "22222222-3333-4444-5555-666666666666"
            }],
            "meta": { "total_items": 1 }
        }"#;
        let list: AutomationTaskList = serde_json::from_str(list_json).unwrap();
        assert_eq!(list.meta.total_items, 1);
        assert_eq!(list.data[0].title, "Nightly audit");
        assert_eq!(
            list.data[0].latest_status,
            Some(AutomationRunStatus::Succeeded)
        );
        assert!(list.data[0].target_conversation_id.is_some());

        let feed_json = r#"{
            "data": [{
                "run_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "automation_id": "11111111-2222-3333-4444-555555555555",
                "automation_title": "Nightly audit",
                "origin": "scheduled",
                "trigger_source": "manual",
                "status": "failed",
                "conversation_id": "22222222-3333-4444-5555-666666666666",
                "conversation_title": "Nightly audit",
                "message": "Missing shared key",
                "created_at": "2026-12-16T10:00:00Z",
                "start_time": "2026-12-16T10:00:01Z",
                "end_time": "2026-12-16T10:00:15Z",
                "run_time": 14,
                "result_posted_to": null
            }],
            "meta": { "total_items": 1 }
        }"#;
        let feed: AutomationRunFeed = serde_json::from_str(feed_json).unwrap();
        assert_eq!(feed.meta.total_items, 1);
        assert_eq!(feed.data[0].status, AutomationRunStatus::Failed);
    }

    #[tokio::test]
    async fn a_permission_403_keeps_the_server_reason_and_is_not_a_login_problem() {
        let server = MockServer::start().await;
        let task = Uuid::from_u128(5);
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/automations/{task}")))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "code": "insufficient_permissions",
                    "message": "You don't have permission to do that. Ask a workspace admin."
                },
                "request_id": "req-1"
            })))
            .mount(&server)
            .await;
        let store = Arc::new(MockTokenStore::new(Some(stored("tok", "ref"))));
        let error = CtClient::new(server.uri(), store)
            .expect("client")
            .get_automation(task)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, CtError::Api { status: 403, detail: Some(detail) }
                if detail.starts_with("You don't have permission to do that.")),
            "{error:?}"
        );
    }
}
