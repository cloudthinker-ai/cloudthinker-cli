use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use minisign_verify::{PublicKey, Signature};

pub(crate) const MAX_SIGNATURE_BYTES: u64 = 4 * 1024;
const RELEASE_KEYS: [&str; 2] = [
    include_str!("../../../release-signing.pub"),
    include_str!("../../../release-signing-next.pub"),
];

#[cfg(any(test, all(debug_assertions, feature = "test-release-signatures")))]
const TEST_KEYS: [&str; 2] = [
    "RWQ+Pj4+Pj4+Pvlcal3/Ax+sexpqVLZhDK64Ozn36KZr4W/1+qSlEe0t",
    "RWRAQEBAQEBAQGd6dNlk5KhP+lAlqLVTe1xKN61tFG6FR4Osc0aEogfE",
];

pub(crate) fn verify_release(bytes: &[u8], signature: &[u8], version: &str, file: &str) -> bool {
    verify(
        bytes,
        signature,
        &format!("cloudthinker-release v{version} {file}"),
    )
}

pub(crate) fn verify(bytes: &[u8], signature: &[u8], comment: &str) -> bool {
    let Some(signature) = std::str::from_utf8(signature)
        .ok()
        .and_then(|encoded| Signature::decode(encoded).ok())
    else {
        return false;
    };
    if signature.trusted_comment() != comment {
        return false;
    }
    if RELEASE_KEYS.iter().any(|key| {
        PublicKey::decode(key).is_ok_and(|key| key.verify(bytes, &signature, false).is_ok())
    }) {
        return true;
    }
    #[cfg(any(test, all(debug_assertions, feature = "test-release-signatures")))]
    if TEST_KEYS.iter().any(|key| {
        PublicKey::from_base64(key).is_ok_and(|key| key.verify(bytes, &signature, false).is_ok())
    }) {
        return true;
    }
    false
}

pub(crate) fn verify_file(file: &Path, version: &str, name: &str, limit: u64) -> bool {
    let signature = file.with_file_name(format!("{name}.minisig"));
    let (Some(bytes), Some(signature)) = (
        read_file(file, limit),
        read_file(&signature, MAX_SIGNATURE_BYTES),
    ) else {
        return false;
    };
    verify_release(&bytes, &signature, version, name)
}

fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}
