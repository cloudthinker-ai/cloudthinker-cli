use std::collections::BTreeSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_util::task::AbortOnDropHandle;
use url::Url;

use super::Failure;
use crate::worker::egress_proxy::{self, ProxyConfig};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    #[serde(default)]
    git_hosts: BTreeSet<String>,
    #[serde(default)]
    registry_hosts: BTreeSet<String>,
    #[serde(default)]
    download_hosts: BTreeSet<String>,
    ssh: Option<Ssh>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ssh {
    private_key: Option<PathBuf>,
    known_hosts: PathBuf,
}

impl Policy {
    pub(super) fn is_valid(&self) -> bool {
        self.hosts().all(|host| {
            egress_proxy::normalize_host(host).is_ok_and(|normalized| &normalized == host)
        }) && self.ssh.as_ref().is_none_or(|ssh| {
            ssh.known_hosts.is_absolute()
                && ssh.private_key.as_ref().is_none_or(|key| key.is_absolute())
        })
    }

    fn hosts(&self) -> impl Iterator<Item = &String> {
        self.git_hosts
            .iter()
            .chain(&self.registry_hosts)
            .chain(&self.download_hosts)
    }

    pub(super) fn check(
        &self,
        source: &str,
        version: Option<&str>,
        registry: &str,
    ) -> Result<(), Failure> {
        let allowed = if let Some(git) = source.strip_prefix("git::") {
            version.is_none() && self.pinned_git(git)
        } else {
            version.is_some_and(exact_version) && self.pinned_registry(source, registry)
        };
        if allowed {
            Ok(())
        } else {
            Err(Failure::UnpinnedSource)
        }
    }

    fn pinned_git(&self, git: &str) -> bool {
        if git
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte == b'\\')
        {
            return false;
        }
        let Ok(url) = Url::parse(git) else {
            return false;
        };
        if !url
            .host_str()
            .is_some_and(|host| self.git_hosts.contains(host))
            || url.password().is_some()
            || url.fragment().is_some()
            || !url
                .path()
                .split_once("//")
                .map_or(url.path(), |(repo, _)| repo)
                .ends_with(".git")
        {
            return false;
        }
        let allowed_transport = match url.scheme() {
            "https" => url.username().is_empty() && url.port().is_none_or(|p| p == 443),
            "ssh" => {
                url.username() == "git" && url.port().is_none_or(|p| p == 22) && self.ssh.is_some()
            }
            _ => false,
        };
        allowed_transport
            && url.query().is_some_and(|query| {
                query.strip_prefix("ref=").is_some_and(|sha| {
                    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            })
    }

    fn pinned_registry(&self, source: &str, registry: &str) -> bool {
        let (address, subdirectory) = source.split_once("//").unwrap_or((source, ""));
        let segments: Vec<_> = address.split('/').collect();
        let (host, parts) = match segments.as_slice() {
            [namespace, name, provider] => (registry, [*namespace, *name, *provider]),
            [host, namespace, name, provider] => (*host, [*namespace, *name, *provider]),
            _ => return false,
        };
        self.registry_hosts.contains(host)
            && parts.into_iter().all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            })
            && (subdirectory.is_empty()
                || subdirectory.split('/').all(|part| {
                    !part.is_empty()
                        && part != "."
                        && part != ".."
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                }))
    }

    pub(super) async fn start(&self, directory: &Path) -> Result<Fetch, Failure> {
        let list = directory.join("module-hosts");
        let mut names: Vec<_> = self.hosts().map(String::as_str).collect();
        names.sort_unstable();
        names.dedup();
        fs::write(&list, names.join("\n")).map_err(|_| Failure::Setup)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Failure::Setup)?;
        let address = listener.local_addr().map_err(|_| Failure::Setup)?;
        let mut ports = BTreeSet::from([443]);
        let ssh_command = match &self.ssh {
            Some(ssh) => {
                ports.insert(22);
                Some(ssh.command(directory, address)?)
            }
            None => None,
        };
        let task = AbortOnDropHandle::new(tokio::spawn(egress_proxy::serve(
            listener,
            ProxyConfig {
                allowlist_file: list,
                allowed_ports: ports,
                resolver: egress_proxy::system_resolver(),
                address_allowed: Arc::new(approved_address),
            },
        )));
        Ok(Fetch {
            proxy: format!("http://{address}"),
            ssh_command,
            _task: task,
        })
    }
}

fn exact_version(value: &str) -> bool {
    let version = value.trim();
    let version = version.strip_prefix('=').map_or(version, str::trim);
    let mut parts = version.split('.');
    (0..3).all(|_| {
        parts.next().is_some_and(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part == "0" || !part.starts_with('0'))
        })
    }) && parts.next().is_none()
}

fn approved_address(addr: IpAddr) -> bool {
    egress_proxy::is_public_ip(addr)
        || match addr {
            IpAddr::V4(value) => value.is_private(),
            IpAddr::V6(value) => value.is_unique_local(),
        }
}

impl Ssh {
    fn command(&self, directory: &Path, proxy: std::net::SocketAddr) -> Result<String, Failure> {
        let key = match &self.private_key {
            Some(path) => path.clone(),
            None => {
                let value =
                    std::env::var_os("CLOUDTHINKER_DRIFT_GIT_DEPLOY_KEY").ok_or(Failure::Setup)?;
                let value = value.to_str().ok_or(Failure::Setup)?;
                let path = directory.join("deploy-key");
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                    .map_err(|_| Failure::Setup)?;
                file.write_all(value.as_bytes())
                    .map_err(|_| Failure::Setup)?;
                if !value.ends_with('\n') {
                    file.write_all(b"\n").map_err(|_| Failure::Setup)?;
                }
                path
            }
        };
        let metadata = key.metadata().map_err(|_| Failure::Setup)?;
        if !metadata.is_file()
            || metadata.permissions().mode() & 0o077 != 0
            || !self.known_hosts.is_file()
        {
            return Err(Failure::Setup);
        }
        let key = shell_path(&key)?;
        let known = shell_path(&self.known_hosts)?;
        Ok(format!(
            "ssh -F /dev/null -i {key} -o UserKnownHostsFile={known} -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes -o BatchMode=yes -o 'ProxyCommand=nc -X connect -x {proxy} %h %p'"
        ))
    }
}

fn shell_path(path: &Path) -> Result<String, Failure> {
    let value = path.to_str().ok_or(Failure::Setup)?;
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

pub(super) struct Fetch {
    proxy: String,
    ssh_command: Option<String>,
    _task: AbortOnDropHandle<std::io::Result<()>>,
}

impl Fetch {
    pub(super) fn configure(&self, command: &mut Command) {
        command
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_1", "http.proxy")
            .env("GIT_CONFIG_VALUE_1", &self.proxy)
            .env("HTTPS_PROXY", &self.proxy)
            .env("HTTP_PROXY", &self.proxy)
            .env_remove("NO_PROXY");
        if let Some(ssh) = &self.ssh_command {
            command.env("GIT_SSH_COMMAND", ssh);
        } else {
            command.env("GIT_ALLOW_PROTOCOL", "https");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_runner_accepts_only_exact_module_pins_on_approved_hosts()
    -> Result<(), serde_json::Error> {
        let policy: Policy = serde_json::from_str(
            r#"{
                "git_hosts":["git.example.com"],
                "registry_hosts":["registry.terraform.io","modules.example.com"],
                "ssh":{"private_key":"/run/keys/git","known_hosts":"/etc/ssh/known_hosts"}
            }"#,
        )?;
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for (source, version) in [
            (
                format!("git::https://git.example.com/owner/mod.git?ref={sha}"),
                None,
            ),
            (
                format!("git::ssh://git@git.example.com/owner/mod.git//directory?ref={sha}"),
                None,
            ),
            ("hashicorp/consul/aws".to_owned(), Some("1.2.3")),
            (
                "modules.example.com/owner/name/aws".to_owned(),
                Some("= 1.2.3"),
            ),
        ] {
            assert!(
                policy
                    .check(&source, version, "registry.terraform.io")
                    .is_ok(),
                "{source}"
            );
        }
        for (source, version) in [
            (
                "git::https://git.example.com/owner/mod.git?ref=main".to_owned(),
                None,
            ),
            (
                "git::ssh://git@git.example.com/owner/mod.git?ref=v1.2.3".to_owned(),
                None,
            ),
            (
                format!("git::https://other.example.com/owner/mod.git?ref={sha}"),
                None,
            ),
            (
                format!("git::https://git.example.com/owner/mod.git?ref={sha}&depth=1"),
                None,
            ),
            (
                format!("git::https://git.example.com/owner/mod.git?ref={sha}"),
                Some("1.2.3"),
            ),
            ("hashicorp/consul/aws".to_owned(), Some("~> 1.2.3")),
            ("hashicorp/consul/aws".to_owned(), Some(">= 1.2.3")),
            ("hashicorp/consul/aws".to_owned(), None),
            (
                "unknown.example.com/owner/name/aws".to_owned(),
                Some("1.2.3"),
            ),
        ] {
            assert_eq!(
                policy.check(&source, version, "registry.terraform.io"),
                Err(Failure::UnpinnedSource),
                "{source}"
            );
        }
        Ok(())
    }
}
