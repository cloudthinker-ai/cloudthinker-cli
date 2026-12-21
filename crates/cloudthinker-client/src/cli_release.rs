use std::env;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use axoupdater::{AxoUpdater, AxoupdateError, ReleaseSourceType, UpdateRequest, Version};
use reqwest::header::{ACCEPT, LOCATION};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Deserializer};
use url::Url;

use crate::agent_release::{CHECKSUM_INVENTORY, MAX_CHECKSUM_BYTES, http_client, read_download};
use crate::error::CtError;
use crate::release_advisory::Advisories;
use crate::release_signature::{MAX_SIGNATURE_BYTES, verify_file, verify_release};

const APP_NAME: &str = "cloudthinker-cli";
const REPO_PATH: &str = "/cloudthinker-ai/cloudthinker-cli";
const GITHUB: &str = "https://github.com";
pub const GHE_BASE_ENV: &str = "CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL";
pub const GITHUB_BASE_ENV: &str = "CLOUDTHINKER_CLI_INSTALLER_GITHUB_BASE_URL";
const INSTALLER_EXT: &str = if cfg!(windows) { "ps1" } else { "sh" };
const INSTALLER_FILE: &str = if cfg!(windows) {
    "cloudthinker-cli-installer.ps1"
} else {
    "cloudthinker-cli-installer.sh"
};
const METADATA_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RECEIPT_BYTES: u64 = 64 * 1024;
const MAX_RELEASE_FEED_BYTES: u64 = 4 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 1024 * 1024;

pub fn verify_release_asset(path: &Path, version: &str) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let limit = match name {
        "cloudthinker-cli-installer.sh" | "cloudthinker-cli-installer.ps1" => MAX_INSTALLER_BYTES,
        CHECKSUM_INVENTORY => MAX_CHECKSUM_BYTES,
        _ => return false,
    };
    verify_file(path, version, name, limit)
}

#[derive(Clone, Copy)]
pub enum UpdateTarget<'a> {
    Stable,
    Dev,
    Version(&'a str),
    SignedVersion(&'a str),
}

impl UpdateTarget<'_> {
    fn api_request(self) -> UpdateRequest {
        match self {
            Self::Stable => UpdateRequest::Latest,
            Self::Dev => UpdateRequest::LatestMaybePrerelease,
            Self::Version(version) | Self::SignedVersion(version) => {
                UpdateRequest::SpecificVersion(version.to_owned())
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CliUpdateError {
    #[error("{0}")]
    NoReceipt(String),
    #[error("the running binary does not match the install receipt")]
    ReceiptMismatch,
    #[error("GitHub is limiting update checks from your network")]
    RateLimited,
    #[error("cloudthinker {0} was never released")]
    NoSuchRelease(String),
    #[error("Could not verify this CloudThinker installer. Try again or pick a signed release.")]
    UnverifiedInstaller,
    #[error("CloudThinker {0} was withdrawn. Pick a signed release.")]
    Withdrawn(String),
    #[error("{0}")]
    Failed(String),
}

pub struct InstalledCli {
    pub old_version: Option<String>,
    pub new_version: String,
}

pub struct CliUpdater {
    api: AxoUpdater,
    public: PublicReleases,
}

impl CliUpdater {
    pub fn load() -> Result<Self, CliUpdateError> {
        if crate::tls::roots_loaded() == 0 {
            return Err(failed(
                "this machine has no trusted CA certificates; install ca-certificates or set SSL_CERT_FILE",
            ));
        }
        let mut api = AxoUpdater::new_for(APP_NAME);
        api.set_client(http_client().map_err(failed)?);
        api.load_receipt()
            .map_err(|error| CliUpdateError::NoReceipt(error.to_string()))?;
        if !matches!(api.check_receipt_is_for_this_executable(), Ok(true)) {
            return Err(CliUpdateError::ReceiptMismatch);
        }
        if env::var_os(GHE_BASE_ENV).is_none()
            && env::var_os(GITHUB_BASE_ENV).is_none()
            && api
                .source
                .as_ref()
                .is_some_and(|source| source.release_type == ReleaseSourceType::GitHub)
            && let Ok(token) = env::var("GITHUB_TOKEN")
            && !token.trim().is_empty()
        {
            api.set_github_token(&token);
        }
        let public = PublicReleases::for_receipt(&api).ok_or_else(|| {
            CliUpdateError::NoReceipt("install CloudThinker from its release page".into())
        })?;
        Ok(Self { api, public })
    }

    pub async fn latest(
        mut self,
        target: UpdateTarget<'_>,
    ) -> Result<Option<String>, CliUpdateError> {
        self.resolve(target)
            .await
            .map(|release| release.map(|release| release.version.to_string()))
    }

    pub async fn install(
        mut self,
        target: UpdateTarget<'_>,
        force: bool,
        advisories: &Advisories,
        warn_unsigned: impl FnOnce(),
    ) -> Result<Option<InstalledCli>, CliUpdateError> {
        let receipt = ReceiptOptions::load().ok_or_else(|| {
            CliUpdateError::NoReceipt(
                "reinstall CloudThinker to repair its install information".into(),
            )
        })?;
        let Some(release) = self.resolve(target).await? else {
            return Ok(None);
        };
        let version = release.version.to_string();
        if advisories.withdrawal(&version).is_some() {
            return Err(CliUpdateError::Withdrawn(version));
        }
        let needs_update = match target {
            UpdateTarget::Version(_) | UpdateTarget::SignedVersion(_) => {
                receipt.version != release.version
            }
            UpdateTarget::Stable | UpdateTarget::Dev => receipt.version < release.version,
        };
        if !force && !needs_update {
            return Ok(None);
        }

        let script = self
            .public
            .download(&release.installer, MAX_INSTALLER_BYTES)
            .await?;
        let signature_url = self
            .public
            .asset(&format!("v{version}"), &format!("{INSTALLER_FILE}.minisig"))?;
        match self
            .public
            .download(&signature_url, MAX_SIGNATURE_BYTES)
            .await
        {
            Ok(signature) if verify_release(&script, &signature, &version, INSTALLER_FILE) => {}
            Err(PublicError::Missing)
                if matches!(target, UpdateTarget::Version(_))
                    && (
                        release.version.major,
                        release.version.minor,
                        release.version.patch,
                    ) < (0, 13, 9)
                    && release.version.pre.is_empty() =>
            {
                warn_unsigned();
            }
            _ => return Err(CliUpdateError::UnverifiedInstaller),
        }
        if script.is_empty() || (cfg!(unix) && !script.starts_with(b"#!")) {
            return Err(CliUpdateError::UnverifiedInstaller);
        }

        let dir = self.api.install_prefix_root().map_err(failed)?;
        run_installer(script, dir.into_std_path_buf(), receipt.modify_path).await?;
        Ok(Some(InstalledCli {
            old_version: Some(receipt.version.to_string()),
            new_version: version,
        }))
    }

    async fn resolve(
        &mut self,
        target: UpdateTarget<'_>,
    ) -> Result<Option<PublicRelease>, CliUpdateError> {
        let web_error = match self.public.resolve(target).await {
            Ok(release) => return Ok(Some(release)),
            Err(error) => error,
        };
        self.api.configure_version_specifier(target.api_request());
        let version = self
            .api
            .query_new_version()
            .await
            .map_err(|error| api_error(error, Some(&web_error)))?;
        version
            .map(|version| self.public.for_tag(&format!("v{version}")))
            .transpose()
            .map_err(Into::into)
    }
}

fn api_error(error: AxoupdateError, web_error: Option<&PublicError>) -> CliUpdateError {
    match error {
        AxoupdateError::Reqwest(ref error) if error.status().is_some_and(rate_limited) => {
            CliUpdateError::RateLimited
        }
        AxoupdateError::Reqwest(_) | AxoupdateError::VersionNotFound { .. }
            if matches!(web_error, Some(PublicError::RateLimited)) =>
        {
            CliUpdateError::RateLimited
        }
        AxoupdateError::Reqwest(ref error) => {
            CliUpdateError::Failed(crate::net_error::NetFailure::classify(error).to_string())
        }
        AxoupdateError::VersionNotFound { version, .. } => CliUpdateError::NoSuchRelease(version),
        error => failed(error),
    }
}

fn failed(error: impl std::fmt::Display) -> CliUpdateError {
    CliUpdateError::Failed(error.to_string())
}

fn rate_limited(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    )
}

#[derive(Debug, thiserror::Error)]
enum PublicError {
    #[error("release file was not found")]
    Missing,
    #[error("public release was unavailable")]
    Unavailable,
    #[error("public release lookup was rate limited")]
    RateLimited,
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Transport(#[from] CtError),
}

impl From<PublicError> for CliUpdateError {
    fn from(error: PublicError) -> Self {
        match error {
            PublicError::RateLimited => Self::RateLimited,
            _ => failed(error),
        }
    }
}

fn release_base_url() -> Option<Url> {
    let base = env::var(GHE_BASE_ENV)
        .or_else(|_| env::var(GITHUB_BASE_ENV))
        .unwrap_or_else(|_| GITHUB.to_owned());
    Url::parse(&base).ok()
}

pub(crate) fn release_download_url(tag: &str, file: &str) -> Option<Url> {
    PublicReleases {
        base: release_base_url()?,
    }
    .asset(tag, file)
    .ok()
}

struct PublicRelease {
    version: Version,
    installer: Url,
}

struct PublicReleases {
    base: Url,
}

impl PublicReleases {
    fn for_receipt(api: &AxoUpdater) -> Option<Self> {
        let source = api.source.as_ref()?;
        if source.release_type != ReleaseSourceType::GitHub
            || source.owner != "cloudthinker-ai"
            || source.name != APP_NAME
            || source.app_name != APP_NAME
            || (env::var_os(GITHUB_BASE_ENV).is_some() && env::var_os(GHE_BASE_ENV).is_some())
        {
            return None;
        }
        Some(Self {
            base: release_base_url()?,
        })
    }

    async fn resolve(&self, target: UpdateTarget<'_>) -> Result<PublicRelease, PublicError> {
        let filename = INSTALLER_FILE;
        let release_path = format!("{REPO_PATH}/releases");
        let http = crate::tls::http_client_builder()
            .timeout(METADATA_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let tag = match target {
            UpdateTarget::Stable => {
                let latest = self.url(&format!("{release_path}/latest/download/{filename}"))?;
                let response = http.head(latest.clone()).send().await?;
                if !status(&response)?.is_redirection() {
                    return Err(PublicError::Unavailable);
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|header| header.to_str().ok());
                let location = latest
                    .join(location.ok_or(PublicError::Unavailable)?)
                    .map_err(|_| PublicError::Unavailable)?;
                let prefix = format!("{release_path}/download/");
                let suffix = format!("/{filename}");
                if location.origin() != latest.origin() {
                    return Err(PublicError::Unavailable);
                }
                let tag = location
                    .path()
                    .strip_prefix(&prefix)
                    .and_then(|path| path.strip_suffix(&suffix))
                    .ok_or(PublicError::Unavailable)?;
                let release = self.for_tag(tag)?;
                if !release.version.pre.is_empty() {
                    return Err(PublicError::Unavailable);
                }
                return Ok(release);
            }
            UpdateTarget::Dev => self.dev_tag(&http, &release_path).await?,
            UpdateTarget::Version(version) | UpdateTarget::SignedVersion(version) => {
                format!("v{version}")
            }
        };

        let release = self.for_tag(&tag)?;
        status(&http.head(release.installer.clone()).send().await?)?;
        Ok(release)
    }

    async fn dev_tag(&self, http: &Client, release_path: &str) -> Result<String, PublicError> {
        let feed = self.url(&format!("{release_path}.atom"))?;
        let response = http.get(feed.clone()).send().await?;
        if !status(&response)?.is_success() {
            return Err(PublicError::Unavailable);
        }
        let body = read_download(
            response,
            feed.as_str(),
            MAX_RELEASE_FEED_BYTES,
            CtError::Transport,
        )
        .await?;
        let feed: ReleaseFeed =
            quick_xml::de::from_reader(body.as_slice()).map_err(|_| PublicError::Unavailable)?;
        feed.entries
            .into_iter()
            .filter_map(|entry| {
                let tag = entry
                    .id
                    .strip_prefix("tag:github.com,2008:Repository/")?
                    .split_once('/')?
                    .1;
                Some((parse_tag(tag)?, tag.to_owned()))
            })
            .max_by(|left, right| left.0.cmp(&right.0))
            .map(|(_, tag)| tag)
            .ok_or(PublicError::Unavailable)
    }

    fn for_tag(&self, tag: &str) -> Result<PublicRelease, PublicError> {
        let version = parse_tag(tag).ok_or(PublicError::Unavailable)?;
        let installer = self.asset(tag, INSTALLER_FILE)?;
        Ok(PublicRelease { version, installer })
    }

    fn url(&self, path: &str) -> Result<Url, PublicError> {
        self.base.join(path).map_err(|_| PublicError::Unavailable)
    }

    fn asset(&self, tag: &str, file: &str) -> Result<Url, PublicError> {
        self.url(&format!("{REPO_PATH}/releases/download/{tag}/{file}"))
    }

    async fn download(&self, url: &Url, max_bytes: u64) -> Result<Vec<u8>, PublicError> {
        let response = crate::tls::http_client_builder()
            .https_only(url.scheme() == "https")
            .timeout(Duration::from_secs(60))
            .build()?
            .get(url.clone())
            .header(ACCEPT, "application/octet-stream")
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(PublicError::Missing);
        }
        if !status(&response)?.is_success() {
            return Err(PublicError::Unavailable);
        }
        Ok(read_download(response, url.as_str(), max_bytes, CtError::Transport).await?)
    }
}

fn status(response: &reqwest::Response) -> Result<StatusCode, PublicError> {
    let status = response.status();
    if rate_limited(status) {
        return Err(PublicError::RateLimited);
    }
    if status.is_success() || status.is_redirection() {
        Ok(status)
    } else {
        Err(PublicError::Unavailable)
    }
}

#[derive(Deserialize)]
struct ReleaseFeed {
    #[serde(rename = "entry", default)]
    entries: Vec<ReleaseEntry>,
}

#[derive(Deserialize)]
struct ReleaseEntry {
    id: String,
}

fn parse_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v')?).ok()
}

#[derive(Deserialize)]
struct ReceiptOptions {
    #[serde(deserialize_with = "receipt_version")]
    version: Version,
    #[serde(default = "modify_path_by_default")]
    modify_path: bool,
}

fn modify_path_by_default() -> bool {
    true
}

fn receipt_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Version, D::Error> {
    let version = String::deserialize(deserializer)?;
    Version::parse(&version).map_err(serde::de::Error::custom)
}

impl ReceiptOptions {
    fn load() -> Option<Self> {
        let filename = format!("{APP_NAME}-receipt.json");
        let path = if env::var("AXOUPDATER_CONFIG_WORKING_DIR").is_ok() {
            env::current_dir().ok()?.join(&filename)
        } else if let Ok(dir) = env::var("AXOUPDATER_CONFIG_PATH") {
            PathBuf::from(dir).join(&filename)
        } else {
            let xdg_path = env::var("XDG_CONFIG_HOME")
                .ok()
                .map(|dir| PathBuf::from(dir).join(APP_NAME).join(&filename));
            match xdg_path.filter(|path| path.exists()) {
                Some(path) => path,
                None => {
                    let dir = if cfg!(windows) {
                        PathBuf::from(env::var("LOCALAPPDATA").ok()?)
                    } else {
                        homedir::my_home().ok().flatten()?.join(".config")
                    };
                    dir.join(APP_NAME).join(&filename)
                }
            }
        };
        let mut body = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_RECEIPT_BYTES + 1)
            .read_to_end(&mut body)
            .ok()?;
        if body.len() as u64 > MAX_RECEIPT_BYTES {
            return None;
        }
        serde_json::from_slice(&body).ok()
    }
}

async fn run_installer(
    script: Vec<u8>,
    dir: PathBuf,
    modify_path: bool,
) -> Result<(), CliUpdateError> {
    tokio::task::spawn_blocking(move || {
        let temp = tempfile::tempdir().map_err(failed)?;
        let path = temp.path().join(format!("installer.{INSTALLER_EXT}"));
        std::fs::write(&path, &script).map_err(failed)?;
        let mut command = installer_command(&path);
        command
            .env("CARGO_DIST_FORCE_INSTALL_DIR", &dir)
            .env("CLOUDTHINKER_CLI_INSTALL_DIR", &dir)
            .env_remove("GITHUB_TOKEN");
        if !modify_path {
            command.env("CLOUDTHINKER_CLI_NO_MODIFY_PATH", "1");
        }
        let output = installer_output(&mut command).map_err(failed)?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let details = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        Err(failed(format!(
            "the installer exited with {}. {details}",
            output.status
        )))
    })
    .await
    .map_err(failed)?
}

#[cfg(not(windows))]
fn installer_command(path: &Path) -> Command {
    let mut command = Command::new("sh");
    command.arg(path);
    command
}

#[cfg(windows)]
fn installer_command(path: &Path) -> Command {
    let mut command = Command::new("powershell");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "ByPass",
            "-File",
        ])
        .arg(path)
        .env_remove("PSModulePath");
    command
}

#[cfg(not(windows))]
fn installer_output(command: &mut Command) -> std::io::Result<Output> {
    command.output()
}

#[cfg(windows)]
fn installer_output(command: &mut Command) -> std::io::Result<Output> {
    let exe = env::current_exe()?;
    remove_stale_backups(&exe);
    let _absorb_ctrl_c = tokio::signal::windows::ctrl_c();
    let mut backup_name = exe.as_os_str().to_os_string();
    backup_name.push(format!(".{}{BACKUP_SUFFIX}", std::process::id()));
    let backup = PathBuf::from(backup_name);
    std::fs::rename(&exe, &backup)?;
    let result = command.output();
    if matches!(&result, Ok(output) if output.status.success()) {
        self_replace::self_delete_at(&backup)?;
    } else {
        if exe.exists() {
            std::fs::remove_file(&exe)?;
        }
        std::fs::rename(&backup, &exe)?;
    }
    result
}

const BACKUP_SUFFIX: &str = ".previous.exe";

#[cfg_attr(
    all(not(windows), not(test)),
    expect(
        dead_code,
        reason = "only the Windows swap leaves backups; tests cover it everywhere"
    )
)]
fn remove_stale_backups(exe: &Path) {
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        let is_backup = file.to_str().is_some_and(|file| {
            file.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix(BACKUP_SUFFIX))
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        });
        if is_backup {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod swap_tests {
    use super::*;

    #[test]
    fn a_stale_backup_is_removed_and_everything_else_stays() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cloudthinker.exe");
        for name in [
            "cloudthinker.exe",
            "cloudthinker.exe.4242.previous.exe",
            "cloudthinker.exe.previous.exe",
            "other.exe.7.previous.exe",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }

        remove_stale_backups(&exe);

        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "cloudthinker.exe",
                "cloudthinker.exe.previous.exe",
                "other.exe.7.previous.exe"
            ]
        );
    }
}
