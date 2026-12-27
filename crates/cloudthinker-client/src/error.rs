use std::time::Duration;

use cloudthinker_api::Error as ApiError;

use crate::net_error::{self, NetFailure};

pub type CtResult<T> = Result<T, CtError>;

#[derive(Debug, thiserror::Error)]
pub enum CtError {
    #[error("not authenticated: {0}")]
    Auth(String),

    #[error(
        "stored credentials are unreadable or use an obsolete format; run `{}`",
        crate::login_command(.origin)
    )]
    ObsoleteCredentials { origin: String },

    #[error("{}", api_line(*status, detail.as_deref()))]
    Api { status: u16, detail: Option<String> },

    #[error("{0}")]
    WorkspaceAccess(String),

    #[error("{0}")]
    WorkerAddress(String),

    #[error("{0}")]
    WorkerEnrollment(String),

    #[error("{0}")]
    Transport(String),

    #[error("{0}")]
    Usage(String),

    #[error("timed out: {0}")]
    Timeout(String),

    #[error("login was denied in the browser")]
    LoginDenied,

    #[error("token store error: {0}")]
    Store(String),

    #[error("login failed: {0}")]
    Login(String),

    #[error("logout incomplete: {0}")]
    Logout(String),

    #[error("agent install failed: {0}")]
    AgentInstall(String),

    #[error("tool install failed: {0}")]
    ToolInstall(String),

    #[error("{0}")]
    Redirect(String),

    #[error("malformed response: {0}")]
    Protocol(String),
}

impl CtError {
    pub fn is_transport(&self) -> bool {
        matches!(self, CtError::Transport(_))
    }

    pub fn has_code(&self, code: &str) -> bool {
        matches!(self, CtError::Api { detail: Some(detail), .. } if detail.contains(&code_tag(code)))
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            CtError::Transport(_) => true,
            CtError::Api { status, .. } => is_retryable_status(*status),
            _ => false,
        }
    }
}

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

pub const REPORT_FAILURE_HINT: &str = " If it keeps failing, run `cloudthinker doctor --report`.";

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

fn status_error(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: Option<&serde_json::Value>,
) -> CtError {
    let message = body.and_then(|value| {
        let message = error_message(value)?;
        Some(with_next_step(status, value, message))
    });
    let error = match status_line(status, headers, message) {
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

fn with_next_step(status: u16, body: &serde_json::Value, message: String) -> String {
    if error_code(body) == Some("EXECUTOR_ASSIGNMENTS_ACTIVE") {
        return match attached_work(body) {
            Some(work) => format!("{message} {work}"),
            None => message,
        };
    }
    let is_final = body
        .pointer("/error/retryable")
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    if status < 500 || is_final {
        return message;
    }
    let stop = if message.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    if message.to_lowercase().contains("try again") {
        if message.contains("doctor --report") {
            return message;
        }
        return format!("{message}{stop}{REPORT_FAILURE_HINT}");
    }
    format!("{message}{stop} Try again in a minute.{REPORT_FAILURE_HINT}")
}

fn attached_work(body: &serde_json::Value) -> Option<String> {
    const SHOWN: usize = 5;
    let status = body.pointer("/error/context/removal_status")?;
    let total = status.get("blocker_count")?.as_u64()?;
    let blockers = status.get("blockers")?.as_array()?;
    let hidden_in_page = blockers
        .iter()
        .filter(|blocker| {
            blocker
                .get("restricted")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
        .count() as u64;
    let has_restricted = hidden_in_page > 0;
    let unreturned = total.saturating_sub(blockers.len() as u64);
    let maybe_restricted = has_restricted || unreturned > 0;
    let has_stoppable = blockers.iter().any(|blocker| {
        blocker
            .get("restricted")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
            && blocker
                .get("can_cancel")
                .and_then(serde_json::Value::as_bool)
                != Some(false)
    });
    let has_unstoppable = blockers.iter().any(|blocker| {
        blocker
            .get("restricted")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
            && blocker
                .get("can_cancel")
                .and_then(serde_json::Value::as_bool)
                == Some(false)
    });
    let named: Vec<String> = blockers
        .iter()
        .filter_map(|blocker| {
            let title = blocker.get("title")?.as_str()?;
            let state = blocker.get("state").and_then(serde_json::Value::as_str);
            Some(match state {
                Some(state) => format!("\"{title}\" ({state})"),
                None => format!("\"{title}\""),
            })
        })
        .take(SHOWN)
        .collect();
    let rest = total.saturating_sub(named.len() as u64);
    let list = match (named.is_empty(), rest) {
        (true, 0) => return None,
        (true, _) if hidden_in_page > 0 && unreturned > 0 => {
            let unseen = rest.saturating_sub(unreturned);
            format!("{unseen} you cannot see, and {unreturned} more")
        }
        (true, rest) => format!("{rest} you cannot see"),
        (false, 0) => named.join(", "),
        (false, rest) => format!("{}, and {rest} more", named.join(", ")),
    };
    let next = if named.is_empty() {
        if hidden_in_page > 0 && unreturned > 0 {
            "Check the removal dialog under Settings > Sandboxes, or ask a workspace admin to stop runs you cannot see."
        } else {
            "Ask a workspace admin to stop them from the removal dialog under Settings > Sandboxes."
        }
    } else if !has_stoppable && has_unstoppable {
        "Wait for them to finish in the removal dialog under Settings > Sandboxes, or ask a workspace admin to stop runs you cannot stop."
    } else if maybe_restricted || has_unstoppable {
        "Stop the ones you can from the removal dialog under Settings > Sandboxes, or ask a workspace admin to stop the others."
    } else {
        "Stop them from the removal dialog under Settings > Sandboxes."
    };
    Some(format!("Still attached: {list}. {next}"))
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
        403 => CtError::Api {
            status,
            detail: Some(detail.unwrap_or_else(|| FORBIDDEN_FALLBACK.into())),
        },
        501..=599 if detail.is_some() => CtError::Api { status, detail },
        500..=599 => CtError::Api {
            status,
            detail: Some(net_error::server_error_line(status)),
        },
        _ => CtError::Api { status, detail },
    }
}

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

pub(crate) fn parse_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    error_message(&value)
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

const WORKSPACE_ACCESS_CODES: [&str; 1] = ["auth_refresh_workspace_access_denied"];

const WORKSPACE_ACCESS_REASONS: [&str; 2] =
    ["Unauthorized workspace access", "No access to workspace"];

pub(crate) const FORBIDDEN_FALLBACK: &str = "The server refused this request (403).";

pub(crate) fn is_workspace_access_refusal(detail: &str) -> bool {
    match detail
        .split_once("[code: ")
        .and_then(|(_, rest)| rest.split_once(']'))
    {
        Some((code, _)) if code != "forbidden" => WORKSPACE_ACCESS_CODES.contains(&code),
        _ => WORKSPACE_ACCESS_REASONS
            .iter()
            .any(|reason| detail.starts_with(reason)),
    }
}

pub(crate) fn reference_suffix(detail: &str) -> &str {
    [" [code: ", " (request id:"]
        .iter()
        .filter_map(|marker| detail.find(marker))
        .min()
        .map_or("", |start| &detail[start..])
}

fn code_tag(code: &str) -> String {
    format!("[code: {code}]")
}

fn with_error_code(message: Option<String>, code: Option<&str>) -> Option<String> {
    match (message, code) {
        (Some(message), Some(code)) => Some(format!("{message} {}", code_tag(code))),
        (None, Some(code)) => Some(format!("Request failed {}", code_tag(code))),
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

fn refusal(status: u16, headers: &reqwest::header::HeaderMap, body: &[u8], host: &str) -> CtError {
    let is_page = net_error::is_web_page(headers) || net_error::body_is_web_page(body);
    if status != 407 && status < 500 && is_page {
        return CtError::Transport(NetFailure::web_page(host).to_string());
    }
    let envelope = serde_json::from_slice(body).ok();
    status_error(status, headers, envelope.as_ref())
}

pub(crate) fn reply_error(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &[u8],
    origin: &str,
) -> CtError {
    refusal(status, headers, body, &host_of(None, origin))
}

pub(crate) async fn to_ct_error_at<E>(err: ApiError<E>, origin: &str) -> CtError {
    match err {
        ApiError::ErrorResponse(rv) => status_error(rv.status().as_u16(), rv.headers(), None),
        ApiError::UnexpectedResponse(resp) => {
            let status = resp.status().as_u16();
            let host = host_of(Some(resp.url()), origin);
            let headers = resp.headers().clone();
            let body = resp.bytes().await.unwrap_or_default();
            refusal(status, &headers, &body, &host)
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

pub(crate) fn transport_error(error: &reqwest::Error) -> CtError {
    CtError::Transport(NetFailure::classify(error).to_string())
}
