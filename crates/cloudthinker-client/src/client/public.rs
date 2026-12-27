use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cloudthinker_spec::{Method, Operation, OperationTable, SpecError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CtClient, login_command};
use crate::auth::store::EnvTokenStore;
use crate::error::{
    CtError, CtResult, is_workspace_access_refusal, reference_suffix, reply_error, transport_error,
};
use crate::update_cache::{cloudthinker_home, write_file, write_json_file};
use crate::worker_api::{CappedReadError, read_capped};

const PUBLIC_BASE: &str = "/api/public";
const SPEC_PATH: &str = "/api/public/v1/openapi.json";
const TOKEN_SELF_PATH: &str = "/api/public/v1/token";
const ACCESS_TOKEN_PREFIXES: &[&str] = &["ct_sat_", "ct_wit_", "ct_pat_"];
const TOKEN_BODY_CHARS: usize = 46;
const MAX_TOKEN_WORKSPACES: usize = 100;
const SPEC_MAX_BYTES: usize = 8 * 1024 * 1024;
const RESPONSE_MAX_BYTES: usize = 16 * 1024 * 1024;
const BODY_MAX_BYTES: usize = 256 * 1024;
const SPEC_FRESH_SECS: u64 = 6 * 60 * 60;
const MAX_ITEMS: usize = 10_000;
const MAX_HEADER_BYTES: usize = 255;
const DIRECT_EXEC_DEFAULT_TIMEOUT_SECS: u64 = 120;
const DIRECT_EXEC_MIN_TIMEOUT_SECS: i64 = 1;
const DIRECT_EXEC_MAX_TIMEOUT_SECS: i64 = 600;
const DIRECT_EXEC_HEADROOM_SECS: u64 = 30;
const DIRECT_EXEC_MAX_HTTP_TIMEOUT_SECS: u64 = 660;
const SURFACE_HEADER: &str = "X-CloudThinker-Surface";
const SURFACE_CLI: &str = "cli";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecFreshness {
    Fresh,
    Revalidated,
    Offline,
}

#[derive(Debug)]
pub struct PublicSpec {
    pub table: OperationTable,
    pub freshness: SpecFreshness,
}

#[derive(Debug, Clone)]
pub struct QueryValue {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct BodyField {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Default, Clone)]
pub struct BodyInput {
    pub raw: Option<String>,
    pub fields: Vec<BodyField>,
}

#[derive(Debug, Clone)]
pub struct PublicCall {
    pub method: Method,
    pub path: String,
    pub query: Vec<QueryValue>,
    pub body: BodyInput,
    pub idempotency_key: Option<String>,
    pub if_match: Option<String>,
    pub all_pages: bool,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationStatus {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct JsonDocument(serde_json::Value);

#[derive(Debug)]
pub struct PublicReply {
    pub body: JsonDocument,
    pub request_id: Option<String>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenView {
    pub token_id: Uuid,
    pub user_id: Uuid,
    pub client: String,
    pub role: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub workspace_ids: Vec<Uuid>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Serialize, Deserialize)]
struct SpecMeta {
    origin: String,
    etag: Option<String>,
    checked_at_unix: u64,
}

struct SpecCachePaths {
    meta: PathBuf,
    spec: PathBuf,
}

struct CachedSpec {
    meta: SpecMeta,
    spec: Vec<u8>,
}

#[derive(Deserialize)]
struct PageShape {
    items: Vec<serde_json::Value>,
    next_cursor: Option<String>,
}

struct Reply {
    status: u16,
    headers: reqwest::header::HeaderMap,
    request_id: Option<String>,
    etag: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

impl CtClient {
    pub async fn public_spec(&self) -> CtResult<PublicSpec> {
        let paths = spec_cache_paths(&self.base_url)?;
        let cached = read_cache(&paths, &self.base_url);
        let now = now_unix();
        if let Some(cache) = &cached
            && now.saturating_sub(cache.meta.checked_at_unix) < SPEC_FRESH_SECS
        {
            return Ok(PublicSpec {
                table: parse_spec(&cache.spec)?,
                freshness: SpecFreshness::Fresh,
            });
        }
        let url = format!("{}{SPEC_PATH}", self.base_url);
        let mut request = self.probe_http()?.get(&url);
        if let Some(etag) = cached.as_ref().and_then(|c| c.meta.etag.as_deref()) {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let reply = match request.send().await {
            Ok(response) => read_reply(response, SPEC_MAX_BYTES).await,
            Err(error) => Err(transport_error(&error)),
        };
        let reply = match (reply, cached) {
            (Ok(reply), Some(mut cache)) if reply.status == 304 => {
                cache.meta.checked_at_unix = now;
                let table = parse_spec(&cache.spec)?;
                write_json_file(&paths.meta, &cache.meta)?;
                return Ok(PublicSpec {
                    table,
                    freshness: SpecFreshness::Revalidated,
                });
            }
            (Ok(reply), _) if reply.status == 200 => reply,
            (Ok(reply), _) if reply.status != 404 => {
                check_redirect(&reply)?;
                return Err(reply_error(
                    reply.status,
                    &reply.headers,
                    &reply.body,
                    &self.base_url,
                ));
            }
            (Ok(reply), _) => {
                return Err(CtError::Api {
                    status: reply.status,
                    detail: Some(format!("could not read the public API spec at {url}")),
                });
            }
            (Err(error), Some(cache))
                if error.is_transport() || matches!(error, CtError::Timeout(_)) =>
            {
                return Ok(PublicSpec {
                    table: parse_spec(&cache.spec)?,
                    freshness: SpecFreshness::Offline,
                });
            }
            (Err(error), _) => return Err(error),
        };
        let table = parse_spec(&reply.body)?;
        write_file(&paths.spec, &reply.body)?;
        write_json_file(
            &paths.meta,
            &SpecMeta {
                origin: self.base_url.clone(),
                etag: reply.etag,
                checked_at_unix: now,
            },
        )?;
        Ok(PublicSpec {
            table,
            freshness: SpecFreshness::Fresh,
        })
    }

    pub async fn token_view(&self, token: &str) -> CtResult<TokenView> {
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| CtError::Usage("the token has characters a header cannot carry".into()))?;
        bearer.set_sensitive(true);
        let response = self
            .probe_http()?
            .get(format!("{}{TOKEN_SELF_PATH}", self.base_url))
            .header(reqwest::header::AUTHORIZATION, bearer)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(SURFACE_HEADER, SURFACE_CLI)
            .send()
            .await
            .map_err(|e| transport_error(&e))?;
        let reply = read_reply(response, RESPONSE_MAX_BYTES).await?;
        match reply.status {
            200 => {
                let found: TokenView = serde_json::from_slice(&reply.body).map_err(|_| {
                    CtError::Protocol("the token check answered an unknown shape".into())
                })?;
                if found.workspace_ids.is_empty() {
                    return Err(CtError::WorkspaceAccess(
                        "This token reaches no workspace; ask a workspace admin to add you, or create a new token.".into(),
                    ));
                }
                if found.workspace_ids.len() > MAX_TOKEN_WORKSPACES {
                    return Err(CtError::Protocol(format!(
                        "the token covers {} workspaces; expected 1 to {MAX_TOKEN_WORKSPACES}",
                        found.workspace_ids.len()
                    )));
                }
                Ok(found)
            }
            401 => {
                let next = if self.store.source() == crate::CredentialSource::Environment {
                    format!(
                        "Check --url or set {} to a valid token.",
                        crate::TOKEN_ENV_VAR
                    )
                } else {
                    format!(
                        "Check --url or create a new token, then run `{} --token`.",
                        crate::login_command(&self.base_url)
                    )
                };
                Err(CtError::Auth(format!(
                    "the server rejected this token; it may be revoked, expired, or for another host. {next}"
                )))
            }
            status => {
                check_redirect(&reply)?;
                Err(reply_error(
                    status,
                    &reply.headers,
                    &reply.body,
                    &self.base_url,
                ))
            }
        }
    }

    pub(crate) async fn public_json<T: DeserializeOwned>(
        &self,
        method: Method,
        rest: &str,
        query: &[QueryValue],
        body: Option<&[u8]>,
        idempotency_key: Option<&str>,
    ) -> CtResult<T> {
        let workspace = self.default_workspace().await?;
        let call = PublicCall {
            method,
            path: format!("/v1/workspaces/{workspace}{rest}"),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: None,
        };
        let key = match idempotency_key {
            Some(key) => Some(check_idempotency_key(key)?),
            None => method.is_write().then(|| Uuid::new_v4().to_string()),
        };
        let reply = self
            .public_send(&call, query, body, key.as_deref())
            .await
            .map_err(|error| self.reclassify(error))?;
        check_status(
            &reply,
            &self.base_url,
            self.store.source() == crate::CredentialSource::Environment,
        )?;
        serde_json::from_slice(&reply.body).map_err(|_| {
            CtError::Protocol(format!(
                "the public API answered {} with an unknown shape",
                call.path
            ))
        })
    }

    pub async fn default_workspace(&self) -> CtResult<Uuid> {
        if let Some(id) = self.store.load()?.and_then(|token| token.workspace_id) {
            return Ok(id);
        }
        let access = self.access_token().await?;
        let found = self.token_view(&access).await?;
        match found.workspace_ids.as_slice() {
            [only] => Ok(*only),
            many => Err(CtError::Usage(format!(
                "this token covers {} workspaces; use a token for one workspace",
                many.len()
            ))),
        }
    }

    pub fn public_workspace(&self, explicit: Option<&str>) -> CtResult<Uuid> {
        let Some(raw) = explicit else {
            return self.stored_workspace();
        };
        if let Ok(id) = Uuid::parse_str(raw) {
            return Ok(id);
        }
        if self.store.source() == crate::CredentialSource::Environment
            || EnvTokenStore::from_env().is_some()
        {
            return Err(CtError::Usage(format!(
                "with CLOUDTHINKER_TOKEN, pass the workspace as a UUID, not '{raw}'"
            )));
        }
        let matching: Vec<Uuid> = self
            .store
            .workspaces()?
            .into_iter()
            .filter_map(|ws| (ws.workspace_name.as_deref() == Some(raw)).then_some(ws.workspace_id))
            .collect();
        match matching.as_slice() {
            [only] => Ok(*only),
            [_, _, ..] => Err(CtError::Usage(format!(
                "workspace name '{raw}' is ambiguous; pass a workspace UUID with --workspace <uuid>"
            ))),
            [] => Err(CtError::Usage(format!(
                "workspace '{raw}' is not a valid workspace UUID; pass a workspace UUID with --workspace <uuid>"
            ))),
        }
    }

    fn stored_workspace(&self) -> CtResult<Uuid> {
        self.store
            .load()?
            .and_then(|token| token.workspace_id)
            .ok_or_else(|| CtError::Usage("pass the workspace ID with -w <workspace-id>".into()))
    }

    pub async fn public_call(&self, call: &PublicCall) -> CtResult<PublicReply> {
        let body = build_body(&call.body)?;
        if body.is_some() && call.method == Method::Get {
            return Err(CtError::Usage("a GET operation takes no body".into()));
        }
        let idempotency_key = match (&call.idempotency_key, call.method.is_write()) {
            (Some(key), true) => Some(check_idempotency_key(key)?),
            (Some(_), false) => {
                return Err(CtError::Usage("--key applies to writes only".into()));
            }
            (None, true) => Some(Uuid::new_v4().to_string()),
            (None, false) => None,
        };
        if let Some(etag) = &call.if_match {
            check_header_value("--etag", etag)?;
        }
        let mut query = call.query.clone();
        let mut merged: Vec<serde_json::Value> = Vec::new();
        let mut seen_cursors = HashSet::new();
        loop {
            let reply = match self
                .public_send(call, &query, body.as_deref(), idempotency_key.as_deref())
                .await
            {
                Ok(reply) => reply,
                Err(CtError::Timeout(detail)) if call.method.is_write() => {
                    if let Some(key) = idempotency_key.as_deref() {
                        return Err(CtError::Timeout(format!(
                            "{detail} Do not retry blindly: check the execution first or reuse --key {key} (Idempotency-Key: {key})."
                        )));
                    }
                    return Err(CtError::Timeout(detail));
                }
                Err(error) => return Err(error),
            };
            check_status(
                &reply,
                &self.base_url,
                self.store.source() == crate::CredentialSource::Environment,
            )?;
            if !call.all_pages {
                return done(reply);
            }
            let request_id = reply.request_id;
            let page = parse_page(&reply.body)?;
            let page_fits = page.items.len() <= MAX_ITEMS - merged.len();
            let next_cursor = if page_fits {
                merged.extend(page.items);
                page.next_cursor
            } else {
                if merged.is_empty() {
                    return Err(CtError::Protocol(
                        "The first page exceeds 10,000 items. Try a smaller page size.".into(),
                    ));
                }
                query
                    .iter()
                    .find(|param| param.name == "cursor")
                    .map(|param| param.value.clone())
            };
            let cursor = match next_cursor {
                Some(cursor) if page_fits && merged.len() < MAX_ITEMS => cursor,
                next_cursor => {
                    let mut object = serde_json::Map::with_capacity(2);
                    object.insert("items".into(), serde_json::Value::Array(merged));
                    object.insert(
                        "next_cursor".into(),
                        next_cursor.map_or(serde_json::Value::Null, serde_json::Value::String),
                    );
                    return Ok(PublicReply {
                        body: JsonDocument(serde_json::Value::Object(object)),
                        request_id,
                        etag: None,
                    });
                }
            };
            if !seen_cursors.insert(cursor.clone()) {
                return Err(CtError::Protocol(format!(
                    "the server repeated cursor {cursor}"
                )));
            }
            query.retain(|q| q.name != "cursor");
            query.push(QueryValue {
                name: "cursor".into(),
                value: cursor,
            });
        }
    }

    async fn public_send(
        &self,
        call: &PublicCall,
        query: &[QueryValue],
        body: Option<&[u8]>,
        idempotency_key: Option<&str>,
    ) -> CtResult<Reply> {
        let access = self.access_token().await?;
        let reply = self
            .public_attempt(&access, call, query, body, idempotency_key)
            .await?;
        if reply.status != 401 || !self.store.refresh_enabled() {
            return self.public_accept(&access, reply);
        }
        let rotated = self.rotate(&access).await?;
        let reply = self
            .public_attempt(&rotated.access_token, call, query, body, idempotency_key)
            .await?;
        self.public_accept(&rotated.access_token, reply)
    }

    fn public_accept(&self, access: &str, reply: Reply) -> CtResult<Reply> {
        if reply.status == 401 {
            return Err(self.record_auth_failure(
                access,
                CtError::Auth(format!(
                    "the API did not accept this sign-in; run `{}` to sign in again",
                    login_command(&self.base_url)
                )),
            ));
        }
        self.accept_credential(access);
        Ok(reply)
    }

    async fn public_attempt(
        &self,
        access: &str,
        call: &PublicCall,
        query: &[QueryValue],
        body: Option<&[u8]>,
        idempotency_key: Option<&str>,
    ) -> CtResult<Reply> {
        let method = match call.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
        };
        let pairs: Vec<(&str, &str)> = query
            .iter()
            .map(|q| (q.name.as_str(), q.value.as_str()))
            .collect();
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {access}"))
            .map_err(|e| CtError::Auth(format!("invalid token header: {e}")))?;
        bearer.set_sensitive(true);
        let timeout = self.effective_timeout(call, body);
        let mut request = self
            .probe_http()?
            .request(
                method,
                format!("{}{PUBLIC_BASE}{}", self.base_url, call.path),
            )
            .query(&pairs)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(SURFACE_HEADER, SURFACE_CLI)
            .timeout(timeout);
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(etag) = &call.if_match {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        if let Some(bytes) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes.to_vec());
        }
        let response = request.send().await.map_err(|e| transport_error(&e))?;
        read_reply(response, RESPONSE_MAX_BYTES).await
    }

    fn effective_timeout(&self, call: &PublicCall, body: Option<&[u8]>) -> Duration {
        if let Some(explicit) = call.timeout {
            return explicit;
        }
        if call.method == Method::Post
            && let Some(kind) = direct_connection_exec_kind(&call.path)
            && let Some(desired) = direct_exec_http_timeout(kind, body)
        {
            return self.request_timeout.max(desired);
        }
        self.request_timeout
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectExecKind {
    Create,
    Resume,
}

#[derive(Deserialize)]
struct DirectExecTimeoutBody {
    #[serde(default)]
    timeout: Option<i64>,
    #[serde(default)]
    run_in_background: Option<bool>,
}

fn direct_connection_exec_kind(path: &str) -> Option<DirectExecKind> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.ends_with("/connections/reads") || trimmed.ends_with("/connections/writes") {
        return Some(DirectExecKind::Create);
    }
    if let Some((_, rest)) = trimmed.split_once("/connections/writes/")
        && matches!(rest.split_once('/'), Some((id, "resume")) if !id.is_empty())
    {
        return Some(DirectExecKind::Resume);
    }
    None
}

fn direct_exec_http_timeout(kind: DirectExecKind, body: Option<&[u8]>) -> Option<Duration> {
    let parsed = body.and_then(|bytes| serde_json::from_slice::<DirectExecTimeoutBody>(bytes).ok());
    if kind == DirectExecKind::Create
        && parsed
            .as_ref()
            .is_some_and(|payload| payload.run_in_background == Some(true))
    {
        return None;
    }
    let body_secs = parsed
        .and_then(|payload| payload.timeout)
        .map_or(DIRECT_EXEC_DEFAULT_TIMEOUT_SECS, |secs| {
            secs.clamp(DIRECT_EXEC_MIN_TIMEOUT_SECS, DIRECT_EXEC_MAX_TIMEOUT_SECS) as u64
        });
    let total_secs = body_secs
        .saturating_add(DIRECT_EXEC_HEADROOM_SECS)
        .min(DIRECT_EXEC_MAX_HTTP_TIMEOUT_SECS);
    Some(Duration::from_secs(total_secs))
}

impl JsonDocument {
    pub fn is_empty_object(&self) -> bool {
        self.0.as_object().is_some_and(serde_json::Map::is_empty)
    }

    pub fn operation_status(&self) -> Option<OperationStatus> {
        let object = self.0.as_object()?;
        let id = object.get("id")?.as_str()?;
        let status = object.get("status")?.as_str()?;
        Some(OperationStatus {
            id: id.to_owned(),
            status: status.to_owned(),
        })
    }

    pub fn next_cursor(&self) -> Option<String> {
        let value = self.0.as_object()?.get("next_cursor")?;
        match value {
            serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    pub fn output_chunk(&self) -> Option<&str> {
        self.0
            .as_object()?
            .get("output")?
            .as_str()
            .filter(|chunk| !chunk.is_empty())
    }

    pub fn set_output(&mut self, output: String) {
        if let Some(object) = self.0.as_object_mut() {
            object.insert("output".into(), serde_json::Value::String(output));
        }
    }
}

pub fn operation_summary(op: &Operation) -> String {
    op.summary
        .clone()
        .unwrap_or_else(|| format!("{} {}", op.method, op.path))
}

fn check_redirect(reply: &Reply) -> CtResult<()> {
    if !(300..=399).contains(&reply.status) {
        return Ok(());
    }
    Err(CtError::Redirect(format!(
        "the server answered {} (redirect to {}); redirects are not followed. Check --url, or sign in to the proxy in front of the server.",
        reply.status,
        reply.location.as_deref().unwrap_or("an unknown location")
    )))
}

fn check_status(reply: &Reply, origin: &str, env_token: bool) -> CtResult<()> {
    if (200..=299).contains(&reply.status) {
        return Ok(());
    }
    check_redirect(reply)?;
    let error = reply_error(reply.status, &reply.headers, &reply.body, origin);
    Err(match error {
        CtError::Api {
            status,
            detail: Some(detail),
        } if is_lost_workspace(status, &detail) => {
            let switch_step = if env_token {
                format!("set {} to a token for that workspace", crate::TOKEN_ENV_VAR)
            } else {
                "pick another with --workspace".into()
            };
            CtError::WorkspaceAccess(format!(
                "The workspace does not exist, or you do not have access to it. Ask a workspace admin to add you, or {switch_step}.{}",
                reference_suffix(&detail)
            ))
        }
        other => other,
    })
}

fn is_lost_workspace(status: u16, detail: &str) -> bool {
    match status {
        403 => is_workspace_access_refusal(detail),
        404 => detail.contains("[code: workspace_not_found]"),
        _ => false,
    }
}

fn parse_page(body: &[u8]) -> CtResult<PageShape> {
    if body.is_empty() {
        return Err(CtError::Usage("--all needs a list operation".into()));
    }
    match serde_json::from_slice::<PageShape>(body) {
        Ok(page) => Ok(page),
        Err(_) => {
            serde_json::from_slice::<serde::de::IgnoredAny>(body).map_err(|_| {
                CtError::Protocol("the public API answered with a body that is not JSON".into())
            })?;
            Err(CtError::Usage("--all needs a list operation".into()))
        }
    }
}

fn done(reply: Reply) -> CtResult<PublicReply> {
    let body = if reply.body.is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_slice(&reply.body).map_err(|_| {
            CtError::Protocol("the public API answered with a body that is not JSON".into())
        })?
    };
    Ok(PublicReply {
        body: JsonDocument(body),
        request_id: reply.request_id,
        etag: reply.etag,
    })
}

async fn read_reply(response: reqwest::Response, max_bytes: usize) -> CtResult<Reply> {
    let header = |name: reqwest::header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let status = response.status().as_u16();
    let request_id = header(reqwest::header::HeaderName::from_static("x-request-id"));
    let etag = header(reqwest::header::ETAG);
    let location = header(reqwest::header::LOCATION);
    let headers = response.headers().clone();
    let body = read_capped(response, max_bytes)
        .await
        .map_err(|error| match error {
            CappedReadError::TooLarge(_) => CtError::Protocol(error.to_string()),
            CappedReadError::Transport(cause) => transport_error(&cause),
        })?;
    Ok(Reply {
        status,
        headers,
        request_id,
        etag,
        location,
        body,
    })
}

fn build_body(input: &BodyInput) -> CtResult<Option<Vec<u8>>> {
    let mut document = match input.raw.as_deref() {
        None if input.fields.is_empty() => return Ok(None),
        None => serde_json::Value::Object(serde_json::Map::new()),
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CtError::Usage(format!("--body is not valid JSON: {e}")))?,
    };
    if !input.fields.is_empty() {
        let object = document
            .as_object_mut()
            .ok_or_else(|| CtError::Usage("--set needs --body to be a JSON object".into()))?;
        for field in &input.fields {
            let value = serde_json::from_str(&field.value)
                .unwrap_or_else(|_| serde_json::Value::String(field.value.clone()));
            object.insert(field.key.clone(), value);
        }
    }
    let bytes = serde_json::to_vec(&document).map_err(|e| CtError::Usage(e.to_string()))?;
    if bytes.len() > BODY_MAX_BYTES {
        return Err(CtError::Usage(format!(
            "the body is larger than {BODY_MAX_BYTES} bytes"
        )));
    }
    Ok(Some(bytes))
}

pub(super) fn check_idempotency_key(key: &str) -> CtResult<String> {
    let valid = (1..=MAX_HEADER_BYTES).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(key.to_string())
    } else {
        Err(CtError::Usage(
            "--key must be 1-255 letters, digits, '-' or '_'".into(),
        ))
    }
}

fn check_header_value(flag: &str, value: &str) -> CtResult<()> {
    let valid = (1..=MAX_HEADER_BYTES).contains(&value.len())
        && value.bytes().all(|b| (0x20..0x7f).contains(&b));
    if valid {
        Ok(())
    } else {
        Err(CtError::Usage(format!(
            "{flag} must be 1-255 printable ASCII characters"
        )))
    }
}

pub fn check_access_token(token: &str) -> CtResult<()> {
    let body = ACCESS_TOKEN_PREFIXES
        .iter()
        .find_map(|prefix| token.strip_prefix(prefix))
        .unwrap_or_default();
    if body.len() == TOKEN_BODY_CHARS && body.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(CtError::Usage(
            "expected a workspace API token starting with ct_sat_ or ct_wit_".to_owned(),
        ))
    }
}

pub fn cached_public_spec(base_url: &str) -> Option<OperationTable> {
    let origin = super::origin_of(base_url)
        .unwrap_or_else(|_| base_url.trim_end_matches('/').to_owned());
    let cache = read_cache(&spec_cache_paths(&origin).ok()?, &origin)?;
    cloudthinker_spec::parse(&cache.spec).ok()
}

pub fn read_public_spec_file(path: &std::path::Path) -> CtResult<OperationTable> {
    let bytes = std::fs::read(path)
        .map_err(|e| CtError::Usage(format!("could not read {}: {e}", path.display())))?;
    parse_spec(&bytes)
}

fn parse_spec(bytes: &[u8]) -> CtResult<OperationTable> {
    cloudthinker_spec::parse(bytes).map_err(|error| match error {
        SpecError::Json(_) | SpecError::Invalid(_) => {
            CtError::Protocol(format!(
                "refusing the public API spec: {error}; this CLI may be older than the server, so run `cloudthinker update`"
            ))
        }
    })
}

fn spec_cache_paths(origin: &str) -> CtResult<SpecCachePaths> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(origin.as_bytes());
    let mut hex_buf = [0u8; 24];
    for (idx, &byte) in digest.iter().take(12).enumerate() {
        hex_buf[idx * 2] = HEX[usize::from(byte >> 4)];
        hex_buf[idx * 2 + 1] = HEX[usize::from(byte & 0x0f)];
    }
    let name = std::str::from_utf8(&hex_buf).unwrap_or_default();
    let folder = cloudthinker_home()?.join("public-api");
    Ok(SpecCachePaths {
        meta: folder.join(format!("{name}.json")),
        spec: folder.join(format!("{name}.spec.json")),
    })
}

fn read_cache(paths: &SpecCachePaths, origin: &str) -> Option<CachedSpec> {
    let meta: SpecMeta = serde_json::from_slice(&std::fs::read(&paths.meta).ok()?).ok()?;
    if meta.origin != origin {
        return None;
    }
    let spec = std::fs::read(&paths.spec).ok()?;
    Some(CachedSpec { meta, spec })
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod pagination_tests {
    use std::sync::Arc;
    use std::time::Instant;

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::test_support::{MockTokenStore, stored};

    #[derive(Clone)]
    struct Pages {
        count: usize,
        size: usize,
        cycle: bool,
        empty_first: bool,
    }

    fn cursor(index: usize) -> String {
        format!("{}-{index:08}", "opaque".repeat(30))
    }

    impl Respond for Pages {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let index = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "cursor")
                .and_then(|(_, value)| value.rsplit('-').next()?.parse::<usize>().ok())
                .unwrap_or(0);
            let next = if self.cycle && index == self.count - 1 {
                Some(cursor(1))
            } else if index + 1 < self.count {
                Some(cursor(index + 1))
            } else {
                None
            };
            let items = if self.empty_first && index == 0 {
                Vec::new()
            } else {
                (index * self.size..(index + 1) * self.size).collect::<Vec<_>>()
            };
            ResponseTemplate::new(200)
                .insert_header("X-Request-Id", format!("pagination-fixture-{index}"))
                .insert_header("ETag", "fixture-etag")
                .set_body_json(json!({"items": items, "next_cursor": next}))
        }
    }

    async fn fixture(pages: Pages) -> (MockServer, CtClient, PublicCall) {
        let server = MockServer::builder()
            .disable_request_recording()
            .start()
            .await;
        Mock::given(method("GET"))
            .and(path("/api/public/v1/workspaces/test/items"))
            .respond_with(pages)
            .mount(&server)
            .await;
        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Get,
            path: "/v1/workspaces/test/items".into(),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: true,
            timeout: None,
        };
        (server, client, call)
    }

    #[tokio::test]
    async fn pagination_preserves_order_and_empty_pages() {
        let (_server, client, mut call) = fixture(Pages {
            count: 4,
            size: 3,
            cycle: false,
            empty_first: true,
        })
        .await;
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(
            reply.body.0,
            json!({"items": (3..12).collect::<Vec<_>>(), "next_cursor": null})
        );
        assert_eq!(reply.request_id.as_deref(), Some("pagination-fixture-3"));
        assert_eq!(reply.etag, None);
        call.all_pages = false;
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(reply.body.0, json!({"items": [], "next_cursor": cursor(1)}));
        assert_eq!(reply.request_id.as_deref(), Some("pagination-fixture-0"));
        assert_eq!(reply.etag.as_deref(), Some("fixture-etag"));
    }

    #[tokio::test]
    async fn a_rejected_sign_in_tells_the_person_to_sign_in_again() {
        let server = MockServer::builder()
            .disable_request_recording()
            .start()
            .await;
        Mock::given(method("GET"))
            .and(path("/api/public/v1/workspaces/test/items"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": {"code": "token_invalid", "message": "The token is missing, unknown, expired or revoked."}
            })))
            .mount(&server)
            .await;
        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Get,
            path: "/v1/workspaces/test/items".into(),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: None,
        };
        let error = client.public_call(&call).await.unwrap_err();
        assert!(
            matches!(&error, CtError::Auth(message) if message.contains("cloudthinker login")),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_raw_call_keeps_the_way_out() {
        for (response, expected) in [
            (
                ResponseTemplate::new(429).insert_header("Retry-After", "120"),
                "wait 120 s and try again",
            ),
            (
                ResponseTemplate::new(500).set_body_string("upstream failure"),
                "server error (HTTP 500); try again in a minute",
            ),
            (
                ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "workspace_not_found", "message": "gone"}
                })),
                "set CLOUDTHINKER_TOKEN to a token for that workspace",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/public/v1/workspaces/test/items"))
                .respond_with(response)
                .mount(&server)
                .await;
            let client = CtClient::new(
                server.uri(),
                Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
            )
            .unwrap();
            let call = PublicCall {
                method: Method::Get,
                path: "/v1/workspaces/test/items".into(),
                query: Vec::new(),
                body: BodyInput::default(),
                idempotency_key: None,
                if_match: None,
                all_pages: false,
                timeout: None,
            };
            let error = client.public_call(&call).await.unwrap_err();
            assert!(error.to_string().contains(expected), "got {error:?}");
            assert_eq!(
                matches!(error, CtError::WorkspaceAccess(_)),
                expected.contains("CLOUDTHINKER_TOKEN")
            );
        }

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/public/v1/workspaces/test/items"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": {"code": "workspace_not_found", "message": "gone"}
            })))
            .mount(&server)
            .await;
        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::new(Some(stored("fixture", "refresh")))),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Get,
            path: "/v1/workspaces/test/items".into(),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: None,
        };
        let error = client.public_call(&call).await.unwrap_err();
        assert!(
            matches!(error, CtError::WorkspaceAccess(_)),
            "got {error:?}"
        );
        assert!(
            error.to_string().contains("pick another with --workspace"),
            "got {error:?}"
        );
        assert!(
            !error.to_string().contains("CLOUDTHINKER_TOKEN"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn pagination_rejects_a_non_adjacent_cursor_cycle() {
        let (_server, client, call) = fixture(Pages {
            count: 4,
            size: 1,
            cycle: true,
            empty_first: false,
        })
        .await;
        let error = client.public_call(&call).await.unwrap_err();
        assert!(
            matches!(error, CtError::Protocol(message) if message == format!("the server repeated cursor {}", cursor(1)))
        );
    }

    #[tokio::test]
    async fn pagination_retains_the_item_limit_and_resume_cursor() {
        let (_server, client, call) = fixture(Pages {
            count: 102,
            size: 100,
            cycle: false,
            empty_first: false,
        })
        .await;
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(
            reply.body.0,
            json!({"items": (0..10_000).collect::<Vec<_>>(), "next_cursor": cursor(100)})
        );
    }

    #[tokio::test]
    async fn pagination_resumes_at_the_first_whole_page_over_the_limit() {
        let (_server, client, mut call) = fixture(Pages {
            count: 103,
            size: 99,
            cycle: false,
            empty_first: false,
        })
        .await;
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(
            reply.body.0,
            json!({"items": (0..9_999).collect::<Vec<_>>(), "next_cursor": cursor(101)})
        );

        call.query.push(QueryValue {
            name: "cursor".into(),
            value: reply.body.0["next_cursor"].as_str().unwrap().into(),
        });
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(
            reply.body.0,
            json!({"items": (9_999..10_197).collect::<Vec<_>>(), "next_cursor": null})
        );
    }

    #[tokio::test]
    #[ignore = "release-mode HTTP boundary benchmark; run explicitly with --ignored --nocapture"]
    async fn pagination_benchmark() {
        for (count, size) in [(100, 100), (1000, 10), (10_000, 1)] {
            let (_server, client, call) = fixture(Pages {
                count,
                size,
                cycle: false,
                empty_first: false,
            })
            .await;
            let expected =
                json!({"items": (0..count * size).collect::<Vec<_>>(), "next_cursor": null});
            let mut times = Vec::new();
            for run in 0..6 {
                let started = Instant::now();
                let reply = client.public_call(&call).await.unwrap();
                let elapsed = started.elapsed();
                assert_eq!(reply.body.0, expected);
                if run > 0 {
                    times.push(elapsed.as_secs_f64() * 1000.0);
                }
            }
            times.sort_by(f64::total_cmp);
            println!(
                "pages={count} items_per_page={size} median_ms={:.3} samples_ms={times:?}",
                times[2]
            );
        }
    }

    #[test]
    fn check_access_token_accepts_workspace_workload_and_legacy_tokens() {
        let body = "a".repeat(TOKEN_BODY_CHARS);
        for prefix in ["ct_sat_", "ct_wit_", "ct_pat_"] {
            let token = format!("{prefix}{body}");
            assert!(check_access_token(&token).is_ok(), "rejected {prefix}");
        }
        assert!(check_access_token(&format!("ct_oat_{body}")).is_err());
        assert!(check_access_token("ct_sat_short").is_err());
    }

    #[test]
    fn direct_exec_timeout_matches_paths_and_clamps_body_timeout() {
        assert_eq!(
            direct_connection_exec_kind(
                "/v1/workspaces/11111111-1111-1111-1111-111111111111/connections/reads"
            ),
            Some(DirectExecKind::Create)
        );
        assert_eq!(
            direct_connection_exec_kind(
                "/v1/workspaces/11111111-1111-1111-1111-111111111111/connections/writes"
            ),
            Some(DirectExecKind::Create)
        );
        assert_eq!(
            direct_connection_exec_kind(
                "/v1/workspaces/11111111-1111-1111-1111-111111111111/connections/writes/exec-1/resume"
            ),
            Some(DirectExecKind::Resume)
        );
        assert_eq!(
            direct_connection_exec_kind(
                "/v1/workspaces/11111111-1111-1111-1111-111111111111/connections/executions/exec-1"
            ),
            None
        );
        assert_eq!(
            direct_exec_http_timeout(DirectExecKind::Create, None),
            Some(Duration::from_secs(150))
        );
        assert_eq!(
            direct_exec_http_timeout(DirectExecKind::Create, Some(br#"{"timeout": 60}"#)),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            direct_exec_http_timeout(DirectExecKind::Create, Some(br#"{"timeout": 0}"#)),
            Some(Duration::from_secs(31))
        );
        assert_eq!(
            direct_exec_http_timeout(DirectExecKind::Create, Some(br#"{"timeout": 600}"#)),
            Some(Duration::from_secs(630))
        );
        assert_eq!(
            direct_exec_http_timeout(DirectExecKind::Create, Some(br#"{"timeout": 9999}"#)),
            Some(Duration::from_secs(630))
        );
        assert_eq!(
            direct_exec_http_timeout(
                DirectExecKind::Create,
                Some(br#"{"run_in_background": true, "timeout": 600}"#)
            ),
            None
        );
        assert_eq!(
            direct_exec_http_timeout(
                DirectExecKind::Resume,
                Some(br#"{"run_in_background": true, "timeout": 300}"#)
            ),
            Some(Duration::from_secs(330))
        );
    }

    #[test]
    fn effective_timeout_keeps_request_timeout_for_background_exec_and_extends_sync() {
        let client = CtClient::with_request_timeout(
            "http://127.0.0.1:9".to_string(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
            Duration::from_secs(30),
        )
        .unwrap();
        let make_call = |path: &str| PublicCall {
            method: Method::Post,
            path: path.into(),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: None,
        };

        let reads_call = make_call("/v1/workspaces/test/connections/reads");
        assert_eq!(
            client.effective_timeout(
                &reads_call,
                Some(br#"{"run_in_background": true, "timeout": 600}"#)
            ),
            Duration::from_secs(30)
        );
        assert_eq!(
            client.effective_timeout(
                &reads_call,
                Some(br#"{"run_in_background": false, "timeout": 300}"#)
            ),
            Duration::from_secs(330)
        );

        let writes_call = make_call("/v1/workspaces/test/connections/writes");
        assert_eq!(
            client.effective_timeout(
                &writes_call,
                Some(br#"{"run_in_background": true, "timeout": 600}"#)
            ),
            Duration::from_secs(30)
        );
        assert_eq!(
            client.effective_timeout(
                &writes_call,
                Some(br#"{"run_in_background": false, "timeout": 300}"#)
            ),
            Duration::from_secs(330)
        );

        let resume_call = make_call("/v1/workspaces/test/connections/writes/exec-1/resume");
        assert_eq!(
            client.effective_timeout(&resume_call, Some(br#"{"timeout": 300}"#)),
            Duration::from_secs(330)
        );
    }

    #[tokio::test]
    async fn public_call_sends_surface_header_and_extends_direct_exec_timeout() {
        use wiremock::matchers::header;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/v1/workspaces/test/connections/reads"))
            .and(header("X-CloudThinker-Surface", "cli"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(json!({"id": "exec-1", "status": "succeeded"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = CtClient::with_request_timeout(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
            Duration::from_millis(50),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Post,
            path: "/v1/workspaces/test/connections/reads".into(),
            query: Vec::new(),
            body: BodyInput {
                raw: Some("{}".into()),
                fields: Vec::new(),
            },
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: None,
        };
        let reply = client.public_call(&call).await.unwrap();
        assert_eq!(reply.body.operation_status().unwrap().status, "succeeded");
    }

    #[tokio::test]
    async fn write_timeout_returns_ct_timeout_with_idempotency_key_warning() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/v1/workspaces/test/connections/writes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(json!({"id": "exec-2", "status": "succeeded"})),
            )
            .mount(&server)
            .await;

        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Post,
            path: "/v1/workspaces/test/connections/writes".into(),
            query: Vec::new(),
            body: BodyInput {
                raw: Some("{}".into()),
                fields: Vec::new(),
            },
            idempotency_key: Some("write-key-123".into()),
            if_match: None,
            all_pages: false,
            timeout: Some(Duration::from_millis(60)),
        };
        let err = client.public_call(&call).await.unwrap_err();
        assert!(matches!(err, CtError::Timeout(_)), "got {err:?}");
        let msg = err.to_string();
        assert!(msg.contains("write-key-123"), "{msg}");
        assert!(msg.contains("Do not retry blindly"), "{msg}");
        assert!(!msg.contains("HTTPS_PROXY"), "{msg}");
    }

    #[test]
    fn public_workspace_rejects_typo_instead_of_falling_back_to_active() {
        let store = Arc::new(MockTokenStore::new(Some(stored("tok", "ref"))));
        let client = CtClient::new("http://127.0.0.1:9", store).unwrap();
        let err = client
            .public_workspace(Some("staging-typo"))
            .unwrap_err();
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
        assert!(
            err.to_string().contains("not a valid workspace UUID"),
            "{err}"
        );
    }

    #[test]
    fn public_workspace_resolves_stored_name_and_never_falls_back_on_typo() {
        use crate::auth::store::TokenStore;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let prod_id = Uuid::from_u128(0x11);
        let staging_id = Uuid::from_u128(0x22);
        let store = Arc::new(crate::FileStore::new(path, "http://127.0.0.1:9"));
        let mut staging_tok = stored("staging-tok", "staging-ref");
        staging_tok.workspace_id = Some(staging_id);
        staging_tok.workspace_name = Some("Staging".into());
        store.save(&staging_tok).unwrap();
        let mut prod_tok = stored("prod-tok", "prod-ref");
        prod_tok.workspace_id = Some(prod_id);
        prod_tok.workspace_name = Some("Production".into());
        store.save(&prod_tok).unwrap();

        let client = CtClient::new("http://127.0.0.1:9", store).unwrap();
        assert_eq!(client.public_workspace(None).unwrap(), prod_id);
        assert_eq!(client.public_workspace(Some("Staging")).unwrap(), staging_id);
        assert_eq!(
            client
                .public_workspace(Some(&staging_id.to_string()))
                .unwrap(),
            staging_id
        );
        let err = client
            .public_workspace(Some("staging-typo"))
            .unwrap_err();
        assert!(matches!(err, CtError::Usage(_)), "got {err:?}");
        assert!(
            err.to_string().contains("not a valid workspace UUID"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn read_timeout_maps_to_ct_timeout_without_proxy_hint_or_write_warning() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/public/v1/workspaces/test/items"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(json!({"items": []})),
            )
            .mount(&server)
            .await;

        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored("fixture", "unused")))),
        )
        .unwrap();
        let call = PublicCall {
            method: Method::Get,
            path: "/v1/workspaces/test/items".into(),
            query: Vec::new(),
            body: BodyInput::default(),
            idempotency_key: None,
            if_match: None,
            all_pages: false,
            timeout: Some(Duration::from_millis(60)),
        };
        let err = client.public_call(&call).await.unwrap_err();
        assert!(matches!(err, CtError::Timeout(_)), "got {err:?}");
        let msg = err.to_string();
        assert!(!msg.contains("HTTPS_PROXY"), "{msg}");
        assert!(!msg.contains("Do not retry blindly"), "{msg}");
    }
}
