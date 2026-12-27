use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Semaphore;

const MAX_HEAD: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CONNECTIONS: usize = 512;
const RELOAD_INTERVAL: Duration = Duration::from_secs(1);
const MAX_ALLOWLIST_BYTES: usize = 1024 * 1024;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

pub type ResolveFuture = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
pub type Resolver = Arc<dyn Fn(String, u16) -> ResolveFuture + Send + Sync>;
pub type AddressPolicy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

pub fn system_resolver() -> Resolver {
    Arc::new(|host, port| {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host.as_str(), port))
                .await?
                .collect())
        })
    })
}

pub fn public_address_policy() -> AddressPolicy {
    Arc::new(is_public_ip)
}

pub struct ProxyConfig {
    pub allowlist_file: PathBuf,
    pub allowed_ports: BTreeSet<u16>,
    pub resolver: Resolver,
    pub address_allowed: AddressPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Exact(String),
    Suffix(String),
}

impl Pattern {
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim().to_ascii_lowercase();
        let line = line.strip_suffix('.').unwrap_or(&line);
        if let Some(rest) = line.strip_prefix("*.") {
            is_dns_name(rest).then(|| Pattern::Suffix(rest.to_string()))
        } else {
            is_dns_name(line).then(|| Pattern::Exact(line.to_string()))
        }
    }

    pub fn matches(&self, host: &str) -> bool {
        match self {
            Pattern::Exact(name) => host == name,
            Pattern::Suffix(base) => host
                .strip_suffix(base.as_str())
                .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.')),
        }
    }
}

pub fn parse_allowlist(text: &str) -> Vec<Pattern> {
    let mut warned = false;
    let mut patterns = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match Pattern::parse(line) {
            Some(pattern) => patterns.push(pattern),
            None if !warned => {
                warned = true;
                eprintln!("egress-proxy: skipping invalid allowlist entries");
            }
            None => {}
        }
    }
    patterns
}

pub fn allowlist_matches(patterns: &[Pattern], host: &str) -> bool {
    patterns.iter().any(|pattern| pattern.matches(host))
}

#[derive(Debug, PartialEq, Eq)]
pub enum HostError {
    IpLiteral,
    Invalid,
}

pub fn normalize_host(raw: &str) -> Result<String, HostError> {
    let mut host = raw.to_ascii_lowercase();
    if let Some(stripped) = host.strip_suffix('.') {
        host = stripped.to_string();
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        host = inner.to_string();
    }
    if host.parse::<IpAddr>().is_ok() || looks_like_ipv4(&host) || host.contains(':') {
        return Err(HostError::IpLiteral);
    }
    if !is_dns_name(&host) {
        return Err(HostError::Invalid);
    }
    Ok(host)
}

fn looks_like_ipv4(host: &str) -> bool {
    host.rsplit('.')
        .find(|label| !label.is_empty())
        .is_some_and(|last| parse_inet_number(last).is_some())
}

fn parse_inet_number(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x") {
        return if hex.is_empty() {
            Some(0)
        } else {
            u64::from_str_radix(hex, 16).ok()
        };
    }
    if part.len() > 1 && part.starts_with('0') {
        return u64::from_str_radix(&part[1..], 8).ok();
    }
    part.parse::<u64>().ok()
}

fn is_dns_name(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }
    host.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    })
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn in_v4(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(net)) & mask
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    const BLOCKED: [([u8; 4], u32); 14] = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([100, 64, 0, 0], 10),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 2, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([224, 0, 0, 0], 4),
        ([240, 0, 0, 0], 4),
    ];
    !BLOCKED.iter().any(|(net, prefix)| in_v4(ip, *net, *prefix))
}

fn in_v6(ip: Ipv6Addr, net: Ipv6Addr, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    u128::from(ip) & mask == u128::from(net) & mask
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if in_v6(ip, Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96) {
        let [.., a, b, c, d] = ip.octets();
        return is_public_v4(Ipv4Addr::new(a, b, c, d));
    }
    if !in_v6(ip, Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3) {
        return false;
    }
    let blocked: [(Ipv6Addr, u32); 4] = [
        (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
        (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
        (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
        (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    ];
    !blocked.iter().any(|(net, prefix)| in_v6(ip, *net, *prefix))
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    len: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: std::time::SystemTime,
    len: u64,
}

fn file_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            len: meta.len(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileStamp {
            modified: meta.modified().ok()?,
            len: meta.len(),
        })
    }
}

fn open_allowlist_file(path: &std::path::Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
        options.custom_flags(flags.bits().cast_signed());
    }
    options.open(path)
}

enum ReloadOutcome {
    Unchanged,
    Loaded(FileStamp, Arc<Vec<Pattern>>),
    Failed,
}

fn read_bounded_allowlist<R: std::io::Read>(
    reader: R,
    expected_len: u64,
    max_bytes: usize,
) -> Option<String> {
    use std::io::Read;

    let max_u64 = max_bytes as u64;
    if expected_len > max_u64 {
        return None;
    }
    let cap = usize::try_from(expected_len)
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut bytes = Vec::with_capacity(cap);
    if reader
        .take(max_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return None;
    }
    if bytes.len() > max_bytes || u64::try_from(bytes.len()).ok() != Some(expected_len) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn read_allowlist_from_file<F: FnOnce()>(
    file: &mut std::fs::File,
    cached_stamp: Option<FileStamp>,
    before_read: F,
) -> ReloadOutcome {
    let Ok(meta) = file.metadata() else {
        return ReloadOutcome::Failed;
    };
    if !meta.file_type().is_file() {
        return ReloadOutcome::Failed;
    }
    let max_bytes = MAX_ALLOWLIST_BYTES as u64;
    if meta.len() > max_bytes {
        return ReloadOutcome::Failed;
    }
    let Some(stamp) = file_stamp(&meta) else {
        return ReloadOutcome::Failed;
    };
    if cached_stamp == Some(stamp) {
        return ReloadOutcome::Unchanged;
    }
    before_read();
    let Some(text) = read_bounded_allowlist(&mut *file, meta.len(), MAX_ALLOWLIST_BYTES) else {
        return ReloadOutcome::Failed;
    };
    let Ok(post_meta) = file.metadata() else {
        return ReloadOutcome::Failed;
    };
    if !post_meta.file_type().is_file() || file_stamp(&post_meta) != Some(stamp) {
        return ReloadOutcome::Failed;
    }
    ReloadOutcome::Loaded(stamp, Arc::new(parse_allowlist(&text)))
}

fn read_allowlist_if_changed(
    path: &std::path::Path,
    cached_stamp: Option<FileStamp>,
) -> ReloadOutcome {
    let Ok(mut file) = open_allowlist_file(path) else {
        return ReloadOutcome::Failed;
    };
    read_allowlist_from_file(&mut file, cached_stamp, || {})
}

struct Allowlist {
    path: PathBuf,
    state: Mutex<AllowlistState>,
}

struct AllowlistState {
    checked: Option<Instant>,
    stamp: Option<FileStamp>,
    patterns: Arc<Vec<Pattern>>,
}

impl AllowlistState {
    fn apply_reload(&mut self, outcome: ReloadOutcome, now: Instant) {
        match outcome {
            ReloadOutcome::Unchanged => {}
            ReloadOutcome::Loaded(stamp, patterns) => {
                self.stamp = Some(stamp);
                self.patterns = patterns;
            }
            ReloadOutcome::Failed => {
                self.stamp = None;
                self.patterns = Arc::new(Vec::new());
            }
        }
        self.checked = Some(now);
    }
}

impl Allowlist {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(AllowlistState {
                checked: None,
                stamp: None,
                patterns: Arc::new(Vec::new()),
            }),
        }
    }

    fn current(&self) -> Arc<Vec<Pattern>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .checked
            .is_some_and(|at| at.elapsed() < RELOAD_INTERVAL)
        {
            return state.patterns.clone();
        }
        let outcome = read_allowlist_if_changed(&self.path, state.stamp);
        state.apply_reload(outcome, Instant::now());
        state.patterns.clone()
    }
}

struct Shared {
    config: ProxyConfig,
    allowlist: Allowlist,
    idle_timeout: Duration,
}

pub async fn serve(listener: TcpListener, config: ProxyConfig) -> io::Result<()> {
    serve_with_limits(listener, config, MAX_CONNECTIONS, TUNNEL_IDLE_TIMEOUT).await
}

async fn serve_with_limits(
    listener: TcpListener,
    config: ProxyConfig,
    max_connections: usize,
    idle_timeout: Duration,
) -> io::Result<()> {
    let shared = Arc::new(Shared {
        allowlist: Allowlist::new(config.allowlist_file.clone()),
        config,
        idle_timeout,
    });
    let permits = Arc::new(Semaphore::new(max_connections));
    loop {
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                drop(permit);
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = handle(stream, &shared).await;
            drop(permit);
        });
    }
}

pub async fn run(listen: SocketAddr, allowlist_file: PathBuf, ports: Vec<u16>) -> io::Result<()> {
    let listener = TcpListener::bind(listen).await?;
    let allowed_ports = if ports.is_empty() {
        BTreeSet::from([80, 443])
    } else {
        ports.into_iter().collect()
    };
    serve(
        listener,
        ProxyConfig {
            allowlist_file,
            allowed_ports,
            resolver: system_resolver(),
            address_allowed: public_address_policy(),
        },
    )
    .await
}

enum Deny {
    NotListed,
    Ip,
    Private,
    Unresolved,
    Port(u16),
}

impl Deny {
    fn reason(&self) -> &'static str {
        match self {
            Deny::NotListed => "not_listed",
            Deny::Ip => "ip_literal",
            Deny::Private => "private_address",
            Deny::Unresolved => "unresolved",
            Deny::Port(_) => "port",
        }
    }

    fn message(&self, host: &str) -> String {
        match self {
            Deny::NotListed => format!(
                "Blocked by the Worker egress policy: {host} is not on the allowlist. \
                 For your own self-hosted sandbox, add it under Settings > Sandboxes; \
                 for a shared one, ask a workspace admin."
            ),
            Deny::Ip => {
                "Blocked by the Worker egress policy: connect by host name, not by IP address."
                    .into()
            }
            Deny::Private => format!(
                "Blocked by the Worker egress policy: {host} resolves to a private or metadata address."
            ),
            Deny::Unresolved => {
                format!("Blocked by the Worker egress policy: {host} did not resolve.")
            }
            Deny::Port(port) => format!(
                "Blocked by the Worker egress policy: port {port} is not allowed. Use HTTPS on port 443."
            ),
        }
    }
}

fn log_decision(host: &str, port: u16, decision: &str, reason: &str) {
    let line = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "event": "egress",
        "host": host,
        "port": port,
        "decision": decision,
        "reason": reason,
    });
    eprintln!("{line}");
}

async fn respond<W: AsyncWrite + Unpin>(
    stream: &mut W,
    status: &str,
    body: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}\n",
        body.len() + 1
    );
    let write = async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    };
    match tokio::time::timeout(HEAD_TIMEOUT, write).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "egress proxy timed out writing response",
        )),
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, Vec<u8>)>,
    rest: Vec<u8>,
}

async fn read_head<R: AsyncRead + Unpin>(stream: &mut R) -> io::Result<Option<Head>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 100];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => {
                if len > MAX_HEAD {
                    return Ok(None);
                }
                return Ok(Some(Head {
                    method: request.method.unwrap_or_default().to_string(),
                    target: request.path.unwrap_or_default().to_string(),
                    headers: request
                        .headers
                        .iter()
                        .map(|h| (h.name.to_string(), h.value.to_vec()))
                        .collect(),
                    rest: buf[len..].to_vec(),
                }));
            }
            Ok(httparse::Status::Partial) => {}
            Err(_) => return Ok(None),
        }
        if buf.len() >= MAX_HEAD {
            return Ok(None);
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn split_authority(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => parse_port(port)?,
            None if after.is_empty() => default_port?,
            None => return None,
        };
        return Some((format!("[{inner}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), parse_port(port)?)),
        None => Some((authority.to_string(), default_port?)),
    }
}

fn trim_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn parse_host_header(value: &[u8]) -> Option<(&str, Option<u16>)> {
    let text = std::str::from_utf8(trim_ows(value)).ok()?;
    if text.is_empty() || text.contains('@') {
        return None;
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            None
        } else {
            Some(parse_port(after.strip_prefix(':')?)?)
        };
        return Some((&text[..inner.len() + 2], port));
    }
    match text.rsplit_once(':') {
        Some((host, port)) => Some((host, Some(parse_port(port)?))),
        None => Some((text, None)),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RequestValidationError {
    DuplicateHost,
    InvalidHost,
    MismatchedHost,
    ConflictingFraming,
    InvalidContentLength,
    ConflictingContentLength,
}

impl RequestValidationError {
    fn message(&self) -> &'static str {
        match self {
            Self::DuplicateHost => "Bad request: multiple Host headers are not allowed.",
            Self::InvalidHost => "Bad request: invalid Host header.",
            Self::MismatchedHost => "Bad request: Host header does not match request target.",
            Self::ConflictingFraming => {
                "Bad request: Transfer-Encoding and Content-Length cannot both be sent."
            }
            Self::InvalidContentLength => "Bad request: invalid Content-Length header.",
            Self::ConflictingContentLength => {
                "Bad request: conflicting Content-Length header values."
            }
        }
    }
}

fn validate_host_header(
    headers: &[(String, Vec<u8>)],
    raw_target_host: &str,
    target_port: u16,
) -> Result<(), RequestValidationError> {
    let mut host_value: Option<&[u8]> = None;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("host") {
            if host_value.is_some() {
                return Err(RequestValidationError::DuplicateHost);
            }
            host_value = Some(value.as_slice());
        }
    }
    let Some(raw_header) = host_value else {
        return Ok(());
    };
    let Some((header_host, header_port)) = parse_host_header(raw_header) else {
        return Err(RequestValidationError::InvalidHost);
    };
    if header_port.is_some_and(|port| port != target_port) {
        return Err(RequestValidationError::MismatchedHost);
    }
    match normalize_host(raw_target_host) {
        Ok(target_host) => match normalize_host(header_host) {
            Ok(normalized_header) if normalized_header == target_host => Ok(()),
            Ok(_) | Err(_) => Err(RequestValidationError::MismatchedHost),
        },
        Err(_) => {
            let trimmed_target = raw_target_host.strip_suffix('.').unwrap_or(raw_target_host);
            let trimmed_header = header_host.strip_suffix('.').unwrap_or(header_host);
            if trimmed_header.eq_ignore_ascii_case(trimmed_target) {
                Ok(())
            } else {
                Err(RequestValidationError::MismatchedHost)
            }
        }
    }
}

fn validate_framing_headers(headers: &[(String, Vec<u8>)]) -> Result<(), RequestValidationError> {
    let mut has_transfer_encoding = false;
    let mut content_length: Option<(u64, &[u8])> = None;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            has_transfer_encoding = true;
            if content_length.is_some() {
                return Err(RequestValidationError::ConflictingFraming);
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if has_transfer_encoding {
                return Err(RequestValidationError::ConflictingFraming);
            }
            for part in value.split(|&byte| byte == b',') {
                let token = trim_ows(part);
                if token.is_empty() || !token.iter().all(u8::is_ascii_digit) {
                    return Err(RequestValidationError::InvalidContentLength);
                }
                let text = std::str::from_utf8(token)
                    .map_err(|_| RequestValidationError::InvalidContentLength)?;
                let parsed = text
                    .parse::<u64>()
                    .map_err(|_| RequestValidationError::InvalidContentLength)?;
                match content_length {
                    None => content_length = Some((parsed, token)),
                    Some((expected_num, expected_token)) => {
                        if parsed != expected_num || token != expected_token {
                            return Err(RequestValidationError::ConflictingContentLength);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_request_headers(
    head: &Head,
    connect: bool,
    raw_target_host: &str,
    target_port: u16,
) -> Result<(), RequestValidationError> {
    validate_host_header(&head.headers, raw_target_host, target_port)?;
    if !connect {
        validate_framing_headers(&head.headers)?;
    }
    Ok(())
}

fn enable_keepalive(stream: TcpStream) -> io::Result<TcpStream> {
    let std_stream = stream.into_std()?;
    if let Ok(cloned) = std_stream.try_clone() {
        let _ = TcpSocket::from_std_stream(cloned).set_keepalive(true);
    }
    TcpStream::from_std(std_stream)
}

struct ActivityTracker {
    base: tokio::time::Instant,
    last_active_us: AtomicU64,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            base: tokio::time::Instant::now(),
            last_active_us: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let elapsed_us = u64::try_from(self.base.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.last_active_us.store(elapsed_us, Ordering::Relaxed);
    }

    async fn wait_idle(&self, idle_timeout: Duration) {
        loop {
            let last_us = self.last_active_us.load(Ordering::Relaxed);
            let deadline = self.base + Duration::from_micros(last_us) + idle_timeout;
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

struct TrackedStream<'a, S> {
    inner: &'a mut S,
    tracker: &'a ActivityTracker,
}

impl<S: AsyncRead + Unpin> AsyncRead for TrackedStream<'_, S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut *self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.tracker.touch();
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TrackedStream<'_, S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut *self.inner).poll_write(cx, buf);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            self.tracker.touch();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

async fn copy_with_idle_timeout<A, B>(
    a: &mut A,
    b: &mut B,
    idle_timeout: Duration,
) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let tracker = ActivityTracker::new();
    let mut tracked_a = TrackedStream {
        inner: a,
        tracker: &tracker,
    };
    let mut tracked_b = TrackedStream {
        inner: b,
        tracker: &tracker,
    };
    tokio::select! {
        result = tokio::io::copy_bidirectional(&mut tracked_a, &mut tracked_b) => result,
        () = tracker.wait_idle(idle_timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "egress proxy tunnel timed out while idle",
        )),
    }
}

async fn handle(client: TcpStream, shared: &Shared) -> io::Result<()> {
    let mut client = enable_keepalive(client)?;
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return respond(&mut client, "400 Bad Request", "Bad request.").await,
        _ => return Ok(()),
    };
    let connect = head.method.eq_ignore_ascii_case("CONNECT");
    let parsed = if connect {
        split_authority(&head.target, None).map(|(h, p)| (h, p, String::new()))
    } else {
        head.target.strip_prefix("http://").and_then(|rest| {
            let split = rest.find(['/', '?']).unwrap_or(rest.len());
            let (authority, path) = rest.split_at(split);
            let path = if path.is_empty() {
                "/".to_string()
            } else if path.starts_with('?') {
                format!("/{path}")
            } else {
                path.to_string()
            };
            split_authority(authority, Some(80)).map(|(h, p)| (h, p, path))
        })
    };
    let Some((raw_host, port, path)) = parsed else {
        return respond(
            &mut client,
            "400 Bad Request",
            "Bad request: use CONNECT or an absolute http:// URL.",
        )
        .await;
    };
    if let Err(err) = validate_request_headers(&head, connect, &raw_host, port) {
        return respond(&mut client, "400 Bad Request", err.message()).await;
    }
    let (target_host, addrs) = match check(shared, &raw_host, port).await {
        Ok((host, addrs)) => {
            log_decision(&host, port, "allow", "allowlisted");
            (host, addrs)
        }
        Err((host, deny)) => {
            log_decision(&host, port, "deny", deny.reason());
            let message = deny.message(&host);
            let status = format!("403 {}", message.replace(char::is_control, " "));
            return respond(&mut client, &status, &message).await;
        }
    };
    let Some(mut upstream) = connect_any(&addrs).await else {
        return respond(
            &mut client,
            "502 Bad Gateway",
            "Upstream connection failed.",
        )
        .await;
    };
    let preface = async {
        if connect {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            if !head.rest.is_empty() {
                upstream.write_all(&head.rest).await?;
            }
        } else {
            upstream
                .write_all(&rewrite_request(&head, &path, &target_host, port))
                .await?;
            upstream.write_all(&head.rest).await?;
        }
        io::Result::Ok(())
    };
    match tokio::time::timeout(HEAD_TIMEOUT, preface).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "egress proxy timed out forwarding request preface",
            ));
        }
    }
    copy_with_idle_timeout(&mut client, &mut upstream, shared.idle_timeout).await?;
    Ok(())
}

fn is_hop_by_hop(name: &str) -> bool {
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
        || name.eq_ignore_ascii_case("upgrade")
        || (name.len() >= 6 && name.as_bytes()[..6].eq_ignore_ascii_case(b"proxy-"))
}

fn connection_names_header(headers: &[(String, Vec<u8>)], target: &str) -> bool {
    let target = target.as_bytes();
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("connection")
            && value
                .split(|&byte| byte == b',')
                .any(|token| token.trim_ascii().eq_ignore_ascii_case(target))
    })
}

fn is_protected_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("content-length")
        || name.eq_ignore_ascii_case("transfer-encoding")
}

fn rewrite_request(head: &Head, path: &str, host: &str, port: u16) -> Vec<u8> {
    let has_connection = head
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("connection"));
    let cap = head.method.len()
        + path.len()
        + host.len()
        + 28
        + head
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len() + 4)
            .sum::<usize>()
        + 21;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(head.method.as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(path.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    out.extend_from_slice(host.as_bytes());
    if port != 80 {
        let _ = std::io::Write::write_fmt(&mut out, format_args!(":{port}"));
    }
    out.extend_from_slice(b"\r\n");
    for (name, value) in &head.headers {
        if name.eq_ignore_ascii_case("host") {
            continue;
        }
        if is_hop_by_hop(name)
            || (has_connection
                && !is_protected_header(name)
                && connection_names_header(&head.headers, name))
        {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

async fn check(
    shared: &Shared,
    raw_host: &str,
    port: u16,
) -> Result<(String, Vec<SocketAddr>), (String, Deny)> {
    let host = match normalize_host(raw_host) {
        Ok(host) => host,
        Err(HostError::IpLiteral) => return Err((raw_host.to_ascii_lowercase(), Deny::Ip)),
        Err(HostError::Invalid) => return Err((raw_host.to_ascii_lowercase(), Deny::NotListed)),
    };
    if !shared.config.allowed_ports.contains(&port) {
        return Err((host, Deny::Port(port)));
    }
    if !allowlist_matches(&shared.allowlist.current(), &host) {
        return Err((host, Deny::NotListed));
    }
    let addrs = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        (shared.config.resolver)(host.clone(), port),
    )
    .await
    {
        Ok(Ok(addrs)) if !addrs.is_empty() => addrs,
        _ => return Err((host, Deny::Unresolved)),
    };
    if addrs
        .iter()
        .any(|addr| !(shared.config.address_allowed)(addr.ip()))
    {
        return Err((host, Deny::Private));
    }
    Ok((host, addrs))
}

async fn connect_any(addrs: &[SocketAddr]) -> Option<TcpStream> {
    connect_any_with_timeout(addrs, CONNECT_TIMEOUT).await
}

async fn connect_any_with_timeout(addrs: &[SocketAddr], timeout: Duration) -> Option<TcpStream> {
    let deadline = tokio::time::Instant::now() + timeout;
    for addr in addrs {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        };
        let Ok(socket) = socket else {
            continue;
        };
        let _ = socket.set_keepalive(true);
        if let Ok(Ok(stream)) = tokio::time::timeout_at(deadline, socket.connect(*addr)).await {
            return Some(stream);
        }
    }
    None
}

#[cfg(test)]
#[path = "egress_proxy_tests.rs"]
mod tests;
