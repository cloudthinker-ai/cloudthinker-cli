//! Crash and issue reports: what the CLI records about a failure and sends to CloudThinker.

mod facts;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use cloudthinker_api::cli_trace::{self, Call};
use cloudthinker_api::types as wire;
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use wire::CliReport;

use crate::auth::store::config_dir;
use crate::cli_config::CliConfig;
use crate::client::normalize_base_url;
use crate::doctor::{Check, Status};
use crate::error::{CtError, CtResult, to_ct_error_at};
use crate::net_error::{NetFailure, Why};
use crate::redact::Redactor;
use crate::update_cache::{write_file, write_json_file};

pub const NO_REPORTS_ENV: &str = "CLOUDTHINKER_CLI_NO_REPORTS";
const KEEP_CRASHES: usize = 5;
const LOG_CHARS: usize = 2_000;
const MAX_DURATION_MS: u64 = 86_400_000_000;
const MAX_ERROR: usize = 20;
const ERROR_CHARS: usize = 500;
const MAX_FRAMES: usize = 30;
const FRAME_CHARS: usize = 200;
const MAX_BREADCRUMBS: usize = 20;
const MAX_CHECKS: usize = 60;
const MAX_FLAGS: usize = 30;
const BODY_BUDGET: usize = 30_000;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
pub const INTERRUPTED_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const CRASH_PREFIX: &str = "crash-";
const RUN_PREFIX: &str = "running-";
const LAST_VERSION_FILE: &str = "last-version";
const NOTICE_FILE: &str = "notice-shown";
const CLOUD_DOMAIN: &str = "cloudthinker.io";
const OUR_CRATES: &[&str] = &[
    "cloudthinker::",
    "cloudthinker_cli",
    "cloudthinker_client",
    "cloudthinker_spec",
];

#[derive(Debug, Clone)]
struct Crumb {
    cmd: Option<String>,
    step: String,
    ok: bool,
    ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct FailedCall {
    method: wire::CliCallMethod,
    route: &'static str,
    status: Option<u16>,
    ms: u64,
    retries: u32,
    net_error: Option<wire::CliCallNetError>,
    request_id: Option<String>,
}

#[derive(Debug)]
struct State {
    version: &'static str,
    target: &'static str,
    commit: Option<&'static str>,
    started: Option<Instant>,
    first_run: bool,
    command: Option<String>,
    flags: Vec<String>,
    step: Option<String>,
    cloud: bool,
    breadcrumbs: VecDeque<Crumb>,
    last_call: Option<(String, &'static str, u32)>,
    failed: Option<FailedCall>,
}

static STATE: Mutex<State> = Mutex::new(State {
    version: "",
    target: "",
    commit: None,
    started: None,
    first_run: false,
    command: None,
    flags: Vec::new(),
    step: None,
    cloud: true,
    breadcrumbs: VecDeque::new(),
    last_call: None,
    failed: None,
});

fn locked() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fit<T: FromStr>(text: &str) -> Option<T> {
    text.parse().ok()
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

pub fn reports_dir() -> CtResult<PathBuf> {
    Ok(config_dir()?.join("reports"))
}

pub fn reports_disabled() -> bool {
    std::env::var_os(NO_REPORTS_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

pub fn auto_send_on() -> bool {
    !reports_disabled() && CliConfig::load_default().reports_on()
}

pub fn take_first_notice() -> bool {
    let Ok(dir) = reports_dir() else {
        return false;
    };
    let marker = dir.join(NOTICE_FILE);
    if marker.exists() {
        return false;
    }
    write_file(&marker, b"1").is_ok()
}

fn first_run_after_update(version: &str) -> bool {
    let Ok(dir) = reports_dir() else {
        return false;
    };
    let marker = dir.join(LAST_VERSION_FILE);
    let previous = std::fs::read_to_string(&marker).unwrap_or_default();
    if previous.trim() == version {
        return false;
    }
    write_file(&marker, version.as_bytes()).ok();
    true
}

pub fn init(version: &'static str, target: &'static str, commit: Option<&'static str>) {
    let mut state = locked();
    state.version = version;
    state.target = target;
    state.commit = commit.filter(|commit| !commit.is_empty());
    state.started = Some(Instant::now());
    drop(state);
    let first_run = !reports_disabled() && first_run_after_update(version);
    locked().first_run = first_run;
}

pub fn start_command(command: Option<&str>, flags: &[&str]) {
    let header = |text: &str| reqwest::header::HeaderValue::from_str(text).ok();
    let version = locked().version;
    if let Some(version) = header(version) {
        cli_trace::install(cli_trace::Context {
            version,
            command: command.and_then(header),
            observe,
        });
    }
    let mut state = locked();
    state.command = command.map(str::to_owned);
    state.flags = flags
        .iter()
        .take(MAX_FLAGS)
        .map(|flag| (*flag).to_owned())
        .collect();
    drop(state);
    breadcrumb("command started", true, None);
}

pub fn set_server(base_url: &str) {
    let cloud = url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host == CLOUD_DOMAIN || host.ends_with(&format!(".{CLOUD_DOMAIN}")));
    locked().cloud = cloud;
}

pub fn set_step(step: &str) {
    locked().step = Some(step.to_owned());
}

pub fn breadcrumb(step: &str, ok: bool, ms: Option<u64>) {
    let mut state = locked();
    let cmd = state.command.clone();
    push_crumb(
        &mut state,
        Crumb {
            cmd,
            step: step.to_owned(),
            ok,
            ms,
        },
    );
}

fn push_crumb(state: &mut State, crumb: Crumb) {
    if state.breadcrumbs.len() == MAX_BREADCRUMBS {
        state.breadcrumbs.pop_front();
    }
    state.breadcrumbs.push_back(crumb);
}

fn method_of(method: &str) -> Option<wire::CliCallMethod> {
    Some(match method {
        "GET" => wire::CliCallMethod::Get,
        "POST" => wire::CliCallMethod::Post,
        "PUT" => wire::CliCallMethod::Put,
        "PATCH" => wire::CliCallMethod::Patch,
        "DELETE" => wire::CliCallMethod::Delete,
        "HEAD" => wire::CliCallMethod::Head,
        "OPTIONS" => wire::CliCallMethod::Options,
        _ => return None,
    })
}

fn net_error(error: &reqwest::Error) -> wire::CliCallNetError {
    match NetFailure::classify(error) {
        NetFailure::Dns { proxy: false, .. } => wire::CliCallNetError::Dns,
        NetFailure::Dns { proxy: true, .. }
        | NetFailure::Connect { proxy: true, .. }
        | NetFailure::ProxyRefused { .. }
        | NetFailure::ProxyAuth { .. } => wire::CliCallNetError::Proxy,
        NetFailure::Connect { why, .. } => match why {
            Why::Refused => wire::CliCallNetError::Refused,
            Why::TimedOut => wire::CliCallNetError::Timeout,
            Why::NoRoute => wire::CliCallNetError::Unreachable,
        },
        NetFailure::UnknownCa { .. }
        | NetFailure::NoRoots { .. }
        | NetFailure::CertTime { .. }
        | NetFailure::CertInvalid { .. } => wire::CliCallNetError::Cert,
        NetFailure::Handshake { .. } => wire::CliCallNetError::Tls,
        NetFailure::Timeout { .. } => wire::CliCallNetError::Timeout,
        NetFailure::WebPage { .. } | NetFailure::Other(_) => wire::CliCallNetError::Other,
    }
}

fn observe(call: &Call<'_>) {
    let ok = call.error.is_none() && call.status.is_some_and(|status| status < 400);
    let ms = u64::try_from(call.elapsed.as_millis()).unwrap_or(u64::MAX);
    let step = format!("{} {}", call.method, call.route);
    let mut state = locked();
    let retries = match &state.last_call {
        Some((method, route, retries)) if method == call.method && *route == call.route => {
            retries + 1
        }
        _ => 0,
    };
    state.last_call = (!ok).then(|| (call.method.to_owned(), call.route, retries));
    let cmd = state.command.clone();
    push_crumb(
        &mut state,
        Crumb {
            cmd,
            step: step.clone(),
            ok,
            ms: Some(ms),
        },
    );
    if ok {
        if state
            .failed
            .as_ref()
            .is_some_and(|failed| failed.route == call.route)
        {
            state.failed = None;
        }
        return;
    }
    let Some(method) = method_of(call.method) else {
        return;
    };
    state.step = Some(format!("API {step}"));
    state.failed = Some(FailedCall {
        method,
        route: call.route,
        status: call.status,
        ms,
        retries,
        net_error: call.error.map(net_error),
        request_id: call.request_id.map(str::to_owned),
    });
}

pub fn our_frames(backtrace: &str) -> Vec<String> {
    let mut frames = Vec::new();
    let mut lines = backtrace.lines().peekable();
    while let Some(line) = lines.next() {
        let Some((index, function)) = line.trim().split_once(": ") else {
            continue;
        };
        if !index.chars().all(|c| c.is_ascii_digit())
            || !OUR_CRATES.iter().any(|name| function.starts_with(name))
        {
            continue;
        }
        let location = lines
            .peek()
            .and_then(|next| next.trim().strip_prefix("at "))
            .map(short_path);
        let frame = match location {
            Some(location) => format!("{function} ({location})"),
            None => function.to_owned(),
        };
        frames.push(cut(&frame, FRAME_CHARS));
        if frames.len() == MAX_FRAMES {
            break;
        }
    }
    frames
}

pub fn short_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let parts: Vec<&str> = path.split('/').collect();
    match parts.iter().rposition(|part| *part == "src") {
        Some(at) if at > 0 => parts[at - 1..].join("/"),
        _ => parts
            .last()
            .map_or_else(String::new, |name| (*name).to_owned()),
    }
}

fn error_lines(lines: &[String], redactor: &Redactor) -> Vec<wire::ErrorItem> {
    lines
        .iter()
        .take(MAX_ERROR)
        .filter_map(|line| fit(&cut(&redactor.apply_line(line), ERROR_CHARS)))
        .collect()
}

fn base(
    kind: wire::CliReportKind,
    error: &[String],
    frames: &[String],
) -> CtResult<wire::CliReport> {
    let redactor = Redactor::for_report();
    let state_dir = reports_dir().ok();
    let install = facts::install();
    let machine = facts::machine(state_dir.as_deref());
    let setup = facts::setup();
    let set = facts::set(&CliConfig::load_default().set_keys());
    let state = locked();
    let bad = |what: &str| CtError::Protocol(format!("report has an unusable {what}"));
    let call = state.failed.as_ref().and_then(|failed| {
        Some(wire::CliCall {
            method: failed.method,
            route: fit(failed.route)?,
            status: failed.status.map(i64::from),
            ms: wire_ms(failed.ms),
            retries: i64::from(failed.retries),
            net_error: failed.net_error,
            request_id: failed.request_id.as_deref().and_then(fit),
        })
    });
    let ms_to_crash = state.started.map_or(0, |started| {
        wire_ms(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
    });
    Ok(wire::CliReport {
        ref_: fit(&format!("cr_{:016x}", rand::random::<u64>())).ok_or_else(|| bad("reference"))?,
        kind,
        at: chrono::Utc::now(),
        cli: wire::CliBuild {
            version: fit(state.version).ok_or_else(|| bad("version"))?,
            commit: state.commit.and_then(fit),
            install,
            target: fit(state.target).ok_or_else(|| bad("target"))?,
        },
        machine,
        setup,
        run: wire::CliRun {
            command: state.command.as_deref().and_then(fit),
            flags: state.flags.iter().filter_map(|flag| fit(flag)).collect(),
            step: state.step.as_deref().and_then(fit),
            exit_code: None,
            ms_to_crash,
            first_run_after_update: state.first_run,
        },
        error: error_lines(error, &redactor),
        frames: frames.iter().filter_map(|frame| fit(frame)).collect(),
        breadcrumbs: report_breadcrumbs(&state),
        call,
        server: if state.cloud {
            wire::CliReportServer::Cloud
        } else {
            wire::CliReportServer::Custom
        },
        set,
        message: None,
        checks: Vec::new(),
        log: None,
    })
}

fn wire_ms(ms: u64) -> i64 {
    i64::try_from(ms.min(MAX_DURATION_MS)).unwrap_or(i64::MAX)
}

fn report_breadcrumbs(state: &State) -> Vec<wire::CliBreadcrumb> {
    state
        .breadcrumbs
        .iter()
        .filter_map(|crumb| {
            Some(wire::CliBreadcrumb {
                cmd: crumb.cmd.as_deref().and_then(fit),
                step: fit(&crumb.step)?,
                ok: crumb.ok,
                ms: crumb.ms.map(wire_ms),
            })
        })
        .collect()
}

pub fn crash(error: &[String], frames: &[String], exit_code: u8) -> CtResult<wire::CliReport> {
    let mut report = base(wire::CliReportKind::Crash, error, frames)?;
    report.run.exit_code = Some(exit_code);
    Ok(report)
}

#[derive(Deserialize, Serialize)]
pub struct InterruptedRun {
    at: chrono::DateTime<chrono::Utc>,
    origin_hash: String,
    version: wire::CliBuildVersion,
    target: wire::CliBuildTarget,
    command: Option<wire::CliRunCommand>,
    breadcrumbs: Vec<wire::CliBreadcrumb>,
}

impl InterruptedRun {
    pub fn into_report(self) -> CtResult<wire::CliReport> {
        let mut report = base(
            wire::CliReportKind::Interrupted,
            &["The previous CloudThinker command stopped before it could finish.".into()],
            &[],
        )?;
        report.at = self.at;
        report.cli.version = self.version;
        report.cli.target = self.target;
        report.cli.commit = None;
        report.run.command = self.command;
        report.run.flags.clear();
        report.run.step = None;
        report.run.ms_to_crash = 0;
        report.run.first_run_after_update = false;
        report.breadcrumbs = self.breadcrumbs;
        report.call = None;
        Ok(report)
    }
}

pub struct ActiveRun {
    _marker: tempfile::NamedTempFile,
}

fn origin_hash(base_url: &str) -> Option<String> {
    let origin = normalize_base_url(base_url).ok()?;
    Some(format!("{:x}", Sha256::digest(origin)))
}

pub fn track_run(base_url: &str) -> Option<ActiveRun> {
    if !auto_send_on() {
        return None;
    }
    let marker = {
        let state = locked();
        InterruptedRun {
            at: chrono::Utc::now(),
            origin_hash: origin_hash(base_url)?,
            version: fit(state.version)?,
            target: fit(state.target)?,
            command: state.command.as_deref().and_then(fit),
            breadcrumbs: report_breadcrumbs(&state),
        }
    };
    let dir = reports_dir().ok()?;
    std::fs::create_dir_all(&dir).ok()?;
    let mut draft = tempfile::NamedTempFile::new_in(&dir).ok()?;
    draft.as_file().try_lock_exclusive().ok()?;
    serde_json::to_writer(&mut draft, &marker).ok()?;
    let name = format!("{RUN_PREFIX}{:016x}.json", rand::random::<u64>());
    let path = dir.join(name);
    // Keep the original lock held while the marker is visible to other runs.
    // TempPath deletes the published marker on ordinary process exit.
    let published = draft.persist_noclobber(&path).ok()?;
    let path = tempfile::TempPath::try_from_path(path).ok()?;
    Some(ActiveRun {
        _marker: tempfile::NamedTempFile::from_parts(published, path),
    })
}

pub fn take_interrupted_run(base_url: &str) -> Option<InterruptedRun> {
    if !auto_send_on() {
        return None;
    }
    let expected_origin = origin_hash(base_url)?;
    for entry in std::fs::read_dir(reports_dir().ok()?).ok()?.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with(RUN_PREFIX) && name.ends_with(".json"))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let path = entry.path();
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        else {
            continue;
        };
        if file.try_lock_exclusive().is_err() {
            continue;
        }
        let Ok(marker) = serde_json::from_reader::<_, InterruptedRun>(&file) else {
            std::fs::remove_file(path).ok();
            continue;
        };
        if marker.origin_hash != expected_origin {
            continue;
        }
        std::fs::remove_file(path).ok()?;
        return Some(marker);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub status: wire::CliCheckStatus,
}

impl Row {
    pub fn from_check<E>(check: &Check<E>) -> Self {
        let status = match check.status {
            Status::Pass => wire::CliCheckStatus::Healthy,
            Status::Warn => wire::CliCheckStatus::Warn,
            Status::Fail => wire::CliCheckStatus::Error,
            Status::Skipped => wire::CliCheckStatus::Skipped,
            Status::Unknown => wire::CliCheckStatus::Unknown,
        };
        Self {
            id: check.id.to_ascii_lowercase(),
            status,
        }
    }
}

pub fn issue(message: Option<&str>, rows: &[Row]) -> CtResult<wire::CliReport> {
    let mut report = base(wire::CliReportKind::Issue, &[], &[])?;
    if let Some(crash) = last_crash() {
        report.run = crash.run;
        report.error = crash.error;
        report.frames = crash.frames;
        report.breadcrumbs = crash.breadcrumbs;
        report.call = crash.call;
        report.server = crash.server;
    }
    let redactor = Redactor::for_report();
    report.message = message.and_then(|text| fit(&cut(&redactor.apply(text), 1000)));
    report.checks = rows
        .iter()
        .take(MAX_CHECKS)
        .filter_map(|row| {
            Some(wire::CliCheck {
                id: fit(&row.id)?,
                status: row.status,
            })
        })
        .collect();
    Ok(report)
}

pub fn attach_log(report: &mut wire::CliReport) {
    let log = crate::cli_log::tail(LOG_CHARS);
    report.log = fit(&Redactor::for_report().apply(&log));
}

pub fn to_pretty_json(report: &wire::CliReport) -> CtResult<String> {
    serde_json::to_string_pretty(report).map_err(|error| CtError::Store(error.to_string()))
}

pub fn save_to(report: &wire::CliReport, path: &Path) -> CtResult<()> {
    to_pretty_json(report).and_then(|json| write_file(path, json.as_bytes()))
}

fn crash_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with(CRASH_PREFIX) && name.ends_with(".json")
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

pub fn save_crash(report: &wire::CliReport) -> CtResult<PathBuf> {
    let dir = reports_dir()?;
    let path = dir.join(format!(
        "{CRASH_PREFIX}{}-{}.json",
        report.at.format("%Y%m%dT%H%M%S"),
        report.ref_.as_str()
    ));
    write_json_file(&path, report)?;
    let files = crash_files(&dir);
    for old in files.iter().take(files.len().saturating_sub(KEEP_CRASHES)) {
        std::fs::remove_file(old).ok();
    }
    Ok(path)
}

pub fn last_crash() -> Option<wire::CliReport> {
    let dir = reports_dir().ok()?;
    let path = crash_files(&dir).pop()?;
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn fitted(report: &wire::CliReport) -> CtResult<wire::CliReport> {
    let mut body = report.clone();
    loop {
        let size = serde_json::to_vec(&body).map_or(usize::MAX, |bytes| bytes.len());
        if size <= BODY_BUDGET {
            return Ok(body);
        }
        if let Some(log) = body.log.take() {
            let chars: Vec<char> = log.chars().collect();
            let kept: String = chars[chars.len() / 2..].iter().collect();
            body.log = (kept.len() > 1).then(|| fit(&kept)).flatten();
        } else if !body.checks.is_empty() {
            body.checks.truncate(body.checks.len() / 2);
        } else if !body.breadcrumbs.is_empty() {
            body.breadcrumbs.drain(..body.breadcrumbs.len().div_ceil(2));
        } else {
            return Err(CtError::Protocol("report is too large to send".into()));
        }
    }
}

pub async fn send(base_url: &str, report: &wire::CliReport) -> CtResult<String> {
    if reports_disabled() {
        return Err(CtError::Usage(format!(
            "Reports are turned off by {NO_REPORTS_ENV}. Save the report with --out <FILE> instead."
        )));
    }
    let base = normalize_base_url(base_url)?;
    let body = fitted(report)?;
    let timeout = if report.kind == wire::CliReportKind::Interrupted {
        INTERRUPTED_SEND_TIMEOUT
    } else {
        SEND_TIMEOUT
    };
    let http = crate::tls::http_client_builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| CtError::Transport(format!("http client build: {error}")))?;
    let api = cloudthinker_api::Client::new_with_client(&base, http);
    match api.client_events_report_cli_problem(&body).await {
        Ok(receipt) => Ok(receipt.into_inner().reference),
        Err(error) => Err(to_ct_error_at(error, &base).await),
    }
}
