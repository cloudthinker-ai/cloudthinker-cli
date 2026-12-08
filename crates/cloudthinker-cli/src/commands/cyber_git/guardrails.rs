use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::engine::private_fs;

use super::workspace::{
    DISK_NEXT, FS_NEXT, GitWorkspaceError, Workspace, io_err, shell_quote, short_sha,
};

const MAX_GIT_FILE_BYTES: usize = 256 * 1024;
const MAX_BLOB_BYTES: u64 = 25 * 1024 * 1024;
const BLOB_CHUNK_BYTES: usize = 64 * 1024;
const RESTAGE: &str = "re-stage files and retry commit";
const OFFLOAD_LARGE: &str =
    "offload large files with 'cloudthinker cyber git blob-put --file <path>'";
const OFFLOAD_BINARY: &str =
    "offload binary artifacts with 'cloudthinker cyber git blob-put --file <path>'";

const BLOCKED_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".ico", ".pdf", ".har", ".pcap", ".pcapng",
    ".zip", ".gz", ".tar", ".tgz", ".7z", ".rar", ".woff", ".woff2", ".mp4", ".webm", ".mov",
    ".avi", ".exe", ".dll", ".so", ".dylib", ".bin",
];

#[derive(Debug, Clone, Serialize)]
pub struct BlobPutResult {
    pub status: String,
    pub sha256: String,
    pub bytes: u64,
    pub media_type: String,
    pub blob_path: String,
    pub filename: String,
}

fn secret_patterns() -> &'static [(&'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let defs: &[(&str, &str)] = &[
            ("private_key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"),
            ("aws_access_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
            ("github_token", r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b"),
            ("cloudthinker_token", r"\bct_(?:pat|sat|wit)_[A-Za-z0-9_\-]{16,}\b"),
            ("openai_or_stripe_key", r"\b(?:sk|rk)_(?:live|test|proj)_[A-Za-z0-9_\-]{16,}\b"),
            ("jwt_token", r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b"),
            ("bearer_token", r#"(?i)(?:"authorization"|'authorization'|\bauthorization)\s*:\s*["']?Bearer\s+[A-Za-z0-9._\-+/=]{24,}"#),
            ("cookie_secret", r"(?i)\b(?:Set-Cookie|Cookie)\s*:\s*[^\n]{0,512}(?:session|token|auth|jwt|sid)=[^;\s\n]{16,}"),
            ("raw_password", r#"(?i)(?:"password"|'password'|\bpassword)\s*[:=]\s*["']?[^\s*<{\["',;}{][^\s"',;}{]{7,}"#),
        ];
        defs.iter()
            .filter_map(|(label, pat)| Regex::new(pat).ok().map(|re| (*label, re)))
            .collect()
    })
}

fn blocked_extension(rel_path: &str) -> Option<String> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))?;
    BLOCKED_EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

fn command_failed(message: String) -> GitWorkspaceError {
    GitWorkspaceError::new("CYBER_GIT_COMMAND_FAILED", message, RESTAGE)
}

fn too_large(rel_path: &str, size: usize) -> GitWorkspaceError {
    GitWorkspaceError::new(
        "CYBER_GIT_FILE_TOO_LARGE",
        format!("'{rel_path}' is {size} bytes (limit {MAX_GIT_FILE_BYTES})."),
        OFFLOAD_LARGE,
    )
}

fn binary(rel_path: &str, ext: &str) -> GitWorkspaceError {
    GitWorkspaceError::new(
        "CYBER_GIT_BINARY_FORBIDDEN",
        format!("'{rel_path}' is binary (ext '{ext}')."),
        OFFLOAD_BINARY,
    )
}

fn check_blob_bytes(rel_path: &str, raw: &[u8]) -> Result<(), GitWorkspaceError> {
    if raw.len() > MAX_GIT_FILE_BYTES {
        return Err(too_large(rel_path, raw.len()));
    }
    if let Some(ext) = blocked_extension(rel_path) {
        return Err(binary(rel_path, &ext));
    }
    if raw[..raw.len().min(4096)].contains(&0) {
        return Err(binary(rel_path, "binary"));
    }
    let text = String::from_utf8_lossy(raw);
    match secret_patterns().iter().find(|(_, re)| re.is_match(&text)) {
        Some((label, _)) => Err(GitWorkspaceError::new(
            "CYBER_GIT_SECRET_BLOCKED",
            format!("Refused commit of '{rel_path}': matched secret rule '{label}'."),
            "run 'cyber git scrub --staged' (or use 'cyber git record --batch --commit') then retry commit",
        )),
        None => Ok(()),
    }
}

struct DiffEntry {
    status: String,
    new_mode: String,
    new_sha: String,
    rel_path: String,
}

fn parse_diff_z(raw_output: &[u8]) -> Vec<DiffEntry> {
    let tokens: Vec<String> = raw_output
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    let mut entries = Vec::new();
    let mut iter = tokens.into_iter();
    while let Some(header) = iter.next() {
        let Some(fields) = header.strip_prefix(':') else {
            continue;
        };
        let fields: Vec<&str> = fields.split_whitespace().collect();
        let field = |i: usize| fields.get(i).copied().unwrap_or_default().to_string();
        let status = field(4);
        if status.starts_with(['R', 'C']) {
            iter.next();
        }
        if let Some(rel_path) = iter.next() {
            entries.push(DiffEntry {
                new_mode: field(1),
                new_sha: field(3),
                status,
                rel_path,
            });
        }
    }
    entries
}

fn wrap_commit_error(
    worktree: &Path,
    err: GitWorkspaceError,
    commit: Option<(&str, &str)>,
) -> GitWorkspaceError {
    let Some((sha, head_commit)) = commit else {
        return err;
    };
    let short_s = short_sha(sha);
    let worktree_q = shell_quote(&worktree.display().to_string());
    let reset = format!(
        "`git -C {worktree_q} reset --soft \"$(git -C {worktree_q} merge-base HEAD refs/heads/main)\" && git -C {worktree_q} commit -m \"<message>\"`"
    );
    let (message, next_action) = if sha != head_commit {
        (
            format!(
                "Blocked merge of '{}': earlier unmerged commit {short_s} failed validation ({}).",
                short_sha(head_commit),
                err.message
            ),
            format!(
                "{}; then rewrite unmerged commits with {reset} so {short_s} is dropped from history",
                err.next_action
            ),
        )
    } else {
        (
            format!("Blocked merge of commit {short_s}: {}", err.message),
            format!(
                "{}; then run {reset} to replace unmerged commit {short_s}",
                err.next_action
            ),
        )
    };
    GitWorkspaceError::new(err.code, message, next_action)
}

struct ObjectSource<'a> {
    cwd: Option<&'a Path>,
    index_file: Option<&'a str>,
}

impl ObjectSource<'_> {
    fn cat_file(
        &self,
        workspace: &Workspace,
        mode: &str,
        shas: &[&str],
    ) -> Result<Vec<u8>, GitWorkspaceError> {
        let payload: String = shas.iter().map(|sha| format!("{sha}\n")).collect();
        Ok(workspace
            .git_raw(
                &["cat-file", mode],
                self.cwd,
                Some(payload.as_bytes()),
                self.index_file,
                &[0],
            )?
            .stdout)
    }

    fn check_objects(
        &self,
        workspace: &Workspace,
        shas: &[&str],
    ) -> Result<HashMap<String, (String, usize)>, GitWorkspaceError> {
        let raw = self.cat_file(workspace, "--batch-check", shas)?;
        let stdout = String::from_utf8_lossy(&raw);
        let lines: Vec<&str> = stdout.lines().collect();
        if lines.len() != shas.len() {
            return Err(command_failed(format!(
                "git cat-file --batch-check returned {} lines for {} objects.",
                lines.len(),
                shas.len()
            )));
        }
        let mut meta = HashMap::with_capacity(shas.len());
        for (req_sha, line) in shas.iter().zip(lines) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 3 || parts[1] == "missing" {
                return Err(command_failed(format!(
                    "Object '{req_sha}' is missing or malformed in Git object store."
                )));
            }
            let size = parts[2]
                .parse::<usize>()
                .map_err(|_| command_failed(format!("Malformed object size for '{req_sha}'.")))?;
            meta.insert((*req_sha).to_string(), (parts[1].to_string(), size));
        }
        Ok(meta)
    }

    fn read_blobs(
        &self,
        workspace: &Workspace,
        shas: &[&str],
    ) -> Result<HashMap<String, Vec<u8>>, GitWorkspaceError> {
        let raw = self.cat_file(workspace, "--batch", shas)?;
        let mut blobs = HashMap::with_capacity(shas.len());
        let mut pos = 0usize;
        for req_sha in shas {
            let Some(rel_nl) = raw[pos..].iter().position(|&b| b == b'\n') else {
                return Err(command_failed(format!(
                    "Truncated git cat-file --batch output while reading '{req_sha}'."
                )));
            };
            let header = String::from_utf8_lossy(&raw[pos..pos + rel_nl]);
            pos += rel_nl + 1;
            let parts: Vec<&str> = header.split_whitespace().collect();
            if parts.len() < 3 || parts[1] != "blob" {
                return Err(command_failed(format!(
                    "Expected blob object for '{req_sha}', got header '{header}'."
                )));
            }
            let size = parts[2].parse::<usize>().map_err(|_| {
                command_failed(format!("Malformed blob size in header '{header}'."))
            })?;
            let Some(body) = raw.get(pos..pos.saturating_add(size)) else {
                return Err(command_failed(format!(
                    "Truncated blob payload for '{req_sha}'."
                )));
            };
            blobs.insert((*req_sha).to_string(), body.to_vec());
            pos += size;
            if raw.get(pos) == Some(&b'\n') {
                pos += 1;
            }
        }
        Ok(blobs)
    }

    fn validate(
        &self,
        workspace: &Workspace,
        entries: &[DiffEntry],
    ) -> Result<(), GitWorkspaceError> {
        let mut to_check: Vec<(&str, &str)> = Vec::new();
        for entry in entries.iter().filter(|e| !e.status.starts_with('D')) {
            let path = &entry.rel_path;
            if entry.new_sha.bytes().all(|b| b == b'0') {
                return Err(command_failed(format!(
                    "Entry '{path}' has missing object SHA for status '{}'.",
                    entry.status
                )));
            }
            if entry.new_mode == "120000" {
                return Err(GitWorkspaceError::new(
                    "CYBER_GIT_SYMLINK_FORBIDDEN",
                    format!("Symlink '{path}' cannot be committed."),
                    "remove the symlink and store regular text files or offload via blob-put",
                ));
            }
            if entry.new_mode != "100644" && entry.new_mode != "100755" {
                return Err(GitWorkspaceError::new(
                    "CYBER_GIT_MODE_FORBIDDEN",
                    format!("Unsupported Git mode '{}' for '{path}'.", entry.new_mode),
                    "commit only regular files (100644/100755)",
                ));
            }
            if let Some(ext) = blocked_extension(path) {
                return Err(binary(path, &ext));
            }
            to_check.push((path.as_str(), entry.new_sha.as_str()));
        }
        if to_check.is_empty() {
            return Ok(());
        }
        let mut unique: Vec<&str> = to_check.iter().map(|(_, sha)| *sha).collect();
        unique.sort_unstable();
        unique.dedup();
        let meta = self.check_objects(workspace, &unique)?;
        for (rel_path, sha) in &to_check {
            let Some((kind, size)) = meta.get(*sha) else {
                return Err(command_failed(format!(
                    "Missing metadata for '{rel_path}' ({sha})."
                )));
            };
            if kind != "blob" {
                return Err(GitWorkspaceError::new(
                    "CYBER_GIT_MODE_FORBIDDEN",
                    format!("'{rel_path}' resolved to non-blob object type '{kind}'."),
                    "commit only regular files",
                ));
            }
            if *size > MAX_GIT_FILE_BYTES {
                return Err(too_large(rel_path, *size));
            }
        }
        let blobs = self.read_blobs(workspace, &unique)?;
        for (rel_path, sha) in &to_check {
            let Some(raw) = blobs.get(*sha) else {
                return Err(command_failed(format!(
                    "Missing blob content for '{rel_path}' ({sha})."
                )));
            };
            check_blob_bytes(rel_path, raw)?;
        }
        Ok(())
    }
}

fn resolve_index_file(index_file: Option<&str>) -> Option<String> {
    let raw = index_file?.trim();
    if raw.is_empty() {
        return None;
    }
    if Path::new(raw).is_absolute() {
        return Some(raw.to_string());
    }
    Some(std::env::current_dir().map_or_else(
        |_| raw.to_string(),
        |cwd| cwd.join(raw).display().to_string(),
    ))
}

pub fn validate_staged_index(
    workspace: &Workspace,
    index_file: Option<&str>,
) -> Result<(), GitWorkspaceError> {
    let resolved_index = resolve_index_file(index_file);
    let source = ObjectSource {
        cwd: Some(&workspace.working),
        index_file: resolved_index.as_deref(),
    };
    let has_head = workspace
        .git_raw(
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            source.cwd,
            None,
            source.index_file,
            &[0, 1],
        )?
        .code
        == 0;
    let mut args = vec![
        "diff",
        "--cached",
        "--raw",
        "-z",
        "--no-abbrev",
        "--no-renames",
    ];
    if has_head {
        args.push("HEAD");
    }
    args.push("--");
    let out = workspace.git_raw(&args, source.cwd, None, source.index_file, &[0])?;
    source.validate(workspace, &parse_diff_z(&out.stdout))
}

pub fn validate_commit_for_actor(
    workspace: &Workspace,
    actor_worker: &str,
    head_commit: &str,
) -> Result<(), GitWorkspaceError> {
    let actor_worktree = workspace.workers_dir.join(actor_worker);
    let range = format!("refs/heads/main..{head_commit}");
    let mut commits = workspace.git(&["rev-list", "--reverse", &range])?.lines();
    if commits.is_empty() {
        commits.push(head_commit.to_string());
    }
    let source = ObjectSource {
        cwd: None,
        index_file: None,
    };
    for sha in &commits {
        let diff_out = workspace.git(&[
            "diff-tree",
            "--no-commit-id",
            "-m",
            "--first-parent",
            "--root",
            "-r",
            "--raw",
            "-z",
            "--no-abbrev",
            "--no-renames",
            sha,
        ])?;
        source
            .validate(workspace, &parse_diff_z(&diff_out.stdout))
            .map_err(|err| {
                wrap_commit_error(&actor_worktree, err, Some((sha.as_str(), head_commit)))
            })?;
    }
    Ok(())
}

pub fn blob_put(
    workspace: &Workspace,
    file_path: &Path,
    media_type: &str,
) -> Result<BlobPutResult, GitWorkspaceError> {
    const EXISTING: &str = "provide an existing regular file to blob-put";
    const REGULAR: &str = "pass a regular file path to blob-put";
    const SHRINK: &str = "trim or compress the artifact under 25 MiB";
    let shown = file_path.display();
    let missing = |message: String, next: &'static str| {
        GitWorkspaceError::new("CYBER_GIT_BLOB_MISSING", message, next)
    };
    let mut reader =
        private_fs::open_nofollow(OpenOptions::new().read(true), file_path).map_err(|err| {
            #[cfg(unix)]
            if rustix::io::Errno::from_io_error(&err) == Some(rustix::io::Errno::LOOP) {
                return GitWorkspaceError::new(
                    "CYBER_GIT_SYMLINK_FORBIDDEN",
                    format!("Refused symlink '{shown}'."),
                    REGULAR,
                );
            }
            missing(format!("Cannot open '{shown}': {err}"), EXISTING)
        })?;
    let meta = reader
        .metadata()
        .map_err(|err| missing(format!("Cannot stat '{shown}': {err}"), EXISTING))?;
    if !meta.is_file() {
        return Err(missing(
            format!("'{shown}' is not a regular file."),
            REGULAR,
        ));
    }
    if meta.len() > MAX_BLOB_BYTES {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_BLOB_TOO_LARGE",
            format!(
                "'{shown}' is {} bytes (limit {MAX_BLOB_BYTES}).",
                meta.len()
            ),
            SHRINK,
        ));
    }
    workspace.ensure_aux_dirs()?;
    let mut tmp = NamedTempFile::new_in(&workspace.blobs_dir)
        .map_err(io_err("Could not create temp blob file", DISK_NEXT))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BLOB_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| missing(format!("Read error on '{shown}': {err}"), "retry blob-put"))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_BLOB_BYTES {
            return Err(GitWorkspaceError::new(
                "CYBER_GIT_BLOB_TOO_LARGE",
                format!("'{shown}' exceeded limit {MAX_BLOB_BYTES} bytes while reading."),
                SHRINK,
            ));
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n])
            .map_err(io_err("Could not write temp blob file", DISK_NEXT))?;
    }
    tmp.as_file()
        .sync_all()
        .map_err(io_err("Could not sync temp blob file", DISK_NEXT))?;
    let digest = format!("{:x}", hasher.finalize());
    let dest = workspace.blobs_dir.join(&digest);
    tmp.persist(&dest).map_err(|err| {
        io_err(
            format!("Could not persist blob '{}'", dest.display()),
            FS_NEXT,
        )(err.error)
    })?;
    Ok(BlobPutResult {
        status: "stored".to_string(),
        sha256: digest,
        bytes: total,
        media_type: media_type.to_string(),
        blob_path: dest.display().to_string(),
        filename: file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("blob")
            .to_string(),
    })
}
