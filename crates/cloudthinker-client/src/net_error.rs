use std::error::Error as StdError;
use std::fmt;
use std::io::ErrorKind;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustls::CertificateError;

const SKEW_LIMIT_SECS: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    TimedOut,
    Refused,
    NoRoute,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Why::TimedOut => "connection timed out",
            Why::Refused => "connection refused",
            Why::NoRoute => "no route to host",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NetFailure {
    Dns {
        host: String,
        proxy: bool,
    },
    Connect {
        host: String,
        port: u16,
        why: Why,
        proxy: bool,
    },
    ProxyRefused {
        proxy: String,
    },
    ProxyAuth {
        proxy: String,
    },
    UnknownCa {
        host: String,
        bundle: String,
    },
    NoRoots {
        tried: String,
    },
    CertTime {
        host: String,
        now: String,
    },
    CertInvalid {
        host: String,
        reason: String,
    },
    Handshake {
        host: String,
        reason: String,
    },
    Timeout {
        host: String,
    },
    WebPage {
        host: String,
    },
    Other(String),
}

impl fmt::Display for NetFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dns { host, proxy: false } => write!(
                f,
                "Cannot find {host} (DNS lookup failed). Check the URL and this server's DNS settings, or set HTTPS_PROXY."
            ),
            Self::Dns { host, proxy: true } => write!(
                f,
                "Cannot find the proxy {host} (DNS lookup failed). Check the proxy name in HTTPS_PROXY."
            ),
            Self::Connect {
                host,
                port,
                why,
                proxy: false,
            } => write!(
                f,
                "Cannot reach {host}:{port} ({why}). Allow outbound HTTPS to {host}:{port} or set HTTPS_PROXY."
            ),
            Self::Connect {
                host,
                port,
                why,
                proxy: true,
            } => write!(
                f,
                "Cannot reach the proxy {host}:{port} ({why}). Check HTTPS_PROXY and that the proxy is running."
            ),
            Self::ProxyRefused { proxy } => write!(
                f,
                "The proxy {proxy} refused the connection. Check HTTPS_PROXY and that the proxy allows this host."
            ),
            Self::ProxyAuth { proxy } => write!(
                f,
                "The proxy {proxy} needs a username and password. Put them in HTTPS_PROXY as http://user:pass@host:port."
            ),
            Self::UnknownCa { host, bundle } => write!(
                f,
                "The certificate for {host} is issued by an unknown CA; your network may replace certificates (TLS inspection). Add your company CA with SSL_CERT_FILE=/path/ca.pem (trusted CAs came from {bundle})."
            ),
            Self::NoRoots { tried } => write!(
                f,
                "No trusted CA certificates were found (tried {tried}). Install your system CA bundle or set SSL_CERT_FILE=/path/ca.pem."
            ),
            Self::CertTime { host, now } => write!(
                f,
                "The certificate for {host} is not valid at this server's time ({now}); check the clock (NTP)."
            ),
            Self::CertInvalid { host, reason } => write!(
                f,
                "The certificate for {host} was rejected ({reason}). Check the URL, or add your company CA with SSL_CERT_FILE=/path/ca.pem."
            ),
            Self::Handshake { host, reason } => write!(
                f,
                "The secure connection to {host} failed ({reason}). A network device may be blocking modern TLS; try another network or set HTTPS_PROXY."
            ),
            Self::Timeout { host } => write!(
                f,
                "{host} did not answer before the request timeout."
            ),
            Self::WebPage { host } => write!(
                f,
                "Got a web page instead of a CloudThinker response from {host}; you may need to sign in to your network or proxy."
            ),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl NetFailure {
    pub(crate) fn web_page(host: &str) -> Self {
        Self::WebPage {
            host: host.to_owned(),
        }
    }

    pub(crate) fn classify(error: &reqwest::Error) -> Self {
        let url = error.url();
        let host = url
            .and_then(|u| u.host_str())
            .unwrap_or("the server")
            .to_owned();
        let port = url.and_then(|u| u.port_or_known_default()).unwrap_or(443);
        let proxy = url.and_then(env_proxy);
        let seen = walk(error);

        if seen.proxy_auth {
            return Self::ProxyAuth {
                proxy: proxy_name(proxy.as_ref()),
            };
        }
        if seen.tunnel {
            return Self::ProxyRefused {
                proxy: proxy_name(proxy.as_ref()),
            };
        }
        if let Some(cert) = seen.cert {
            return Self::from_cert(cert, &host);
        }
        if let Some(text) = seen.cert_text {
            return Self::from_cert_text(&text, &host);
        }
        if seen.tls_other.is_some() || seen.no_roots {
            return match seen.tls_other {
                Some(reason) if !seen.no_roots => Self::Handshake { host, reason },
                _ => Self::NoRoots {
                    tried: crate::tls::ca_paths_tried(),
                },
            };
        }
        let via = proxy.as_ref().filter(|_| error.is_connect());
        let (target, target_port) = via.map_or((host.clone(), port), |p| (p.host.clone(), p.port));
        if seen.dns {
            return Self::Dns {
                host: target,
                proxy: via.is_some(),
            };
        }
        if error.is_timeout() && !error.is_connect() {
            return Self::Timeout { host };
        }
        let why = match seen.kind {
            Some(ErrorKind::ConnectionRefused) => Some(Why::Refused),
            Some(ErrorKind::TimedOut) => Some(Why::TimedOut),
            Some(ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable) => Some(Why::NoRoute),
            _ if error.is_connect() && error.is_timeout() => Some(Why::TimedOut),
            _ => None,
        };
        if let Some(why) = why {
            return Self::Connect {
                host: target,
                port: target_port,
                why,
                proxy: via.is_some(),
            };
        }
        if error.is_timeout() {
            return Self::Timeout { host };
        }
        Self::Other(format!(
            "Network error talking to {host}: {}",
            root_cause(error)
        ))
    }

    fn from_cert_text(text: &str, host: &str) -> Self {
        let text = text.to_lowercase();
        let cert = if text.contains("revocation") {
            CertificateError::BadEncoding
        } else if text.contains("unknownissuer") || text.contains("unknown issuer") {
            CertificateError::UnknownIssuer
        } else if text.contains("expired") {
            CertificateError::Expired
        } else if text.contains("notvalidyet") || text.contains("not valid yet") {
            CertificateError::NotValidYet
        } else if text.contains("notvalidforname") || text.contains("not valid for name") {
            CertificateError::NotValidForName
        } else {
            CertificateError::BadEncoding
        };
        Self::from_cert(&cert, host)
    }

    fn from_cert(cert: &CertificateError, host: &str) -> Self {
        let host = host.to_owned();
        match cert {
            CertificateError::UnknownIssuer if crate::tls::roots_loaded() == 0 => Self::NoRoots {
                tried: crate::tls::ca_paths_tried(),
            },
            CertificateError::UnknownIssuer => Self::UnknownCa {
                host,
                bundle: crate::tls::ca_source(),
            },
            CertificateError::Expired
            | CertificateError::ExpiredContext { .. }
            | CertificateError::NotValidYet
            | CertificateError::NotValidYetContext { .. } => Self::CertTime {
                host,
                now: Utc::now().format("%Y-%m-%d %H:%M UTC").to_string(),
            },
            other => Self::CertInvalid {
                host,
                reason: other_name(other),
            },
        }
    }
}

fn other_name(cert: &CertificateError) -> String {
    match cert {
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "it does not match the host name".into()
        }
        CertificateError::Revoked => "it was revoked".into(),
        _ => "it could not be verified".into(),
    }
}

#[derive(Default)]
struct Seen<'a> {
    kind: Option<ErrorKind>,
    cert: Option<&'a CertificateError>,
    tls_other: Option<String>,
    cert_text: Option<String>,
    no_roots: bool,
    dns: bool,
    tunnel: bool,
    proxy_auth: bool,
}

fn walk<'a>(error: &'a (dyn StdError + 'static)) -> Seen<'a> {
    let mut seen = Seen::default();
    let mut link: Option<&'a (dyn StdError + 'static)> = Some(error);
    while let Some(err) = link {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            seen.kind.get_or_insert(io.kind());
            if let Some(inner) = io.get_ref() {
                note_tls(inner, &mut seen);
            }
        }
        note_tls(err, &mut seen);
        let text = err.to_string();
        if seen.cert.is_none() && text.starts_with("invalid peer certificate") {
            seen.cert_text = Some(text.clone());
        }
        if text == "dns error" {
            seen.dns = true;
        }
        if text.contains("proxy authorization required") {
            seen.proxy_auth = true;
        } else if matches!(
            text.as_str(),
            "tunnel error: unsuccessful"
                | "tunnel error: unexpected end of file"
                | "tunnel error: proxy response headers too long"
        ) {
            seen.tunnel = true;
        }
        link = err.source();
    }
    seen
}

fn note_tls<'a>(err: &'a (dyn StdError + 'static), seen: &mut Seen<'a>) {
    let Some(tls) = err.downcast_ref::<rustls::Error>() else {
        return;
    };
    match tls {
        rustls::Error::InvalidCertificate(cert) => seen.cert = Some(cert),
        other => seen.tls_other = Some(other.to_string()),
    }
}

fn root_cause(error: &(dyn StdError + 'static)) -> String {
    let mut last = error.to_string();
    let mut link = error.source();
    while let Some(err) = link {
        last = err.to_string();
        link = err.source();
    }
    last
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyAddr {
    pub(crate) host: String,
    pub(crate) port: u16,
}

fn proxy_name(proxy: Option<&ProxyAddr>) -> String {
    proxy.map_or_else(
        || "from HTTPS_PROXY".into(),
        |p| format!("{}:{}", p.host, p.port),
    )
}

fn env_var(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .filter(|value| !value.trim().is_empty())
}

pub(crate) fn env_proxy(target: &url::Url) -> Option<ProxyAddr> {
    let host = target.host_str()?;
    if let Some(no_proxy) = env_var(&["NO_PROXY", "no_proxy"])
        && no_proxy.split(',').map(str::trim).any(|entry| {
            let entry = entry.trim_start_matches('.');
            entry == "*" || host == entry || host.ends_with(&format!(".{entry}"))
        })
    {
        return None;
    }
    let raw = if target.scheme() == "https" {
        env_var(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])
    } else {
        env_var(&["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"])
    }?;
    let parsed = url::Url::parse(&raw)
        .or_else(|_| url::Url::parse(&format!("http://{raw}")))
        .ok()?;
    Some(ProxyAddr {
        host: parsed.host_str()?.to_owned(),
        port: parsed.port_or_known_default()?,
    })
}

pub(crate) fn clock_skew_note(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let date = headers.get(reqwest::header::DATE)?.to_str().ok()?;
    let server = DateTime::parse_from_rfc2822(date).ok()?.with_timezone(&Utc);
    let secs = (Utc::now() - server).num_seconds();
    (secs.abs() > SKEW_LIMIT_SECS).then(|| {
        format!(
            "This server's clock is off by {} min; fix NTP.",
            secs.abs() / 60
        )
    })
}

pub(crate) fn is_web_page(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html"))
}

pub(crate) fn body_is_web_page(body: &[u8]) -> bool {
    let head = &body[..body.len().min(256)];
    let head = String::from_utf8_lossy(head)
        .trim_start()
        .to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

pub(crate) fn rate_limit_line(retry_after: Option<Duration>) -> String {
    let wait = retry_after.map_or_else(
        || "a minute".to_owned(),
        |d| format!("{} s", d.as_secs().max(1)),
    );
    format!("CloudThinker is rate-limiting this account; wait {wait} and try again.")
}

pub(crate) fn server_error_line(status: u16) -> String {
    format!(
        "CloudThinker had a server error (HTTP {status}); try again in a minute.{}",
        crate::error::REPORT_FAILURE_HINT
    )
}

pub(crate) fn http_proxy_label() -> String {
    let probe = url::Url::parse("http://proxy.probe.invalid/").ok();
    proxy_name(probe.as_ref().and_then(env_proxy).as_ref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxySetting {
    pub(crate) name: &'static str,
    pub(crate) shown: String,
    pub(crate) readable: bool,
}

pub(crate) fn proxy_settings() -> Vec<ProxySetting> {
    ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .into_iter()
        .filter_map(|name| {
            let value = env_var(&[name, &name.to_ascii_lowercase()])?;
            if name == "NO_PROXY" {
                return Some(ProxySetting {
                    name,
                    shown: value,
                    readable: true,
                });
            }
            let parsed = url::Url::parse(&value)
                .or_else(|_| url::Url::parse(&format!("http://{value}")))
                .ok()
                .and_then(|u| {
                    Some((
                        u.scheme().to_owned(),
                        u.host_str()?.to_owned(),
                        u.port_or_known_default()?,
                        !u.username().is_empty(),
                    ))
                });
            Some(match parsed {
                Some((scheme, host, port, auth)) => ProxySetting {
                    name,
                    shown: format!(
                        "{scheme}://{host}:{port}{}",
                        if auth { " (credentials hidden)" } else { "" }
                    ),
                    readable: true,
                },
                None => ProxySetting {
                    name,
                    shown: "(not a valid URL)".into(),
                    readable: false,
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::test_support::{MockTokenStore, stored};
    use crate::{CtClient, CtError};

    const WHOAMI: &str = "/api/v1/cli/whoami";

    async fn whoami_error(response: ResponseTemplate, expected_calls: u64) -> CtError {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WHOAMI))
            .respond_with(response)
            .expect(expected_calls)
            .mount(&server)
            .await;
        let store = Arc::new(MockTokenStore::read_only(Some(stored("live", "refresh"))));
        CtClient::new(server.uri(), store)
            .unwrap()
            .whoami()
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_401_says_the_login_expired_and_how_to_sign_in() {
        let error = whoami_error(ResponseTemplate::new(401), 1).await;

        assert!(
            matches!(&error, CtError::Auth(line) if line.starts_with("Your login expired or was revoked. Run `cloudthinker login")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_401_from_a_skewed_clock_adds_the_ntp_hint() {
        let error = whoami_error(
            ResponseTemplate::new(401).insert_header("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
            1,
        )
        .await;

        assert!(error.to_string().contains("clock is off by"), "{error}");
        assert!(error.to_string().contains("fix NTP"), "{error}");
    }

    #[tokio::test]
    async fn a_workspace_access_403_names_the_workspace_and_the_flag_to_switch() {
        let error = whoami_error(
            ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "code": "auth_refresh_workspace_access_denied",
                    "message": "No access to the specified workspace"
                }
            })),
            1,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "You do not have access to this workspace (00000000-0000-0000-0000-000000000001). Ask a workspace admin to add you, or set CLOUDTHINKER_TOKEN to a token for that workspace. [code: auth_refresh_workspace_access_denied]"
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WHOAMI))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "code": "auth_refresh_workspace_access_denied",
                    "message": "No access to the specified workspace"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let stored_error = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::new(Some(stored("live", "refresh")))),
        )
        .unwrap()
        .whoami()
        .await
        .unwrap_err();
        assert_eq!(
            stored_error.to_string(),
            "You do not have access to this workspace (00000000-0000-0000-0000-000000000001). Ask a workspace admin to add you, or pick another with --workspace. [code: auth_refresh_workspace_access_denied]"
        );
    }

    #[tokio::test]
    async fn a_permission_403_keeps_the_server_reason() {
        let error = whoami_error(
            ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {
                    "code": "insufficient_permissions",
                    "message": "You don't have permission to do that. Ask a workspace admin."
                }
            })),
            1,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "You don't have permission to do that. Ask a workspace admin. [code: insufficient_permissions]"
        );
    }

    #[tokio::test]
    async fn a_403_without_a_reason_says_the_server_refused_it() {
        let error = whoami_error(ResponseTemplate::new(403), 1).await;

        assert_eq!(error.to_string(), "The server refused this request (403).");
    }

    #[tokio::test]
    async fn a_403_with_only_a_request_id_keeps_the_refusal_line() {
        let error = whoami_error(
            ResponseTemplate::new(403).insert_header("x-request-id", "req-9"),
            1,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "The server refused this request (403). (request id: req-9)"
        );
    }

    #[tokio::test]
    async fn a_short_429_is_retried_once_then_reported_with_the_wait() {
        let error = whoami_error(
            ResponseTemplate::new(429).insert_header("Retry-After", "0"),
            2,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "CloudThinker is rate-limiting this account; wait 1 s and try again."
        );
    }

    #[tokio::test]
    async fn a_long_429_is_reported_at_once_without_waiting() {
        let error = whoami_error(
            ResponseTemplate::new(429).insert_header("Retry-After", "120"),
            1,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "CloudThinker is rate-limiting this account; wait 120 s and try again."
        );
    }

    #[tokio::test]
    async fn a_5xx_is_a_server_error_not_an_unreachable_network() {
        let error = whoami_error(ResponseTemplate::new(503), 1).await;

        assert_eq!(
            error.to_string(),
            "CloudThinker had a server error (HTTP 503); try again in a minute. If it keeps failing, run `cloudthinker doctor --report`."
        );
        assert!(matches!(error, CtError::Api { status: 503, .. }));
    }

    #[tokio::test]
    async fn a_5xx_with_a_server_message_shows_that_message_and_code() {
        let body = r#"{"error":{"code":"cli_conversation_search_disabled","message":"Conversation search is turned off on this CloudThinker instance. Ask an administrator to turn it on.","retryable":false}}"#;
        let error = whoami_error(
            ResponseTemplate::new(503).set_body_raw(body, "application/json"),
            1,
        )
        .await;

        assert_eq!(
            error.to_string(),
            "Conversation search is turned off on this CloudThinker instance. Ask an administrator to turn it on. [code: cli_conversation_search_disabled]"
        );
    }

    #[tokio::test]
    async fn an_html_page_from_a_captive_portal_is_named_as_such() {
        let error = whoami_error(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/html")
                .set_body_string("<html><body>Sign in to Wi-Fi</body></html>"),
            1,
        )
        .await;

        assert!(
            error
                .to_string()
                .starts_with("Got a web page instead of a CloudThinker response from 127.0.0.1;")
                && error
                    .to_string()
                    .ends_with("sign in to your network or proxy."),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_html_error_page_from_a_proxy_is_named_as_such() {
        let error = whoami_error(
            ResponseTemplate::new(403)
                .insert_header("Content-Type", "text/html; charset=utf-8")
                .set_body_string("<!DOCTYPE html><title>Blocked</title>"),
            1,
        )
        .await;

        assert!(
            error.to_string().starts_with("Got a web page instead"),
            "{error}"
        );
    }
}
