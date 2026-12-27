use super::*;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::thread;
use std::time::{Duration, SystemTime};
use tar::{Builder, Header};

struct CacheRoot(tempfile::TempDir);

impl CacheRoot {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for CacheRoot {
    fn drop(&mut self) {
        restore_directory_write_access(self.0.path());
    }
}

fn restore_directory_write_access(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            restore_directory_write_access(&entry.path());
        }
    }
}

#[test]
fn dropping_a_cache_root_removes_its_read_only_bundles() {
    let temporary = CacheRoot::new();
    let root = temporary.path().to_path_buf();
    let store = SkillBundleStore::new(&root);
    for chunk in &chunks(&valid_archive()) {
        store.install(chunk).unwrap();
    }
    assert!(store.verify_all().is_ok());
    drop(temporary);
    assert!(!root.exists());
}

fn valid_archive() -> Vec<u8> {
    archive_from_entries(&[
        (
            "SKILL.md",
            b"---\nname: demo\ndescription: Demo\n---\n".as_slice(),
        ),
        ("scripts/validate.ts", b"console.log('ok')\n".as_slice()),
    ])
}

fn archive_from_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = Builder::new(&mut compressed);
        for &(path, body) in entries {
            let mut header = Header::new_gnu();
            header.set_path(path).unwrap();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, body).unwrap();
        }
        builder.finish().unwrap();
    }
    compressed.finish().unwrap()
}

fn large_archive() -> (Vec<u8>, Vec<u8>) {
    let mut payload = Vec::with_capacity(330_000);
    let mut state = 0x1234_5678_u32;
    for _ in 0..330_000 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        payload.push((state >> 24) as u8);
    }
    let archive = archive_from_entries(&[
        (
            "SKILL.md",
            b"---\nname: demo\ndescription: Demo\n---\n".as_slice(),
        ),
        ("scripts/payload.bin", payload.as_slice()),
    ]);
    (archive, payload)
}

fn missing_skill_archive() -> Vec<u8> {
    archive_from_entries(&[("scripts/validate.ts", b"console.log('ok')\n")])
}

fn symlink_archive() -> Vec<u8> {
    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = Builder::new(&mut compressed);
        let mut header = Header::new_gnu();
        header.set_path("scripts/validate.ts").unwrap();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name("SKILL.md").unwrap();
        header.set_size(0);
        header.set_cksum();
        builder.append(&header, &[][..]).unwrap();
        builder.finish().unwrap();
    }
    compressed.finish().unwrap()
}

fn chunks(bytes: &[u8]) -> Vec<SkillBundleChunk> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    let count = bytes.len().div_ceil(CHUNK_BYTES);
    bytes
        .chunks(CHUNK_BYTES)
        .enumerate()
        .map(|(index, chunk)| SkillBundleChunk {
            kind: KIND.into(),
            digest: digest.clone(),
            chunk_index: index as u64,
            chunk_count: count as u64,
            archive_size: bytes.len() as u64,
            content_base64: base64::engine::general_purpose::STANDARD.encode(chunk),
        })
        .collect()
}

fn create_staging_state(
    store: &SkillBundleStore,
    digest: &str,
    archive_size: u64,
    chunk_count: u64,
    modified: SystemTime,
) {
    let staging_root = store.root().join(".staging");
    private_directory(&staging_root).unwrap();
    let staging = staging_root.join(digest);
    let staging_dir = private_directory(&staging).unwrap();
    let state = skill_bundle_archive::BundleState {
        digest: digest.to_owned(),
        archive_size,
        chunk_count,
    };
    write_private(
        &staging_dir,
        "state.json",
        &serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(staging.join("state.json"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn create_orphan_staging(store: &SkillBundleStore, digest: &str, modified: SystemTime) {
    let staging_root = store.root().join(".staging");
    private_directory(&staging_root).unwrap();
    let staging = staging_root.join(digest);
    private_directory(&staging).unwrap();
    std::fs::File::open(staging)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn test_digest(prefix: u8, suffix: u8) -> String {
    format!("{prefix:02x}{suffix:02x}{}", "0".repeat(60))
}

fn traversal_archive() -> Vec<u8> {
    let mut raw = Vec::new();
    {
        let mut builder = Builder::new(&mut raw);
        let body = b"bad";
        let mut header = Header::new_gnu();
        header.set_path("safe").unwrap();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &body[..]).unwrap();
        builder.finish().unwrap();
    }
    raw[..100].fill(0);
    raw[..9].copy_from_slice(b"../escape");
    raw[148..156].fill(b' ');
    let checksum: u32 = raw[..512].iter().map(|byte| u32::from(*byte)).sum();
    let text = format!("{checksum:06o}");
    raw[148..154].copy_from_slice(text.as_bytes());
    raw[154] = 0;
    raw[155] = b' ';
    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    compressed.write_all(&raw).unwrap();
    compressed.finish().unwrap()
}

#[test]
fn installs_chunks_and_reuses_verified_bundle_after_restart() {
    let temporary = CacheRoot::new();
    let bytes = valid_archive();
    let chunks = chunks(&bytes);
    let first = SkillBundleStore::new(temporary.path());
    for chunk in &chunks {
        first.install(chunk).unwrap();
    }
    let digest = &chunks[0].digest;
    let final_dir = first.root().join(digest);
    assert!(final_dir.join("scripts/validate.ts").is_file());
    assert!(first.verify_all().is_ok());
    let second = SkillBundleStore::new(temporary.path());
    assert!(second.verify_all().is_ok());
    assert_eq!(
        second.install(&chunks[0]).unwrap()["installed"].as_bool(),
        Some(true)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(final_dir.join("scripts/validate.ts"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }
}

#[test]
fn out_of_order_chunks_resume_after_restart_and_preserve_exact_bytes() {
    let temporary = CacheRoot::new();
    let (bytes, payload) = large_archive();
    assert!(bytes.len() > CHUNK_BYTES);
    let chunks = chunks(&bytes);
    assert!(chunks.len() >= 3);
    let first = SkillBundleStore::new(temporary.path());
    assert_eq!(
        first.install(&chunks[0]).unwrap()["installed"].as_bool(),
        Some(false)
    );
    assert!(!first.root().join(&chunks[0].digest).exists());

    let second = SkillBundleStore::new(temporary.path());
    let mut order = vec![2_usize, 1];
    order.extend(3..chunks.len());
    let order_len = order.len();
    for (position, index) in order.into_iter().enumerate() {
        let result = second.install(&chunks[index]).unwrap();
        if position + 1 == order_len {
            assert_eq!(result["installed"].as_bool(), Some(true));
        } else {
            assert_eq!(result["installed"].as_bool(), Some(false));
            assert!(!second.root().join(&chunks[0].digest).exists());
        }
    }
    assert_eq!(
        fs::read(
            second
                .root()
                .join(&chunks[0].digest)
                .join("scripts/payload.bin")
        )
        .unwrap(),
        payload
    );
}

#[test]
fn rejects_traversal_without_publishing() {
    let temporary = CacheRoot::new();
    let bytes = traversal_archive();
    let chunks = chunks(&bytes);
    let store = SkillBundleStore::new(temporary.path());
    for chunk in &chunks {
        let result = store.install(chunk);
        if chunk.chunk_index + 1 == chunk.chunk_count {
            assert_eq!(result, Err("BUNDLE_ARCHIVE_UNSAFE_PATH"));
        }
    }
    assert!(!store.root().join(&chunks[0].digest).exists());
}

#[test]
fn malformed_skill_archives_fail_without_publishing() {
    let cases = [
        (
            "missing skill",
            missing_skill_archive(),
            "BUNDLE_SKILL_MD_MISSING",
        ),
        (
            "unsafe path",
            traversal_archive(),
            "BUNDLE_ARCHIVE_UNSAFE_PATH",
        ),
        ("symlink", symlink_archive(), "BUNDLE_ARCHIVE_UNSAFE_MEMBER"),
        ("malformed gzip", vec![1, 2, 3], "BUNDLE_ARCHIVE_INVALID"),
    ];
    for (name, bytes, expected) in cases {
        let temporary = CacheRoot::new();
        let chunks = chunks(&bytes);
        let store = SkillBundleStore::new(temporary.path());
        let result = store.install(&chunks[0]);
        assert_eq!(result, Err(expected), "{name}");
        assert!(!store.root().join(&chunks[0].digest).exists(), "{name}");
    }
}

#[test]
fn detects_tampered_files_before_execution() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let temporary = CacheRoot::new();
    let bytes = valid_archive();
    let chunks = chunks(&bytes);
    let store = SkillBundleStore::new(temporary.path());
    for chunk in &chunks {
        store.install(chunk).unwrap();
    }
    let file = store.root().join(&chunks[0].digest).join("SKILL.md");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"tampered").unwrap();
    assert_eq!(store.verify_all(), Err("BUNDLE_CACHE_TAMPERED"));
}

#[test]
fn concurrent_chunk_delivery_publishes_one_verified_tree() {
    let temporary = CacheRoot::new();
    let chunks = chunks(&valid_archive());
    let store = SkillBundleStore::new(temporary.path());
    let handles = (0..4)
        .map(|_| {
            let store = store.clone();
            let chunk = chunks[0].clone();
            thread::spawn(move || store.install(&chunk))
        })
        .collect::<Vec<_>>();
    for handle in handles {
        assert!(handle.join().unwrap().is_ok());
    }
    assert!(store.verify_all().is_ok());
}

#[test]
fn staging_quota_blocks_new_bundles_but_allows_existing_resume() {
    let temporary = CacheRoot::new();
    let store = SkillBundleStore::new(temporary.path());
    let bytes = valid_archive();
    let bundle_chunks = chunks(&bytes);
    let now = SystemTime::now();
    let fake_digests = (1..=MAX_STAGING_BUNDLES)
        .map(|index| test_digest(index as u8, 0))
        .collect::<Vec<_>>();
    for digest in &fake_digests {
        create_staging_state(&store, digest, 1, 1, now);
    }

    assert_eq!(store.install(&bundle_chunks[0]), Err("BUNDLE_CACHE_BUSY"));

    skill_bundle_archive::remove_staging_tree(
        &store.root().join(".staging").join(&fake_digests[0]),
    )
    .unwrap();
    create_staging_state(
        &store,
        &bundle_chunks[0].digest,
        bundle_chunks[0].archive_size,
        bundle_chunks[0].chunk_count,
        now,
    );
    assert_eq!(
        store.install(&bundle_chunks[0]).unwrap()["installed"].as_bool(),
        Some(true)
    );
}

#[test]
fn stale_staging_cleanup_removes_idle_entries_and_preserves_locked_entries() {
    let temporary = CacheRoot::new();
    let store = SkillBundleStore::new(temporary.path());
    let now = SystemTime::now();
    let old = now
        .checked_sub(STAGING_IDLE_TTL + Duration::from_secs(1))
        .unwrap();
    let fresh_digest = test_digest(1, 0);
    let old_digest = test_digest(2, 0);
    let locked_digest = test_digest(3, 0);
    let orphan_digest = test_digest(4, 0);
    create_staging_state(&store, &fresh_digest, 1, 1, now);
    create_staging_state(&store, &old_digest, 1, 1, old);
    create_staging_state(&store, &locked_digest, 1, 1, old);
    create_orphan_staging(&store, &orphan_digest, old);
    let _locked = lock_file(&store.root, &locked_digest).unwrap();

    cleanup_stale_stages_at(&store.root, &store.root().join(".staging"), now).unwrap();

    assert!(store.root().join(".staging").join(&fresh_digest).exists());
    assert!(!store.root().join(".staging").join(&old_digest).exists());
    assert!(store.root().join(".staging").join(&locked_digest).exists());
    assert!(!store.root().join(".staging").join(&orphan_digest).exists());
}

#[test]
fn rejected_digests_reuse_a_bounded_lock_slot_set() {
    let temporary = CacheRoot::new();
    let store = SkillBundleStore::new(temporary.path());
    let now = SystemTime::now();
    for prefix in 0..MAX_STAGING_BUNDLES {
        create_staging_state(&store, &test_digest(prefix as u8, 0), 1, 1, now);
    }
    let rejected = (0..=u8::MAX)
        .flat_map(|prefix| [test_digest(prefix, 1), test_digest(prefix, 2)])
        .map(|digest| SkillBundleChunk {
            kind: KIND.to_owned(),
            digest,
            chunk_index: 0,
            chunk_count: 1,
            archive_size: 1,
            content_base64: base64::engine::general_purpose::STANDARD.encode([0_u8]),
        })
        .collect::<Vec<_>>();
    for chunk in &rejected {
        assert_eq!(store.install(chunk), Err("BUNDLE_CACHE_BUSY"));
    }
    let lock_count = fs::read_dir(store.root())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(is_lock_name))
        .count();
    assert_eq!(lock_count, 256);
}

#[cfg(unix)]
#[test]
fn readonly_staging_tree_is_recoverable_after_restart() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = CacheRoot::new();
    let tree = temporary.path().join("tree");
    let nested = tree.join("scripts");
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("validate.ts");
    fs::write(&file, b"validate").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o700)).unwrap();
    super::skill_bundle_archive::remove_staging_tree(&tree).unwrap();
    assert!(!tree.exists());
}

#[cfg(unix)]
#[test]
fn lock_open_refuses_a_dangling_symlink_without_creating_its_target() {
    let temporary = CacheRoot::new();
    let root = temporary.path().join("root");
    let target = temporary.path().join("elsewhere").join("planted");
    fs::create_dir(&root).unwrap();
    fs::create_dir(target.parent().unwrap()).unwrap();
    let name = lock_name(&test_digest(0xab, 0));
    std::os::unix::fs::symlink(&target, root.join(&name)).unwrap();

    assert_eq!(
        open_lock(&root, &name).err(),
        Some("BUNDLE_CACHE_UNAVAILABLE")
    );
    assert!(!target.exists());
}

#[test]
fn completed_cache_is_bounded_without_removing_installed_bundles() {
    let temp = CacheRoot::new();
    let store = SkillBundleStore::new(temp.path());
    let installed = chunks(&valid_archive());
    store.install(&installed[0]).unwrap();
    for index in 0..63 {
        let archive = archive_from_entries(&[("SKILL.md", format!("skill {index}").as_bytes())]);
        store.install(&chunks(&archive)[0]).unwrap();
    }
    let incoming = chunks(&archive_from_entries(&[("SKILL.md", b"another skill")]));
    assert_eq!(store.install(&incoming[0]), Err("BUNDLE_CACHE_FULL"));
    assert!(
        !store
            .root()
            .join(".staging")
            .join(&incoming[0].digest)
            .exists()
    );
    assert_eq!(store.install(&installed[0]).unwrap()["installed"], true);
}

#[test]
fn a_full_cache_evicts_the_least_recently_used_idle_bundle() {
    let temp = CacheRoot::new();
    let store = SkillBundleStore::new(temp.path());
    let mut digests = Vec::new();
    for index in 0..64 {
        let archive = archive_from_entries(&[("SKILL.md", format!("skill {index}").as_bytes())]);
        let chunk = chunks(&archive).remove(0);
        store.install(&chunk).unwrap();
        digests.push(chunk.digest);
    }
    let now = SystemTime::now();
    let age = |hours: u64| now - Duration::from_secs(hours * 60 * 60);
    for (digest, hours) in [(&digests[3], 30), (&digests[7], 40), (&digests[9], 2)] {
        std::fs::File::open(store.root().join(digest))
            .unwrap()
            .set_modified(age(hours))
            .unwrap();
    }

    let incoming = chunks(&archive_from_entries(&[("SKILL.md", b"another skill")]));
    assert_eq!(store.install(&incoming[0]).unwrap()["installed"], true);

    assert!(!store.root().join(&digests[7]).exists());
    assert!(store.root().join(&digests[3]).exists());
    assert!(store.root().join(&digests[9]).exists());
    assert!(store.verify_all().is_ok());

    let second = chunks(&archive_from_entries(&[("SKILL.md", b"a third skill")]));
    assert_eq!(store.install(&second[0]).unwrap()["installed"], true);
    assert!(!store.root().join(&digests[3]).exists());

    let third = chunks(&archive_from_entries(&[("SKILL.md", b"a fourth skill")]));
    assert_eq!(store.install(&third[0]), Err("BUNDLE_CACHE_FULL"));
}

#[test]
fn reusing_a_bundle_marks_it_recently_used() {
    let temp = CacheRoot::new();
    let store = SkillBundleStore::new(temp.path());
    let chunk = chunks(&valid_archive()).remove(0);
    store.install(&chunk).unwrap();
    let bundle = store.root().join(&chunk.digest);
    let old = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
    std::fs::File::open(&bundle)
        .unwrap()
        .set_modified(old)
        .unwrap();

    store.install(&chunk).unwrap();

    let used = std::fs::metadata(&bundle).unwrap().modified().unwrap();
    assert!(used > old + Duration::from_secs(47 * 60 * 60));
}

#[test]
fn staging_reserves_cache_capacity_and_can_complete_when_full() {
    let temp = CacheRoot::new();
    let store = SkillBundleStore::new(temp.path());
    let staged = chunks(&large_archive().0);
    assert_eq!(store.install(&staged[0]).unwrap()["installed"], false);
    for index in 0..63 {
        let archive = archive_from_entries(&[("SKILL.md", format!("skill {index}").as_bytes())]);
        store.install(&chunks(&archive)[0]).unwrap();
    }
    assert_eq!(
        store.install(&chunks(&valid_archive())[0]),
        Err("BUNDLE_CACHE_FULL")
    );
    for chunk in &staged[1..] {
        store.install(chunk).unwrap();
    }
    assert_eq!(store.install(&staged[0]).unwrap()["installed"], true);
}

#[test]
fn archives_over_the_extraction_limits_fail_without_publishing() {
    let skill = (
        "SKILL.md".to_owned(),
        b"---\nname: demo\ndescription: Demo\n---\n".to_vec(),
    );
    let mut many = vec![skill.clone()];
    many.extend((0..MAX_FILES).map(|index| (format!("scripts/f-{index}.ts"), b"ok\n".to_vec())));
    let cases = [
        ("too many files", many, "BUNDLE_ARCHIVE_TOO_MANY_FILES"),
        (
            "single file over the ceiling",
            vec![
                skill.clone(),
                (
                    "scripts/huge.bin".to_owned(),
                    vec![0_u8; (MAX_FILE_BYTES + 1) as usize],
                ),
            ],
            "BUNDLE_ARCHIVE_TOO_LARGE",
        ),
        (
            "duplicate path",
            vec![
                skill,
                ("scripts/validate.ts".to_owned(), b"first".to_vec()),
                ("scripts/validate.ts".to_owned(), b"second".to_vec()),
            ],
            "BUNDLE_ARCHIVE_DUPLICATE_PATH",
        ),
    ];
    for (name, entries, expected) in cases {
        let borrowed = entries
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_slice()))
            .collect::<Vec<_>>();
        let bytes = archive_from_entries(&borrowed);
        assert!(bytes.len() <= CHUNK_BYTES, "{name} needs a single chunk");
        let temporary = CacheRoot::new();
        let store = SkillBundleStore::new(temporary.path());
        let chunks = chunks(&bytes);
        assert_eq!(store.install(&chunks[0]), Err(expected), "{name}");
        assert!(!store.root().join(&chunks[0].digest).exists(), "{name}");
        assert!(store.verify_all().is_ok(), "{name}");
    }
}

#[test]
fn a_chunk_that_contradicts_a_stored_one_is_refused_without_overwriting_it() {
    let temporary = CacheRoot::new();
    let store = SkillBundleStore::new(temporary.path());
    let chunks = chunks(&large_archive().0);
    assert!(chunks.len() >= 3);
    assert_eq!(store.install(&chunks[0]).unwrap()["installed"], false);
    let stored = fs::read(
        store
            .root()
            .join(".staging")
            .join(&chunks[0].digest)
            .join("chunks/0"),
    )
    .unwrap();

    let mut contradicting = chunks[0].clone();
    contradicting.content_base64 =
        base64::engine::general_purpose::STANDARD.encode(vec![0_u8; stored.len()]);
    assert_eq!(store.install(&contradicting), Err("BUNDLE_CHUNK_MISMATCH"));

    let mut short = chunks[0].clone();
    short.content_base64 =
        base64::engine::general_purpose::STANDARD.encode(&stored[..stored.len() - 1]);
    assert_eq!(store.install(&short), Err("BUNDLE_INVALID_CHUNK"));

    assert_eq!(
        fs::read(
            store
                .root()
                .join(".staging")
                .join(&chunks[0].digest)
                .join("chunks/0")
        )
        .unwrap(),
        stored
    );
    for chunk in &chunks[1..] {
        store.install(chunk).unwrap();
    }
    assert_eq!(store.install(&chunks[0]).unwrap()["installed"], true);
    assert!(store.verify_all().is_ok());
}

fn raw_tar_gz_with_header(entry_type: tar::EntryType, path: &str, payload: &[u8]) -> Vec<u8> {
    let mut compressed = GzEncoder::new(Vec::new(), Compression::best());
    {
        let mut builder = Builder::new(&mut compressed);
        let mut header = Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_path(path).unwrap();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, payload).unwrap();
        let skill = b"---\nname: demo\ndescription: Demo\n---\n";
        let mut skill_header = Header::new_gnu();
        skill_header.set_path("SKILL.md").unwrap();
        skill_header.set_size(skill.len() as u64);
        skill_header.set_mode(0o644);
        skill_header.set_cksum();
        builder.append(&skill_header, skill.as_slice()).unwrap();
        builder.finish().unwrap();
    }
    compressed.finish().unwrap()
}

fn dir_entry_header(path: &str) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_path(path).unwrap();
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    header
}

fn file_entry_header(path: &str, len: usize) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_path(path).unwrap();
    header.set_size(len as u64);
    header.set_mode(0o644);
    header.set_cksum();
    header
}

#[test]
fn gzip_bomb_headers_are_rejected_with_too_large() {
    let bomb_len = (MAX_EXPANDED_BYTES + 8 * 1024 * 1024 + 4096) as usize;
    let payload = vec![b'a'; bomb_len];
    let cases = [
        (
            "oversized pax extended header",
            raw_tar_gz_with_header(tar::EntryType::XHeader, "pax_header", &payload),
        ),
        (
            "oversized gnu longname header",
            raw_tar_gz_with_header(tar::EntryType::GNULongName, "././@LongLink", &payload),
        ),
    ];
    for (name, bytes) in cases {
        assert!(bytes.len() <= CHUNK_BYTES, "{name} should compress small");
        let temporary = CacheRoot::new();
        let store = SkillBundleStore::new(temporary.path());
        let bundle_chunks = chunks(&bytes);
        assert_eq!(
            store.install(&bundle_chunks[0]),
            Err("BUNDLE_ARCHIVE_TOO_LARGE"),
            "{name}"
        );
        assert!(
            !store.root().join(&bundle_chunks[0].digest).exists(),
            "{name}"
        );
    }
}

#[test]
fn skill_md_directory_is_rejected_by_extract_archive_and_install() {
    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = Builder::new(&mut compressed);
        let dir = dir_entry_header("SKILL.md");
        builder.append(&dir, &[][..]).unwrap();
        builder.finish().unwrap();
    }
    let bytes = compressed.finish().unwrap();
    let temporary = CacheRoot::new();
    let archive_path = temporary.path().join("archive.tar.gz");
    fs::write(&archive_path, &bytes).unwrap();
    let state = skill_bundle_archive::BundleState {
        digest: format!("{:x}", Sha256::digest(&bytes)),
        archive_size: bytes.len() as u64,
        chunk_count: 1,
    };
    let tree = temporary.path().join("tree");
    assert_eq!(
        skill_bundle_archive::extract_archive(&archive_path, &tree, &state).err(),
        Some("BUNDLE_SKILL_MD_MISSING")
    );

    let store = SkillBundleStore::new(temporary.path());
    let bundle_chunks = chunks(&bytes);
    assert_eq!(
        store.install(&bundle_chunks[0]),
        Err("BUNDLE_SKILL_MD_MISSING")
    );
}

#[test]
fn rejects_dir_file_and_trailing_slash_collisions() {
    let skill = b"---\nname: demo\ndescription: Demo\n---\n";
    let build = |entries: Vec<(bool, &str, &[u8])>| {
        let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = Builder::new(&mut compressed);
            let h = file_entry_header("SKILL.md", skill.len());
            builder.append(&h, skill.as_slice()).unwrap();
            for (is_dir, path, body) in entries {
                if is_dir {
                    let h = dir_entry_header(path);
                    builder.append(&h, &[][..]).unwrap();
                } else {
                    let h = file_entry_header(path, body.len());
                    builder.append(&h, body).unwrap();
                }
            }
            builder.finish().unwrap();
        }
        compressed.finish().unwrap()
    };

    let cases = [
        (
            "dir slash then file",
            build(vec![(true, "foo/", &[]), (false, "foo", b"x")]),
            "BUNDLE_ARCHIVE_DUPLICATE_PATH",
        ),
        (
            "file then nested file",
            build(vec![(false, "foo", b"x"), (false, "foo/bar", b"y")]),
            "BUNDLE_ARCHIVE_DUPLICATE_PATH",
        ),
        (
            "nested file then ancestor file",
            build(vec![(false, "foo/bar", b"y"), (false, "foo", b"x")]),
            "BUNDLE_ARCHIVE_DUPLICATE_PATH",
        ),
        (
            "dir slash then dir",
            build(vec![(true, "foo/", &[]), (true, "foo", &[])]),
            "BUNDLE_ARCHIVE_DUPLICATE_PATH",
        ),
        (
            "reserved marker dir nested",
            build(vec![(false, ".verified/evil", b"x")]),
            "BUNDLE_ARCHIVE_UNSAFE_PATH",
        ),
    ];

    for (name, bytes, expected) in cases {
        let temporary = CacheRoot::new();
        let store = SkillBundleStore::new(temporary.path());
        let bundle_chunks = chunks(&bytes);
        assert_eq!(store.install(&bundle_chunks[0]), Err(expected), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn extracted_files_and_dirs_and_temp_archive_use_private_modes() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = CacheRoot::new();
    let chunks_path = temporary.path().join("chunks");
    let chunks_dir = private_directory(&chunks_path).unwrap();
    let bytes = valid_archive();
    write_private(&chunks_dir, "0", &bytes).unwrap();
    let archive_path = temporary.path().join("archive.tar.gz");
    skill_bundle_archive::write_archive(&chunks_dir, &[0], &archive_path).unwrap();
    assert_eq!(
        fs::metadata(&archive_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let tree = temporary.path().join("tree");
    let state = skill_bundle_archive::BundleState {
        digest: format!("{:x}", Sha256::digest(&bytes)),
        archive_size: bytes.len() as u64,
        chunk_count: 1,
    };
    skill_bundle_archive::extract_archive(&archive_path, &tree, &state).unwrap();
    assert_eq!(
        fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(tree.join("scripts"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(tree.join("SKILL.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(tree.join("scripts/validate.ts"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn write_archive_enforces_max_archive_bytes_and_cleans_temp() {
    let temporary = CacheRoot::new();
    let chunks_path = temporary.path().join("chunks");
    let chunks_dir = private_directory(&chunks_path).unwrap();
    let full_chunk = vec![0x42_u8; CHUNK_BYTES];
    write_private(&chunks_dir, "0", &full_chunk).unwrap();
    let indexes = vec![0_u64; (MAX_CHUNKS + 1) as usize];
    let archive_path = temporary.path().join("archive.tar.gz");
    assert_eq!(
        skill_bundle_archive::write_archive(&chunks_dir, &indexes, &archive_path),
        Err("BUNDLE_ARCHIVE_TOO_LARGE")
    );
    assert!(!archive_path.exists());
    assert!(!temporary.path().join(".archive.tar.gz.tmp").exists());
}

#[cfg(unix)]
#[test]
fn extract_archive_verifies_size_digest_and_nofollow() {
    let temporary = CacheRoot::new();
    let bytes = valid_archive();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let archive_path = temporary.path().join("archive.tar.gz");
    fs::write(&archive_path, &bytes).unwrap();

    let oversize_state = skill_bundle_archive::BundleState {
        digest: digest.clone(),
        archive_size: MAX_ARCHIVE_BYTES + 1,
        chunk_count: MAX_CHUNKS + 1,
    };
    assert_eq!(
        skill_bundle_archive::extract_archive(
            &archive_path,
            &temporary.path().join("t1"),
            &oversize_state
        )
        .err(),
        Some("BUNDLE_ARCHIVE_TOO_LARGE")
    );

    let wrong_size_state = skill_bundle_archive::BundleState {
        digest: digest.clone(),
        archive_size: bytes.len() as u64 + 1,
        chunk_count: 1,
    };
    assert_eq!(
        skill_bundle_archive::extract_archive(
            &archive_path,
            &temporary.path().join("t2"),
            &wrong_size_state
        )
        .err(),
        Some("BUNDLE_CACHE_CORRUPT")
    );

    let wrong_digest_state = skill_bundle_archive::BundleState {
        digest: test_digest(0xaa, 0xbb),
        archive_size: bytes.len() as u64,
        chunk_count: 1,
    };
    let bad_tree = temporary.path().join("t3");
    assert_eq!(
        skill_bundle_archive::extract_archive(&archive_path, &bad_tree, &wrong_digest_state).err(),
        Some("BUNDLE_DIGEST_MISMATCH")
    );
    assert!(!bad_tree.exists());

    let symlink_path = temporary.path().join("link.tar.gz");
    std::os::unix::fs::symlink(&archive_path, &symlink_path).unwrap();
    let valid_state = skill_bundle_archive::BundleState {
        digest,
        archive_size: bytes.len() as u64,
        chunk_count: 1,
    };
    assert_eq!(
        skill_bundle_archive::extract_archive(
            &symlink_path,
            &temporary.path().join("t4"),
            &valid_state
        )
        .err(),
        Some("BUNDLE_CACHE_CORRUPT")
    );
    assert_eq!(
        skill_bundle_archive::hash_file(&symlink_path),
        Err("BUNDLE_CACHE_CORRUPT")
    );

    let big_file = temporary.path().join("big.tar.gz");
    let f = fs::File::create(&big_file).unwrap();
    f.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
    drop(f);
    assert_eq!(
        skill_bundle_archive::extract_archive(
            &big_file,
            &temporary.path().join("t5"),
            &wrong_size_state
        )
        .err(),
        Some("BUNDLE_ARCHIVE_TOO_LARGE")
    );
}

#[cfg(unix)]
#[test]
fn verify_bundle_rejects_symlinks_and_fifos_without_blocking() {
    use std::os::unix::fs::PermissionsExt;

    let cases = [
        ("symlink verified", ".verified", "BUNDLE_CACHE_CORRUPT"),
        (
            "symlink archive",
            ".archive.tar.gz",
            "BUNDLE_DIGEST_MISMATCH",
        ),
        ("symlink member", "SKILL.md", "BUNDLE_CACHE_TAMPERED"),
    ];
    for (name, target_name, expected) in cases {
        let temporary = CacheRoot::new();
        let store = SkillBundleStore::new(temporary.path());
        let bundle_chunks = chunks(&valid_archive());
        store.install(&bundle_chunks[0]).unwrap();
        let final_dir = store.root().join(&bundle_chunks[0].digest);
        let decoy = temporary.path().join("decoy");
        fs::write(&decoy, b"decoy").unwrap();
        fs::set_permissions(&final_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let victim = final_dir.join(target_name);
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&victim).unwrap();
        std::os::unix::fs::symlink(&decoy, &victim).unwrap();
        fs::set_permissions(&final_dir, fs::Permissions::from_mode(0o555)).unwrap();

        assert_eq!(
            skill_bundle_archive::verify_bundle(&final_dir, &bundle_chunks[0].digest),
            Err(expected),
            "{name}"
        );
    }

    let temporary = CacheRoot::new();
    let store = SkillBundleStore::new(temporary.path());
    let bundle_chunks = chunks(&valid_archive());
    store.install(&bundle_chunks[0]).unwrap();
    let final_dir = store.root().join(&bundle_chunks[0].digest);
    fs::set_permissions(&final_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let verified = final_dir.join(".verified");
    fs::set_permissions(&verified, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&verified).unwrap();
    let c_path = std::ffi::CString::new(verified.to_str().unwrap()).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        c_path.as_c_str(),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o444),
        0,
    )
    .unwrap();
    fs::set_permissions(&final_dir, fs::Permissions::from_mode(0o555)).unwrap();

    assert_eq!(
        skill_bundle_archive::verify_bundle(&final_dir, &bundle_chunks[0].digest),
        Err("BUNDLE_CACHE_CORRUPT")
    );
}
