use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CtClient, login_command};
use crate::error::{CtError, CtResult, reply_error, transport_error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultScope {
    Personal,
    Shared,
}

impl VaultScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Shared => "shared",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultListScope {
    All,
    Personal,
    Shared,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultKeyView {
    pub id: Uuid,
    pub key: String,
    pub scope: VaultScope,
    pub is_secret: bool,
    pub description: Option<String>,
    pub overrides_shared: bool,
    pub allowed_hosts: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultKeyList {
    pub workspace_id: Uuid,
    pub keys: Vec<VaultKeyView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultSetOutcome {
    pub workspace_id: Uuid,
    pub key: String,
    pub scope: VaultScope,
    pub is_secret: bool,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultDeleteOutcome {
    pub workspace_id: Uuid,
    pub key: String,
    pub scope: VaultScope,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct SharedListWire {
    data: Vec<SharedKeyWire>,
}

#[derive(Debug, Deserialize)]
struct SharedKeyWire {
    id: Uuid,
    key: String,
    description: Option<String>,
    is_secret: bool,
    #[serde(default)]
    allowed_hosts: Vec<String>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct PersonalListWire {
    data: Vec<PersonalKeyWire>,
}

#[derive(Debug, Deserialize)]
struct PersonalKeyWire {
    id: Uuid,
    key: String,
    description: Option<String>,
    is_secret: bool,
    overrides_shared: bool,
    #[serde(default)]
    allowed_hosts: Vec<String>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct ReplaceBody<'a> {
    value: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_secret: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_hosts: Option<&'a [String]>,
}

#[derive(Debug, Deserialize)]
struct SavedKeyWire {
    key: String,
    is_secret: bool,
    hint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeleteWire {
    message: String,
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    detail: Option<String>,
    message: Option<String>,
}

pub fn validate_vault_key(key: &str) -> CtResult<()> {
    if key.is_empty() || key.len() > 255 {
        return Err(CtError::Usage(
            "Vault key name must be 1 to 255 characters (A-Z, 0-9, _).".into(),
        ));
    }
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return Err(CtError::Usage("Vault key name cannot be empty.".into()));
    };
    let valid_first = first.is_ascii_uppercase() || first == '_';
    let valid_rest = chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !valid_first || !valid_rest {
        return Err(CtError::Usage(
            "Vault key name must match ^[A-Z_][A-Z0-9_]*$ (e.g. STRIPE_API_KEY).".into(),
        ));
    }
    Ok(())
}

impl CtClient {
    async fn vault_request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> CtResult<(u16, String)> {
        let access = self.access_token().await?;
        let (status, headers, text) = self
            .vault_attempt(&access, method.clone(), path, query, body.as_deref())
            .await?;
        if status != 401 || !self.store.refresh_enabled() {
            return self.vault_accept(&access, status, &headers, text);
        }
        let rotated = self.rotate(&access).await?;
        let (status, headers, text) = self
            .vault_attempt(&rotated.access_token, method, path, query, body.as_deref())
            .await?;
        self.vault_accept(&rotated.access_token, status, &headers, text)
    }

    async fn vault_attempt(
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

    fn vault_accept(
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
                .unwrap_or_else(|| format!("Vault rejected the request (HTTP {status})"));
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

    pub async fn list_vault_keys(
        &self,
        scope: VaultListScope,
        search: Option<&str>,
    ) -> CtResult<VaultKeyList> {
        let workspace_id = self.whoami().await?.workspace_id;
        let needle = search.map(str::to_lowercase);
        let personal_fut = async {
            if !matches!(scope, VaultListScope::All | VaultListScope::Personal) {
                return Ok(Vec::new());
            }
            let path = format!("/api/v1/workspaces/{workspace_id}/credentials/personal");
            let (_, body) = self
                .vault_request(reqwest::Method::GET, &path, &[], None)
                .await?;
            let parsed: PersonalListWire = serde_json::from_str(&body)
                .map_err(|e| CtError::Protocol(format!("invalid Personal Vault response: {e}")))?;
            let mut rows = Vec::new();
            for row in parsed.data {
                if let Some(ref q) = needle
                    && !row.key.to_lowercase().contains(q)
                {
                    continue;
                }
                rows.push(VaultKeyView {
                    id: row.id,
                    key: row.key,
                    scope: VaultScope::Personal,
                    is_secret: row.is_secret,
                    description: row.description,
                    overrides_shared: row.overrides_shared,
                    allowed_hosts: row.allowed_hosts,
                    updated_at: row.updated_at,
                });
            }
            Ok::<Vec<VaultKeyView>, CtError>(rows)
        };
        let shared_fut = async {
            if !matches!(scope, VaultListScope::All | VaultListScope::Shared) {
                return Ok(Vec::new());
            }
            let path = format!("/api/v1/workspaces/{workspace_id}/credentials");
            let query: Vec<(&str, &str)> = search.map(|q| vec![("search", q)]).unwrap_or_default();
            let (_, body) = self
                .vault_request(reqwest::Method::GET, &path, &query, None)
                .await?;
            let parsed: SharedListWire = serde_json::from_str(&body)
                .map_err(|e| CtError::Protocol(format!("invalid Shared Vault response: {e}")))?;
            let mut rows = Vec::new();
            for row in parsed.data {
                rows.push(VaultKeyView {
                    id: row.id,
                    key: row.key,
                    scope: VaultScope::Shared,
                    is_secret: row.is_secret,
                    description: row.description,
                    overrides_shared: false,
                    allowed_hosts: row.allowed_hosts,
                    updated_at: row.updated_at,
                });
            }
            Ok::<Vec<VaultKeyView>, CtError>(rows)
        };
        let (mut keys, shared_keys) = tokio::try_join!(personal_fut, shared_fut)?;
        keys.extend(shared_keys);
        Ok(VaultKeyList { workspace_id, keys })
    }

    pub async fn set_vault_key(
        &self,
        scope: VaultScope,
        key: &str,
        value: &str,
        description: Option<&str>,
        is_secret: Option<bool>,
        allowed_hosts: Option<&[String]>,
    ) -> CtResult<VaultSetOutcome> {
        validate_vault_key(key)?;
        if value.is_empty() {
            return Err(CtError::Usage("Vault key value cannot be empty.".into()));
        }
        let workspace_id = self.whoami().await?.workspace_id;
        let path = match scope {
            VaultScope::Personal => {
                format!("/api/v1/workspaces/{workspace_id}/credentials/personal/{key}")
            }
            VaultScope::Shared => format!("/api/v1/workspaces/{workspace_id}/credentials/{key}"),
        };
        let payload = serde_json::to_vec(&ReplaceBody {
            value,
            description,
            is_secret,
            allowed_hosts,
        })
        .map_err(|e| CtError::Protocol(format!("failed to encode Vault payload: {e}")))?;
        let (_, body) = self
            .vault_request(reqwest::Method::PUT, &path, &[], Some(payload))
            .await?;
        let saved: SavedKeyWire = serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Vault save response: {e}")))?;
        Ok(VaultSetOutcome {
            workspace_id,
            key: saved.key,
            scope,
            is_secret: saved.is_secret,
            hint: saved.hint,
        })
    }

    pub async fn delete_vault_key(
        &self,
        scope: VaultScope,
        key: &str,
    ) -> CtResult<VaultDeleteOutcome> {
        validate_vault_key(key)?;
        let workspace_id = self.whoami().await?.workspace_id;
        let path = match scope {
            VaultScope::Personal => {
                format!("/api/v1/workspaces/{workspace_id}/credentials/personal/{key}")
            }
            VaultScope::Shared => format!("/api/v1/workspaces/{workspace_id}/credentials/{key}"),
        };
        let (_, body) = self
            .vault_request(reqwest::Method::DELETE, &path, &[], None)
            .await?;
        let deleted: DeleteWire = serde_json::from_str(&body)
            .map_err(|e| CtError::Protocol(format!("invalid Vault delete response: {e}")))?;
        Ok(VaultDeleteOutcome {
            workspace_id,
            key: key.to_string(),
            scope,
            message: deleted.message,
        })
    }
}

fn parse_error_message(body: &str) -> Option<String> {
    if let Some(message) = crate::error::parse_error_message(body) {
        return Some(message);
    }
    let envelope: ErrorEnvelope = serde_json::from_str(body).ok()?;
    envelope
        .detail
        .or(envelope.message)
        .filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::{MockTokenStore, stored};

    const WS: Uuid = Uuid::from_u128(42);

    async fn mock_whoami(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/cli/whoami"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "user_id": Uuid::from_u128(7),
                "user_email": "hao.lam@cloudthinker.io",
                "workspace_id": WS,
                "workspace_name": "Dev",
                "organization_id": Uuid::from_u128(9),
                "organization_name": "CloudThinker",
                "role": "admin"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn list_set_delete_vault_keys_roundtrip() {
        let server = MockServer::start().await;
        mock_whoami(&server).await;

        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/workspaces/{WS}/credentials/personal"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": Uuid::from_u128(100),
                    "key": "OPENROUTER_API_KEY",
                    "description": "Personal OpenRouter",
                    "is_secret": true,
                    "overrides_shared": false,
                    "allowed_hosts": ["openrouter.ai"],
                    "created_at": "2026-12-14T00:00:00Z",
                    "updated_at": "2026-12-14T00:00:00Z"
                }],
                "count": 1
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/api/v1/workspaces/{WS}/credentials")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": Uuid::from_u128(101),
                    "key": "STRIPE_API_KEY",
                    "description": "Shared Stripe",
                    "is_secret": true,
                    "updated_at": "2026-12-14T00:00:00Z"
                }],
                "count": 1
            })))
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path(format!(
                "/api/v1/workspaces/{WS}/credentials/personal/OPENROUTER_API_KEY"
            )))
            .and(body_partial_json(serde_json::json!({
                "allowed_hosts": ["openrouter.ai"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": Uuid::from_u128(100),
                "key": "OPENROUTER_API_KEY",
                "is_secret": true,
                "hint": null
            })))
            .mount(&server)
            .await;

        Mock::given(method("DELETE"))
            .and(path(format!(
                "/api/v1/workspaces/{WS}/credentials/personal/OPENROUTER_API_KEY"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "message": "Personal credential 'OPENROUTER_API_KEY' deleted"
            })))
            .mount(&server)
            .await;

        let store = Arc::new(MockTokenStore::new(Some(stored("tok", "ref"))));
        let client = CtClient::new(server.uri(), store).expect("client");

        let listed = client
            .list_vault_keys(VaultListScope::All, None)
            .await
            .expect("list");
        assert_eq!(listed.keys.len(), 2);
        assert_eq!(listed.keys[0].scope, VaultScope::Personal);
        assert_eq!(listed.keys[0].allowed_hosts, vec!["openrouter.ai"]);
        assert_eq!(listed.keys[1].scope, VaultScope::Shared);
        assert!(listed.keys[1].allowed_hosts.is_empty());

        let saved = client
            .set_vault_key(
                VaultScope::Personal,
                "OPENROUTER_API_KEY",
                "sk-or-v1-secret",
                Some("Personal OpenRouter"),
                None,
                Some(&["openrouter.ai".to_string()]),
            )
            .await
            .expect("set");
        assert_eq!(saved.key, "OPENROUTER_API_KEY");
        assert!(saved.is_secret);

        let deleted = client
            .delete_vault_key(VaultScope::Personal, "OPENROUTER_API_KEY")
            .await
            .expect("delete");
        assert_eq!(deleted.key, "OPENROUTER_API_KEY");
    }

    async fn delete_error(response: ResponseTemplate) -> CtError {
        let server = MockServer::start().await;
        mock_whoami(&server).await;
        Mock::given(method("DELETE"))
            .and(path(format!(
                "/api/v1/workspaces/{WS}/credentials/STRIPE_API_KEY"
            )))
            .respond_with(response)
            .mount(&server)
            .await;
        let store = Arc::new(MockTokenStore::new(Some(stored("tok", "ref"))));
        CtClient::new(server.uri(), store)
            .expect("client")
            .delete_vault_key(VaultScope::Shared, "STRIPE_API_KEY")
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_permission_403_keeps_the_server_reason_and_is_not_a_login_problem() {
        let error = delete_error(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": {
                "code": "insufficient_permissions",
                "message": "You don't have permission to do that. Ask a workspace admin."
            },
            "request_id": "req-1"
        })))
        .await;

        assert!(
            matches!(&error, CtError::Api { status: 403, detail: Some(detail) }
                if detail == "You don't have permission to do that. Ask a workspace admin. [code: insufficient_permissions] (request id: req-1)"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_workspace_access_403_names_the_workspace() {
        let error = delete_error(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "detail": "No access to workspace"
        })))
        .await;

        assert!(matches!(error, CtError::WorkspaceAccess(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_codeless_403_says_the_server_refused_it() {
        let error = delete_error(ResponseTemplate::new(403)).await;

        assert_eq!(error.to_string(), "The server refused this request (403).");
    }
}
