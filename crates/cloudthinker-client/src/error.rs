//! Typed errors for every wire + auth operation.
//!
//! The binary crate maps these onto stable exit codes (`engine/exit.rs`); keep
//! the variants coarse enough that the mapping stays a small table.

use std::time::Duration;

use cloudthinker_api::Error as ApiError;

use crate::net_error::{self, NetFailure};

/// Result alias used throughout the client crate.
pub type CtResult<T> = Result<T, CtError>;

/// Everything that can go wrong talking to the CloudThinker API.
#[derive(Debug, thiserror::Error)]
pub enum CtError {
    /// Authentication is missing, expired, or refresh failed — the user must
    /// run `cloudthinker login`.
    #[error("not authenticated: {0}")]
    Auth(String),

    /// Persisted credentials predate workspace-keyed storage or cannot be
    /// read. They are never migrated or used; a new login replaces them.
    #[error(
        "stored credentials are unreadable or use an obsolete format; run `{}`",
        crate::login_command(.origin)
    )]
    ObsoleteCredentials { origin: String },

    /// A structured API error carrying the HTTP status and safe backend
    /// message. The exit-code mapping keys off `status`.
    #[error("{}", api_line(*status, detail.as_deref()))]
    Api { status: u16, detail: Option<String> },

    /// A network / transport failure (DNS, firewall, proxy, TLS, timeout),
    /// already worded as one line saying what happened and what to do. The
    /// watch loop tolerates a bounded run of these before giving up.
    #[error("{0}")]
    Transport(String),

    /// The user gave an argument the client rejected before any request
    /// (e.g. an empty prompt) — maps to the usage exit code.
    #[error("{0}")]
    Usage(String),

    /// A client-imposed deadline (login wait or `chat --timeout`) elapsed.
    #[error("timed out: {0}")]
    Timeout(String),

    /// The user denied the consent screen during login.
    #[error("login was denied in the browser")]
    LoginDenied,

    /// A local token-store failure (credentials file unusable).
    #[error("token store error: {0}")]
    Store(String),

    /// Login PKCE / loopback plumbing failure.
    #[error("login failed: {0}")]
    Login(String),

    /// Local credentials were cleared, but one or more server sessions could
    /// not be revoked.
    #[error("logout incomplete: {0}")]
    Logout(String),

    /// The released `cloudthinker-agent` bundle could not be resolved,
    /// downloaded, verified, or installed. Distinct from `Transport` so a bad
    /// digest or a tampered archive never reads as a flaky network.
    #[error("agent install failed: {0}")]
    AgentInstall(String),

    /// A pinned probe tool could not be downloaded, verified, or unpacked.
    /// Kept distinct from `AgentInstall` because the source is a third-party
    /// release host, not the CloudThinker release channel, so the message must
    /// name the tool, not the agent.
    #[error("tool install failed: {0}")]
    ToolInstall(String),

    /// A response body that failed to parse into either the documented success
    /// or error shape — the server sent something we don't understand rather
    /// than the user giving bad input. Kept distinct from `Api` so scripts
    /// don't treat "server sent garbage" as "bad user input".
    #[error("malformed response: {0}")]
    Protocol(String),
}

impl CtError {
    /// True when the watch loop should count this toward its transient-error
    /// budget and keep polling, rather than aborting immediately.
    pub fn is_transport(&self) -> bool {
        matches!(self, CtError::Transport(_))
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            CtError::Transport(_) => true,
            CtError::Api { status, .. } => is_retryable_status(*status),
            _ => false,
        }
    }
}

/// Statuses whose `detail` is already the full user line.
fn api_line(status: u16, detail: Option<&str>) -> String {
    match (status, detail) {
        (402 | 403 | 407 | 429 | 500..=599, Some(line)) => line.to_owned(),
        (_, Some(note)) if note.starts_with(REQUEST_ID_NOTE) => {
            format!("API error {status} {note}")
        }
        (_, Some(detail)) => format!("API error {status}: {detail}"),
        (_, None) => format!("API error {status}"),
    }
}

const REQUEST_ID_NOTE: &str = "(request id:";

fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let id: String = headers
        .get("x-request-id")?
        .to_str()
        .ok()?
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        .take(64)
        .collect();
    (!id.is_empty()).then_some(id)
}

/// Fold a non-success response into the user line for its status, ending with
/// the server's request id when it sent one so a report can name the request.
fn status_error(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: Option<&serde_json::Value>,
) -> CtError {
    let error = match status_line(status, headers, body.and_then(error_message)) {
        CtError::Api { status, detail } => CtError::Api {
            status,
            detail: with_error_code(detail, body.and_then(error_code)),
        },
        other => other,
    };
    let Some(id) = request_id(headers) else {
        crate::cli_log::warn(&format!("API error {status}"));
        return error;
    };
    crate::cli_log::warn(&format!("API error {status} (request id: {id})"));
    match error {
        CtError::Api { status, detail } => CtError::Api {
            status,
            detail: Some(match detail {
                Some(line) => format!("{line} {REQUEST_ID_NOTE} {id})"),
                None => format!("{REQUEST_ID_NOTE} {id})"),
            }),
        },
        other => other,
    }
}

fn status_line(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    detail: Option<String>,
) -> CtError {
    let skew = net_error::clock_skew_note(headers);
    match status {
        401 => CtError::Api {
            status,
            detail: skew,
        },
        402 => CtError::Api {
            status,
            detail: Some(detail.unwrap_or_else(|| {
                "Your organization is out of credits. Add credits or turn on Pay-As-You-Go in Billing, then try again.".into()
            })),
        },
        407 => CtError::Api {
            status,
            detail: Some(
                NetFailure::ProxyAuth {
                    proxy: net_error::http_proxy_label(),
                }
                .to_string(),
            ),
        },
        429 => CtError::Api {
            status,
            detail: Some(net_error::rate_limit_line(crate::retry::retry_after(
                headers,
            ))),
        },
        501..=599 if detail.is_some() => CtError::Api { status, detail },
        500..=599 => CtError::Api {
            status,
            detail: Some(net_error::server_error_line(status)),
        },
        _ => CtError::Api { status, detail },
    }
}

/// Seconds a 429 asks us to wait, only when short enough to wait out here.
pub(crate) fn short_rate_limit_wait(error: &ApiError<()>) -> Option<Duration> {
    let headers = match error {
        ApiError::UnexpectedResponse(response) if response.status().as_u16() == 429 => {
            response.headers()
        }
        ApiError::ErrorResponse(response) if response.status().as_u16() == 429 => {
            response.headers()
        }
        _ => return None,
    };
    let wait = crate::retry::retry_after(headers).unwrap_or(Duration::from_secs(1));
    (wait <= RATE_LIMIT_WAIT_CAP).then_some(wait)
}

const RATE_LIMIT_WAIT_CAP: Duration = Duration::from_secs(10);

fn host_of(url: Option<&url::Url>, origin: &str) -> String {
    url.and_then(|u| u.host_str().map(str::to_owned))
        .or_else(|| {
            url::Url::parse(origin)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "the server".into())
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

/// Parse safe human text from a current or legacy API error body.
///
/// Current responses use `error.message`. Legacy `detail` may be a string or a
/// validation array; validation messages are flattened to one line.
pub(crate) fn parse_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    error_message(&value)
}

pub(crate) fn parse_coded_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    with_error_code(error_message(&value), error_code(&value))
}

fn error_code(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 128
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        })
}

fn with_error_code(message: Option<String>, code: Option<&str>) -> Option<String> {
    match (message, code) {
        (Some(message), Some(code)) => Some(format!("{message} [code: {code}]")),
        (None, Some(code)) => Some(format!("Request failed [code: {code}]")),
        (message, None) => message,
    }
}

fn error_message(value: &serde_json::Value) -> Option<String> {
    if let Some(message) = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(|message| message.as_str())
        .filter(|message| !message.trim().is_empty())
    {
        return Some(message.to_string());
    }
    let detail = value.get("detail")?;
    match detail {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            let msgs: Vec<String> = items
                .iter()
                .filter_map(|item| item.get("msg").and_then(|m| m.as_str()))
                .map(str::to_string)
                .collect();
            if msgs.is_empty() {
                None
            } else {
                Some(msgs.join("; "))
            }
        }
        _ => None,
    }
}

/// Convert a generated-client error into a `CtError`.
///
/// Generic HTTP failures stay `UnexpectedResponse` so their status remains
/// available while old servers may still return detail-only bodies. Reading
/// that response body makes this conversion async. `origin` names the server
/// when the error itself carries no URL.
pub(crate) async fn to_ct_error_at<E>(err: ApiError<E>, origin: &str) -> CtError {
    match err {
        ApiError::ErrorResponse(rv) => status_error(rv.status().as_u16(), rv.headers(), None),
        ApiError::UnexpectedResponse(resp) => {
            let status = resp.status().as_u16();
            let host = host_of(Some(resp.url()), origin);
            let headers = resp.headers().clone();
            let body = resp.bytes().await.unwrap_or_default();
            let is_page = net_error::is_web_page(&headers) || net_error::body_is_web_page(&body);
            if status != 407 && status < 500 && is_page {
                return CtError::Transport(NetFailure::web_page(&host).to_string());
            }
            let envelope = serde_json::from_slice(&body).ok();
            status_error(status, &headers, envelope.as_ref())
        }
        ApiError::InvalidResponsePayload(body, parse_err) => {
            if net_error::body_is_web_page(&body) {
                return CtError::Transport(
                    NetFailure::web_page(&host_of(None, origin)).to_string(),
                );
            }
            CtError::Protocol(format!("unreadable response body: {parse_err}"))
        }
        ApiError::CommunicationError(e)
        | ApiError::ResponseBodyError(e)
        | ApiError::InvalidUpgrade(e) => transport_error(&e),
        ApiError::InvalidRequest(s) | ApiError::Custom(s) => CtError::Transport(s),
    }
}

pub(crate) async fn to_ct_error(err: ApiError<()>) -> CtError {
    to_ct_error_at(err, "").await
}

/// Word a failed request as one line saying what happened and what to do.
pub(crate) fn transport_error(error: &reqwest::Error) -> CtError {
    CtError::Transport(NetFailure::classify(error).to_string())
}
