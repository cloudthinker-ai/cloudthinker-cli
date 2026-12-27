use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use cloudthinker_client::worker_types as api;
use serde_json::{Value, json};

pub const MAX_BYTES: usize = 1_400_000;
const MAX_BASE64_BYTES: usize = MAX_BYTES.div_ceil(3) * 4;
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ARTIFACT_FILES: usize = 64;
const MAX_ENTRIES: usize = 10000;
const MAX_PATTERN_BYTES: usize = 1024;
const MAX_SEARCH_BYTES: usize = 16 * 1024 * 1024;
const PRUNED_DIRS: &[&str] = &[".git", "node_modules", ".venv", "__pycache__", ".next"];
const ALL_PRUNED_MASK: u16 = (1u16 << PRUNED_DIRS.len()) - 1;
const NON_NOISE_PROBES: &[&str] = &["zzzzzzzzzzzzzzzz", ".zzzzzzzzzzzzzzzz"];

pub fn relative(path: &str) -> Result<&Path, &'static str> {
    let result = Path::new(path);
    if path.len() > MAX_PATTERN_BYTES
        || result.components().count() > 64
        || path.contains('\0')
        || result.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err("TRUSTED_ROOT_REJECTED");
    }
    Ok(if path.is_empty() {
        Path::new(".")
    } else {
        result
    })
}

pub fn download(dir: &Dir, request: &api::FileDownload) -> Result<Vec<u8>, &'static str> {
    if !request.agent_send {
        return read(dir, &request.path, MAX_BYTES);
    }
    use rustix::fs::{Mode, OFlags, openat};
    let path = relative(&request.path)?;
    let name = path.file_name().ok_or("FILE_NOT_REGULAR")?;
    let mut parent = rustix::io::dup(dir).map_err(|e| io_error(e.into()))?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for part in path.parent().ok_or("FILE_NOT_REGULAR")?.components() {
        parent = openat(
            &parent,
            part.as_os_str(),
            flags | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|_| "FILE_NOT_FOUND")?;
    }
    let fd = openat(&parent, name, flags | OFlags::NONBLOCK, Mode::empty())
        .map_err(|_| "FILE_NOT_FOUND")?;
    let file = std::fs::File::from(fd);
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err("FILE_NOT_REGULAR");
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_BYTES {
        return Err("FILE_TOO_LARGE");
    }
    Ok(bytes)
}

pub fn read(dir: &Dir, path: &str, limit: usize) -> Result<Vec<u8>, &'static str> {
    let bytes = read_prefix(dir, path, limit.min(MAX_BYTES) + 1)?;
    if bytes.len() > limit.min(MAX_BYTES) {
        return Err("FILE_TOO_LARGE");
    }
    Ok(bytes)
}

fn read_prefix(dir: &Dir, path: &str, limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    let file = dir.open_with(relative(path)?, &options).map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err("FILE_NOT_REGULAR");
    }
    let mut bytes = Vec::new();
    file.take(limit as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    Ok(bytes)
}

fn write(dir: &Dir, path: &str, content: &[u8]) -> Result<(), &'static str> {
    if content.len() > MAX_BYTES {
        return Err("FILE_TOO_LARGE");
    }
    let path = relative(path)?;
    let Some(file_name) = path.file_name() else {
        return Err("FILE_NOT_REGULAR");
    };
    let parent_path = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent_path {
        dir.create_dir_all(parent).map_err(io_error)?;
    }
    let existing_mode = match dir.symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err("FILE_NOT_REGULAR");
            }
            Some(meta.permissions())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(error)),
    };
    let parent_dir = match parent_path {
        Some(parent) => dir.open_dir(parent).map_err(io_error)?,
        None => dir.try_clone().map_err(io_error)?,
    };
    let temp_name = format!(".ct-write-{}.tmp", uuid::Uuid::new_v4().simple());
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).custom_flags(
        (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW)
            .bits()
            .cast_signed(),
    );
    let mut temp = parent_dir
        .open_with(&temp_name, &options)
        .map_err(io_error)?;
    let result = (|| -> Result<(), &'static str> {
        temp.write_all(content).map_err(io_error)?;
        if let Some(permissions) = existing_mode {
            temp.set_permissions(permissions).map_err(io_error)?;
        }
        temp.sync_all().map_err(io_error)?;
        drop(temp);
        parent_dir
            .rename(&temp_name, &parent_dir, Path::new(file_name))
            .map_err(io_error)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = parent_dir.remove_file(&temp_name);
    }
    result
}

fn decode_bounded_base64(raw: &str) -> Result<Vec<u8>, &'static str> {
    if raw.trim().len() > MAX_BASE64_BYTES {
        return Err("FILE_TOO_LARGE");
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|_| "INVALID_REQUEST")?;
    if bytes.len() > MAX_BYTES {
        return Err("FILE_TOO_LARGE");
    }
    Ok(bytes)
}

fn is_single_normal_filename(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || name.contains(std::path::is_separator) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn parse_max_bytes(value: Option<i64>) -> Result<usize, &'static str> {
    match value {
        None => Ok(MAX_BYTES),
        Some(v) if v < 0 => Err("INVALID_REQUEST"),
        Some(v) => Ok(usize::try_from(v).map_or(MAX_BYTES, |limit| limit.min(MAX_BYTES))),
    }
}

fn is_root_or_curdir_target(raw: &str, path: &Path) -> bool {
    let trimmed = raw.trim_end_matches('/');
    trimmed.is_empty()
        || trimmed.split('/').next_back() == Some(".")
        || path.components().all(|c| matches!(c, Component::CurDir))
}

fn same_relative_path(a: &Path, b: &Path) -> bool {
    a.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .eq(b.components().filter(|c| !matches!(c, Component::CurDir)))
}

pub fn content(dir: &Dir, request: &api::FileContent) -> Result<Value, &'static str> {
    let bytes = read(dir, &request.path, parse_max_bytes(request.max_bytes)?)?;
    let (content, binary) = match String::from_utf8(bytes) {
        Ok(text) => (text, false),
        Err(error) => (
            base64::engine::general_purpose::STANDARD.encode(error.into_bytes()),
            true,
        ),
    };
    let mut value = json!({"path": request.path, "name": Path::new(&request.path).file_name().and_then(|s| s.to_str()).unwrap_or("file"), "is_binary": binary});
    value["content"] = Value::String(content);
    Ok(value)
}

pub fn list(dir: &Dir, request: &api::FilesList) -> Result<Value, &'static str> {
    let path = request.path.as_deref().unwrap_or(".");
    let root = relative(path)?;
    let search_raw = request.search.as_deref().unwrap_or("");
    let recursive = !search_raw.is_empty();
    let prune_mask = if recursive {
        pruned_mask(root, Some(search_raw), false)
    } else {
        0
    };
    let scan = scan(dir, root, recursive, prune_mask)?.entries;
    let search = search_raw.to_lowercase();
    let matching: Vec<_> = scan
        .iter()
        .filter(|item| item.path.to_string_lossy().to_lowercase().contains(&search))
        .collect();
    let page = request.page.unwrap_or(1).max(1) as usize;
    let limit = request.limit.unwrap_or(100).clamp(1, 200) as usize;
    let offset = page.saturating_sub(1).saturating_mul(limit);
    let files: Vec<_> = matching.iter().skip(offset).take(limit).map(|entry| {
        let path = entry.path.to_string_lossy();
        json!({"id": path, "path": path, "name": entry.path.file_name().and_then(|s| s.to_str()).unwrap_or("file"), "type": if entry.directory {"directory"} else {"file"}, "size": entry.size, "modified_at": entry.modified})
    }).collect();
    Ok(
        json!({"files":files,"current_path":path,"page":page,"limit":limit,"total":matching.len(),"has_more":offset.saturating_add(limit)<matching.len(),"truncated":scan.len()==MAX_ENTRIES}),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    size: u64,
    modified_ns: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: i128,
}

impl FileIdentity {
    fn from_metadata(metadata: &cap_std::fs::Metadata, modified_ns: u128) -> Self {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            let ctime_ns =
                i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec());
            Self {
                size: metadata.len(),
                modified_ns,
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime_ns,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                size: metadata.len(),
                modified_ns,
            }
        }
    }
}

pub type OutputBaseline = std::collections::HashMap<PathBuf, FileIdentity>;

pub fn output_baseline(dir: &Dir) -> OutputBaseline {
    scan(dir, Path::new("output"), true, 0)
        .map(|outcome| outcome.entries)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !entry.directory)
        .map(|entry| (entry.path, entry.identity))
        .collect()
}

pub fn artifact_paths(dir: &Dir, baseline: &OutputBaseline) -> Result<Vec<PathBuf>, &'static str> {
    let entries = match scan(dir, Path::new("output"), true, 0) {
        Ok(outcome) => outcome.entries,
        Err("FILE_NOT_FOUND") => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    let mut size = 0u64;
    if entries.len() == MAX_ENTRIES {
        return Err("EXECUTOR_ARTIFACT_LIMIT_EXCEEDED");
    }
    for entry in entries
        .into_iter()
        .filter(|e| !e.directory && baseline.get(&e.path) != Some(&e.identity))
    {
        size = size.saturating_add(entry.size);
        if paths.len() == MAX_ARTIFACT_FILES
            || size > MAX_ARTIFACT_BYTES as u64
            || entry.size > MAX_BYTES as u64
        {
            return Err("EXECUTOR_ARTIFACT_LIMIT_EXCEEDED");
        }
        paths.push(entry.path);
    }
    Ok(paths)
}

pub fn deliverables(dir: &Dir) -> Result<Value, &'static str> {
    let entries = match scan(dir, Path::new("output"), true, 0) {
        Ok(outcome) => outcome.entries,
        Err("FILE_NOT_FOUND") => return Ok(json!({"files":[],"current_path":"/"})),
        Err(error) => return Err(error),
    };
    let truncated = entries.len() == MAX_ENTRIES;
    let mut children: std::collections::BTreeMap<PathBuf, Vec<Value>> =
        std::collections::BTreeMap::new();
    for entry in entries.into_iter().rev() {
        let mut nested = children.remove(&entry.path).unwrap_or_default();
        nested.reverse();
        let parent = entry.path.parent().ok_or("TRUSTED_ROOT_REJECTED")?;
        let node = json!({
            "id":entry.path,"path":entry.path,
            "name":entry.path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
            "type":if entry.directory {"directory"} else {"file"},
            "size":entry.size,"modified_at":entry.modified,
            "children":if entry.directory {Some(nested)} else {None},"content":null
        });
        children.entry(parent.to_path_buf()).or_default().push(node);
    }
    let mut files = children.remove(Path::new("output")).unwrap_or_default();
    files.reverse();
    let result = json!({"files":files,"current_path":"/","truncated":truncated});
    if encoded_len(&result)? > MAX_BYTES {
        return Err("FILE_SCAN_LIMIT_EXCEEDED");
    }
    Ok(result)
}

pub fn execute(dir: &Dir, operation: &api::FileOperation) -> Result<Value, &'static str> {
    use api::FileEndpoint as E;
    let api::Request::FileRequest(r) = &operation.request else {
        return Err("UNSUPPORTED_ENDPOINT");
    };
    if r.trusted_root.is_some() || r.create_if_absent.unwrap_or(false) {
        return Err("TRUSTED_ROOT_REJECTED");
    }
    let path = r.file_path.as_deref().or(r.path.as_deref()).unwrap_or(".");
    relative(path)?;
    let result = match operation.endpoint {
        E::Read => read_op(dir, path, r)?,
        E::Write => {
            let content = r.content.as_deref().ok_or("INVALID_REQUEST")?;
            write(dir, path, content.as_bytes())?;
            json!({"status":"success","message":"File written","file_path":path,"content":content,"formatting_applied":false})
        }
        E::WriteBinary => {
            let raw = r.content_base64.as_deref().ok_or("INVALID_REQUEST")?;
            let bytes = decode_bounded_base64(raw)?;
            write(dir, path, &bytes)?;
            json!({"status":"success","message":"File written","file_path":path})
        }
        E::Edit => edit_op(dir, path, r)?,
        E::Rename => rename_op(dir, r)?,
        E::ListDirectory => {
            let entries = scan(dir, relative(path)?, false, 0)?.entries;
            let text = entries
                .iter()
                .map(|e| format!("{}{}", e.path.display(), if e.directory { "/" } else { "" }))
                .collect::<Vec<_>>()
                .join("\n");
            json!({"status":"success","path":path,"content":text,"ignore_patterns":[]})
        }
        E::Glob => glob(dir, r, path)?,
        E::GlobRead => glob_read(dir, r, path)?,
        E::Grep => grep(dir, r, path)?,
        E::Conventions | E::ConventionChains => {
            json!({"convention_files":conventions(dir,path,r)?})
        }
        E::WriteBatch | E::WriteAtomicBatch | E::ProjectFinding => {
            return Err("UNSUPPORTED_ENDPOINT");
        }
    };
    let mut result = result;
    if let Some(fields) = result.as_object_mut()
        && !fields.contains_key("convention_files")
    {
        fields.insert(
            "convention_files".into(),
            Value::Array(conventions(dir, path, r)?),
        );
    }
    Ok(result)
}

fn read_op(dir: &Dir, path: &str, r: &api::FileRequest) -> Result<Value, &'static str> {
    let limit = parse_max_bytes(r.max_bytes)?;
    let bytes = match read(dir, path, limit) {
        Err("FILE_TOO_LARGE")
            if r.auto_detect_binary.unwrap_or(false)
                && read_prefix(dir, path, 12).is_ok_and(|head| image_mime(&head).is_some()) =>
        {
            return Err("IMAGE_TOO_LARGE");
        }
        other => other?,
    };
    if r.binary.unwrap_or(false) {
        return Ok(
            json!({"status":"success", "file_path":path,"content_base64":base64::engine::general_purpose::STANDARD.encode(bytes)}),
        );
    }
    if r.auto_detect_binary.unwrap_or(false)
        && let Some(mime) = image_mime(&bytes)
    {
        return Ok(json!({
            "status":"success",
            "file_path":path,
            "content":null,
            "is_binary":true,
            "mime_type":mime,
            "content_base64":base64::engine::general_purpose::STANDARD.encode(&bytes),
            "convention_files":[],
        }));
    }
    let text = String::from_utf8(bytes).map_err(|_| "FILE_BINARY")?;
    let skip = (number(r.offset.as_ref(), 1).max(1) - 1) as usize;
    let limit = number(r.limit.as_ref(), 2000).max(1) as usize;
    let total_lines = text.lines().count();
    let body = if r.raw.unwrap_or(false) {
        text
    } else {
        text.lines()
            .enumerate()
            .skip(skip)
            .take(limit)
            .map(|(i, line)| format!("{}\t{line}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut value = json!({"status":"success","file_path":path,"total_lines":total_lines});
    value["content"] = Value::String(body);
    Ok(value)
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

fn edit_op(dir: &Dir, path: &str, r: &api::FileRequest) -> Result<Value, &'static str> {
    let old = r
        .old_string
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("INVALID_REQUEST")?;
    let new = r.new_string.as_deref().ok_or("INVALID_REQUEST")?;
    let previous = String::from_utf8(read(dir, path, MAX_BYTES)?).map_err(|_| "FILE_BINARY")?;
    let count = previous.matches(old).count();
    if count == 0 {
        return Err("EDIT_NOT_FOUND");
    }
    if count > 1 && !r.replace_all.unwrap_or(false) {
        return Err("EDIT_AMBIGUOUS");
    }
    let removed = count.checked_mul(old.len()).ok_or("FILE_TOO_LARGE")?;
    let added = count.checked_mul(new.len()).ok_or("FILE_TOO_LARGE")?;
    let size = previous
        .len()
        .checked_sub(removed)
        .and_then(|remaining| remaining.checked_add(added))
        .ok_or("FILE_TOO_LARGE")?;
    if size > MAX_BYTES {
        return Err("FILE_TOO_LARGE");
    }
    let updated = previous.replace(old, new);
    write(dir, path, updated.as_bytes())?;
    Ok(
        json!({"status":"success","message":"File edited","file_path":path,"content":updated,"occurrences":count,"formatting_applied":false}),
    )
}

fn rename_op(dir: &Dir, r: &api::FileRequest) -> Result<Value, &'static str> {
    let src_raw = r.src_path.as_deref().ok_or("INVALID_REQUEST")?;
    let dst_raw = r.dst_path.as_deref().ok_or("INVALID_REQUEST")?;
    let src = relative(src_raw)?;
    let dst = relative(dst_raw)?;
    if is_root_or_curdir_target(src_raw, src) || is_root_or_curdir_target(dst_raw, dst) {
        return Err("INVALID_REQUEST");
    }
    let overwrite = r.overwrite.unwrap_or(false);
    let src_meta = dir.symlink_metadata(src).map_err(io_error)?;
    if src_meta.is_symlink() || (!overwrite && !src_meta.is_file()) {
        return Err("FILE_NOT_REGULAR");
    }
    if same_relative_path(src, dst) {
        if overwrite {
            return Ok(
                json!({"status":"success","message":"File renamed","src_path":src,"dst_path":dst}),
            );
        }
        return Err("FILE_ALREADY_EXISTS");
    }
    if overwrite {
        dir.rename(src, dir, dst).map_err(io_error)?;
    } else {
        dir.hard_link(src, dir, dst).map_err(io_error)?;
        if let Err(error) = dir.remove_file(src) {
            let _ = dir.remove_file(dst);
            return Err(io_error(error));
        }
    }
    Ok(json!({"status":"success","message":"File renamed","src_path":src,"dst_path":dst}))
}

fn conventions(dir: &Dir, path: &str, r: &api::FileRequest) -> Result<Vec<Value>, &'static str> {
    let mut result = Vec::new();
    let path = relative(path)?;
    for file in r.convention_filenames.iter().flatten().take(8) {
        if !is_single_normal_filename(file) {
            return Err("TRUSTED_ROOT_REJECTED");
        }
        for parent in path.ancestors().skip(1).take(32) {
            let candidate = parent.join(file);
            let candidate_str = candidate.to_string_lossy();
            if relative(&candidate_str).is_err() {
                continue;
            }
            match read(dir, &candidate_str, 20000) {
                Ok(bytes) => {
                    result.push(json!({"path":candidate,"content":String::from_utf8_lossy(&bytes)}))
                }
                Err(
                    "FILE_NOT_FOUND"
                    | "FILE_NOT_REGULAR"
                    | "FILE_TOO_LARGE"
                    | "TRUSTED_ROOT_REJECTED",
                ) => {}
                Err(error) => return Err(error),
            }
            if result.len() == 12 {
                return Ok(result);
            }
        }
    }
    Ok(result)
}

struct SearchBudget {
    output: usize,
    read: usize,
    truncated: bool,
    skipped: bool,
}

impl SearchBudget {
    fn new(entries: &[Entry]) -> Self {
        Self {
            output: MAX_BYTES,
            read: MAX_SEARCH_BYTES,
            truncated: entries.len() == MAX_ENTRIES,
            skipped: false,
        }
    }

    fn read(&mut self, dir: &Dir, entry: &Entry) -> Result<Option<Vec<u8>>, &'static str> {
        if entry.size > self.read as u64 {
            self.truncated = true;
            return Ok(None);
        }
        let bytes = read(dir, &entry.path.to_string_lossy(), MAX_BYTES)?;
        self.read = self.read.saturating_sub(bytes.len());
        Ok(Some(bytes))
    }

    fn read_head(&mut self, dir: &Dir, entry: &Entry) -> Result<Option<Vec<u8>>, &'static str> {
        if self.read == 0 {
            self.truncated = true;
            return Ok(None);
        }
        let bytes = read_prefix(dir, &entry.path.to_string_lossy(), MAX_BYTES.min(self.read))?;
        if bytes.is_empty() && entry.size > 0 {
            self.truncated = true;
            return Ok(None);
        }
        self.read = self.read.saturating_sub(bytes.len());
        Ok(Some(bytes))
    }

    fn push<T: serde::Serialize>(
        &mut self,
        rows: &mut Vec<T>,
        row: T,
    ) -> Result<bool, &'static str> {
        let pushed = push_bounded(rows, row, &mut self.output)?;
        self.truncated |= !pushed;
        Ok(pushed)
    }

    fn backstop_hit(&self) -> bool {
        self.truncated || self.skipped
    }
}

struct GlobMatches<'r> {
    pattern: &'r str,
    files: Vec<Entry>,
    budget: SearchBudget,
    pruned_seen: u16,
}

fn glob_matches<'r>(
    dir: &Dir,
    r: &'r api::FileRequest,
    path: &str,
) -> Result<GlobMatches<'r>, &'static str> {
    let pattern = r.pattern.as_deref().ok_or("INVALID_REQUEST")?;
    let root = relative(path)?;
    relative(pattern)?;
    let matcher = globset::Glob::new(pattern)
        .map_err(|_| "INVALID_PATTERN")?
        .compile_matcher();
    let outcome = scan(dir, root, true, pruned_mask(root, Some(pattern), true))?;
    let budget = SearchBudget::new(&outcome.entries);
    let files = outcome
        .entries
        .into_iter()
        .filter(|e| {
            !e.directory
                && (matcher.is_match(e.path.strip_prefix(path).unwrap_or(&e.path))
                    || matcher.is_match(&e.path))
        })
        .collect();
    Ok(GlobMatches {
        pattern,
        files,
        budget,
        pruned_seen: outcome.pruned_seen,
    })
}

fn glob_result(matches: &GlobMatches<'_>, path: &str, values: &[Value]) -> Value {
    let mut result = json!({"status":"success","files":values,"pattern":matches.pattern,"search_path":path,"count":values.len(),"total_count":matches.files.len(),"backstop_hit":matches.budget.backstop_hit()});
    if let Some(message) = skipped_dirs_message(matches.pruned_seen) {
        result["message"] = Value::String(message);
    }
    result
}

fn glob(dir: &Dir, r: &api::FileRequest, path: &str) -> Result<Value, &'static str> {
    let mut matches = glob_matches(dir, r, path)?;
    let mut values = Vec::new();
    for entry in &matches.files {
        if !matches.budget.push(&mut values, json!(entry.path))? {
            break;
        }
    }
    Ok(glob_result(&matches, path, &values))
}

fn glob_read(dir: &Dir, r: &api::FileRequest, path: &str) -> Result<Value, &'static str> {
    let mut matches = glob_matches(dir, r, path)?;
    let line_limit = r.line_limit.unwrap_or(2000).clamp(1, 2000) as usize;
    let mut values = Vec::new();
    for entry in &matches.files {
        let bytes = match matches.budget.read_head(dir, entry) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err("FILE_NOT_FOUND" | "FILE_NOT_REGULAR") => continue,
            Err("FILE_TOO_LARGE" | "TRUSTED_ROOT_REJECTED") => {
                matches.budget.skipped = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let content = String::from_utf8_lossy(&bytes)
            .lines()
            .take(line_limit)
            .collect::<Vec<_>>()
            .join("\n");
        let value = json!({"file_path": entry.path, "content": content});
        if !matches.budget.push(&mut values, value)? {
            break;
        }
    }
    Ok(glob_result(&matches, path, &values))
}

#[derive(Clone, Copy)]
enum GrepMode {
    FilesWithMatches,
    Count,
    Content,
}

impl GrepMode {
    fn parse(mode: &str) -> Option<Self> {
        match mode {
            "files_with_matches" => Some(Self::FilesWithMatches),
            "count" => Some(Self::Count),
            "content" => Some(Self::Content),
            _ => None,
        }
    }
}

enum WholeFilePrefilter<'a> {
    None,
    ReuseLineRegex(&'a regex::Regex),
    MultiLine {
        regex: regex::Regex,
        skip_when_cr: bool,
    },
}

impl<'a> WholeFilePrefilter<'a> {
    fn build(pattern: &str, case_insensitive: bool, line_regex: &'a regex::Regex) -> Self {
        if pattern.contains(r"\A") || pattern.contains(r"\z") || pattern.contains("(?") {
            return Self::None;
        }
        if !pattern.contains('^') && !pattern.contains('$') {
            return Self::ReuseLineRegex(line_regex);
        }
        match regex::RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .multi_line(true)
            .size_limit(1_000_000)
            .build()
        {
            Ok(regex) => Self::MultiLine {
                regex,
                skip_when_cr: pattern.contains('$'),
            },
            Err(_) => Self::None,
        }
    }

    fn may_match(&self, text: &str) -> bool {
        match self {
            Self::None => true,
            Self::ReuseLineRegex(regex) => regex.is_match(text),
            Self::MultiLine {
                regex,
                skip_when_cr,
            } => (*skip_when_cr && text.as_bytes().contains(&b'\r')) || regex.is_match(text),
        }
    }
}

fn grep(dir: &Dir, r: &api::FileRequest, path: &str) -> Result<Value, &'static str> {
    let pattern = r.pattern.as_deref().ok_or("INVALID_REQUEST")?;
    let mode_name = r.output_mode.as_deref().unwrap_or("files_with_matches");
    let mode = GrepMode::parse(mode_name).ok_or("INVALID_REQUEST")?;
    let root = relative(path)?;
    let case_insensitive = r.case_insensitive.unwrap_or(false);
    let regex = regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(1_000_000)
        .build()
        .map_err(|_| "INVALID_PATTERN")?;
    let prefilter = WholeFilePrefilter::build(pattern, case_insensitive, &regex);
    if r.glob
        .as_deref()
        .is_some_and(|raw| raw.len() > MAX_PATTERN_BYTES)
    {
        return Err("TRUSTED_ROOT_REJECTED");
    }
    let glob = r
        .glob
        .as_deref()
        .map(globset::Glob::new)
        .transpose()
        .map_err(|_| "INVALID_PATTERN")?
        .map(|g| g.compile_matcher());
    let outcome = scan(dir, root, true, pruned_mask(root, r.glob.as_deref(), true))?;
    let entries = outcome.entries;
    let mut budget = SearchBudget::new(&entries);
    let limit = number(r.head_limit.as_ref(), 1000).clamp(1, 10000) as usize;
    let line_numbers = r.line_numbers.unwrap_or(false);
    let mut rows = Vec::new();
    for entry in entries.iter().filter(|e| !e.directory) {
        if glob.as_ref().is_some_and(|g| !g.is_match(&entry.path)) {
            continue;
        }
        if entry.size > MAX_BYTES as u64 {
            budget.skipped = true;
            continue;
        }
        let bytes = match budget.read(dir, entry) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err("FILE_NOT_FOUND" | "FILE_NOT_REGULAR") => continue,
            Err("FILE_TOO_LARGE" | "TRUSTED_ROOT_REJECTED") => {
                budget.skipped = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if !prefilter.may_match(&text) {
            continue;
        }
        let mut matches = text
            .lines()
            .enumerate()
            .filter(|(_, line)| regex.is_match(line))
            .peekable();
        if matches.peek().is_none() {
            continue;
        }
        match mode {
            GrepMode::FilesWithMatches => {
                budget.push(&mut rows, entry.path.to_string_lossy().into_owned())?;
            }
            GrepMode::Count => {
                let row = format!("{}:{}", entry.path.display(), matches.count());
                budget.push(&mut rows, row)?;
            }
            GrepMode::Content => {
                for (index, line) in matches {
                    let row = if line_numbers {
                        format!("{}:{}:{line}", entry.path.display(), index + 1)
                    } else {
                        format!("{}:{line}", entry.path.display())
                    };
                    if !budget.push(&mut rows, row)? || rows.len() >= limit {
                        break;
                    }
                }
            }
        }
        if rows.len() >= limit || budget.truncated {
            break;
        }
    }
    let mut result = json!({"status":"success","results":rows,"pattern":pattern,"search_path":path,"output_mode":mode_name,"count":rows.len(),"total_count":rows.len(),"backstop_hit":budget.backstop_hit() || rows.len()==limit});
    if let Some(message) = skipped_dirs_message(outcome.pruned_seen) {
        result["message"] = Value::String(message);
    }
    Ok(result)
}

struct Entry {
    path: PathBuf,
    directory: bool,
    size: u64,
    modified: u64,
    identity: FileIdentity,
}

struct ScanOutcome {
    entries: Vec<Entry>,
    pruned_seen: u16,
}

fn skipped_dirs_message(pruned_seen: u16) -> Option<String> {
    if pruned_seen == 0 {
        return None;
    }
    let names: Vec<&str> = PRUNED_DIRS
        .iter()
        .enumerate()
        .filter(|(index, _)| (pruned_seen & (1u16 << index)) != 0)
        .map(|(_, name)| *name)
        .collect();
    Some(format!(
        "Skipped directories: {}. Pass an explicit path or pattern to search inside them.",
        names.join(", ")
    ))
}

fn is_unpruned_root(root: &Path) -> bool {
    let mut components = root
        .components()
        .filter(|component| !matches!(component, Component::CurDir));
    if matches!(components.next(), Some(Component::Normal(part)) if part == "output") {
        return true;
    }
    root.components()
        .any(|component| matches!(component, Component::Normal(part) if pruned_dir_bit(part) != 0))
}

fn pruned_dir_bit(name: &std::ffi::OsStr) -> u16 {
    let Some(name) = name.to_str() else {
        return 0;
    };
    for (index, dir_name) in PRUNED_DIRS.iter().enumerate() {
        if name == *dir_name {
            return 1u16 << index;
        }
    }
    0
}

fn find_innermost_brace(pattern: &str) -> Option<(usize, usize)> {
    let mut last_open = None;
    for (index, byte) in pattern.bytes().enumerate() {
        match byte {
            b'{' => last_open = Some(index),
            b'}' => {
                if let Some(open) = last_open {
                    return Some((open, index));
                }
            }
            _ => {}
        }
    }
    None
}

fn expand_brace_paths(pattern: &str, max_results: usize) -> Option<Vec<String>> {
    let mut results = vec![pattern.to_owned()];
    loop {
        let mut next = Vec::new();
        let mut expanded_any = false;
        for item in results {
            if let Some((open, close)) = find_innermost_brace(&item) {
                expanded_any = true;
                let prefix = &item[..open];
                let suffix = &item[close + 1..];
                for alt in item[open + 1..close].split(',') {
                    if next.len() >= max_results {
                        return None;
                    }
                    next.push(format!("{prefix}{alt}{suffix}"));
                }
            } else {
                next.push(item);
            }
        }
        results = next;
        if !expanded_any {
            return Some(results);
        }
    }
}

fn glob_segment_mask(segment: &str) -> u16 {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment == "*"
        || segment == "**"
        || segment.chars().all(|c| c == '?')
    {
        return 0;
    }
    let mut matched = 0u16;
    if !segment.contains(['*', '?', '[', ']']) {
        for (index, dir_name) in PRUNED_DIRS.iter().enumerate() {
            if segment == *dir_name {
                matched |= 1u16 << index;
            }
        }
        return matched;
    }
    let Ok(glob) = globset::GlobBuilder::new(segment)
        .literal_separator(true)
        .build()
    else {
        return 0;
    };
    let matcher = glob.compile_matcher();
    if NON_NOISE_PROBES.iter().any(|probe| matcher.is_match(probe)) {
        return 0;
    }
    for (index, dir_name) in PRUNED_DIRS.iter().enumerate() {
        if matcher.is_match(dir_name) {
            matched |= 1u16 << index;
        }
    }
    matched
}

fn pruned_mask(root: &Path, hint: Option<&str>, is_glob: bool) -> u16 {
    if is_unpruned_root(root) {
        return 0;
    }
    let Some(raw) = hint else {
        return ALL_PRUNED_MASK;
    };
    if !is_glob {
        let mut allowed = 0u16;
        for segment in raw.split(['/', '\\']) {
            for (index, dir_name) in PRUNED_DIRS.iter().enumerate() {
                if segment.eq_ignore_ascii_case(dir_name) {
                    allowed |= 1u16 << index;
                }
            }
        }
        return ALL_PRUNED_MASK & !allowed;
    }
    let Some(expanded) = expand_brace_paths(raw, 32) else {
        return 0;
    };
    let mut allowed = 0u16;
    for path in &expanded {
        for segment in path.split(['/', '\\']) {
            allowed |= glob_segment_mask(segment);
        }
    }
    ALL_PRUNED_MASK & !allowed
}

fn scan(
    dir: &Dir,
    root: &Path,
    recursive: bool,
    prune_mask: u16,
) -> Result<ScanOutcome, &'static str> {
    let mut queue = vec![(root.to_path_buf(), prune_mask)];
    let mut result = Vec::new();
    let mut pruned_seen = 0u16;
    let mut path_bytes = 0usize;
    let started = std::time::Instant::now();
    while let Some((parent, active_mask)) = queue.pop() {
        let read_dir = match dir.read_dir(&parent) {
            Ok(entries) => entries,
            Err(error) if parent != root && error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => return Err(io_error(error)),
        };
        for entry in read_dir {
            let entry = entry.map_err(io_error)?;
            let file_name = entry.file_name();
            let path = parent.join(&file_name);
            relative(&path.to_string_lossy())?;
            path_bytes = path_bytes.saturating_add(path.as_os_str().len());
            if path_bytes > MAX_BYTES || started.elapsed() > std::time::Duration::from_secs(5) {
                return Err("FILE_SCAN_LIMIT_EXCEEDED");
            }
            let metadata = match dir.symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(error)),
            };
            if metadata.is_symlink() {
                continue;
            }
            let directory = metadata.is_dir();
            if directory && recursive {
                let dir_bit = pruned_dir_bit(&file_name);
                if (active_mask & dir_bit) != 0 {
                    pruned_seen |= dir_bit;
                    continue;
                }
                let child_mask = if dir_bit != 0 { 0 } else { active_mask };
                queue.push((path.clone(), child_mask));
            }
            let modified = metadata
                .modified()
                .ok()
                .and_then(|t| t.into_std().duration_since(std::time::UNIX_EPOCH).ok())
                .unwrap_or_default();
            let identity = FileIdentity::from_metadata(&metadata, modified.as_nanos());
            result.push(Entry {
                path,
                directory,
                size: metadata.len(),
                modified: modified.as_secs(),
                identity,
            });
            if result.len() >= MAX_ENTRIES {
                result.sort_by(|a, b| a.path.cmp(&b.path));
                return Ok(ScanOutcome {
                    entries: result,
                    pruned_seen,
                });
            }
        }
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ScanOutcome {
        entries: result,
        pruned_seen,
    })
}

fn push_bounded<T: serde::Serialize>(
    rows: &mut Vec<T>,
    row: T,
    budget: &mut usize,
) -> Result<bool, &'static str> {
    let size = encoded_len(&row)?.saturating_add(1);
    if size > *budget {
        return Ok(false);
    }
    *budget -= size;
    rows.push(row);
    Ok(true)
}

struct EncodedLen(usize);

impl Write for EncodedLen {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encoded_len<T: serde::Serialize>(value: &T) -> Result<usize, &'static str> {
    let mut length = EncodedLen(0);
    serde_json::to_writer(&mut length, value).map_err(|_| "FILE_OPERATION_FAILED")?;
    Ok(length.0)
}

fn number<T: serde::Serialize>(value: Option<&T>, default: i64) -> i64 {
    value
        .and_then(|x| serde_json::to_value(x).ok())
        .and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(default)
}

fn io_error(error: std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "FILE_NOT_FOUND",
        std::io::ErrorKind::PermissionDenied => "TRUSTED_ROOT_REJECTED",
        std::io::ErrorKind::AlreadyExists => "FILE_ALREADY_EXISTS",
        _ => "FILE_OPERATION_FAILED",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_detect_read_returns_images_and_binary_as_base64() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".as_slice();
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10].as_slice();
        let blob = [0x00, 0xFE, 0xFF, 0x80].as_slice();
        for (name, bytes, mime) in [
            ("shot.png", png, Some("image/png")),
            ("shot.jpg", jpeg, Some("image/jpeg")),
            ("notes.txt", b"hello\nworld".as_slice(), None),
        ] {
            write(&dir, name, bytes).unwrap();
            let request: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "read",
                "request": {"file_path": name, "auto_detect_binary": true}
            }))
            .unwrap();
            let result = execute(&dir, &request).unwrap();
            match mime {
                Some(mime) => {
                    assert_eq!(result["is_binary"], true, "{name}");
                    assert_eq!(result["mime_type"], mime, "{name}");
                    assert_eq!(
                        result["content_base64"],
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                        "{name}"
                    );
                }
                None => {
                    assert_eq!(result.get("is_binary"), None, "{name}");
                    assert_eq!(result["content"], "1\thello\n2\tworld", "{name}");
                }
            }
        }
        let large = [png, &vec![0; MAX_BYTES]].concat();
        std::fs::write(root.path().join("large.png"), large).unwrap();
        let request: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {"file_path": "large.png", "auto_detect_binary": true}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &request), Err("IMAGE_TOO_LARGE"));
        write(&dir, "blob.bin", blob).unwrap();
        let request: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {"file_path": "blob.bin", "auto_detect_binary": true}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &request).unwrap_err(), "FILE_BINARY");
    }

    #[test]
    fn worker_rejects_server_only_memory_bootstrap_fields() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        for operation in [
            json!({
                "kind": "file_operation",
                "endpoint": "write",
                "request": {
                    "file_path": ".memory/MEMORY.md",
                    "content": "template",
                    "trusted_root": "workspace_memory"
                }
            }),
            json!({
                "kind": "file_operation",
                "endpoint": "write",
                "request": {
                    "file_path": ".memory/MEMORY.md",
                    "content": "template",
                    "create_if_absent": true
                }
            }),
        ] {
            let request: api::FileOperation = serde_json::from_value(operation).unwrap();
            assert_eq!(
                execute(&dir, &request).unwrap_err(),
                "TRUSTED_ROOT_REJECTED"
            );
        }
        assert_eq!(
            read(&dir, ".memory/MEMORY.md", MAX_BYTES).unwrap_err(),
            "FILE_NOT_FOUND"
        );
    }

    #[test]
    fn deliverables_preserve_nested_file_nodes_without_reading_large_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        assert_eq!(
            deliverables(&dir).unwrap(),
            json!({"files":[],"current_path":"/"})
        );
        write(&dir, "output/reports/proof.txt", b"proof").unwrap();
        dir.create("output/large.bin")
            .unwrap()
            .set_len((MAX_BYTES + 1) as u64)
            .unwrap();
        let result = deliverables(&dir).unwrap();
        assert_eq!(result["current_path"], "/");
        let report = &result["files"][1];
        assert_eq!(report["type"], "directory");
        assert_eq!(report["path"], "output/reports");
        assert_eq!(report["children"][0]["path"], "output/reports/proof.txt");
        assert_eq!(report["children"][0]["size"], 5);
        assert_eq!(
            artifact_paths(&dir, &OutputBaseline::new()).unwrap_err(),
            "EXECUTOR_ARTIFACT_LIMIT_EXCEEDED"
        );
    }

    #[test]
    fn artifact_scan_cannot_publish_a_partial_directory_tree() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        dir.create_dir("output").unwrap();
        for index in 0..MAX_ENTRIES {
            dir.create_dir(format!("output/d-{index}")).unwrap();
        }
        assert_eq!(
            artifact_paths(&dir, &OutputBaseline::new()).unwrap_err(),
            "EXECUTOR_ARTIFACT_LIMIT_EXCEEDED"
        );
    }

    #[test]
    fn search_stops_before_aggregate_content_exceeds_budget() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        for index in 0..8 {
            write(&dir, &format!("file-{index}.txt"), &vec![b'x'; 400_000]).unwrap();
        }
        let request: api::FileOperation = serde_json::from_value(
            json!({"kind":"file_operation","endpoint":"glob_read","request":{"path":".","pattern":"*.txt"}}),
        )
        .unwrap();
        let result = execute(&dir, &request).unwrap();
        assert_eq!(result["backstop_hit"], true);
        assert!(result["files"].as_array().unwrap().len() < 8);
        assert!(serde_json::to_vec(&result).unwrap().len() < MAX_BYTES + 1024);
        let request: api::FileOperation = serde_json::from_value(json!({"kind":"file_operation","endpoint":"grep","request":{"path":".","pattern":"x","output_mode":"content"}})).unwrap();
        let result = execute(&dir, &request).unwrap();
        assert_eq!(result["backstop_hit"], true);
        assert!(serde_json::to_vec(&result).unwrap().len() < MAX_BYTES + 1024);
    }

    fn search_fixture() -> (tempfile::TempDir, Dir) {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(
            &dir,
            "src/a.rs",
            b"fn alpha() {}\nlet beta = 1;\nFN gamma() {}\n",
        )
        .unwrap();
        write(&dir, "src/nested/b.rs", b"fn delta() {}\n").unwrap();
        write(&dir, "docs/readme.md", b"Alpha docs\nfn in docs\nlast\n").unwrap();
        write(&dir, "bin.dat", &[0xff, 0xfe, b'f', b'n']).unwrap();
        dir.create_dir("empty").unwrap();
        (root, dir)
    }

    const SEARCH_CASES: &[(&str, &str, &str)] = &[
        (
            "glob",
            r#"{"path":".","pattern":"*.rs"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":2,"files":["./src/a.rs","./src/nested/b.rs"],"pattern":"*.rs","search_path":".","status":"success","total_count":2}"#,
        ),
        (
            "glob",
            r#"{"path":"src","pattern":"*.rs"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":2,"files":["src/a.rs","src/nested/b.rs"],"pattern":"*.rs","search_path":"src","status":"success","total_count":2}"#,
        ),
        (
            "glob",
            r#"{"path":".","pattern":"docs/*"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":1,"files":["./docs/readme.md"],"pattern":"docs/*","search_path":".","status":"success","total_count":1}"#,
        ),
        (
            "glob",
            r#"{"path":".","pattern":"*.none"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":0,"files":[],"pattern":"*.none","search_path":".","status":"success","total_count":0}"#,
        ),
        (
            "glob",
            r#"{"path":".","pattern":"../escape"}"#,
            r#"!TRUSTED_ROOT_REJECTED"#,
        ),
        (
            "glob",
            r#"{"path":".","pattern":"["}"#,
            r#"!INVALID_PATTERN"#,
        ),
        ("glob", r#"{"path":"."}"#, r#"!INVALID_REQUEST"#),
        (
            "glob",
            r#"{"path":"missing","pattern":"*"}"#,
            r#"!FILE_NOT_FOUND"#,
        ),
        (
            "glob_read",
            r#"{"path":".","pattern":"src/*.rs","line_limit":1}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":2,"files":[{"content":"fn alpha() {}","file_path":"./src/a.rs"},{"content":"fn delta() {}","file_path":"./src/nested/b.rs"}],"pattern":"src/*.rs","search_path":".","status":"success","total_count":2}"#,
        ),
        (
            "glob_read",
            r#"{"path":".","pattern":"*.dat"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":1,"files":[{"content":"\ufffd\ufffdfn","file_path":"./bin.dat"}],"pattern":"*.dat","search_path":".","status":"success","total_count":1}"#,
        ),
        (
            "glob_read",
            r#"{"path":"docs","pattern":"*.md"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":1,"files":[{"content":"Alpha docs\nfn in docs\nlast","file_path":"docs/readme.md"}],"pattern":"*.md","search_path":"docs","status":"success","total_count":1}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":3,"output_mode":"files_with_matches","pattern":"fn","results":["./docs/readme.md","./src/a.rs","./src/nested/b.rs"],"search_path":".","status":"success","total_count":3}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","glob":"**/*.rs"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":2,"output_mode":"files_with_matches","pattern":"fn","results":["./src/a.rs","./src/nested/b.rs"],"search_path":".","status":"success","total_count":2}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","case_insensitive":true,"output_mode":"count"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":3,"output_mode":"count","pattern":"fn","results":["./docs/readme.md:1","./src/a.rs:2","./src/nested/b.rs:1"],"search_path":".","status":"success","total_count":3}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","output_mode":"content","line_numbers":true}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":3,"output_mode":"content","pattern":"fn","results":["./docs/readme.md:2:fn in docs","./src/a.rs:1:fn alpha() {}","./src/nested/b.rs:1:fn delta() {}"],"search_path":".","status":"success","total_count":3}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","output_mode":"content","head_limit":2}"#,
            r#"{"backstop_hit":true,"convention_files":[],"count":2,"output_mode":"content","pattern":"fn","results":["./docs/readme.md:fn in docs","./src/a.rs:fn alpha() {}"],"search_path":".","status":"success","total_count":2}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","output_mode":"files_with_matches","head_limit":1}"#,
            r#"{"backstop_hit":true,"convention_files":[],"count":1,"output_mode":"files_with_matches","pattern":"fn","results":["./docs/readme.md"],"search_path":".","status":"success","total_count":1}"#,
        ),
        (
            "grep",
            r#"{"path":"src","pattern":"^let","output_mode":"content"}"#,
            r#"{"backstop_hit":false,"convention_files":[],"count":1,"output_mode":"content","pattern":"^let","results":["src/a.rs:let beta = 1;"],"search_path":"src","status":"success","total_count":1}"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","output_mode":"bogus"}"#,
            r#"!INVALID_REQUEST"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"zzz","output_mode":"bogus"}"#,
            r#"!INVALID_REQUEST"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"("}"#,
            r#"!INVALID_PATTERN"#,
        ),
        (
            "grep",
            r#"{"path":".","pattern":"fn","glob":"["}"#,
            r#"!INVALID_PATTERN"#,
        ),
    ];

    #[test]
    fn search_endpoints_match_their_golden_output() {
        let (_root, dir) = search_fixture();
        for (endpoint, request, expected) in SEARCH_CASES {
            let request: Value = serde_json::from_str(request).unwrap();
            let operation: api::FileOperation = serde_json::from_value(
                json!({"kind":"file_operation","endpoint":endpoint,"request":request}),
            )
            .unwrap();
            let expected = match expected.strip_prefix('!') {
                Some(code) => Err(code),
                None => Ok(serde_json::from_str::<Value>(expected).unwrap()),
            };
            assert_eq!(execute(&dir, &operation), expected, "{endpoint} {request}");
        }
    }

    #[test]
    fn content_and_read_return_text_or_base64_for_invalid_utf8() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "notes/text.txt", "é\nsecond\nthird".as_bytes()).unwrap();
        write(&dir, "blob.bin", &[0x66, 0xff, 0xfe, 0x00]).unwrap();
        let content_of = |path: &str| {
            let request: api::FileContent =
                serde_json::from_value(json!({"kind":"file_content","path":path})).unwrap();
            content(&dir, &request).unwrap()
        };
        assert_eq!(
            content_of("notes/text.txt"),
            json!({"path":"notes/text.txt","name":"text.txt","content":"é\nsecond\nthird","is_binary":false})
        );
        assert_eq!(
            content_of("blob.bin"),
            json!({"path":"blob.bin","name":"blob.bin","content":"Zv/+AA==","is_binary":true})
        );
        let read_with = |request: Value| {
            let operation: api::FileOperation = serde_json::from_value(
                json!({"kind":"file_operation","endpoint":"read","request":request}),
            )
            .unwrap();
            let mut result = execute(&dir, &operation);
            if let Ok(value) = &mut result {
                value.as_object_mut().unwrap().remove("convention_files");
            }
            result
        };
        assert_eq!(
            read_with(json!({"file_path":"notes/text.txt","offset":2,"limit":1})).unwrap(),
            json!({"status":"success","file_path":"notes/text.txt","content":"2\tsecond","total_lines":3})
        );
        assert_eq!(
            read_with(json!({"file_path":"notes/text.txt","raw":true})).unwrap(),
            json!({"status":"success","file_path":"notes/text.txt","content":"é\nsecond\nthird","total_lines":3})
        );
        assert_eq!(
            read_with(json!({"file_path":"blob.bin"})).unwrap_err(),
            "FILE_BINARY"
        );
    }

    #[test]
    fn glob_read_returns_skill_heads_for_the_backend_skill_scan() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let body = "---\ndescription: Deploy\n---\n".to_string() + &"line\n".repeat(MAX_BYTES / 4);
        std::fs::create_dir_all(root.path().join(".agents/skills/deploy")).unwrap();
        std::fs::write(root.path().join(".agents/skills/deploy/SKILL.md"), &body).unwrap();
        write(
            &dir,
            ".agents/skills/team/review/SKILL.md",
            b"---\ndescription: Review\n---\n",
        )
        .unwrap();
        write(&dir, ".agents/skills/deploy/notes.md", b"skip").unwrap();
        let request: api::FileOperation = serde_json::from_value(json!({"kind":"file_operation","endpoint":"glob_read","request":{"path":".agents/skills","pattern":"**/SKILL.md","line_limit":80}})).unwrap();
        let result = execute(&dir, &request).unwrap();
        let files = result["files"].as_array().unwrap();
        assert_eq!(
            files
                .iter()
                .map(|f| f["file_path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                ".agents/skills/deploy/SKILL.md",
                ".agents/skills/team/review/SKILL.md"
            ]
        );
        assert_eq!(files[0]["content"].as_str().unwrap().lines().count(), 80);
        let missing: api::FileOperation = serde_json::from_value(json!({"kind":"file_operation","endpoint":"glob_read","request":{"path":".missing/skills","pattern":"**/SKILL.md"}})).unwrap();
        assert_eq!(execute(&dir, &missing).unwrap_err(), "FILE_NOT_FOUND");
    }

    #[test]
    fn ca_wo_09_confines_files_and_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "nested/file.txt", b"hello").unwrap();
        assert_eq!(read(&dir, "nested/file.txt", 100).unwrap(), b"hello");
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        for path in ["../bad", "/absolute", "escape/new", "nul\0bad"] {
            assert!(write(&dir, path, b"blocked").is_err());
        }
        assert!(!outside.path().join("new").exists());
    }

    #[test]
    fn write_binary_rejects_oversized_base64_before_decode() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let oversized_cases = [
            "A".repeat(MAX_BASE64_BYTES + 1),
            "!".repeat(MAX_BASE64_BYTES + 4),
            format!("  {}  ", "!".repeat(MAX_BASE64_BYTES + 4)),
            base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_BYTES + 1]),
        ];
        for payload in oversized_cases {
            let request: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "write_binary",
                "request": {"file_path": "too-big.bin", "content_base64": payload}
            }))
            .unwrap();
            assert_eq!(execute(&dir, &request).unwrap_err(), "FILE_TOO_LARGE");
            assert!(!root.path().join("too-big.bin").exists());
        }
        let exact = base64::engine::general_purpose::STANDARD.encode(vec![b'z'; MAX_BYTES]);
        assert_eq!(exact.len(), MAX_BASE64_BYTES);
        let request: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "write_binary",
            "request": {"file_path": "exact.bin", "content_base64": exact}
        }))
        .unwrap();
        assert!(execute(&dir, &request).is_ok());
        assert_eq!(
            std::fs::metadata(root.path().join("exact.bin"))
                .unwrap()
                .len(),
            MAX_BYTES as u64
        );
    }

    #[test]
    fn conventions_rejects_non_normal_filename_components() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "AGENTS.md", b"rules").unwrap();
        write(&dir, "src/main.rs", b"fn main() {}").unwrap();
        for bad in [".", "..", "/", "", "a/b", "AGENTS.md/", "nul\0name"] {
            let request: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "conventions",
                "request": {"file_path": "src/main.rs", "convention_filenames": [bad]}
            }))
            .unwrap();
            assert_eq!(
                execute(&dir, &request).unwrap_err(),
                "TRUSTED_ROOT_REJECTED",
                "accepted bad convention filename {bad:?}"
            );
        }
        let good: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "conventions",
            "request": {"file_path": "src/main.rs", "convention_filenames": ["AGENTS.md"]}
        }))
        .unwrap();
        let result = execute(&dir, &good).unwrap();
        assert_eq!(result["convention_files"][0]["content"], "rules");
    }

    #[test]
    fn write_rejects_non_regular_targets_without_truncating_or_blocking() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        dir.create_dir("subdir").unwrap();
        assert_eq!(write(&dir, "subdir", b"nope"), Err("FILE_NOT_REGULAR"));
        assert_eq!(write(&dir, ".", b"nope"), Err("FILE_NOT_REGULAR"));

        std::fs::write(root.path().join("target.txt"), b"preserve-me").unwrap();
        std::os::unix::fs::symlink(root.path().join("target.txt"), root.path().join("link.txt"))
            .unwrap();
        assert_eq!(
            write(&dir, "link.txt", b"overwrite"),
            Err("FILE_NOT_REGULAR")
        );
        assert_eq!(
            std::fs::read(root.path().join("target.txt")).unwrap(),
            b"preserve-me"
        );

        let fifo_path = root.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(write(&dir, "pipe.fifo", b"nope"), Err("FILE_NOT_REGULAR"));
        assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ct-write-")
        }));
    }

    #[test]
    fn write_overwrites_regular_file_atomically_and_preserves_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let path = root.path().join("run.sh");
        write(&dir, "run.sh", b"#!/bin/sh\necho one\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before_ino = std::fs::metadata(&path).unwrap().ino();

        write(&dir, "run.sh", b"#!/bin/sh\necho two\n").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_ne!(after.ino(), before_ino);
        assert_eq!(after.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh\necho two\n");
        assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ct-write-")
        }));
    }

    #[test]
    fn output_baseline_detects_same_mtime_same_size_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let file_path = root.path().join("output/report.txt");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"aaaa").unwrap();
        let fixed_mtime =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        let baseline = output_baseline(&dir);
        assert!(artifact_paths(&dir, &baseline).unwrap().is_empty());

        // Atomic overwrite with identical byte size and identical mtime.
        write(&dir, "output/report.txt", b"bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        assert_eq!(
            artifact_paths(&dir, &baseline).unwrap(),
            vec![PathBuf::from("output/report.txt")]
        );
    }

    #[test]
    fn conventions_skips_non_regular_oversized_escaped_and_overlong_candidates() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        std::fs::write(outside.path().join("ESCAPE.md"), b"secret").unwrap();
        dir.create_dir("AGENTS.md").unwrap();
        let fifo_path = root.path().join("FIFO.md");
        let status = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        write(&dir, "LARGE.md", &vec![b'a'; 20_001]).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("ESCAPE.md"),
            root.path().join("ESCAPE.md"),
        )
        .unwrap();
        write(&dir, "GOOD.md", b"keep me").unwrap();
        write(&dir, "src/main.rs", b"fn main() {}\n").unwrap();

        let request: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {
                "file_path": "src/main.rs",
                "convention_filenames": ["AGENTS.md", "FIFO.md", "LARGE.md", "ESCAPE.md", "GOOD.md"]
            }
        }))
        .unwrap();
        let result = execute(&dir, &request).unwrap();
        let convs = result["convention_files"].as_array().unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0]["path"], "GOOD.md");
        assert_eq!(convs[0]["content"], "keep me");

        // Deeply nested file whose parent + convention name exceeds 1024 bytes.
        let mut deep_dir = String::new();
        for i in 0..20 {
            if !deep_dir.is_empty() {
                deep_dir.push('/');
            }
            deep_dir.push_str(&format!("{i:02}{}", "d".repeat(48)));
        }
        assert!(deep_dir.len() > 1015);
        assert!(deep_dir.len() < 1024);
        let leaf = format!("{deep_dir}/a");
        assert!(leaf.len() <= 1024);
        std::fs::create_dir_all(root.path().join(&deep_dir)).unwrap();
        std::fs::write(root.path().join(&leaf), b"deep").unwrap();
        let deep_req: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {
                "file_path": leaf,
                "convention_filenames": ["LONG_CONVENTION_NAME.md", "GOOD.md"]
            }
        }))
        .unwrap();
        let deep_res = execute(&dir, &deep_req).unwrap();
        assert_eq!(deep_res["convention_files"][0]["path"], "GOOD.md");
    }

    #[test]
    fn content_and_read_reject_negative_max_bytes_and_honor_zero() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "empty.txt", b"").unwrap();
        write(&dir, "data.txt", b"abcd").unwrap();

        for bad in [-1_i64, -4096, i64::MIN] {
            let content_req: api::FileContent = serde_json::from_value(json!({
                "kind": "file_content",
                "path": "data.txt",
                "max_bytes": bad
            }))
            .unwrap();
            assert_eq!(content(&dir, &content_req), Err("INVALID_REQUEST"));

            let read_req: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "read",
                "request": {"file_path": "data.txt", "max_bytes": bad}
            }))
            .unwrap();
            assert_eq!(execute(&dir, &read_req), Err("INVALID_REQUEST"));
        }

        let zero_content_empty: api::FileContent = serde_json::from_value(json!({
            "kind": "file_content",
            "path": "empty.txt",
            "max_bytes": 0
        }))
        .unwrap();
        assert_eq!(content(&dir, &zero_content_empty).unwrap()["content"], "");

        let zero_content_nonempty: api::FileContent = serde_json::from_value(json!({
            "kind": "file_content",
            "path": "data.txt",
            "max_bytes": 0
        }))
        .unwrap();
        assert_eq!(content(&dir, &zero_content_nonempty), Err("FILE_TOO_LARGE"));

        let zero_read_empty: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {"file_path": "empty.txt", "max_bytes": 0}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &zero_read_empty).unwrap()["content"], "");

        let three_read: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "read",
            "request": {"file_path": "data.txt", "max_bytes": 3}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &three_read), Err("FILE_TOO_LARGE"));
    }

    #[test]
    fn rename_op_guards_root_curdir_symlinks_non_regular_and_same_path() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "a.txt", b"alpha").unwrap();
        write(&dir, "b.txt", b"beta").unwrap();
        dir.create_dir("sub").unwrap();
        std::os::unix::fs::symlink(root.path().join("a.txt"), root.path().join("link.txt"))
            .unwrap();

        let rename = |src: &str, dst: &str, overwrite: bool| {
            let op: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "rename",
                "request": {"src_path": src, "dst_path": dst, "overwrite": overwrite}
            }))
            .unwrap();
            execute(&dir, &op)
        };

        for (src, dst) in [
            (".", "a.txt"),
            ("a.txt", "."),
            ("", "a.txt"),
            ("./.", "a.txt"),
            ("a.txt", "sub/."),
            ("a.txt", "sub/./"),
        ] {
            assert_eq!(rename(src, dst, false), Err("INVALID_REQUEST"));
            assert_eq!(rename(src, dst, true), Err("INVALID_REQUEST"));
        }

        // Same normalized path.
        assert_eq!(
            rename("a.txt", "./a.txt", false),
            Err("FILE_ALREADY_EXISTS")
        );
        assert!(rename("a.txt", "./a.txt", true).is_ok());
        assert_eq!(read(&dir, "a.txt", 100).unwrap(), b"alpha");
        assert_eq!(
            rename("missing.txt", "missing.txt", true),
            Err("FILE_NOT_FOUND")
        );

        // Symlink source rejected in both modes.
        assert_eq!(
            rename("link.txt", "moved.txt", false),
            Err("FILE_NOT_REGULAR")
        );
        assert_eq!(
            rename("link.txt", "moved.txt", true),
            Err("FILE_NOT_REGULAR")
        );
        assert!(root.path().join("link.txt").symlink_metadata().is_ok());
        assert_eq!(read(&dir, "a.txt", 100).unwrap(), b"alpha");

        // Directory rejected without overwrite, allowed with overwrite.
        assert_eq!(rename("sub", "moved_dir", false), Err("FILE_NOT_REGULAR"));
        assert!(rename("sub", "moved_dir", true).is_ok());
        assert!(root.path().join("moved_dir").is_dir());

        // Existing destination untouched when overwrite is false.
        assert_eq!(rename("a.txt", "b.txt", false), Err("FILE_ALREADY_EXISTS"));
        assert_eq!(read(&dir, "a.txt", 100).unwrap(), b"alpha");
        assert_eq!(read(&dir, "b.txt", 100).unwrap(), b"beta");

        // Clean non-overwrite rename.
        assert!(rename("a.txt", "c.txt", false).is_ok());
        assert_eq!(read(&dir, "a.txt", 100), Err("FILE_NOT_FOUND"));
        assert_eq!(read(&dir, "c.txt", 100).unwrap(), b"alpha");
    }

    #[test]
    fn edit_op_validates_inputs_before_read_and_bounds_output_size() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();

        let edit = |path: &str, old: Option<&str>, new: Option<&str>, replace_all: bool| {
            let mut req = serde_json::Map::new();
            req.insert("file_path".into(), json!(path));
            req.insert("replace_all".into(), json!(replace_all));
            if let Some(o) = old {
                req.insert("old_string".into(), json!(o));
            }
            if let Some(n) = new {
                req.insert("new_string".into(), json!(n));
            }
            let op: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "edit",
                "request": Value::Object(req)
            }))
            .unwrap();
            execute(&dir, &op)
        };

        // Validated before disk access.
        assert_eq!(
            edit("nonexistent.txt", None, Some("x"), false),
            Err("INVALID_REQUEST")
        );
        assert_eq!(
            edit("nonexistent.txt", Some(""), Some("x"), false),
            Err("INVALID_REQUEST")
        );
        assert_eq!(
            edit("nonexistent.txt", Some("a"), None, false),
            Err("INVALID_REQUEST")
        );

        // Expanding past MAX_BYTES fails cleanly without modifying the file.
        write(&dir, "grow.txt", b"aa").unwrap();
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        assert_eq!(
            edit("grow.txt", Some("a"), Some(&big), false),
            Err("EDIT_AMBIGUOUS")
        );
        assert_eq!(
            edit("grow.txt", Some("z"), Some(&big), false),
            Err("EDIT_NOT_FOUND")
        );
        assert_eq!(
            edit("grow.txt", Some("a"), Some(&big), true),
            Err("FILE_TOO_LARGE")
        );
        assert_eq!(read(&dir, "grow.txt", 100).unwrap(), b"aa");

        // Exact MAX_BYTES output succeeds.
        let exact = "x".repeat(MAX_BYTES / 2);
        assert!(edit("grow.txt", Some("a"), Some(&exact), true).is_ok());
        assert_eq!(
            std::fs::metadata(root.path().join("grow.txt"))
                .unwrap()
                .len(),
            MAX_BYTES as u64
        );
    }

    #[test]
    fn search_skips_oversized_non_regular_files_and_validates_patterns_first() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        dir.create("00_huge.log")
            .unwrap()
            .set_len((MAX_BYTES + 1) as u64)
            .unwrap();
        let fifo_path = root.path().join("01_pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        write(&dir, "02_match.txt", b"needle here\n").unwrap();

        let grep_req: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {"path": ".", "pattern": "needle", "output_mode": "content"}
        }))
        .unwrap();
        let grep_res = execute(&dir, &grep_req).unwrap();
        assert_eq!(grep_res["results"], json!(["./02_match.txt:needle here"]));
        assert_eq!(grep_res["backstop_hit"], true);

        let glob_read_req: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob_read",
            "request": {"path": ".", "pattern": "0[12]_*"}
        }))
        .unwrap();
        let glob_read_res = execute(&dir, &glob_read_req).unwrap();
        assert_eq!(glob_read_res["count"], 1);
        assert_eq!(glob_read_res["files"][0]["file_path"], "./02_match.txt");

        // Pattern validation runs before scanning a missing root directory.
        let bad_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": "missing-dir", "pattern": "../escape"}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &bad_glob), Err("TRUSTED_ROOT_REJECTED"));

        let bad_grep: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {"path": "missing-dir", "pattern": "("}
        }))
        .unwrap();
        assert_eq!(execute(&dir, &bad_grep), Err("INVALID_PATTERN"));

        let long_glob_grep: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {
                "path": "missing-dir",
                "pattern": "needle",
                "glob": "*".repeat(MAX_PATTERN_BYTES + 1)
            }
        }))
        .unwrap();
        assert_eq!(execute(&dir, &long_glob_grep), Err("TRUSTED_ROOT_REJECTED"));

        // Zero read budget stops even on an empty file.
        write(&dir, "empty.txt", b"").unwrap();
        let entries = scan(&dir, Path::new("."), false, 0).unwrap().entries;
        let empty = entries
            .iter()
            .find(|e| e.path == Path::new("./empty.txt"))
            .unwrap();
        let mut budget = SearchBudget {
            output: MAX_BYTES,
            read: 0,
            truncated: false,
            skipped: false,
        };
        assert!(budget.read_head(&dir, empty).unwrap().is_none());
        assert!(budget.truncated);
    }

    #[test]
    fn relative_rejects_traversal_absolute_nul_and_overlong_paths() {
        let too_long = "a".repeat(1025);
        let too_deep = vec!["d"; 65].join("/");
        for bad in [
            "../a",
            "a/../b",
            "/abs",
            "a\0b",
            too_long.as_str(),
            too_deep.as_str(),
        ] {
            assert_eq!(relative(bad), Err("TRUSTED_ROOT_REJECTED"), "{bad:?}");
        }
        assert_eq!(relative(""), Ok(Path::new(".")));
    }

    #[test]
    fn recursive_search_prunes_noise_dirs_without_exhausting_entry_budget() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        for group in 0..105 {
            let subdir = root.path().join(format!("node_modules/pkg-{group:03}"));
            std::fs::create_dir_all(&subdir).unwrap();
            for item in 0..100 {
                std::fs::write(subdir.join(format!("m-{item:03}.js")), b"needle\n").unwrap();
            }
        }
        for noise_file in [
            ".git/objects/ab/cdef0123",
            ".git/config",
            ".venv/lib/site.py",
            "__pycache__/mod.pyc",
            ".next/static/chunk.js",
        ] {
            write(&dir, noise_file, b"needle\n").unwrap();
        }
        write(&dir, "src/app.rs", b"fn main() { let _ = \"needle\"; }\n").unwrap();
        write(&dir, "src/util.rs", b"pub fn helper() {}\n").unwrap();
        write(
            &dir,
            "templates/build/agent_interrupt.html",
            b"<p>tracked template</p>\n",
        )
        .unwrap();
        write(&dir, "output/dist/r.txt", b"deliverable\n").unwrap();
        write(&dir, "target/generated.rs", b"pub fn gen() {}\n").unwrap();
        write(&dir, "src/.next", b"regular file\n").unwrap();

        let regular_noise_name_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "src/*"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &regular_noise_name_op).unwrap()["files"],
            json!(["./src/.next", "./src/app.rs", "./src/util.rs"])
        );

        let glob_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "*.rs"}
        }))
        .unwrap();
        let glob_res = execute(&dir, &glob_op).unwrap();
        assert_eq!(glob_res["backstop_hit"], false);
        assert_eq!(
            glob_res["files"],
            json!(["./src/app.rs", "./src/util.rs", "./target/generated.rs"])
        );
        let glob_msg = glob_res["message"].as_str().unwrap();
        for skipped in [".git", "node_modules", ".venv", "__pycache__", ".next"] {
            assert!(glob_msg.contains(skipped), "{glob_msg}");
        }

        let html_glob_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "**/*.html"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &html_glob_op).unwrap()["files"],
            json!(["./templates/build/agent_interrupt.html"])
        );

        let output_dist_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "output/dist/*.txt"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &output_dist_op).unwrap()["files"],
            json!(["./output/dist/r.txt"])
        );

        let glob_read_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob_read",
            "request": {"path": ".", "pattern": "src/*.rs", "line_limit": 1}
        }))
        .unwrap();
        let glob_read_res = execute(&dir, &glob_read_op).unwrap();
        assert_eq!(glob_read_res["backstop_hit"], false);
        assert_eq!(glob_read_res["count"], 2);
        assert!(glob_read_res["message"].as_str().is_some());

        let grep_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {"path": ".", "pattern": "needle"}
        }))
        .unwrap();
        let grep_res = execute(&dir, &grep_op).unwrap();
        assert_eq!(grep_res["backstop_hit"], false);
        assert_eq!(grep_res["results"], json!(["./src/app.rs"]));
        assert!(
            grep_res["message"]
                .as_str()
                .unwrap()
                .contains("node_modules")
        );

        let list_search_req: api::FilesList = serde_json::from_value(json!({
            "kind": "files_list",
            "path": ".",
            "search": "app.rs"
        }))
        .unwrap();
        let list_search_res = list(&dir, &list_search_req).unwrap();
        assert_eq!(list_search_res["truncated"], false);
        assert_eq!(list_search_res["total"], 1);
        assert_eq!(list_search_res["files"][0]["path"], "./src/app.rs");
    }

    #[test]
    fn list_search_for_gitignore_and_github_keeps_dot_git_pruned() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        for group in 0..101 {
            let subdir = root.path().join(format!(".git/objects/{group:02x}"));
            std::fs::create_dir_all(&subdir).unwrap();
            for item in 0..100 {
                std::fs::write(subdir.join(format!("obj_{item:03}")), b"blob\n").unwrap();
            }
        }
        write(&dir, ".git/info/exclude", b".gitignore\n").unwrap();
        write(&dir, "node_modules/pkg/mod_noise.js", b"noise\n").unwrap();
        write(&dir, ".venv/lib/env_noise.py", b"noise\n").unwrap();
        write(&dir, "__pycache__/cache_noise.pyc", b"noise\n").unwrap();
        write(&dir, ".gitignore", b"target/\n").unwrap();
        write(&dir, "pkg_a/.gitignore", b"dist/\n").unwrap();
        write(&dir, "pkg_b/.gitignore", b"build/\n").unwrap();
        write(&dir, ".github/workflows/ci.yml", b"name: ci\n").unwrap();
        write(&dir, "src/mod.rs", b"pub mod a;\n").unwrap();
        write(&dir, "src/env.rs", b"pub fn env() {}\n").unwrap();
        write(&dir, "src/cache.rs", b"pub fn cache() {}\n").unwrap();

        let gitignore_req: api::FilesList = serde_json::from_value(json!({
            "kind": "files_list",
            "path": ".",
            "search": ".gitignore"
        }))
        .unwrap();
        let gitignore_res = list(&dir, &gitignore_req).unwrap();
        assert_eq!(gitignore_res["truncated"], false);
        assert_eq!(gitignore_res["total"], 3);
        let paths: Vec<&str> = gitignore_res["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec!["./.gitignore", "./pkg_a/.gitignore", "./pkg_b/.gitignore"]
        );

        let github_req: api::FilesList = serde_json::from_value(json!({
            "kind": "files_list",
            "path": ".",
            "search": ".github/workflows"
        }))
        .unwrap();
        let github_res = list(&dir, &github_req).unwrap();
        assert_eq!(github_res["truncated"], false);
        assert_eq!(github_res["total"], 2);
        let workflow_paths: Vec<&str> = github_res["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            workflow_paths,
            vec!["./.github/workflows", "./.github/workflows/ci.yml"]
        );

        for (term, expected) in [
            ("mod", "./src/mod.rs"),
            ("env", "./src/env.rs"),
            ("cache", "./src/cache.rs"),
        ] {
            let req: api::FilesList = serde_json::from_value(json!({
                "kind": "files_list",
                "path": ".",
                "search": term
            }))
            .unwrap();
            let res = list(&dir, &req).unwrap();
            assert_eq!(res["truncated"], false, "{term}");
            assert_eq!(res["total"], 1, "{term}");
            assert_eq!(res["files"][0]["path"], expected, "{term}");
        }
    }

    #[test]
    fn explicit_access_listing_and_output_artifacts_reach_pruned_dir_names() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, ".git/config", b"[remote \"origin\"]\nurl = git@x\n").unwrap();
        write(&dir, "node_modules/pkg/index.js", b"module_needle\n").unwrap();
        write(&dir, "node_modules/pkg/.next/x.js", b"nested_next_needle\n").unwrap();
        write(
            &dir,
            "node_modules/pkg/__pycache__/out.js",
            b"nested_cache_needle\n",
        )
        .unwrap();
        write(&dir, ".next/chunk.js", b"next_chunk\n").unwrap();
        write(&dir, "__pycache__/mod.pyc", b"pyc_bytes\n").unwrap();
        write(&dir, "docs/guide.js", b"docs_guide\n").unwrap();
        write(&dir, "output/dist/report.txt", b"report\n").unwrap();
        write(&dir, "output/.venv/keep.txt", b"keep\n").unwrap();
        write(&dir, "output/build/summary.json", b"{}\n").unwrap();
        write(&dir, "src/main.rs", b"fn main() {}\n").unwrap();

        let list_req: api::FilesList = serde_json::from_value(json!({
            "kind": "files_list",
            "path": "."
        }))
        .unwrap();
        let listed_names: Vec<String> = list(&dir, &list_req).unwrap()["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect();
        for expected in [
            ".git",
            "node_modules",
            ".next",
            "__pycache__",
            "output",
            "src",
        ] {
            assert!(
                listed_names.iter().any(|name| name == expected),
                "{expected}"
            );
        }

        let list_dir_op: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "list_directory",
            "request": {"path": "."}
        }))
        .unwrap();
        let list_dir_content = execute(&dir, &list_dir_op).unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned();
        for expected in ["./.git/", "./node_modules/", "./.next/"] {
            assert!(list_dir_content.contains(expected), "{expected}");
        }

        let git_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".git", "pattern": "*"}
        }))
        .unwrap();
        let git_glob_res = execute(&dir, &git_glob).unwrap();
        assert_eq!(git_glob_res["files"], json!([".git/config"]));
        assert_eq!(git_glob_res.get("message"), None);

        let git_grep: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {"path": ".git", "pattern": "origin"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &git_grep).unwrap()["results"],
            json!([".git/config"])
        );

        let nm_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "**/node_modules/**/*.js"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &nm_glob).unwrap()["files"],
            json!([
                "./node_modules/pkg/.next/x.js",
                "./node_modules/pkg/__pycache__/out.js",
                "./node_modules/pkg/index.js"
            ])
        );

        let nm_grep: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "grep",
            "request": {
                "path": ".",
                "pattern": "needle",
                "glob": "**/node_modules/**/*.js"
            }
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &nm_grep).unwrap()["results"],
            json!([
                "./node_modules/pkg/.next/x.js",
                "./node_modules/pkg/__pycache__/out.js",
                "./node_modules/pkg/index.js"
            ])
        );

        let nm_root_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": "node_modules/pkg", "pattern": "*.js"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &nm_root_glob).unwrap()["files"],
            json!([
                "node_modules/pkg/.next/x.js",
                "node_modules/pkg/__pycache__/out.js",
                "node_modules/pkg/index.js"
            ])
        );

        let output_root_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": "output", "pattern": "**/*.txt"}
        }))
        .unwrap();
        assert_eq!(
            execute(&dir, &output_root_glob).unwrap()["files"],
            json!(["output/.venv/keep.txt", "output/dist/report.txt"])
        );

        for (pattern, expected) in [
            ("[.]next/*.js", json!(["./.next/chunk.js"])),
            (".n{ext,otes}/*.js", json!(["./.next/chunk.js"])),
            (".n*t/*.js", json!(["./.next/chunk.js"])),
            (".[n*]ext/*.js", json!(["./.next/chunk.js"])),
            (
                "*no*/**/*.js",
                json!([
                    "./node_modules/pkg/.next/x.js",
                    "./node_modules/pkg/__pycache__/out.js",
                    "./node_modules/pkg/index.js"
                ]),
            ),
            ("__*__/*.pyc", json!(["./__pycache__/mod.pyc"])),
        ] {
            let wildcard_glob: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "glob",
                "request": {"path": ".", "pattern": pattern}
            }))
            .unwrap();
            assert_eq!(
                execute(&dir, &wildcard_glob).unwrap()["files"],
                expected,
                "{pattern}"
            );
        }

        for catch_all in ["**/*.js", "*/*.js"] {
            let generic_glob: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "glob",
                "request": {"path": ".", "pattern": catch_all}
            }))
            .unwrap();
            assert_eq!(
                execute(&dir, &generic_glob).unwrap()["files"],
                json!(["./docs/guide.js"]),
                "{catch_all}"
            );
        }

        for search_term in ["node_modules", "Node_Modules", "NODE_MODULES"] {
            let nm_list_search: api::FilesList = serde_json::from_value(json!({
                "kind": "files_list",
                "path": ".",
                "search": search_term
            }))
            .unwrap();
            assert!(
                list(&dir, &nm_list_search).unwrap()["total"]
                    .as_u64()
                    .unwrap()
                    >= 5,
                "{search_term}"
            );
        }

        let symlink_root = tempfile::tempdir().unwrap();
        let symlink_dir =
            Dir::open_ambient_dir(symlink_root.path(), cap_std::ambient_authority()).unwrap();
        let long_prefix = "s".repeat(240);
        for index in 0..6000 {
            let link_name = format!("{long_prefix}-{index:04}");
            std::os::unix::fs::symlink(
                symlink_root.path().join("missing"),
                symlink_root.path().join(link_name),
            )
            .unwrap();
        }
        let symlink_glob: api::FileOperation = serde_json::from_value(json!({
            "kind": "file_operation",
            "endpoint": "glob",
            "request": {"path": ".", "pattern": "*.rs"}
        }))
        .unwrap();
        assert_eq!(
            execute(&symlink_dir, &symlink_glob),
            Err("FILE_SCAN_LIMIT_EXCEEDED")
        );

        let artifacts = artifact_paths(&dir, &OutputBaseline::new()).unwrap();
        assert_eq!(
            artifacts,
            vec![
                PathBuf::from("output/.venv/keep.txt"),
                PathBuf::from("output/build/summary.json"),
                PathBuf::from("output/dist/report.txt"),
            ]
        );
        let deliv = deliverables(&dir).unwrap();
        assert_eq!(deliv["files"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn grep_whole_file_prefilter_preserves_line_anchors_crlf_and_inline_flags() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        write(&dir, "lf.txt", b"alpha\nlet beta = 1;\ngamma end\n").unwrap();
        write(&dir, "crlf.txt", b"first\r\nlet crlf = 2;\r\ntail_end\r\n").unwrap();
        write(&dir, "cross.txt", b"foo\nbar\n").unwrap();

        let run_grep = |pattern: &str, mode: &str| {
            let op: api::FileOperation = serde_json::from_value(json!({
                "kind": "file_operation",
                "endpoint": "grep",
                "request": {"path": ".", "pattern": pattern, "output_mode": mode}
            }))
            .unwrap();
            execute(&dir, &op).unwrap()["results"].clone()
        };

        assert_eq!(
            run_grep("^let", "content"),
            json!(["./crlf.txt:let crlf = 2;", "./lf.txt:let beta = 1;"])
        );
        assert_eq!(
            run_grep("end$", "content"),
            json!(["./crlf.txt:tail_end", "./lf.txt:gamma end"])
        );
        assert_eq!(
            run_grep(r"\Alet", "content"),
            json!(["./crlf.txt:let crlf = 2;", "./lf.txt:let beta = 1;"])
        );
        assert_eq!(
            run_grep("(?i)FIRST", "files_with_matches"),
            json!(["./crlf.txt"])
        );
        assert_eq!(run_grep(r"foo\s+bar", "files_with_matches"), json!([]));
    }
}
