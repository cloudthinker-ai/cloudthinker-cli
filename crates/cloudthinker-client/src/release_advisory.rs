use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use axoupdater::Version;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::agent_release::read_download;
use crate::cli_release::release_download_url;
use crate::error::CtError;
use crate::release_signature::{MAX_SIGNATURE_BYTES, verify};
use crate::update_cache::{cloudthinker_home, write_json_file};

const BODY_FILE: &str = "revoked.json";
const SIGNATURE_FILE: &str = "revoked.json.minisig";
const COMMENT: &str = "cloudthinker-advisories revoked.json";
const CACHE_FILE: &str = "release-advisories.json";
const MAX_BODY_BYTES: u64 = 128 * 1024;
const MAX_CACHE_BYTES: u64 = 2 * (MAX_BODY_BYTES + MAX_SIGNATURE_BYTES);

#[derive(Default, Deserialize)]
pub struct Advisories {
    issued_at: u64,
    versions: BTreeMap<String, Withdrawal>,
}

#[derive(Deserialize)]
pub struct Withdrawal {
    safe_version: String,
    reason: String,
}

impl Withdrawal {
    pub fn safe_version(&self) -> &str {
        &self.safe_version
    }

    pub fn message(&self, version: &str) -> String {
        format!(
            "CloudThinker {version} was withdrawn. {} Run cloudthinker update to install {}.",
            self.reason, self.safe_version
        )
    }
}

#[derive(Deserialize, Serialize)]
struct SignedList {
    body: String,
    signature: String,
}

impl SignedList {
    fn verified(&self) -> Option<Advisories> {
        if !verify(self.body.as_bytes(), self.signature.as_bytes(), COMMENT) {
            return None;
        }
        let list: Advisories = serde_json::from_str(&self.body).ok()?;
        if list.issued_at == 0 {
            return None;
        }
        if list.versions.iter().any(|(version, entry)| {
            !canonical_version(version)
                || !Version::parse(&entry.safe_version)
                    .is_ok_and(|safe| safe.pre.is_empty() && safe.to_string() == entry.safe_version)
                || list.versions.contains_key(&entry.safe_version)
                || entry.reason.trim().is_empty()
                || entry.reason.chars().count() > 160
                || entry.reason.chars().any(char::is_control)
        }) {
            return None;
        }
        Some(list)
    }
}

fn canonical_version(version: &str) -> bool {
    Version::parse(version).is_ok_and(|parsed| parsed.to_string() == version)
}

impl Advisories {
    pub fn withdrawal(&self, version: &str) -> Option<&Withdrawal> {
        self.versions.get(version)
    }

    pub fn cached() -> Self {
        cloudthinker_home()
            .ok()
            .and_then(|home| Self::load(&home.join(CACHE_FILE)))
            .unwrap_or_default()
    }

    pub async fn inspect() -> Self {
        let fetched = Self::fetch().await;
        let cached = Self::cached();
        match fetched {
            Some((_, list)) if list.issued_at > cached.issued_at => list,
            _ => cached,
        }
    }

    pub async fn refresh() -> Self {
        let Ok(home) = cloudthinker_home() else {
            return Self::default();
        };
        let path = home.join(CACHE_FILE);
        let Some((signed, list)) = Self::fetch().await else {
            crate::cli_log::info("Release advisory could not be downloaded or verified.");
            return Self::load(&path).unwrap_or_default();
        };
        if let Some(persisted) = Self::accept(&home, &path, &signed, list) {
            return persisted;
        }
        Self::load(&path).unwrap_or_default()
    }

    fn load(path: &Path) -> Option<Self> {
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(MAX_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return None;
        }
        serde_json::from_slice::<SignedList>(&bytes)
            .ok()?
            .verified()
    }

    fn accept(home: &Path, path: &Path, signed: &SignedList, list: Self) -> Option<Self> {
        std::fs::create_dir_all(home).ok()?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.join("release-advisories.lock"))
            .ok()?;
        fs2::FileExt::try_lock_exclusive(&lock).ok()?;
        if let Some(cached) = Self::load(path)
            && cached.issued_at >= list.issued_at
        {
            return Some(cached);
        }
        write_json_file(path, signed).ok()?;
        Some(list)
    }

    async fn fetch() -> Option<(SignedList, Self)> {
        let http = crate::tls::http_client_builder()
            .timeout(Duration::from_millis(850))
            .build()
            .ok()?;
        let (body, signature) = tokio::join!(
            fetch_file(&http, BODY_FILE, MAX_BODY_BYTES),
            fetch_file(&http, SIGNATURE_FILE, MAX_SIGNATURE_BYTES)
        );
        let signed = SignedList {
            body: body?,
            signature: signature?,
        };
        let list = signed.verified()?;
        Some((signed, list))
    }
}

async fn fetch_file(http: &Client, file: &str, max_bytes: u64) -> Option<String> {
    let url = release_download_url("advisories", file)?;
    let response = http
        .get(url.clone())
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let bytes = read_download(response, url.as_str(), max_bytes, CtError::Transport)
        .await
        .ok()?;
    String::from_utf8(bytes).ok()
}
