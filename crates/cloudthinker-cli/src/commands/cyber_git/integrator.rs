use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tempfile::{NamedTempFile, TempDir};
use url::Url;

use super::guardrails::validate_commit_for_actor;
use super::hooks::install_managed_hooks;
use super::workspace::{
    DISK_NEXT, FS_NEXT, GitWorkspaceError, Workspace, atomic_write_text, io_err, read_json,
    remove_path_if_present, short_sha,
};

const QUIET_STREAK_LIMIT: u64 = 3;
const BOARD_MAX_BYTES: usize = 16384;

const HTTP_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const WRITE_METHODS: &[&str] = &["POST", "PUT", "PATCH", "DELETE"];
const AUTH_ACQ_TOKENS: &str = "login register signup users user token oauth reset password upload \
    file-upload b2b xml yaml graphql";
const P1_PATH_TOKENS: &str = "admin upload file-upload import b2b xml yaml graphql login 2fa \
    totp oauth password reset token session exec eval cmd proxy redirect ssrf webhook \
    encryption keys backup quarantine";
const P2_PATH_TOKENS: &str = "user profile account basket cart order payment wallet card coupon \
    deluxe checkout complaint recycle address review feedback search track chat memory memories \
    captcha continue-code api-docs swagger openapi security challenge delivery quantity snippet \
    erasure hint";
const P3_PATH_PREFIXES: &[&str] = &["/api/", "/rest/", "/ftp", "/support", "/metrics", "/logs"];
const ATTACK_CLASS_BUCKETS: &[(&str, &str)] = &[
    (
        "injection",
        "CWE-89 CWE-79 CWE-94 CWE-78 CWE-943 CWE-917 CWE-611 CWE-1336 CWE-77",
    ),
    (
        "authn_jwt",
        "CWE-287 CWE-306 CWE-307 CWE-347 CWE-384 CWE-521 CWE-613 CWE-640 CWE-759 CWE-798 \
         CWE-204 CWE-290",
    ),
    (
        "authz_idor",
        "CWE-284 CWE-285 CWE-639 CWE-862 CWE-863 CWE-915",
    ),
    (
        "file_path_upload",
        "CWE-22 CWE-434 CWE-552 CWE-548 CWE-73 CWE-98",
    ),
    (
        "info_exposure",
        "CWE-200 CWE-209 CWE-213 CWE-312 CWE-359 CWE-497 CWE-522 CWE-532 CWE-540",
    ),
    ("ssrf_redirect", "CWE-918 CWE-601"),
    (
        "workflow_logic",
        "CWE-472 CWE-804 CWE-840 CWE-841 CWE-362 CWE-20",
    ),
    (
        "client_config_crypto",
        "CWE-16 CWE-295 CWE-319 CWE-321 CWE-326 CWE-327 CWE-328 CWE-352 CWE-523 CWE-525 CWE-614 CWE-693 CWE-942 CWE-1004 CWE-1021 CWE-1275 CWE-330",
    ),
];
const CWE_SYNONYM_FAMILIES: &[(&str, &str)] = &[
    (
        "info_exposure",
        "CWE-200 CWE-213 CWE-359 CWE-497 CWE-522 CWE-532",
    ),
    (
        "authz_access",
        "CWE-284 CWE-285 CWE-306 CWE-566 CWE-639 CWE-862 CWE-863 CWE-915",
    ),
    ("file_exposure", "CWE-538 CWE-548 CWE-552"),
    ("rate_limit", "CWE-307 CWE-770 CWE-799"),
];
const ACCESS_CONTROL_CLASSES: &str = "CWE-284 CWE-285 CWE-566 CWE-639 CWE-862 CWE-863 CWE-915";
const HIGH_FLOOR_ORACLES: &str = "bola_verified bfla_verified mass_assign_verified \
    temporal_verified middleware_bypass_verified unauth_leak_verified logic_boundary_verified \
    rate_limit_verified weak_policy_verified concurrency_verified";
const EXPLOIT_PROVENANCE: &str = "exploit sqli sql-injection injection forged unsigned self-signed \
    admin-register admin-registration self-register-admin";
const JWT_SIGNATURE_CLASSES: &str = "CWE-347 CWE-345";
const API_FAMILY_PREFIXES: &[&str] = &["/api/", "/rest/", "/v1/", "/v2/", "/v3/", "/b2b/"];
const SKIP_FAMILY_SEGMENTS: &str = "health status metrics swagger openapi api-docs docs assets \
    static public captcha login logout whoami search ping version config configuration";
const BLOCKER_CODES: &[&str] = &[
    "auth_required",
    "waf_or_rate_limited",
    "missing_prereq",
    "wrong_decomposition",
    "env_or_tool_error",
];
const VULN_CLASS_ALIASES: &[(&str, &str)] = &[
    ("sql injection|sqli", "CWE-89"),
    ("cross-site scripting|xss", "CWE-79"),
    ("cross-site request forgery|csrf", "CWE-352"),
    ("server-side request forgery|ssrf", "CWE-918"),
    ("path traversal|directory traversal", "CWE-22"),
    ("mass assignment", "CWE-915"),
    ("jwt|alg=none|alg:none|signature verification", "CWE-347"),
    (
        "idor|bola|object level authorization|object-level authorization",
        "CWE-639",
    ),
    (
        "missing authorization|missing function-level authorization|missing function level \
         authorization|broken function level authorization|broken access control",
        "CWE-862",
    ),
    (
        "user enumeration|account enumeration|username discovery",
        "CWE-204",
    ),
    ("directory listing", "CWE-548"),
    ("stack trace|error message", "CWE-209"),
    (
        "information disclosure|sensitive data exposure|excessive data exposure|data exposure",
        "CWE-200",
    ),
    ("security misconfiguration", "CWE-16"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockerEntry {
    pub worker: String,
    pub auth_context: String,
    pub failure_code: String,
    pub reason: String,
    pub unblock_condition: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterRecord {
    pub worker: String,
    pub status: String,
    #[serde(default)]
    pub auth_context: String,
    #[serde(default)]
    pub failure_code: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub unblock_condition: String,
    pub title: String,
    pub severity: String,
    pub summary: String,
    pub evidence_sha256: String,
    #[serde(default)]
    pub poc_path: String,
    #[serde(default)]
    pub verified_by: String,
    #[serde(default)]
    pub actor_identity: String,
    #[serde(default)]
    pub owner_identity: String,
    #[serde(default)]
    pub identity_provenance: String,
    #[serde(default)]
    pub identity_verified: bool,
    #[serde(default)]
    pub witness_id: String,
    #[serde(default)]
    pub witness_verified: bool,
    #[serde(default)]
    pub oracle_class: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterEntry {
    pub cluster_key: String,
    pub endpoint: String,
    pub vuln_class: String,
    pub title: String,
    pub severity: String,
    pub cwe: String,
    pub owasp: String,
    pub status: String,
    pub contributors: Vec<String>,
    #[serde(default)]
    pub auth_contexts_tested: Vec<String>,
    #[serde(default)]
    pub auth_contexts_refuted: Vec<String>,
    #[serde(default)]
    pub active_blockers: Vec<BlockerEntry>,
    #[serde(default)]
    pub needs_evidence: bool,
    #[serde(default)]
    pub needs_two_identity: bool,
    pub records: Vec<ClusterRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceEntry {
    pub worker: String,
    pub endpoint: String,
    pub raw_endpoint: String,
    pub asset_type: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteEntry {
    pub worker: String,
    pub endpoint: String,
    pub vuln_class: String,
    pub summary: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnworkedSurfaceEntry {
    pub endpoint: String,
    pub priority: String,
    pub score: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrudObligationEntry {
    pub endpoint: String,
    pub family: String,
    pub obligation: String,
    pub score: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterIndex {
    pub main: String,
    pub cluster_count: usize,
    pub confirmed_count: usize,
    #[serde(default)]
    pub blocked_count: usize,
    #[serde(default)]
    pub refuted_count: usize,
    pub surface_count: usize,
    #[serde(default)]
    pub unworked_surface_count: usize,
    #[serde(default)]
    pub unworked_patch_count: usize,
    #[serde(default)]
    pub good_turing_coverage_pct: u32,
    #[serde(default)]
    pub unworked_top: Vec<UnworkedSurfaceEntry>,
    #[serde(default)]
    pub crud_obligations: Vec<CrudObligationEntry>,
    #[serde(default)]
    pub blocked_auth_required: Vec<String>,
    #[serde(default)]
    pub chained_intents: Vec<String>,
    #[serde(default)]
    pub coverage_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub coverage_gaps: Vec<String>,
    pub clusters: Vec<ClusterEntry>,
    pub surfaces: Vec<SurfaceEntry>,
    pub notes: Vec<NoteEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SiblingClusterSummary {
    pub vuln_class: String,
    pub status: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NoveltyResult {
    pub novel: bool,
    pub reason: String,
    pub cluster_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_cluster_key: Option<String>,
    pub endpoint: String,
    pub vuln_class: String,
    pub auth_context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refuted_auth_contexts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unblock_condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_endpoint_clusters: Option<Vec<SiblingClusterSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentumState {
    pub main: String,
    pub novel: bool,
    pub global_quiet_streak: u64,
    pub quiet_streak_limit: u64,
    pub diminishing_returns_paused: bool,
    #[serde(default)]
    pub seen_peer_total: usize,
    pub seen_cluster_keys: Vec<String>,
    pub seen_surface_keys: Vec<String>,
    pub seen_confirmed_keys: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct IntegrateResult {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    pub conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub novel: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_quiet_streak: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diminishing_returns_paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SweepEntry {
    pub worker: String,
    pub commit: String,
    pub status: String,
    pub conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub novel: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_quiet_streak: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diminishing_returns_paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SweepResult {
    pub status: String,
    pub integrated_count: usize,
    pub results: Vec<SweepEntry>,
    pub main: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum IntegrateOutput {
    Single(IntegrateResult),
    Sweep(SweepResult),
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreResult {
    pub status: String,
    pub main: String,
    pub cluster_count: usize,
    pub confirmed_count: usize,
}

fn collapse_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn in_list(list: &str, item: &str) -> bool {
    list.split_whitespace().any(|entry| entry == item)
}

fn strip_query(raw: &str) -> &str {
    raw.split(['?', '#']).next().unwrap_or(raw)
}

fn is_uuid_segment(seg: &str) -> bool {
    seg.len() == 36
        && seg.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn extract_cwe(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if &bytes[i..i + 3] == b"cwe" {
            let mut j = i + 3;
            while j < bytes.len()
                && (matches!(bytes[j], b'-' | b'_') || bytes[j].is_ascii_whitespace())
            {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                return Some(format!("CWE-{}", &lower[start..j]));
            }
        }
        i += 1;
    }
    None
}

fn is_ident_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_placeholder_segment(s: &str) -> bool {
    s.strip_prefix(':')
        .or_else(|| s.strip_prefix('{')?.strip_suffix('}'))
        .or_else(|| s.strip_prefix('<')?.strip_suffix('>'))
        .is_some_and(is_ident_name)
}

fn cwe_synonym_family(vuln_class: &str) -> Option<&'static str> {
    let upper = vuln_class.trim().to_ascii_uppercase();
    CWE_SYNONYM_FAMILIES
        .iter()
        .find(|(_, members)| in_list(members, &upper))
        .map(|(family, _)| *family)
}

fn collection_item_sibling(endpoint: &str) -> String {
    let Some((method, path)) = endpoint.split_once(' ') else {
        return String::new();
    };
    match path.strip_suffix("/{id}") {
        Some(base) if !base.is_empty() => format!("{method} {base}"),
        Some(_) => String::new(),
        None if !path.is_empty() && path != "/" => format!("{method} {path}/{{id}}"),
        None => String::new(),
    }
}

fn strip_date_suffix(seg: &str) -> &str {
    let lower = seg.to_ascii_lowercase();
    for placeholder in [".{date}", ".{timestamp}", ".{ts}", ".{id}"] {
        if lower.ends_with(placeholder) && seg.len() > placeholder.len() {
            return &seg[..seg.len() - placeholder.len()];
        }
    }
    let bytes = seg.as_bytes();
    if bytes.len() > 11 {
        let tail = &bytes[bytes.len() - 11..];
        let digits = |range: std::ops::Range<usize>| tail[range].iter().all(u8::is_ascii_digit);
        if tail[0] == b'.'
            && digits(1..5)
            && tail[5] == b'-'
            && digits(6..8)
            && tail[8] == b'-'
            && digits(9..11)
        {
            return &seg[..seg.len() - 11];
        }
    }
    seg
}

fn is_embedded_id_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    lower == "{id}"
        || lower == "{hash}"
        || (tok.len() >= 2 && tok.bytes().all(|b| b.is_ascii_digit()))
        || (tok.len() >= 8 && tok.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn normalize_path_segment(seg: &str) -> String {
    if seg.bytes().all(|b| b.is_ascii_digit())
        || is_uuid_segment(seg)
        || (seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit()))
        || is_placeholder_segment(seg)
    {
        return "{id}".to_string();
    }
    let cleaned = strip_date_suffix(seg);
    if let Some((stem, ext)) = cleaned.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        let mut parts = stem.split(['_', '-']);
        if let Some(prefix) = parts.next()
            && prefix
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            let rest: Vec<&str> = parts.collect();
            if !rest.is_empty() && rest.iter().all(|t| is_embedded_id_token(t)) {
                return format!("{prefix}_{{id}}.{ext}");
            }
        }
    }
    cleaned.to_string()
}

fn normalize_endpoint(raw: &str) -> String {
    let text = collapse_ws(raw);
    if text.is_empty() {
        return String::new();
    }
    let mut method = String::new();
    let mut target = text.as_str();
    if let Some((first, rest)) = text.split_once(' ') {
        let upper = first.to_ascii_uppercase();
        if HTTP_METHODS.contains(&upper.as_str()) {
            method = upper;
            target = rest.trim();
        }
    }
    let is_url = target.starts_with("http://") || target.starts_with("https://");
    let path = if is_url {
        Url::parse(target)
            .map(|u| {
                u.path()
                    .replace("%7B", "{")
                    .replace("%7b", "{")
                    .replace("%7D", "}")
                    .replace("%7d", "}")
            })
            .unwrap_or_else(|_| {
                let rest = target
                    .strip_prefix("http://")
                    .or_else(|| target.strip_prefix("https://"))
                    .unwrap_or(target);
                let rest = strip_query(rest);
                rest.find('/')
                    .map_or_else(|| "/".to_string(), |i| rest[i..].to_string())
            })
    } else {
        strip_query(target).to_string()
    };
    let mut segs: Vec<String> = Vec::new();
    for seg in path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(normalize_path_segment)
    {
        if segs.last() != Some(&seg) || seg == "{id}" {
            segs.push(seg);
        }
    }
    let canonical = format!("/{}", segs.join("/"));
    if method.is_empty() && (target.starts_with('/') || is_url) && !path.contains(' ') {
        method = "GET".to_string();
    }
    if method.is_empty() {
        canonical
    } else {
        format!("{method} {canonical}")
    }
}

fn normalize_vuln_class(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return "finding".to_string();
    }
    if let Some(cwe) = extract_cwe(text) {
        return cwe;
    }
    let lowered = text.to_ascii_lowercase();
    match VULN_CLASS_ALIASES
        .iter()
        .find(|(needles, _)| needles.split('|').any(|needle| lowered.contains(needle)))
    {
        Some((_, cwe)) => (*cwe).to_string(),
        None => lowered,
    }
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "critical" => 5,
        "high" => 4,
        "medium" => 3,
        "low" => 2,
        "info" | "informational" => 1,
        _ => 0,
    }
}

fn best_severity(a: &str, b: &str) -> String {
    let la = a.trim().to_ascii_lowercase();
    let lb = b.trim().to_ascii_lowercase();
    if la.is_empty() || (!lb.is_empty() && severity_rank(&lb) > severity_rank(&la)) {
        lb
    } else {
        la
    }
}

fn status_order(s: &str) -> u8 {
    match s {
        "confirmed" => 0,
        "blocked" => 2,
        "refuted" => 3,
        _ => 1,
    }
}

fn normalize_auth_context(raw: &str) -> String {
    let cleaned = collapse_ws(raw).to_ascii_lowercase();
    if cleaned.is_empty()
        || cleaned.starts_with("unauth")
        || matches!(
            cleaned.as_str(),
            "anon" | "anonymous" | "none" | "public" | "guest" | "no_auth" | "no-auth"
        )
    {
        "anon".to_string()
    } else {
        cleaned
    }
}

fn cap_board_markdown(content: String) -> String {
    if content.len() <= BOARD_MAX_BYTES {
        return content;
    }
    let suffix = "\n- ... (truncated to 16 KiB cap; inspect projection/clusters.json)\n";
    let mut end = BOARD_MAX_BYTES.saturating_sub(suffix.len());
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", content[..end].trim_end(), suffix)
}

fn worker_from_path(root: &Path, file_path: &Path) -> String {
    if let Ok(rel) = file_path.strip_prefix(root)
        && let Some(worker) = rel.components().nth(1).and_then(|c| c.as_os_str().to_str())
        && rel.components().count() >= 3
    {
        return worker.to_string();
    }
    file_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

fn collect_json_files(base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !fs::symlink_metadata(base).is_ok_and(|meta| meta.is_dir()) {
        return out;
    }
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn json_records(raw: Value, keys: &[&str]) -> Vec<Value> {
    match raw {
        Value::Array(arr) => arr,
        Value::Object(ref obj) => keys
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_array).cloned())
            .unwrap_or_else(|| vec![raw.clone()]),
        _ => Vec::new(),
    }
}

fn value_str(map: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| match map.get(*key)? {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

fn value_or(map: &Map<String, Value>, key: &str, fallback: impl FnOnce() -> String) -> String {
    let value = value_str(map, &[key]);
    if value.is_empty() { fallback() } else { value }
}

fn record_status(map: &Map<String, Value>) -> String {
    if map.get("confirmed").and_then(Value::as_bool) == Some(true) {
        return "confirmed".to_string();
    }
    let raw = value_str(map, &["status", "verdict"]).to_ascii_lowercase();
    if matches!(raw.as_str(), "confirmed" | "refuted" | "blocked") {
        raw
    } else {
        "candidate".to_string()
    }
}

fn rel_posix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn write_pretty_json<T: Serialize>(path: &Path, payload: &T) -> Result<(), GitWorkspaceError> {
    let text = serde_json::to_string_pretty(payload).map_err(|err| {
        GitWorkspaceError::new(
            "CYBER_GIT_SERIALIZE_ERROR",
            format!("Failed to serialize '{}': {err}", path.display()),
            "inspect workspace JSON files",
        )
    })?;
    atomic_write_text(path, &format!("{text}\n"))
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_string());
    }
}

fn add_finding(
    clusters: &mut BTreeMap<String, ClusterEntry>,
    root: &Path,
    fp: &Path,
    doc: &Map<String, Value>,
) {
    let ep = normalize_endpoint(&value_str(doc, &["endpoint", "url", "locator"]));
    let vc = normalize_vuln_class(&value_str(doc, &["vuln_class", "finding_type", "cwe"]));
    if ep.is_empty() {
        return;
    }
    let key = format!("{ep}::{vc}");
    let entry = clusters.entry(key.clone()).or_insert_with(|| ClusterEntry {
        cluster_key: key,
        endpoint: ep,
        vuln_class: vc,
        status: "refuted".to_string(),
        ..ClusterEntry::default()
    });
    let worker = value_or(doc, "worker", || worker_from_path(root, fp));
    if !worker.is_empty() {
        push_unique(&mut entry.contributors, &worker);
    }
    let status = record_status(doc);
    let auth_context = normalize_auth_context(&value_str(doc, &["auth_context"]));
    push_unique(&mut entry.auth_contexts_tested, &auth_context);
    let reason = value_str(doc, &["reason"]);
    let mut failure_code = value_str(doc, &["failure_code"]).to_ascii_lowercase();
    if !BLOCKER_CODES.contains(&failure_code.as_str()) && status != "blocked" {
        failure_code.clear();
    }
    let unblock_condition = value_str(doc, &["unblock_condition"]);
    let title = value_str(doc, &["title"]);
    if !title.is_empty() && (entry.title.is_empty() || status == "confirmed") {
        entry.title = title.clone();
    }
    let severity = value_str(doc, &["severity"]);
    entry.severity = best_severity(&entry.severity, &severity);
    for (slot, key) in [(&mut entry.cwe, "cwe"), (&mut entry.owasp, "owasp")] {
        if slot.is_empty() {
            *slot = value_str(doc, &[key]);
        }
    }
    if status_order(&status) < status_order(&entry.status) {
        entry.status = status.clone();
    }
    if status == "refuted" {
        push_unique(&mut entry.auth_contexts_refuted, &auth_context);
    }
    let summary = value_str(doc, &["summary", "description"]);
    if status == "blocked" {
        let code = if failure_code.is_empty() {
            "env_or_tool_error".to_string()
        } else {
            failure_code.clone()
        };
        if !entry
            .active_blockers
            .iter()
            .any(|b| b.auth_context == auth_context && b.failure_code == code)
        {
            entry.active_blockers.push(BlockerEntry {
                worker: worker.clone(),
                auth_context: auth_context.clone(),
                failure_code: code,
                reason: non_empty_or(Some(reason.as_str()), &summary),
                unblock_condition: unblock_condition.clone(),
            });
        }
    }
    entry.records.push(ClusterRecord {
        worker,
        status,
        auth_context,
        failure_code,
        reason,
        unblock_condition,
        title,
        severity,
        summary,
        evidence_sha256: value_str(doc, &["evidence_sha256"]),
        poc_path: value_str(doc, &["poc_path"]),
        verified_by: value_str(doc, &["verified_by"]),
        actor_identity: value_str(doc, &["actor_identity"]),
        owner_identity: value_str(doc, &["owner_identity"]),
        identity_provenance: value_str(doc, &["identity_provenance"]),
        identity_verified: doc
            .get("identity_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        witness_id: value_str(doc, &["witness_id"]),
        witness_verified: doc
            .get("witness_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        oracle_class: value_str(doc, &["oracle_class"]),
        path: rel_posix(root, fp),
    });
}

fn forged_jwt_proof_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:alg\s*[:=]\s*['\x22]?none['\x22]?|(?:forged|unsigned|self-signed)\s+(?:signed\s+|admin\s+|hs256\s+|bearer\s+)?(?:jwt|token)|(?:jwt|token)\s+forged\s+with|algorithm\s+confusion|hmac\s+key\s+set\s+to.{0,60}public\s+key|signed\s+with\s+(?:the\s+)?public\s+key)",
        )
        .ok()
    })
    .as_ref()
}

fn placeholder_proof_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:[=?/:\s"'_.-]<(?:[A-Za-z0-9_'-]+[\s_-]){0,3}(?:id|bid|hash|addr|email|user|victim|owner|actor|token|uid|key|pass|password|target|host|path|file|filename|name|value|uuid|jwt|session|secret|seed|otp|code|param|slug|num|nonexistent|order|item|resource|registered|uploaded|placeholder|example|sample|chosen|correct|computed|valid|invalid|answer|result|current|new|base32|base64|hex|digits|rs256|hs256|date|timestamp|ts|day|month|year|md5|sha1|sha256|plaintext|cleartext)(?:[\s_-][A-Za-z0-9_'-]{1,12})?>|=\.\.(?:&|\s|$)|\bEXAMPLE_(?:ID|TOKEN|EMAIL|USER)\b|[a-z0-9]_\*\.[a-z0-9]{2,5}\b)"#,
        )
        .ok()
    })
    .as_ref()
}

fn single_letter_placeholder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"[=?/:'"_.%-]<([A-Za-z])>"#).ok())
        .as_ref()
}

fn has_placeholder_token(text: &str) -> bool {
    if placeholder_proof_re().is_some_and(|re| re.is_match(text)) {
        return true;
    }
    let Some(re) = single_letter_placeholder_re() else {
        return false;
    };
    let lowered = text.to_ascii_lowercase();
    for caps in re.captures_iter(text) {
        let Some(letter) = caps.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if matches!(letter, "a" | "b" | "i" | "p" | "q" | "s" | "u") {
            continue;
        }
        let close_tag = format!("</{}>", letter.to_ascii_lowercase());
        if lowered.contains(&close_tag) {
            continue;
        }
        return true;
    }
    false
}

fn spa_shell_html_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:<app-root\b|<!doctype\s+html\b)").ok())
        .as_ref()
}

fn setup_only_state_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:\bsetup\s*[:=]\s*false\b|["']setup["']\s*:\s*false\b|\bnot\s+(?:yet\s+)?enrolled\b|\bunconfigured\s+account\b)"#,
        )
        .ok()
    })
    .as_ref()
}

fn active_token_misuse_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:accepted\s+as\s+a\s+full\s+session|unrelated\s+endpoint|other\s+user|cross-user|another\s+account|\bbypass\b)",
        )
        .ok()
    })
    .as_ref()
}

fn mfa_status_path_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)/(?:2fa|mfa|totp)/status\b").ok())
        .as_ref()
}

fn curly_placeholder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)[=/_-]\s*\{[A-Za-z0-9_]{0,16}(?:id|uid|uuid|slug|name|file|filename|email|user|token|hash|key|code)\}",
        )
        .ok()
    })
    .as_ref()
}

fn concrete_instance_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:/\d{1,12}(?:\b|[/?.])|[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}|\b(?:id|userid|basketid|orderid|productid)\s*[:=]\s*\d+)",
        )
        .ok()
    })
    .as_ref()
}

fn summary_is_placeholder_only(summary: &str) -> bool {
    let trimmed = summary.trim();
    if !trimmed.is_empty() && trimmed.len() < 4 {
        return true;
    }
    if has_placeholder_token(summary) {
        return true;
    }
    if setup_only_state_re().is_some_and(|re| re.is_match(summary))
        && !active_token_misuse_re().is_some_and(|re| re.is_match(summary))
    {
        return true;
    }
    curly_placeholder_re().is_some_and(|re| re.is_match(summary))
        && !concrete_instance_re().is_some_and(|re| re.is_match(summary))
}

fn has_access_control_proof(records: &[ClusterRecord]) -> bool {
    for r in records {
        if r.status != "confirmed" && r.status != "candidate" {
            continue;
        }
        if r.witness_verified {
            return true;
        }
        if !r.identity_verified {
            continue;
        }
        let actor = r.actor_identity.trim();
        let owner = r.owner_identity.trim();
        let prov = r.identity_provenance.trim().to_ascii_lowercase();
        if !actor.is_empty()
            && !owner.is_empty()
            && actor != owner
            && !prov.is_empty()
            && !in_list(EXPLOIT_PROVENANCE, &prov)
        {
            return true;
        }
    }
    false
}

fn record_is_forgery_chained(r: &ClusterRecord) -> bool {
    if r.witness_verified {
        return false;
    }
    let prov = r.identity_provenance.trim().to_ascii_lowercase();
    (!prov.is_empty() && in_list(EXPLOIT_PROVENANCE, &prov))
        || forged_jwt_proof_re().is_some_and(|re| re.is_match(&r.summary) || re.is_match(&r.title))
}

fn is_forgery_chained_cluster(entry: &ClusterEntry) -> bool {
    if in_list(JWT_SIGNATURE_CLASSES, &entry.vuln_class) {
        return false;
    }
    if entry.records.iter().any(|r| r.witness_verified) {
        return false;
    }
    let confirmed: Vec<&ClusterRecord> = entry
        .records
        .iter()
        .filter(|r| r.status == "confirmed")
        .collect();
    if confirmed.is_empty() {
        return false;
    }
    confirmed.iter().all(|r| record_is_forgery_chained(r))
}

fn is_placeholder_only_cluster(entry: &ClusterEntry) -> bool {
    if entry.records.iter().any(|r| r.witness_verified) {
        return false;
    }
    let confirmed: Vec<&ClusterRecord> = entry
        .records
        .iter()
        .filter(|r| r.status == "confirmed")
        .collect();
    if confirmed.is_empty() {
        return false;
    }
    if entry.endpoint.to_ascii_uppercase().starts_with("GET ")
        && mfa_status_path_re().is_some_and(|re| re.is_match(&entry.endpoint))
        && confirmed.iter().all(|r| {
            !active_token_misuse_re()
                .is_some_and(|re| re.is_match(&r.title) || re.is_match(&r.summary))
        })
    {
        return true;
    }
    confirmed.iter().all(|r| {
        let t = r.title.trim();
        summary_is_placeholder_only(&r.summary)
            || has_placeholder_token(&r.title)
            || (!t.is_empty() && t.len() < 4)
    })
}

fn is_spa_shell_api_fp(entry: &ClusterEntry) -> bool {
    if entry.vuln_class.eq_ignore_ascii_case("CWE-79") {
        return false;
    }
    let path = entry
        .endpoint
        .split_once(' ')
        .map_or(entry.endpoint.as_str(), |(_, p)| p);
    let path_low = path.to_ascii_lowercase();
    if !API_FAMILY_PREFIXES.iter().any(|p| path_low.starts_with(p)) {
        return false;
    }
    if entry.records.iter().any(|r| r.witness_verified) {
        return false;
    }
    let confirmed: Vec<&ClusterRecord> = entry
        .records
        .iter()
        .filter(|r| r.status == "confirmed")
        .collect();
    if confirmed.is_empty() {
        return false;
    }
    confirmed
        .iter()
        .all(|r| spa_shell_html_re().is_some_and(|re| re.is_match(&r.summary)))
}

pub fn build_cluster_index(
    workspace: &Workspace,
    write: bool,
) -> Result<ClusterIndex, GitWorkspaceError> {
    let root = &workspace.integration;
    let main_sha = workspace.main_sha()?;
    let mut clusters: BTreeMap<String, ClusterEntry> = BTreeMap::new();
    let mut surfaces: Vec<SurfaceEntry> = Vec::new();
    let mut notes: Vec<NoteEntry> = Vec::new();

    let surface_keys = ["items", "endpoints", "routes", "rows", "surfaces", "assets"];
    for sf in collect_json_files(&root.join("surface")) {
        let Some(raw) = read_json::<Value>(&sf) else {
            continue;
        };
        let default_worker = worker_from_path(root, &sf);
        let path = rel_posix(root, &sf);
        for rec in json_records(raw, &surface_keys) {
            let (ep, worker, asset_type) = match &rec {
                Value::String(s) => (s.trim().to_string(), String::new(), String::new()),
                Value::Object(obj) => (
                    value_str(obj, &["locator", "endpoint", "url"]),
                    value_str(obj, &["worker"]),
                    value_str(obj, &["asset_type"]),
                ),
                _ => continue,
            };
            if ep.is_empty() {
                continue;
            }
            surfaces.push(SurfaceEntry {
                worker: if worker.is_empty() {
                    default_worker.clone()
                } else {
                    worker
                },
                endpoint: normalize_endpoint(&ep),
                raw_endpoint: ep,
                asset_type: if asset_type.is_empty() {
                    "endpoint".to_string()
                } else {
                    asset_type
                },
                path: path.clone(),
            });
        }
    }

    for folder in ["findings", "claims"] {
        for fp in collect_json_files(&root.join(folder)) {
            if let Some(Value::Object(doc)) = read_json::<Value>(&fp) {
                add_finding(&mut clusters, root, &fp, &doc);
            }
        }
    }

    for entry in clusters.values_mut() {
        if entry.severity.is_empty() {
            entry.severity = "medium".to_string();
        }
        let is_jwt_sig = in_list(JWT_SIGNATURE_CLASSES, &entry.vuln_class);
        entry.records.sort_by_key(|r| {
            (
                if r.witness_verified { 0_u8 } else { 1_u8 },
                if r.identity_verified { 0_u8 } else { 1_u8 },
                if is_jwt_sig || !record_is_forgery_chained(r) {
                    0_u8
                } else {
                    1_u8
                },
                if !summary_is_placeholder_only(&r.summary) {
                    0_u8
                } else {
                    1_u8
                },
                status_order(&r.status),
                if !r.evidence_sha256.trim().is_empty() || !r.poc_path.trim().is_empty() {
                    0_u8
                } else {
                    1_u8
                },
            )
        });
        if let Some(first) = entry.records.first()
            && (first.witness_verified
                || (!is_jwt_sig
                    && !record_is_forgery_chained(first)
                    && !summary_is_placeholder_only(&first.summary)))
            && !first.title.trim().is_empty()
        {
            entry.title = first.title.trim().to_string();
        }
        entry.auth_contexts_tested.sort();
        entry.auth_contexts_tested.dedup();
        let has_proof = entry.records.iter().any(|r| {
            (r.status == "confirmed" || r.status == "candidate")
                && (!r.evidence_sha256.trim().is_empty() || !r.poc_path.trim().is_empty())
        });
        if entry.status == "confirmed"
            && (entry.severity.eq_ignore_ascii_case("high")
                || entry.severity.eq_ignore_ascii_case("critical"))
            && !has_proof
        {
            entry.status = "candidate".to_string();
            entry.needs_evidence = true;
        }
        if entry.status == "confirmed"
            && (entry.severity.eq_ignore_ascii_case("medium")
                || entry.severity.eq_ignore_ascii_case("high")
                || entry.severity.eq_ignore_ascii_case("critical"))
            && in_list(ACCESS_CONTROL_CLASSES, &entry.vuln_class)
            && !has_access_control_proof(&entry.records)
        {
            entry.status = "candidate".to_string();
            entry.needs_evidence = true;
            entry.needs_two_identity = true;
        }
        if entry.status == "confirmed" && is_forgery_chained_cluster(entry) {
            entry.status = "candidate".to_string();
            entry.needs_evidence = true;
            entry.needs_two_identity = true;
        }
        if entry.status == "confirmed"
            && (is_placeholder_only_cluster(entry) || is_spa_shell_api_fp(entry))
        {
            entry.status = "candidate".to_string();
            entry.needs_evidence = true;
        }
        if entry.status == "confirmed"
            && entry.severity.eq_ignore_ascii_case("medium")
            && entry
                .records
                .iter()
                .any(|r| r.witness_verified && in_list(HIGH_FLOOR_ORACLES, &r.oracle_class))
        {
            entry.severity = "high".to_string();
        }
        if entry.status == "confirmed" {
            entry.auth_contexts_refuted.clear();
            entry.active_blockers.clear();
        } else {
            entry.auth_contexts_refuted.sort();
            entry.auth_contexts_refuted.dedup();
        }
    }

    for folder in ["notes", "negative"] {
        for nf in collect_json_files(&root.join(folder)) {
            let Some(raw) = read_json::<Value>(&nf) else {
                continue;
            };
            let default_worker = worker_from_path(root, &nf);
            let path = rel_posix(root, &nf);
            for rec in json_records(raw, &["items", "notes"]) {
                let Some(doc) = rec.as_object() else {
                    continue;
                };
                let raw_vc = value_str(doc, &["vuln_class", "check"]);
                notes.push(NoteEntry {
                    worker: value_or(doc, "worker", || default_worker.clone()),
                    endpoint: normalize_endpoint(&value_str(doc, &["endpoint", "url", "locator"])),
                    vuln_class: if raw_vc.is_empty() {
                        raw_vc
                    } else {
                        normalize_vuln_class(&raw_vc)
                    },
                    summary: value_str(doc, &["summary", "note", "detail", "result"]),
                    path: path.clone(),
                });
            }
        }
    }

    let mut confirmed_jwt_keys: Vec<(u8, String)> = clusters
        .values()
        .filter(|e| e.status == "confirmed" && e.vuln_class == "CWE-347")
        .map(|e| (severity_rank(&e.severity), e.cluster_key.clone()))
        .collect();
    confirmed_jwt_keys.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, dup_key) in confirmed_jwt_keys.into_iter().skip(1) {
        if let Some(extra) = clusters.get_mut(&dup_key) {
            extra.status = "refuted".to_string();
            extra.needs_evidence = false;
        }
    }

    type FamGroupMap = BTreeMap<(String, String), Vec<(u8, u8, String)>>;
    let mut by_ep_fam: FamGroupMap = BTreeMap::new();
    for e in clusters.values() {
        if e.status != "confirmed" || e.endpoint.is_empty() {
            continue;
        }
        if let Some(fam) = cwe_synonym_family(&e.vuln_class) {
            let has_w = if e.records.iter().any(|r| r.witness_verified) {
                0_u8
            } else {
                1_u8
            };
            by_ep_fam
                .entry((e.endpoint.clone(), fam.to_string()))
                .or_default()
                .push((
                    has_w,
                    u8::MAX - severity_rank(&e.severity),
                    e.cluster_key.clone(),
                ));
        }
    }
    for mut group in by_ep_fam.into_values() {
        if group.len() <= 1 {
            continue;
        }
        group.sort();
        for (_, _, dup_key) in group.into_iter().skip(1) {
            if let Some(extra) = clusters.get_mut(&dup_key) {
                extra.status = "refuted".to_string();
                extra.needs_evidence = false;
            }
        }
    }

    let mut authz_get_sev: BTreeMap<String, u8> = BTreeMap::new();
    for e in clusters.values() {
        if e.status == "confirmed"
            && e.endpoint.starts_with("GET ")
            && cwe_synonym_family(&e.vuln_class) == Some("authz_access")
        {
            let sv = severity_rank(&e.severity.to_ascii_lowercase());
            authz_get_sev
                .entry(e.endpoint.clone())
                .and_modify(|cur| {
                    if sv > *cur {
                        *cur = sv;
                    }
                })
                .or_insert(sv);
        }
    }
    for e in clusters.values_mut() {
        if e.status == "confirmed"
            && let Some(&authz_sv) = authz_get_sev.get(&e.endpoint)
            && cwe_synonym_family(&e.vuln_class) == Some("info_exposure")
            && (!e.records.iter().any(|r| r.witness_verified)
                || severity_rank(&e.severity.to_ascii_lowercase()) <= authz_sv)
        {
            e.status = "refuted".to_string();
            e.needs_evidence = false;
        }
    }

    let mut ordered: Vec<ClusterEntry> = clusters.into_values().collect();
    ordered.sort_by(|a, b| {
        status_order(&a.status)
            .cmp(&status_order(&b.status))
            .then_with(|| a.cluster_key.cmp(&b.cluster_key))
    });
    let count = |status: &str| ordered.iter().filter(|c| c.status == status).count();
    let unique_surfaces: BTreeSet<&str> = surfaces.iter().map(|s| s.endpoint.as_str()).collect();
    let unworked_all = compute_unworked_surfaces(&surfaces, &ordered);
    let crud_obligations = compute_crud_obligations(&surfaces, &ordered);
    let (coverage_counts, coverage_gaps) = compute_attack_class_coverage(&ordered);
    let (good_turing_coverage_pct, unworked_patch_count) =
        compute_discovery_telemetry(&surfaces, &ordered);
    let index = ClusterIndex {
        main: main_sha,
        cluster_count: ordered.len(),
        confirmed_count: count("confirmed"),
        blocked_count: count("blocked"),
        refuted_count: count("refuted"),
        surface_count: unique_surfaces.len(),
        unworked_surface_count: unworked_all.len(),
        unworked_patch_count,
        good_turing_coverage_pct,
        unworked_top: unworked_all.into_iter().take(25).collect(),
        crud_obligations,
        blocked_auth_required: compute_blocked_auth_required(&ordered),
        chained_intents: compute_chained_intents(&ordered),
        coverage_counts,
        coverage_gaps,
        clusters: ordered,
        surfaces,
        notes,
    };
    if write {
        workspace.ensure_aux_dirs()?;
        write_pretty_json(&workspace.projection_dir.join("clusters.json"), &index)?;
    }
    Ok(index)
}

fn key_set(keys: Option<&Vec<String>>) -> BTreeSet<String> {
    keys.into_iter().flatten().cloned().collect()
}

fn update_momentum(
    workspace: &Workspace,
    index: &ClusterIndex,
    evaluate: bool,
) -> Result<MomentumState, GitWorkspaceError> {
    let mpath = workspace.projection_dir.join("momentum.json");
    let prev: Option<MomentumState> = read_json(&mpath);
    let prev_clusters = key_set(prev.as_ref().map(|p| &p.seen_cluster_keys));
    let prev_surfaces = key_set(prev.as_ref().map(|p| &p.seen_surface_keys));
    let prev_confirmed = key_set(prev.as_ref().map(|p| &p.seen_confirmed_keys));
    let prev_peers = prev.as_ref().map_or(0, |p| p.seen_peer_total);
    let curr_clusters: BTreeSet<String> = index
        .clusters
        .iter()
        .map(|c| c.cluster_key.clone())
        .collect();
    let curr_surfaces: BTreeSet<String> =
        index.surfaces.iter().map(|s| s.endpoint.clone()).collect();
    let curr_confirmed: BTreeSet<String> = index
        .clusters
        .iter()
        .filter(|c| c.status == "confirmed")
        .map(|c| c.cluster_key.clone())
        .collect();
    let curr_peers: usize = index
        .clusters
        .iter()
        .filter(|c| matches!(c.status.as_str(), "confirmed" | "candidate"))
        .map(|c| c.contributors.len())
        .sum();
    let novel = !curr_clusters.is_subset(&prev_clusters)
        || !curr_surfaces.is_subset(&prev_surfaces)
        || !curr_confirmed.is_subset(&prev_confirmed)
        || curr_peers > prev_peers;
    let mut quiet = prev.as_ref().map_or(0, |p| p.global_quiet_streak);
    if evaluate {
        quiet = if novel { 0 } else { quiet.saturating_add(1) };
    }
    let high_value_left = index
        .unworked_top
        .iter()
        .any(|u| u.priority == "P1" || u.priority == "P2");
    let limit = if high_value_left {
        QUIET_STREAK_LIMIT * 2
    } else {
        QUIET_STREAK_LIMIT
    };
    let state = MomentumState {
        main: index.main.clone(),
        novel: evaluate && novel,
        global_quiet_streak: quiet,
        quiet_streak_limit: limit,
        diminishing_returns_paused: quiet >= limit,
        seen_peer_total: prev_peers.max(curr_peers),
        seen_cluster_keys: prev_clusters.union(&curr_clusters).cloned().collect(),
        seen_surface_keys: prev_surfaces.union(&curr_surfaces).cloned().collect(),
        seen_confirmed_keys: prev_confirmed.union(&curr_confirmed).cloned().collect(),
    };
    workspace.ensure_aux_dirs()?;
    write_pretty_json(&mpath, &state)?;
    Ok(state)
}

fn split_method(endpoint: &str) -> (String, &str) {
    match endpoint.split_once(' ') {
        Some((m, rest)) if HTTP_METHODS.contains(&m.to_ascii_uppercase().as_str()) => {
            (m.to_ascii_uppercase(), rest)
        }
        _ => (String::new(), endpoint),
    }
}

fn contains_any(text: &str, tokens: &str) -> bool {
    tokens.split_whitespace().any(|tok| text.contains(tok))
}

fn endpoint_priority(endpoint: &str) -> (u32, &'static str) {
    let (method, path) = split_method(endpoint);
    let path = path.to_ascii_lowercase();
    let bonus = if WRITE_METHODS.contains(&method.as_str()) {
        5
    } else {
        0
    };
    let (score, tier) = if contains_any(&path, P1_PATH_TOKENS) {
        (100, "P1")
    } else if contains_any(&path, P2_PATH_TOKENS) {
        (70, "P2")
    } else if P3_PATH_PREFIXES.iter().any(|p| path.starts_with(p)) {
        (40, "P3")
    } else {
        (10, "P4")
    };
    (score + bonus, tier)
}

fn endpoint_patch(endpoint: &str) -> String {
    let lower = split_method(endpoint).1.to_ascii_lowercase();
    let segs: Vec<&str> = lower
        .split('/')
        .filter(|s| !s.is_empty() && *s != "{id}")
        .take(3)
        .collect();
    if segs.len() >= 3
        && matches!(segs[0], "api" | "rest" | "b2b")
        && matches!(segs[1], "v1" | "v2" | "v3" | "v4")
    {
        format!("/{}", segs[..3].join("/"))
    } else {
        format!(
            "/{}",
            segs.iter().take(2).copied().collect::<Vec<_>>().join("/")
        )
    }
}

fn pheromone_weight(severity: &str) -> i32 {
    match severity.trim().to_ascii_lowercase().as_str() {
        "critical" => 18,
        "high" => 12,
        "low" => 2,
        "info" | "informational" => 0,
        _ => 6,
    }
}

fn is_anon_auth_label(raw: &str) -> bool {
    normalize_auth_context(raw) == "anon"
}

fn has_auth_signal(clusters: &[ClusterEntry]) -> bool {
    clusters.iter().any(|c| {
        c.auth_contexts_tested
            .iter()
            .any(|a| !is_anon_auth_label(a))
            || (c.status == "confirmed"
                && in_list(
                    "CWE-89 CWE-287 CWE-347 CWE-639",
                    &c.vuln_class.to_ascii_uppercase(),
                )
                && contains_any(
                    &c.endpoint.to_ascii_lowercase(),
                    "login user auth token session register",
                ))
    })
}

fn compute_chained_intents(clusters: &[ClusterEntry]) -> Vec<String> {
    let confirmed: Vec<(String, String, &ClusterEntry)> = clusters
        .iter()
        .filter(|c| c.status == "confirmed")
        .map(|c| {
            (
                c.vuln_class.to_ascii_uppercase(),
                c.endpoint.to_ascii_lowercase(),
                c,
            )
        })
        .collect();
    if confirmed.is_empty() {
        return Vec::new();
    }
    let any_cwe = |cwes: &str| confirmed.iter().any(|(vc, _, _)| in_list(cwes, vc));
    let any_ep = |tokens: &str| confirmed.iter().any(|(_, ep, _)| contains_any(ep, tokens));
    let any_cwe_or_ep = |cwes: &str, tokens: &str| {
        confirmed
            .iter()
            .any(|(vc, ep, _)| in_list(cwes, vc) || contains_any(ep, tokens))
    };
    let cwe_count = |cwe: &str| confirmed.iter().filter(|(vc, _, _)| vc == cwe).count();
    let write_authz_count = confirmed
        .iter()
        .filter(|(vc, _, c)| {
            in_list("CWE-285 CWE-639 CWE-862 CWE-863 CWE-915", vc)
                && c.endpoint
                    .split_once(' ')
                    .is_some_and(|(m, _)| WRITE_METHODS.contains(&m.to_ascii_uppercase().as_str()))
        })
        .count();
    let rules = [
        (
            any_cwe_or_ep("CWE-321 CWE-798", "key jwks pem secret .well-known")
                && !any_cwe("CWE-347"),
            "Key/secret leak confirmed -> test JWT alg-confusion (RS256->HS256 / none) & forged privileged token (CWE-347)",
        ),
        (
            cwe_count("CWE-89") == 1,
            "SQLi confirmed on 1 route -> pivot to login auth-bypass and UNION search/order extraction (CWE-89)",
        ),
        (
            any_cwe_or_ep(
                "CWE-538 CWE-548 CWE-552",
                "/ftp /backup /logs /support /upload /quarantine",
            ) && !any_cwe("CWE-22"),
            "File/directory exposure confirmed -> test path traversal & null-byte extension bypass (%2500.md) (CWE-22)",
        ),
        (
            has_auth_signal(clusters) && write_authz_count < 4,
            "Authenticated session active -> test cross-user PUT/PATCH/DELETE IDOR, BFLA & mass assignment (CWE-639/CWE-863/CWE-915)",
        ),
        (
            any_ep("basket cart wallet order coupon checkout payment quantity deluxe")
                && cwe_count("CWE-840") < 3,
            "Commerce surface confirmed -> test negative qty/price, forged coupons & wallet/deluxe checkout bypass (CWE-840)",
        ),
        (
            (confirmed.len() >= 8
                || any_ep("review feedback comment profile complaint b2b xml yaml upload"))
                && !any_cwe("CWE-79 CWE-94 CWE-611 CWE-943 CWE-1336"),
            "Input/upload surface active -> test stored XSS (CWE-79), SSTI (CWE-94/CWE-1336), NoSQLi (CWE-943) & XXE/YAML (CWE-611)",
        ),
    ];
    rules
        .into_iter()
        .filter(|(fires, _)| *fires)
        .map(|(_, intent)| intent.to_string())
        .take(6)
        .collect()
}

fn extract_resource_family(endpoint: &str) -> String {
    let (_, path) = split_method(endpoint);
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return String::new();
    }
    let has_id = segs.contains(&"{id}");
    let norm_path = format!("/{}", segs.join("/"));
    let lower_path = norm_path.to_ascii_lowercase();
    let has_api_prefix = API_FAMILY_PREFIXES
        .iter()
        .any(|p| lower_path.starts_with(p));
    if !has_id && !has_api_prefix {
        return String::new();
    }
    let family_segs: &[&str] = if segs.last() == Some(&"{id}") && segs.len() >= 2 {
        &segs[..segs.len() - 1]
    } else if segs.len() == 2 && has_api_prefix {
        &segs[..]
    } else if segs.len() >= 3
        && matches!(segs[1].to_ascii_lowercase().as_str(), "v1" | "v2" | "v3")
        && segs[2] != "{id}"
    {
        &segs[..3]
    } else {
        return String::new();
    };
    let leaf = family_segs
        .last()
        .copied()
        .unwrap_or("")
        .to_ascii_lowercase();
    if leaf.is_empty()
        || in_list(SKIP_FAMILY_SEGMENTS, &leaf)
        || leaf.contains('.')
        || leaf.starts_with('{')
    {
        return String::new();
    }
    format!("/{}", family_segs.join("/"))
}

fn compute_crud_obligations(
    surfaces: &[SurfaceEntry],
    clusters: &[ClusterEntry],
) -> Vec<CrudObligationEntry> {
    let mut families: BTreeSet<String> = BTreeSet::new();
    for s in surfaces {
        let fam = extract_resource_family(&s.endpoint);
        if !fam.is_empty() {
            families.insert(fam);
        }
    }
    for c in clusters {
        let fam = extract_resource_family(&c.endpoint);
        if !fam.is_empty() {
            families.insert(fam);
        }
    }
    if families.is_empty() {
        return Vec::new();
    }
    let mut covered_auth_ops: BTreeSet<(String, String)> = BTreeSet::new();
    let mut confirmed_families: BTreeSet<String> = BTreeSet::new();
    let mut confirmed_prefix_verbs: BTreeSet<(String, String)> = BTreeSet::new();
    for c in clusters {
        let (method, _) = split_method(&c.endpoint);
        if method.is_empty() {
            continue;
        }
        let fam = extract_resource_family(&c.endpoint);
        if fam.is_empty() {
            continue;
        }
        let has_auth = c
            .auth_contexts_tested
            .iter()
            .any(|a| !is_anon_auth_label(a));
        if c.status == "confirmed" {
            covered_auth_ops.insert((method.clone(), fam.clone()));
            if c.severity.eq_ignore_ascii_case("high")
                || c.severity.eq_ignore_ascii_case("critical")
            {
                confirmed_families.insert(fam.clone());
                let prefix = format!(
                    "/{}",
                    fam.trim_start_matches('/').split('/').next().unwrap_or("")
                );
                if in_list(ACCESS_CONTROL_CLASSES, &c.vuln_class) {
                    confirmed_prefix_verbs.insert((prefix, method));
                }
            }
        } else if c.status == "refuted" && has_auth {
            covered_auth_ops.insert((method, fam));
        }
    }
    let verb_specs: &[(&str, &str, &str, u32)] = &[
        ("PUT", "/{id}", "bola_write", 92),
        ("DELETE", "/{id}", "bola_delete", 90),
        ("POST", "", "mass_assign_or_bfla_create", 88),
        ("GET", "/{id}", "bola_read", 80),
    ];
    let mut obligations: Vec<CrudObligationEntry> = Vec::new();
    for fam in &families {
        let prefix = format!(
            "/{}",
            fam.trim_start_matches('/').split('/').next().unwrap_or("")
        );
        let (base_pri, _) = endpoint_priority(&format!("GET {fam}"));
        let fam_hit_boost = if confirmed_families.contains(fam) {
            40
        } else {
            0
        };
        for &(method, suffix, obl_kind, verb_weight) in verb_specs {
            if covered_auth_ops.contains(&(method.to_string(), fam.clone())) {
                continue;
            }
            let clonal_boost =
                if confirmed_prefix_verbs.contains(&(prefix.clone(), method.to_string())) {
                    25
                } else {
                    0
                };
            obligations.push(CrudObligationEntry {
                endpoint: format!("{method} {fam}{suffix}"),
                family: fam.clone(),
                obligation: obl_kind.to_string(),
                score: base_pri + verb_weight + fam_hit_boost + clonal_boost,
            });
        }
    }
    obligations.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.endpoint.cmp(&b.endpoint))
    });
    obligations.truncate(24);
    obligations
}

fn compute_attack_class_coverage(
    clusters: &[ClusterEntry],
) -> (BTreeMap<String, usize>, Vec<String>) {
    let mut counts: Vec<(&str, usize)> = ATTACK_CLASS_BUCKETS
        .iter()
        .map(|(name, _)| (*name, 0))
        .collect();
    for cluster in clusters {
        let vc = cluster.vuln_class.to_ascii_uppercase();
        if let Some(i) = ATTACK_CLASS_BUCKETS
            .iter()
            .position(|(_, cwes)| in_list(cwes, &vc))
        {
            counts[i].1 += 1;
        }
    }
    let gaps = counts
        .iter()
        .filter(|(_, n)| *n == 0)
        .map(|(name, _)| (*name).to_string())
        .collect();
    let counts = counts
        .into_iter()
        .map(|(name, n)| (name.to_string(), n))
        .collect();
    (counts, gaps)
}

fn compute_discovery_telemetry(
    surfaces: &[SurfaceEntry],
    clusters: &[ClusterEntry],
) -> (u32, usize) {
    let worked: BTreeSet<&str> = clusters.iter().map(|c| c.endpoint.as_str()).collect();
    let unworked_patches: BTreeSet<String> = surfaces
        .iter()
        .filter(|s| !s.endpoint.is_empty() && !worked.contains(s.endpoint.as_str()))
        .map(|s| endpoint_patch(&s.endpoint))
        .collect();
    let mut confirmed_patch_counts: BTreeMap<String, usize> = BTreeMap::new();
    for c in clusters
        .iter()
        .filter(|c| c.status == "confirmed" && !c.endpoint.is_empty())
    {
        *confirmed_patch_counts
            .entry(endpoint_patch(&c.endpoint))
            .or_default() += 1;
    }
    let confirmed_total: usize = confirmed_patch_counts.values().sum();
    if confirmed_total < 5 {
        return (0, unworked_patches.len());
    }
    let singletons = confirmed_patch_counts.values().filter(|&&n| n == 1).count();
    let raw = (100.0_f64 * (1.0 - (singletons as f64) / (confirmed_total as f64)) + 0.5).floor();
    (raw.clamp(0.0, 100.0) as u32, unworked_patches.len())
}

fn compute_unworked_surfaces(
    surfaces: &[SurfaceEntry],
    clusters: &[ClusterEntry],
) -> Vec<UnworkedSurfaceEntry> {
    let worked: BTreeSet<&str> = clusters.iter().map(|c| c.endpoint.as_str()).collect();
    let all_eps: BTreeSet<&str> = surfaces
        .iter()
        .map(|s| s.endpoint.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let mut confirmed_max: BTreeMap<String, i32> = BTreeMap::new();
    let mut confirmed_cnt: BTreeMap<String, i32> = BTreeMap::new();
    let mut refuted_cnt: BTreeMap<String, i32> = BTreeMap::new();
    let mut worked_cnt: BTreeMap<String, usize> = BTreeMap::new();
    for c in clusters.iter().filter(|c| !c.endpoint.is_empty()) {
        let patch = endpoint_patch(&c.endpoint);
        *worked_cnt.entry(patch.clone()).or_default() += 1;
        if c.status == "confirmed" {
            let slot = confirmed_max.entry(patch.clone()).or_default();
            *slot = (*slot).max(pheromone_weight(&c.severity));
            *confirmed_cnt.entry(patch).or_default() += 1;
        } else if c.status == "refuted" {
            *refuted_cnt.entry(patch).or_default() += 1;
        }
    }
    let total_worked: usize = worked_cnt.values().sum();
    let auth_active = has_auth_signal(clusters);
    let mut ranked: Vec<UnworkedSurfaceEntry> = all_eps
        .difference(&worked)
        .map(|ep| {
            let (base_score, tier) = endpoint_priority(ep);
            let (method, path) = split_method(ep);
            let phase_delta: i32 = if !WRITE_METHODS.contains(&method.as_str()) {
                0
            } else if auth_active {
                10
            } else if !contains_any(&path.to_ascii_lowercase(), AUTH_ACQ_TOKENS) {
                -10
            } else {
                0
            };
            let patch = endpoint_patch(ep);
            let get = |m: &BTreeMap<String, i32>| m.get(&patch).copied().unwrap_or(0);
            let pheromone = (get(&confirmed_max) + (get(&confirmed_cnt) - 1).max(0) * 2).min(24);
            let depletion = (get(&refuted_cnt) * 7).min(28);
            let worked_p = worked_cnt.get(&patch).copied().unwrap_or(0);
            let total_confirmed: i32 = confirmed_cnt.values().sum();
            let conf_p = get(&confirmed_cnt);
            let mvt_penalty: i32 = if total_worked >= 6
                && conf_p >= 1
                && worked_p >= 4
                && ((conf_p as f64) / (worked_p as f64))
                    < 0.5 * ((total_confirmed as f64) / (total_worked as f64))
            {
                14
            } else {
                0
            };
            let total_depletion = (depletion + mvt_penalty).min(28);
            let ucb = (8.0_f64
                * (((total_worked as f64) + 2.0).ln() / ((worked_p as f64) + 1.0)).sqrt())
            .floor() as i32;
            let score = ((base_score as i32) + phase_delta + pheromone - total_depletion + ucb)
                .max(1) as u32;
            UnworkedSurfaceEntry {
                endpoint: (*ep).to_string(),
                priority: tier.to_string(),
                score,
            }
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.endpoint.cmp(&b.endpoint))
    });
    ranked
}

fn compute_blocked_auth_required(clusters: &[ClusterEntry]) -> Vec<String> {
    let mut confirmed_auth_eps: BTreeSet<&str> = BTreeSet::new();
    let mut blocked_eps: BTreeSet<&str> = BTreeSet::new();
    for cluster in clusters.iter().filter(|c| !c.endpoint.is_empty()) {
        let endpoint = cluster.endpoint.as_str();
        if cluster.status == "confirmed" {
            if cluster
                .auth_contexts_tested
                .iter()
                .any(|a| !is_anon_auth_label(a))
            {
                confirmed_auth_eps.insert(endpoint);
            }
        } else if cluster.status == "blocked"
            && cluster
                .active_blockers
                .iter()
                .any(|b| b.failure_code == "auth_required")
        {
            blocked_eps.insert(endpoint);
        }
    }
    let mut ranked: Vec<String> = blocked_eps
        .difference(&confirmed_auth_eps)
        .map(|ep| (*ep).to_string())
        .collect();
    ranked.sort_by(|a, b| {
        endpoint_priority(b)
            .0
            .cmp(&endpoint_priority(a).0)
            .then_with(|| a.cmp(b))
    });
    ranked.truncate(15);
    ranked
}

fn truncate_text(raw: &str, limit: usize) -> String {
    let text = collapse_ws(raw);
    if text.chars().count() <= limit {
        return text;
    }
    let trimmed: String = text.chars().take(limit.saturating_sub(1)).collect();
    format!("{}…", trimmed.trim_end())
}

fn non_empty_or(value: Option<&str>, fallback: &str) -> String {
    value
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn format_cluster_line(c: &ClusterEntry, include_peers: bool, summary_limit: usize) -> String {
    let first_summary = c.records.first().map(|r| r.summary.as_str());
    let summary = truncate_text(
        &non_empty_or(Some(c.title.as_str()), first_summary.unwrap_or_default()),
        summary_limit,
    );
    let peers = if include_peers {
        format!(" (peers: {})", c.contributors.len())
    } else {
        String::new()
    };
    let needs_ev = if c.needs_evidence {
        " [NEEDS EVIDENCE]"
    } else {
        ""
    };
    format!(
        "- [{}]{needs_ev} `{}` ({}) — {summary}{peers}",
        c.severity.to_ascii_uppercase(),
        c.endpoint,
        c.vuln_class,
    )
}

fn format_blocked_line(c: &ClusterEntry) -> String {
    let first = c.active_blockers.first();
    let fc = non_empty_or(first.map(|b| b.failure_code.as_str()), "env_or_tool_error");
    let auth = non_empty_or(first.map(|b| b.auth_context.as_str()), "anon");
    let reason = truncate_text(
        &non_empty_or(first.map(|b| b.reason.as_str()), &c.title),
        90,
    );
    let unblock = truncate_text(
        &non_empty_or(first.map(|b| b.unblock_condition.as_str()), ""),
        70,
    );
    let tail = if unblock.is_empty() {
        String::new()
    } else {
        format!(" | unblock: {unblock}")
    };
    format!(
        "- [{fc}] `{}` ({}, auth={auth}) — {reason}{tail}",
        c.endpoint, c.vuln_class
    )
}

fn record_reason(r: &ClusterRecord) -> &str {
    if r.reason.is_empty() {
        &r.summary
    } else {
        &r.reason
    }
}

fn format_refuted_line(c: &ClusterEntry) -> String {
    let auths = if c.auth_contexts_refuted.is_empty() {
        "anon".to_string()
    } else {
        c.auth_contexts_refuted.join(", ")
    };
    let first_refuted = c.records.iter().find(|r| r.status == "refuted");
    let reason = truncate_text(
        &non_empty_or(first_refuted.map(record_reason), "ruled out"),
        90,
    );
    format!(
        "- `{}` ({}, auth=[{auths}]) — {reason}",
        c.endpoint, c.vuln_class
    )
}

fn endpoint_path(endpoint: &str) -> &str {
    endpoint.split_once(' ').map_or(endpoint, |(_, p)| p)
}

pub fn check_novelty(
    workspace: &Workspace,
    endpoint: &str,
    vuln_class: &str,
    auth_context: &str,
) -> Result<NoveltyResult, GitWorkspaceError> {
    let ep = normalize_endpoint(endpoint);
    let vc = normalize_vuln_class(vuln_class);
    let auth = normalize_auth_context(auth_context);
    let key = format!("{ep}::{vc}");
    let index = match read_json::<ClusterIndex>(&workspace.projection_dir.join("clusters.json")) {
        Some(parsed) => parsed,
        None => build_cluster_index(workspace, false)?,
    };
    let result = |novel: bool, reason: &str, hint: String, next_action: &str| NoveltyResult {
        novel,
        reason: reason.to_string(),
        cluster_key: key.clone(),
        endpoint: ep.clone(),
        vuln_class: vc.clone(),
        auth_context: auth.clone(),
        hint: Some(hint),
        next_action: Some(next_action.to_string()),
        ..NoveltyResult::default()
    };
    let Some(matched) = index.clusters.iter().find(|c| c.cluster_key == key) else {
        let siblings: Vec<SiblingClusterSummary> = index
            .clusters
            .iter()
            .filter(|c| c.endpoint == ep && (c.status == "confirmed" || c.status == "candidate"))
            .map(|c| SiblingClusterSummary {
                vuln_class: c.vuln_class.clone(),
                status: c.status.clone(),
                title: c.title.clone(),
            })
            .collect();
        let family = cwe_synonym_family(&vc);
        let confirmed = |c: &&ClusterEntry| c.status == "confirmed";
        if let Some(family_name) = family
            && let Some(same) = index.clusters.iter().filter(confirmed).find(|c| {
                c.endpoint == ep
                    && (cwe_synonym_family(&c.vuln_class) == Some(family_name)
                        || (family_name == "info_exposure"
                            && ep.starts_with("GET ")
                            && cwe_synonym_family(&c.vuln_class) == Some("authz_access")))
            })
        {
            return Ok(NoveltyResult {
                matched_cluster_key: Some(same.cluster_key.clone()),
                same_endpoint_clusters: Some(siblings),
                ..result(
                    false,
                    "already_confirmed_in_same_family",
                    format!(
                        "Endpoint already confirmed under synonym CWE ({}) in family {family_name}; skip duplicate probe.",
                        same.vuln_class
                    ),
                    "Skip immediately; do not re-probe or commit a synonym-CWE duplicate.",
                )
            });
        }
        let sib_ep = collection_item_sibling(&ep);
        if !sib_ep.is_empty()
            && let Some(sib) = index.clusters.iter().filter(confirmed).find(|c| {
                c.endpoint == sib_ep
                    && (c.vuln_class == vc
                        || (family.is_some() && cwe_synonym_family(&c.vuln_class) == family))
            })
        {
            return Ok(NoveltyResult {
                matched_cluster_key: Some(sib.cluster_key.clone()),
                same_endpoint_clusters: Some(siblings),
                ..result(
                    false,
                    "already_confirmed_collection_or_item_sibling",
                    format!(
                        "Collection/item sibling already confirmed ({}); skip duplicate probe.",
                        sib.cluster_key
                    ),
                    "Skip immediately; pivot to a distinct endpoint or attack class.",
                )
            });
        }
        if vc == "CWE-347"
            && let Some(jwt_match) = index
                .clusters
                .iter()
                .filter(confirmed)
                .find(|c| c.vuln_class == "CWE-347")
        {
            return Ok(NoveltyResult {
                matched_cluster_key: Some(jwt_match.cluster_key.clone()),
                ..result(
                    false,
                    "already_confirmed_global_jwt_flaw",
                    format!(
                        "JWT signature flaw already confirmed on {}; test this route with two clean low-priv identities instead of forged tokens.",
                        jwt_match.endpoint
                    ),
                    "Skip forged-token duplicate; run `cyber git check-novelty --endpoint <endpoint> --vuln-class CWE-639 --auth-context <low-privilege identity>`, and if it is novel, send the same request as two low-privilege identities and compare the replies.",
                )
            });
        }
        if vc == "CWE-434"
            && let Some(upload) = index.clusters.iter().filter(confirmed).find(|c| {
                c.vuln_class == "CWE-434" && endpoint_path(&c.endpoint) == endpoint_path(&ep)
            })
        {
            return Ok(NoveltyResult {
                matched_cluster_key: Some(upload.cluster_key.clone()),
                ..result(
                    false,
                    "already_confirmed",
                    format!(
                        "Upload flaw already confirmed on {}; skip cross-verb duplicate.",
                        upload.endpoint
                    ),
                    "Skip immediately; do not log CWE-434 twice for the same upload path.",
                )
            });
        }
        if siblings.is_empty() {
            return Ok(NoveltyResult {
                hint: None,
                ..result(
                    true,
                    "unseen",
                    String::new(),
                    "Send 1-2 targeted probes, then commit confirmed/blocked/refuted before finishing.",
                )
            });
        }
        let sib_desc = siblings
            .iter()
            .map(|s| format!("{} ({})", s.vuln_class, s.status))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(NoveltyResult {
            same_endpoint_clusters: Some(siblings),
            ..result(
                true,
                "unseen",
                format!(
                    "Endpoint already has cluster(s): {sib_desc}. Verify this is a distinct root cause (not a synonym CWE for the same flaw) before probing or committing."
                ),
                "Check existing same-endpoint clusters first; if same root cause under another CWE, skip without probing or committing a duplicate/refuted record, else send 1-2 probes and commit.",
            )
        });
    };
    if matched.status == "confirmed" {
        return Ok(result(
            false,
            "already_confirmed",
            "Already confirmed on main; skip duplicate probe.".to_string(),
            "Skip immediately; do not re-probe this confirmed endpoint.",
        ));
    }
    let refuted = &matched.auth_contexts_refuted;
    if refuted.contains(&auth) {
        let prior_reason = matched
            .records
            .iter()
            .find(|r| r.status == "refuted" && normalize_auth_context(&r.auth_context) == auth)
            .map(|r| record_reason(r).to_string());
        return Ok(NoveltyResult {
            prior_reason,
            ..result(
                false,
                "refuted_in_same_auth",
                format!(
                    "Already ruled out under auth={auth}; test only with a different auth_context or new primitive."
                ),
                "Skip under this auth_context; pivot to an unworked surface.",
            )
        });
    }
    if !refuted.is_empty() {
        return Ok(NoveltyResult {
            refuted_auth_contexts: Some(refuted.clone()),
            ..result(
                true,
                "novel_auth_context",
                format!(
                    "Prior refutation only covers {refuted:?}; testing under auth={auth} is novel."
                ),
                &format!("Proceed: probe under auth={auth} and commit your typed outcome."),
            )
        });
    }
    if matched.status == "blocked"
        && let Some(first) = matched.active_blockers.first()
    {
        let detail = non_empty_or(
            Some(first.unblock_condition.as_str()),
            &non_empty_or(Some(first.reason.as_str()), "check prereq first"),
        );
        return Ok(NoveltyResult {
            failure_code: Some(first.failure_code.clone()),
            unblock_condition: Some(first.unblock_condition.clone()),
            ..result(
                true,
                "previously_blocked",
                format!("Previously blocked ({}): {detail}.", first.failure_code),
                "Only re-probe if unblock_condition is satisfied; otherwise pivot.",
            )
        });
    }
    if matched.needs_evidence {
        return Ok(result(
            true,
            "needs_evidence",
            "High/critical candidate lacks evidence_sha256 or poc_path; verify and attach proof to promote to confirmed."
                .to_string(),
            "Run 1 verification probe and commit confirmed with evidence_sha256 or poc_path.",
        ));
    }
    Ok(result(
        true,
        "already_candidate",
        "Peer candidate exists; probe only to confirm or refute independently.".to_string(),
        "Run 1 verification probe and commit confirmed or refuted.",
    ))
}

fn with_status<'a>(index: &'a ClusterIndex, status: &str) -> Vec<&'a ClusterEntry> {
    index
        .clusters
        .iter()
        .filter(|c| c.status == status)
        .collect()
}

fn capped_lines<T>(items: &[T], cap: usize, render: impl Fn(&T) -> String) -> Vec<String> {
    let mut lines: Vec<String> = items.iter().take(cap).map(render).collect();
    if items.len() > cap {
        lines.push(format!(
            "- ... (+{} more in projection/clusters.json)",
            items.len() - cap
        ));
    }
    lines
}

fn push_section(lines: &mut Vec<String>, title: &str, items: Vec<String>, empty: &str) {
    lines.push(String::new());
    lines.push(title.to_string());
    if items.is_empty() {
        lines.push(empty.to_string());
    } else {
        lines.extend(items);
    }
}

fn render_board(workspace: &Workspace, index: &ClusterIndex, momentum: &MomentumState) -> String {
    let confirmed = with_status(index, "confirmed");
    let candidates = with_status(index, "candidate");
    let blocked = with_status(index, "blocked");
    let refuted = with_status(index, "refuted");
    let surfaces: BTreeSet<&str> = index
        .surfaces
        .iter()
        .map(|s| s.endpoint.as_str())
        .chain(index.clusters.iter().map(|c| c.endpoint.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    let coverage_summary = ATTACK_CLASS_BUCKETS
        .iter()
        .map(|(name, _)| {
            let count = index.coverage_counts.get(*name).copied().unwrap_or(0);
            format!("{name}={count}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let gaps_text = if index.coverage_gaps.is_empty() {
        "none".to_string()
    } else {
        index.coverage_gaps.join(", ")
    };
    let mut lines = vec![
        "# Investigation Board (auto-generated on main)".to_string(),
        String::new(),
        format!(
            "Mapped surface: {} (unworked: {}, patches: {}) | Findings: {} ({} confirmed, {} candidate, {} blocked, {} refuted) | Notes: {}",
            surfaces.len(),
            index.unworked_surface_count,
            index.unworked_patch_count,
            index.clusters.len(),
            confirmed.len(),
            candidates.len(),
            blocked.len(),
            refuted.len(),
            index.notes.len()
        ),
        format!(
            "Global quiet streak: {}/{} | Diminishing-returns paused: {} | Good-Turing coverage: {}%",
            momentum.global_quiet_streak,
            momentum.quiet_streak_limit,
            if momentum.diminishing_returns_paused {
                "True"
            } else {
                "False"
            },
            index.good_turing_coverage_pct
        ),
        format!("Attack-class coverage: {coverage_summary} | Untested gaps: {gaps_text}"),
    ];
    let confirmed_limit = if confirmed.len() > 35 { 64 } else { 110 };
    push_section(
        &mut lines,
        "## Confirmed findings",
        confirmed
            .iter()
            .map(|c| format_cluster_line(c, true, confirmed_limit))
            .collect(),
        "- None yet.",
    );
    push_section(
        &mut lines,
        "## Candidate findings",
        candidates
            .iter()
            .map(|c| format_cluster_line(c, false, 110))
            .collect(),
        "- None.",
    );
    push_section(
        &mut lines,
        "## Blocked (Manager action needed)",
        capped_lines(&blocked, 20, |c| format_blocked_line(c)),
        "- None.",
    );
    if !index.chained_intents.is_empty() {
        push_section(
            &mut lines,
            "## Chained intents (auto-clearing)",
            index
                .chained_intents
                .iter()
                .take(6)
                .map(|intent| format!("- {intent}"))
                .collect(),
            "",
        );
    }
    let mut client_spec_fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let spec_path = workspace.root.join("runtime").join("client_spec.json");
    if let Ok(raw) = fs::read_to_string(&spec_path)
        && let Ok(spec_doc) = serde_json::from_str::<Value>(&raw)
        && let Some(raw_routes) = spec_doc.get("routes").and_then(Value::as_object)
    {
        for (sep, smeta) in raw_routes {
            if let Some(arr) = smeta.get("fields").and_then(Value::as_array) {
                let fnames: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .take(6)
                    .map(ToString::to_string)
                    .collect();
                if !fnames.is_empty() {
                    client_spec_fields.insert(normalize_endpoint(sep), fnames);
                }
            }
        }
    }
    push_section(
        &mut lines,
        "## Unworked high-value surface (next leads)",
        index
            .unworked_top
            .iter()
            .take(25)
            .map(|u| {
                if let Some(fnames) = client_spec_fields.get(&u.endpoint) {
                    format!(
                        "- [{}] `{}` (fields: {})",
                        u.priority,
                        u.endpoint,
                        fnames.join(", ")
                    )
                } else {
                    format!("- [{}] `{}`", u.priority, u.endpoint)
                }
            })
            .collect(),
        "- None (all mapped surfaces worked).",
    );
    push_section(
        &mut lines,
        "## Ruled out (refuted — do not re-test under same auth)",
        capped_lines(&refuted, 25, |c| format_refuted_line(c)),
        "- None.",
    );
    let shown_eps: BTreeSet<&str> = index
        .clusters
        .iter()
        .map(|c| c.endpoint.as_str())
        .chain(
            index
                .unworked_top
                .iter()
                .take(25)
                .map(|u| u.endpoint.as_str()),
        )
        .collect();
    let remaining: Vec<&str> = surfaces
        .iter()
        .copied()
        .filter(|ep| !shown_eps.contains(ep))
        .collect();
    let mut surface_items: Vec<String> = remaining
        .iter()
        .take(20)
        .map(|ep| format!("- `{ep}`"))
        .collect();
    if remaining.len() > 20 {
        surface_items.push(format!(
            "- ... (+{} more in projection/clusters.json)",
            remaining.len() - 20
        ));
    }
    if !surfaces.is_empty() && remaining.is_empty() {
        surface_items.push(format!(
            "- All {} mapped routes are listed above.",
            surfaces.len()
        ));
    }
    push_section(
        &mut lines,
        "## Mapped surface",
        surface_items,
        "- None yet.",
    );
    push_section(
        &mut lines,
        "## Notes & ruled-out checks",
        index
            .notes
            .iter()
            .take(12)
            .map(|n| {
                format!(
                    "- `{}` ({}): {}",
                    non_empty_or(Some(n.endpoint.as_str()), "general"),
                    non_empty_or(Some(n.vuln_class.as_str()), "note"),
                    truncate_text(&n.summary, 110)
                )
            })
            .collect(),
        "- None yet.",
    );
    cap_board_markdown(format!("{}\n", lines.join("\n").trim_end()))
}

fn commit_board_markdown(
    workspace: &Workspace,
    index: &ClusterIndex,
    momentum: &MomentumState,
) -> Result<(), GitWorkspaceError> {
    let content = render_board(workspace, index, momentum);
    let board_path = workspace.integration.join("BOARD.md");
    if fs::read_to_string(&board_path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    atomic_write_text(&board_path, &content)?;
    let main = &workspace.integration;
    workspace.git_in(main, &["add", "--", "BOARD.md"])?;
    if !workspace.git_test(Some(main), &["diff", "--cached", "--quiet"])? {
        workspace.git_in(main, &["commit", "-m", "Update auto-generated BOARD.md"])?;
    }
    Ok(())
}

fn export_bundle(workspace: &Workspace) -> Result<String, GitWorkspaceError> {
    workspace.ensure_aux_dirs()?;
    let target = workspace.projection_dir.join("latest.bundle");
    let tmp_path = NamedTempFile::new_in(&workspace.projection_dir)
        .map_err(io_err("Could not create temp bundle file", DISK_NEXT))?
        .into_temp_path();
    workspace.git(&[
        "bundle",
        "create",
        &tmp_path.to_string_lossy(),
        "refs/heads/main",
    ])?;
    if let Ok(file) = File::open(&tmp_path) {
        let _ = file.sync_all();
    }
    tmp_path
        .persist(&target)
        .map_err(|err| io_err("Could not persist recovery bundle", FS_NEXT)(err.error))?;
    Ok(target.display().to_string())
}

fn finalize_projection(
    workspace: &Workspace,
    evaluate_momentum: bool,
    include_bundle: bool,
) -> Result<(ClusterIndex, MomentumState, Option<String>), GitWorkspaceError> {
    let mut index = build_cluster_index(workspace, false)?;
    let momentum = update_momentum(workspace, &index, evaluate_momentum)?;
    commit_board_markdown(workspace, &index, &momentum)?;
    index.main = workspace.main_sha()?;
    write_pretty_json(&workspace.projection_dir.join("clusters.json"), &index)?;
    let bundle = if include_bundle {
        Some(export_bundle(workspace)?)
    } else {
        None
    };
    Ok((index, momentum, bundle))
}

fn abort_merge_verified(workspace: &Workspace) -> Result<(), GitWorkspaceError> {
    if !workspace.merge_head()? {
        return Ok(());
    }
    if !workspace.git_test(Some(&workspace.integration), &["merge", "--abort"])?
        || workspace.merge_head()?
    {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_MERGE_ABORT_FAILED",
            "Could not abort conflicted merge in integration worktree 'main/'.",
            "inspect 'main/' worktree status and clear MERGE_HEAD before continuing",
        ));
    }
    Ok(())
}

fn merge_commit(
    workspace: &Workspace,
    actor_worker: &str,
    commit: &str,
) -> Result<Option<Vec<String>>, GitWorkspaceError> {
    let msg = format!("Auto-integrate {actor_worker} {}", short_sha(commit));
    if workspace.git_test(
        Some(&workspace.integration),
        &["merge", "--no-ff", "-m", &msg, "--", commit],
    )? {
        return Ok(None);
    }
    let conflicts = workspace.conflicts()?;
    abort_merge_verified(workspace)?;
    Ok(Some(conflicts))
}

fn projected(
    status: &str,
    index: ClusterIndex,
    momentum: &MomentumState,
    bundle: Option<String>,
) -> IntegrateResult {
    IntegrateResult {
        status: status.to_string(),
        main: Some(index.main),
        conflicts: Vec::new(),
        cluster_count: Some(index.cluster_count),
        confirmed_count: Some(index.confirmed_count),
        novel: Some(momentum.novel),
        global_quiet_streak: Some(momentum.global_quiet_streak),
        diminishing_returns_paused: Some(momentum.diminishing_returns_paused),
        bundle,
    }
}

pub fn auto_integrate_locked(
    workspace: &Workspace,
    actor_worker: &str,
    commit: &str,
) -> Result<IntegrateResult, GitWorkspaceError> {
    if workspace.merge_head()? {
        return Ok(IntegrateResult {
            status: "merge_pending".to_string(),
            conflicts: workspace.conflicts()?,
            ..IntegrateResult::default()
        });
    }
    if workspace.merged(commit)? {
        let index = build_cluster_index(workspace, true)?;
        let momentum = update_momentum(workspace, &index, false)?;
        return Ok(projected("already_merged", index, &momentum, None));
    }
    validate_commit_for_actor(workspace, actor_worker, commit)?;
    if let Some(conflicts) = merge_commit(workspace, actor_worker, commit)? {
        return Ok(IntegrateResult {
            status: "conflict".to_string(),
            conflicts,
            ..IntegrateResult::default()
        });
    }
    let (index, momentum, bundle) = finalize_projection(workspace, true, true)?;
    Ok(projected("auto_merged", index, &momentum, bundle))
}

pub fn integrate_all_locked(
    workspace: &Workspace,
    worker_filter: Option<&str>,
    commit_filter: Option<&str>,
) -> Result<IntegrateOutput, GitWorkspaceError> {
    if let (Some(w), Some(c)) = (worker_filter, commit_filter) {
        return Ok(IntegrateOutput::Single(auto_integrate_locked(
            workspace, w, c,
        )?));
    }
    let refs = workspace
        .git(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/worker/",
        ])?
        .stdout_lossy();
    let mut results: Vec<SweepEntry> = Vec::new();
    for line in refs.lines() {
        let Some((refname, sha)) = line.split_once(' ') else {
            continue;
        };
        let actor = refname.rsplit('/').next().unwrap_or(refname);
        if worker_filter.is_some_and(|filter| actor != filter) || workspace.merged(sha)? {
            continue;
        }
        let entry = |status: &str| SweepEntry {
            worker: actor.to_string(),
            commit: sha.to_string(),
            status: status.to_string(),
            ..SweepEntry::default()
        };
        if workspace.merge_head()? {
            results.push(SweepEntry {
                conflicts: workspace.conflicts()?,
                ..entry("merge_pending")
            });
            continue;
        }
        results.push(match validate_commit_for_actor(workspace, actor, sha) {
            Err(err) => SweepEntry {
                code: Some(err.code.clone()),
                error: Some(err.to_string()),
                ..entry("blocked")
            },
            Ok(()) => match merge_commit(workspace, actor, sha)? {
                Some(conflicts) => SweepEntry {
                    conflicts,
                    ..entry("conflict")
                },
                None => entry("auto_merged"),
            },
        });
    }
    let merged_count = results.iter().filter(|e| e.status == "auto_merged").count();
    let final_main = if merged_count > 0 {
        let (index, momentum, bundle) = finalize_projection(workspace, true, true)?;
        for entry in results.iter_mut().filter(|e| e.status == "auto_merged") {
            entry.main = Some(index.main.clone());
            entry.cluster_count = Some(index.cluster_count);
            entry.confirmed_count = Some(index.confirmed_count);
            entry.novel = Some(momentum.novel);
            entry.global_quiet_streak = Some(momentum.global_quiet_streak);
            entry.diminishing_returns_paused = Some(momentum.diminishing_returns_paused);
            entry.bundle = bundle.clone();
        }
        index.main
    } else {
        workspace.main_sha()?
    };
    let all = |status: &str| results.iter().all(|e| e.status == status);
    let status = if all("auto_merged") {
        "integrated"
    } else if merged_count > 0 {
        "partial"
    } else if all("conflict") {
        "conflict"
    } else if all("merge_pending") {
        "merge_pending"
    } else {
        "blocked"
    };
    Ok(IntegrateOutput::Sweep(SweepResult {
        status: status.to_string(),
        integrated_count: merged_count,
        results,
        main: final_main,
    }))
}

fn backup_dir_if_present(src: &Path, dst: &Path) -> Result<bool, GitWorkspaceError> {
    remove_path_if_present(dst)?;
    let Ok(meta) = fs::symlink_metadata(src) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() {
        fs::remove_file(src).map_err(io_err(
            format!("Could not unlink symlink '{}'", src.display()),
            FS_NEXT,
        ))?;
        return Ok(false);
    }
    crate::engine::platform::rename_dir(src, dst).map_err(io_err(
        format!("Could not back up '{}'", src.display()),
        FS_NEXT,
    ))?;
    Ok(true)
}

fn rollback_backup(dst: &Path, backup: &Path, had_backup: bool) {
    let _ = remove_path_if_present(dst);
    if had_backup && fs::symlink_metadata(backup).is_ok() {
        let _ = crate::engine::platform::rename_dir(backup, dst);
    }
}

fn swap_in_restored(
    workspace: &Workspace,
    staged_repo: &Path,
) -> Result<RestoreResult, GitWorkspaceError> {
    crate::engine::platform::rename_dir(staged_repo, &workspace.repository)
        .map_err(io_err("Could not swap restored repository.git", FS_NEXT))?;
    workspace.add_worktree(&workspace.integration, None, "main")?;
    workspace.ensure_aux_dirs()?;
    install_managed_hooks(workspace)?;
    let (index, _, _) = finalize_projection(workspace, false, false)?;
    Ok(RestoreResult {
        status: "restored".to_string(),
        main: index.main,
        cluster_count: index.cluster_count,
        confirmed_count: index.confirmed_count,
    })
}

pub fn restore_from_bundle(
    workspace: &Workspace,
    bundle_path: &Path,
) -> Result<RestoreResult, GitWorkspaceError> {
    let shown = bundle_path.display();
    let missing = |message: String| {
        GitWorkspaceError::new(
            "CYBER_GIT_BUNDLE_MISSING",
            message,
            "supply a valid bundle path",
        )
    };
    if !fs::symlink_metadata(bundle_path).is_ok_and(|meta| meta.file_type().is_file()) {
        return Err(missing(format!(
            "Recovery bundle '{shown}' does not exist."
        )));
    }
    let canonical_bundle = dunce::canonicalize(bundle_path)
        .map_err(|err| missing(format!("Could not resolve bundle '{shown}': {err}")))?;
    let _lock = workspace.repo_lock()?;
    workspace.ensure_aux_dirs()?;
    let staging = TempDir::new_in(&workspace.root)
        .map_err(io_err("Could not create staging directory", FS_NEXT))?;
    let staged_repo = staging.path().join("repository.git");
    workspace.git_in(
        staging.path(),
        &[
            "init",
            "--bare",
            "--initial-branch=main",
            "--",
            &staged_repo.to_string_lossy(),
        ],
    )?;
    let unbundled = workspace.git_in(
        &staged_repo,
        &["bundle", "unbundle", &canonical_bundle.to_string_lossy()],
    )?;
    let updates: Vec<String> = unbundled
        .stdout_lossy()
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let sha = parts.next()?;
            (parts.next()? == "refs/heads/main").then(|| format!("update refs/heads/main {sha}"))
        })
        .collect();
    if updates.is_empty() {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_BUNDLE_INVALID",
            format!("Recovery bundle '{shown}' does not contain refs/heads/main."),
            "supply a valid Pentest recovery bundle",
        ));
    }
    let stdin_updates = format!("{}\n", updates.join("\n"));
    workspace.git_raw(
        &["update-ref", "--stdin"],
        Some(&staged_repo),
        Some(stdin_updates.as_bytes()),
        None,
        &[0],
    )?;
    let prev_repo = workspace.root.join(".repository.prev");
    let prev_main = workspace.root.join(".main.prev");
    let moved_repo = backup_dir_if_present(&workspace.repository, &prev_repo)?;
    let moved_main =
        backup_dir_if_present(&workspace.integration, &prev_main).inspect_err(|_| {
            rollback_backup(&workspace.repository, &prev_repo, moved_repo);
        })?;
    match swap_in_restored(workspace, &staged_repo) {
        Ok(result) => {
            let _ = remove_path_if_present(&prev_repo);
            let _ = remove_path_if_present(&prev_main);
            Ok(result)
        }
        Err(err) => {
            rollback_backup(&workspace.integration, &prev_main, moved_main);
            rollback_backup(&workspace.repository, &prev_repo, moved_repo);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_guard_keeps_html_xss_proofs_and_catches_placeholders() {
        assert!(!summary_is_placeholder_only(
            "Reflected XSS: GET /search?q=<b>pwned</b> rendered bold"
        ));
        assert!(!summary_is_placeholder_only(
            r#"Reflected HTML via name="<i>" unescaped"#
        ));
        assert!(!summary_is_placeholder_only(
            "Reflected XSS: GET /search?q=<B>bold</B> rendered"
        ));
        assert!(summary_is_placeholder_only(
            "Cross-user access to GET /rest/basket/<B>"
        ));
        assert!(summary_is_placeholder_only(
            "q is interpolated into LIKE '%<x>%'"
        ));
        assert!(summary_is_placeholder_only(
            "Log at /support/logs/access.log.<date>"
        ));
    }
}
