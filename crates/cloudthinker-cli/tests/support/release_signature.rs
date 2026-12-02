use base64::{Engine as _, engine::general_purpose::STANDARD};
use blake2::{Blake2b512, Digest};
use ring::signature::Ed25519KeyPair;

pub fn sign(bytes: &[u8], comment: &str) -> String {
    sign_with_seed(bytes, comment, 62)
}

pub fn sign_with_other_key(bytes: &[u8], comment: &str) -> String {
    sign_with_seed(bytes, comment, 63)
}

pub fn sign_with_next_key(bytes: &[u8], comment: &str) -> String {
    sign_with_seed(bytes, comment, 64)
}

fn sign_with_seed(bytes: &[u8], comment: &str, seed: u8) -> String {
    let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let signature = key.sign(&Blake2b512::digest(bytes));
    let mut file_signature = b"ED".to_vec();
    file_signature.extend_from_slice(&[seed; 8]);
    file_signature.extend_from_slice(signature.as_ref());
    let mut trusted = signature.as_ref().to_vec();
    trusted.extend_from_slice(comment.as_bytes());
    let global_signature = key.sign(&trusted);
    format!(
        "untrusted comment: test signature\n{}\ntrusted comment: {comment}\n{}\n",
        STANDARD.encode(file_signature),
        STANDARD.encode(global_signature.as_ref()),
    )
}
