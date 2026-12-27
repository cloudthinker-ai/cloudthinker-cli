use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Component, Path};
use std::rc::Rc;

use cap_std::fs::Dir;
use cloudthinker_client::auth::worker_store::read_private;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::Archive;

use super::{
    CHUNK_BYTES, MAX_ARCHIVE_BYTES, MAX_EXPANDED_BYTES, MAX_FILE_BYTES, MAX_FILES, is_digest,
};

const MAX_TAR_OVERHEAD_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: u64 = MAX_EXPANDED_BYTES + MAX_TAR_OVERHEAD_BYTES;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BundleState {
    pub(super) digest: String,
    pub(super) archive_size: u64,
    pub(super) chunk_count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BundleManifest {
    digest: String,
    archive_size: u64,
    files: Vec<BundleFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BundleFile {
    path: String,
    size: u64,
    digest: String,
}

enum OpenRegularError {
    Symlink,
    Invalid,
}

struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    exceeded: Rc<Cell<bool>>,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, limit: u64, exceeded: Rc<Cell<bool>>) -> Self {
        Self {
            inner,
            remaining: limit,
            exceeded,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? > 0 {
                self.exceeded.set(true);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BUNDLE_ARCHIVE_TOO_LARGE",
                ));
            }
            return Ok(0);
        }
        let cap = self.remaining.min(buf.len() as u64);
        let max_len = usize::try_from(cap).unwrap_or(buf.len());
        let count = self.inner.read(&mut buf[..max_len])?;
        self.remaining = self.remaining.saturating_sub(count as u64);
        Ok(count)
    }
}

pub(super) fn write_archive(
    chunks: &Dir,
    indexes: &[u64],
    path: &Path,
) -> Result<(), &'static str> {
    let temporary = path.with_file_name(".archive.tar.gz.tmp");
    for candidate in [&temporary, path] {
        match fs::symlink_metadata(candidate) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err("BUNDLE_CACHE_CORRUPT");
                }
                fs::remove_file(candidate).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("BUNDLE_CACHE_UNAVAILABLE"),
        }
    }
    let mut file = create_private_file(&temporary, "BUNDLE_CACHE_UNAVAILABLE")?;
    let mut written = 0u64;
    let result = (|| {
        for index in indexes {
            let bytes = read_private(chunks, &index.to_string(), CHUNK_BYTES as u64)
                .map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
            written = written
                .checked_add(bytes.len() as u64)
                .ok_or("BUNDLE_ARCHIVE_TOO_LARGE")?;
            if written > MAX_ARCHIVE_BYTES {
                return Err("BUNDLE_ARCHIVE_TOO_LARGE");
            }
            file.write_all(&bytes)
                .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        }
        file.sync_all().map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        fs::rename(&temporary, path).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub(super) fn extract_archive(
    archive_path: &Path,
    tree: &Path,
    state: &BundleState,
) -> Result<BundleManifest, &'static str> {
    if state.archive_size > MAX_ARCHIVE_BYTES {
        return Err("BUNDLE_ARCHIVE_TOO_LARGE");
    }
    if state.archive_size == 0 {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    if !is_digest(&state.digest) {
        return Err("BUNDLE_DIGEST_MISMATCH");
    }
    let (mut archive_file, archive_meta) =
        open_regular_nofollow(archive_path).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    if archive_meta.len() > MAX_ARCHIVE_BYTES {
        return Err("BUNDLE_ARCHIVE_TOO_LARGE");
    }
    if archive_meta.len() != state.archive_size {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    let digest = hash_opened_file(&mut archive_file, Some(state.archive_size))
        .map_err(|_| "BUNDLE_DIGEST_MISMATCH")?;
    if digest != state.digest {
        return Err("BUNDLE_DIGEST_MISMATCH");
    }
    archive_file
        .seek(SeekFrom::Start(0))
        .map_err(|_| "BUNDLE_CACHE_CORRUPT")?;

    create_private_dir(tree, "BUNDLE_CACHE_UNAVAILABLE")?;

    let exceeded = Rc::new(Cell::new(false));
    let decoder = GzDecoder::new(archive_file.take(state.archive_size));
    let bounded = BoundedReader::new(decoder, MAX_DECOMPRESSED_BYTES, Rc::clone(&exceeded));
    let mut archive = Archive::new(bounded);
    let mut explicit_entries = BTreeSet::new();
    let mut seen_files = BTreeSet::new();
    let mut seen_dirs = BTreeSet::new();
    let mut parent_dirs = BTreeSet::new();
    let mut files = Vec::new();
    let mut expanded = 0u64;
    let map_stream_err = |exceeded: &Cell<bool>| {
        if exceeded.get() {
            "BUNDLE_ARCHIVE_TOO_LARGE"
        } else {
            "BUNDLE_ARCHIVE_INVALID"
        }
    };
    let entries = archive.entries().map_err(|_| map_stream_err(&exceeded))?;
    for entry in entries {
        let mut entry = entry.map_err(|_| map_stream_err(&exceeded))?;
        if explicit_entries.len() as u64 >= MAX_FILES {
            return Err("BUNDLE_ARCHIVE_TOO_MANY_FILES");
        }
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err("BUNDLE_ARCHIVE_UNSAFE_MEMBER");
        }
        let path = entry
            .path()
            .map_err(|_| "BUNDLE_ARCHIVE_UNSAFE_PATH")?
            .into_owned();
        let normalized = normalize_member_path(&path, entry_type.is_file())?;
        let normalized_path = Path::new(&normalized);
        let destination = tree.join(normalized_path);
        if entry_type.is_dir() {
            if seen_files.contains(&normalized) || !explicit_entries.insert(normalized.clone()) {
                return Err("BUNDLE_ARCHIVE_DUPLICATE_PATH");
            }
            check_parent_dirs(&normalized, &seen_files, &mut parent_dirs)?;
            create_private_dir_all(tree, normalized_path)?;
            seen_dirs.insert(normalized);
            continue;
        }
        if seen_dirs.contains(&normalized)
            || parent_dirs.contains(&normalized)
            || !explicit_entries.insert(normalized.clone())
        {
            return Err("BUNDLE_ARCHIVE_DUPLICATE_PATH");
        }
        check_parent_dirs(&normalized, &seen_files, &mut parent_dirs)?;
        seen_files.insert(normalized.clone());
        let size = entry.size();
        if size > MAX_FILE_BYTES || expanded.saturating_add(size) > MAX_EXPANDED_BYTES {
            return Err("BUNDLE_ARCHIVE_TOO_LARGE");
        }
        if let Some(parent) = normalized_path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_private_dir_all(tree, parent)?;
        }
        let mut output = create_private_file(&destination, "BUNDLE_ARCHIVE_INVALID")?;
        let mut hasher = Sha256::new();
        let mut limited = (&mut entry).take(size.saturating_add(1));
        let mut buffer = [0u8; 64 * 1024];
        let mut actual = 0u64;
        loop {
            let count = limited
                .read(&mut buffer)
                .map_err(|_| map_stream_err(&exceeded))?;
            if count == 0 {
                break;
            }
            actual = actual.saturating_add(count as u64);
            if actual > size {
                return Err("BUNDLE_ARCHIVE_INVALID");
            }
            output
                .write_all(&buffer[..count])
                .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
            hasher.update(&buffer[..count]);
        }
        if actual != size {
            return Err("BUNDLE_ARCHIVE_INVALID");
        }
        output.sync_all().map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        expanded = expanded.saturating_add(size);
        files.push(BundleFile {
            path: normalized,
            size,
            digest: format!("{:x}", hasher.finalize()),
        });
    }
    if exceeded.get() {
        return Err("BUNDLE_ARCHIVE_TOO_LARGE");
    }
    if !seen_files.contains("SKILL.md") {
        return Err("BUNDLE_SKILL_MD_MISSING");
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(BundleManifest {
        digest: state.digest.clone(),
        archive_size: state.archive_size,
        files,
    })
}

fn normalize_member_path(path: &Path, is_file: bool) -> Result<String, &'static str> {
    let text = path.to_str().ok_or("BUNDLE_ARCHIVE_UNSAFE_PATH")?;
    if text.is_empty()
        || text.contains('\\')
        || text.contains('\0')
        || text.contains("//")
        || text.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
        || (is_file && text.ends_with('/'))
    {
        return Err("BUNDLE_ARCHIVE_UNSAFE_PATH");
    }
    let mut normalized = String::with_capacity(text.len());
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let part = segment.to_str().ok_or("BUNDLE_ARCHIVE_UNSAFE_PATH")?;
                if !normalized.is_empty() {
                    normalized.push('/');
                }
                normalized.push_str(part);
            }
            _ => return Err("BUNDLE_ARCHIVE_UNSAFE_PATH"),
        }
    }
    if normalized.is_empty()
        || matches!(
            normalized.split('/').next(),
            Some(".verified" | ".archive.tar.gz")
        )
    {
        return Err("BUNDLE_ARCHIVE_UNSAFE_PATH");
    }
    Ok(normalized)
}

fn check_parent_dirs(
    normalized: &str,
    seen_files: &BTreeSet<String>,
    parent_dirs: &mut BTreeSet<String>,
) -> Result<(), &'static str> {
    for (index, _) in normalized.match_indices('/') {
        let prefix = &normalized[..index];
        if seen_files.contains(prefix) {
            return Err("BUNDLE_ARCHIVE_DUPLICATE_PATH");
        }
        if !parent_dirs.contains(prefix) {
            parent_dirs.insert(prefix.to_owned());
        }
    }
    Ok(())
}

fn create_private_file(path: &Path, open_error: &'static str) -> Result<File, &'static str> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    }
    let file = options.open(path).map_err(|_| open_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
    }
    Ok(file)
}

fn create_private_dir(path: &Path, error_code: &'static str) -> Result<(), &'static str> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|_| error_code)
}

fn create_private_dir_all(root: &Path, relative: &Path) -> Result<(), &'static str> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err("BUNDLE_ARCHIVE_INVALID");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&current, "BUNDLE_ARCHIVE_INVALID")?;
            }
            Err(_) => return Err("BUNDLE_ARCHIVE_INVALID"),
        }
    }
    Ok(())
}

fn open_regular_nofollow(path: &Path) -> Result<(File, fs::Metadata), OpenRegularError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .cast_signed(),
        );
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) => {
            #[cfg(unix)]
            if rustix::io::Errno::from_io_error(&error) == Some(rustix::io::Errno::LOOP) {
                return Err(OpenRegularError::Symlink);
            }
            let _ = error;
            return Err(OpenRegularError::Invalid);
        }
    };
    let metadata = file.metadata().map_err(|_| OpenRegularError::Invalid)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(OpenRegularError::Invalid);
    }
    Ok((file, metadata))
}

pub(super) fn verify_bundle(path: &Path, expected_digest: &str) -> Result<(), &'static str> {
    let metadata = fs::symlink_metadata(path).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    validate_readonly_metadata(&metadata, true)?;
    let marker = read_bundle_file(path, ".verified", 256 * 1024)?;
    let manifest: BundleManifest =
        serde_json::from_slice(&marker).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    if manifest.digest != expected_digest
        || !is_digest(&manifest.digest)
        || manifest.archive_size == 0
        || manifest.archive_size > MAX_ARCHIVE_BYTES
        || manifest.files.len() as u64 > MAX_FILES
    {
        return Err("BUNDLE_DIGEST_MISMATCH");
    }
    let mut expanded = 0u64;
    let archive = path.join(".archive.tar.gz");
    let (mut archive_file, archive_meta) =
        open_regular_nofollow(&archive).map_err(|error| match error {
            OpenRegularError::Symlink => "BUNDLE_DIGEST_MISMATCH",
            OpenRegularError::Invalid => "BUNDLE_CACHE_CORRUPT",
        })?;
    if archive_meta.len() != manifest.archive_size
        || validate_readonly_metadata(&archive_meta, false).is_err()
        || hash_opened_file(&mut archive_file, Some(manifest.archive_size))
            .map_err(|_| "BUNDLE_DIGEST_MISMATCH")?
            != expected_digest
    {
        return Err("BUNDLE_DIGEST_MISMATCH");
    }
    let mut expected = BTreeSet::new();
    for file in &manifest.files {
        let normalized = normalize_member_path(Path::new(&file.path), true)?;
        if normalized != file.path || file.size > MAX_FILE_BYTES {
            return Err("BUNDLE_CACHE_CORRUPT");
        }
        expanded = expanded
            .checked_add(file.size)
            .ok_or("BUNDLE_CACHE_CORRUPT")?;
        if expanded > MAX_EXPANDED_BYTES || !is_digest(&file.digest) {
            return Err("BUNDLE_CACHE_CORRUPT");
        }
        if !expected.insert(normalized) {
            return Err("BUNDLE_CACHE_CORRUPT");
        }
        let file_path = path.join(&file.path);
        let (mut opened, metadata) =
            open_regular_nofollow(&file_path).map_err(|error| match error {
                OpenRegularError::Symlink => "BUNDLE_CACHE_TAMPERED",
                OpenRegularError::Invalid => "BUNDLE_CACHE_CORRUPT",
            })?;
        if metadata.len() != file.size
            || validate_readonly_metadata(&metadata, false).is_err()
            || hash_opened_file(&mut opened, Some(file.size))
                .map_err(|_| "BUNDLE_CACHE_TAMPERED")?
                != file.digest
        {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
    }
    if !expected.contains("SKILL.md") {
        return Err("BUNDLE_SKILL_MD_MISSING");
    }
    verify_tree_shape(path, path, &expected)?;
    Ok(())
}

pub(super) fn any_with_prefix(expected: &BTreeSet<String>, prefix: &str) -> bool {
    expected
        .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .next()
        .is_some_and(|file| file.starts_with(prefix))
}

fn verify_tree_shape(
    root: &Path,
    path: &Path,
    expected: &BTreeSet<String>,
) -> Result<(), &'static str> {
    let metadata = fs::symlink_metadata(path).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    validate_readonly_metadata(&metadata, true)?;
    for entry in fs::read_dir(path).map_err(|_| "BUNDLE_CACHE_CORRUPT")? {
        let entry = entry.map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
        let name = entry.file_name();
        let name = name.to_str().ok_or("BUNDLE_CACHE_CORRUPT")?;
        if matches!(name, ".verified" | ".archive.tar.gz") {
            continue;
        }
        let entry_path = entry.path();
        let relative = entry_path
            .strip_prefix(root)
            .map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
        let file_type = entry.file_type().map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
        if file_type.is_symlink() {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
        if file_type.is_file() {
            validate_readonly_metadata(
                &entry.metadata().map_err(|_| "BUNDLE_CACHE_CORRUPT")?,
                false,
            )?;
            let relative = relative.to_str().ok_or("BUNDLE_CACHE_CORRUPT")?;
            if !expected.contains(relative) {
                return Err("BUNDLE_CACHE_TAMPERED");
            }
        } else if file_type.is_dir() {
            let prefix = if relative.as_os_str().is_empty() {
                String::new()
            } else {
                format!("{}/", relative.to_str().ok_or("BUNDLE_CACHE_CORRUPT")?)
            };
            if !any_with_prefix(expected, &prefix) {
                return Err("BUNDLE_CACHE_TAMPERED");
            }
            verify_tree_shape(root, &entry.path(), expected)?;
        } else {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
    }
    Ok(())
}

fn read_bundle_file(path: &Path, name: &str, limit: u64) -> Result<Vec<u8>, &'static str> {
    let file_path = path.join(name);
    let (file, metadata) = open_regular_nofollow(&file_path).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    validate_readonly_metadata(&metadata, false)?;
    if metadata.len() > limit {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    if bytes.len() as u64 > limit {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    Ok(bytes)
}

fn validate_readonly_metadata(
    metadata: &fs::Metadata,
    directory: bool,
) -> Result<(), &'static str> {
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o222 != 0
            || (!directory && metadata.nlink() != 1)
        {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
    }
    #[cfg(not(unix))]
    if !metadata.permissions().readonly() {
        return Err("BUNDLE_CACHE_TAMPERED");
    }
    Ok(())
}

pub(super) fn hash_file(path: &Path) -> Result<String, &'static str> {
    let (mut file, _metadata) = open_regular_nofollow(path).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
    hash_opened_file(&mut file, None)
}

fn hash_opened_file(file: &mut File, expected_len: Option<u64>) -> Result<String, &'static str> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if let Some(expected) = expected_len
            && total > expected
        {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
        hasher.update(&buffer[..count]);
    }
    if let Some(expected) = expected_len
        && total != expected
    {
        return Err("BUNDLE_CACHE_TAMPERED");
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn set_permission_mode(path: &Path, mode: u32) -> Result<(), &'static str> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
    }
    #[cfg(not(unix))]
    {
        let mut permissions = fs::metadata(path)
            .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?
            .permissions();
        permissions.set_readonly((mode & 0o200) == 0);
        fs::set_permissions(path, permissions).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
    }
    Ok(())
}

pub(super) fn set_readonly_file(path: &Path) -> Result<(), &'static str> {
    set_permission_mode(path, 0o444)
}

pub(super) fn set_readonly_tree(path: &Path) -> Result<(), &'static str> {
    for entry in fs::read_dir(path).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")? {
        let entry = entry.map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        let file_type = entry.file_type().map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        if file_type.is_dir() {
            set_readonly_tree(&entry.path())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o555))
                    .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
            }
        } else if file_type.is_file() {
            set_readonly_file(&entry.path())?;
        } else {
            return Err("BUNDLE_CACHE_TAMPERED");
        }
    }
    Ok(())
}

pub(super) fn set_readonly_directory(path: &Path) -> Result<(), &'static str> {
    set_permission_mode(path, 0o555)
}

pub(super) fn remove_staging_tree(path: &Path) -> Result<(), &'static str> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("BUNDLE_CACHE_UNAVAILABLE"),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("BUNDLE_CACHE_CORRUPT");
    }
    set_staging_directory_writable(path)?;
    for entry in fs::read_dir(path).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")? {
        let entry = entry.map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        let child = entry.path();
        let metadata = fs::symlink_metadata(&child).map_err(|_| "BUNDLE_CACHE_CORRUPT")?;
        if metadata.file_type().is_symlink() {
            return Err("BUNDLE_CACHE_CORRUPT");
        }
        if metadata.is_dir() {
            remove_staging_tree(&child)?;
        } else if metadata.is_file() {
            set_staging_file_writable(&child)?;
            fs::remove_file(&child).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?;
        } else {
            return Err("BUNDLE_CACHE_CORRUPT");
        }
    }
    fs::remove_dir(path).map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")
}

fn set_staging_directory_writable(path: &Path) -> Result<(), &'static str> {
    set_permission_mode(path, 0o700)
}

fn set_staging_file_writable(path: &Path) -> Result<(), &'static str> {
    set_permission_mode(path, 0o600)
}

pub(super) fn fsync_dir(path: &Path) -> Result<(), &'static str> {
    File::open(path)
        .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")?
        .sync_all()
        .map_err(|_| "BUNDLE_CACHE_UNAVAILABLE")
}
