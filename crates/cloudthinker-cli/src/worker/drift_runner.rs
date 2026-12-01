use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use cloudthinker_client::{CtError, CtResult, worker_types as api};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod config_check;
mod modules;

use crate::infra_plan::{self, MAX_PLAN_BYTES, StackPlan};
const PROGRAM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    StackNotPinned,
    Checkout,
    Branch,
    BackendMismatch,
    Setup,
    Checksum,
    Version,
    UnpinnedSource,
    UnsupportedConfig,
    Init,
    Plan,
    Show,
    Cancelled,
}

impl Failure {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::StackNotPinned => "INFRA_STACK_NOT_PINNED",
            Self::Checkout => "INFRA_REPOSITORY_UNAVAILABLE",
            Self::Branch => "INFRA_DEFAULT_BRANCH_CHANGED",
            Self::BackendMismatch => "INFRA_BACKEND_MISMATCH",
            Self::Setup => "INFRA_RUNNER_SETUP",
            Self::Checksum => "INFRA_TOOL_CHECKSUM",
            Self::Version => "INFRA_TOOL_VERSION",
            Self::UnpinnedSource => "INFRA_SOURCE_NOT_PINNED",
            Self::UnsupportedConfig => "INFRA_CONFIG_UNSUPPORTED",
            Self::Init => "INFRA_INIT_FAILED",
            Self::Plan => "INFRA_PLAN_FAILED",
            Self::Show => "INFRA_PLAN_UNREADABLE",
            Self::Cancelled => "CANCELLED",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    stacks: BTreeMap<Uuid, Stack>,
    git_config: Option<PathBuf>,
    #[serde(default)]
    modules: modules::Policy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stack {
    repo_url: String,
    branch: String,
    root: PathBuf,
    backend_config: PathBuf,
    workspace: Option<String>,
    #[serde(default)]
    dependency_backends: BTreeMap<PathBuf, PathBuf>,
    pipeline_role_arn: String,
    binary: Binary,
    engine: Option<Binary>,
    providers: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binary {
    tool: Tool,
    path: PathBuf,
    version: String,
    sha256: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Tool {
    Terraform,
    Tofu,
    Terragrunt,
}

pub(crate) fn configured() -> CtResult<Option<Profile>> {
    let Some(path) = std::env::var_os("CLOUDTHINKER_DRIFT_PROFILE") else {
        return Ok(None);
    };
    let invalid = || CtError::Usage("Check the drift runner configuration file.".into());
    let bytes = fs::read(path).map_err(|_| invalid())?;
    let profile: Profile = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if !profile.modules.is_valid()
        || profile.stacks.is_empty()
        || profile.stacks.values().any(|stack| {
            !stack.repo_url.starts_with("https://")
                || stack.repo_url.chars().any(char::is_whitespace)
                || stack.branch.is_empty()
                || stack.branch.starts_with('-')
                || stack.root.is_absolute()
                || !stack.backend_config.is_absolute()
                || stack.workspace.as_deref().is_some_and(|workspace| {
                    workspace.is_empty()
                        || matches!(workspace, "." | "..")
                        || !workspace
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                })
                || stack
                    .dependency_backends
                    .iter()
                    .any(|(unit, config)| unit.is_absolute() || !config.is_absolute())
                || !stack.pipeline_role_arn.starts_with("arn:aws")
                || !stack.pipeline_role_arn.contains(":iam::")
                || !stack.pipeline_role_arn.contains(":role/")
        })
        || profile
            .git_config
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
    {
        return Err(invalid());
    }
    Ok(Some(profile))
}

impl Binary {
    async fn verify(&self, commands: &Commands<'_>) -> Result<(), Failure> {
        if !self.path.is_absolute() || self.sha256.len() != 64 {
            return Err(Failure::Checksum);
        }
        let mut file = fs::File::open(&self.path).map_err(|_| Failure::Checksum)?;
        let mut hash = Sha256::new();
        io::copy(&mut file.by_ref(), &mut hash).map_err(|_| Failure::Checksum)?;
        if format!("{:x}", hash.finalize()) != self.sha256 {
            return Err(Failure::Checksum);
        }
        let arg = if self.tool == Tool::Terragrunt {
            "--version"
        } else {
            "version"
        };
        let output = commands
            .output(&self.path, &[arg], Failure::Version)
            .await?;
        let output = std::str::from_utf8(&output).map_err(|_| Failure::Version)?;
        let name = match self.tool {
            Tool::Terraform => "Terraform",
            Tool::Tofu => "OpenTofu",
            Tool::Terragrunt => "terragrunt version",
        };
        if output.lines().next() != Some(&format!("{name} v{}", self.version)) {
            return Err(Failure::Version);
        }
        Ok(())
    }
}

struct ChildGroup(Option<Pid>);

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

struct Commands<'a> {
    cwd: &'a Path,
    home: &'a Path,
    git_config: Option<&'a Path>,
    cancel: &'a CancellationToken,
    terragrunt_engine: Option<&'a Path>,
    module_fetch: Option<&'a modules::Fetch>,
    workspace: Option<&'a str>,
}

impl Commands<'_> {
    async fn output(
        &self,
        program: impl AsRef<Path>,
        args: &[&str],
        failure: Failure,
    ) -> Result<Vec<u8>, Failure> {
        let mut cmd = Command::new(program.as_ref());
        cmd.args(args)
            .env_clear()
            .env("PATH", PROGRAM_PATH)
            .env("HOME", self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.git_config.unwrap_or_else(|| Path::new("/dev/null")),
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env("TF_IN_AUTOMATION", "1")
            .env("TF_CLI_CONFIG_FILE", "/dev/null")
            .env("CHECKPOINT_DISABLE", "1")
            .env("TG_NO_AUTO_INIT", "true")
            .env("TG_NO_HOOKS", "true")
            .env("TG_NON_INTERACTIVE", "true")
            .env("TG_TF_FORWARD_STDOUT", "true")
            .current_dir(self.cwd)
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(workspace) = self.workspace {
            cmd.env("TF_WORKSPACE", workspace);
        }
        if let Some(engine) = self.terragrunt_engine {
            cmd.env("TG_TF_PATH", engine);
        }
        for name in [
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "HTTPS_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        if let Some(fetch) = self.module_fetch {
            fetch.configure(&mut cmd);
        }
        let mut child = cmd.spawn().map_err(|_| failure)?;
        let mut group = ChildGroup(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(Pid::from_raw),
        );
        let stdout = child.stdout.take().ok_or(failure)?;
        let mut output = Vec::new();
        tokio::select! {
            () = self.cancel.cancelled() => Err(Failure::Cancelled),
            result = async {
                stdout.take(MAX_PLAN_BYTES + 1).read_to_end(&mut output).await.map_err(|_| failure)?;
                if output.len() as u64 > MAX_PLAN_BYTES {
                    return Err(failure);
                }
                let status = child.wait().await.map_err(|_| failure)?;
                group.0 = None;
                if !status.success() {
                    return Err(failure);
                }
                Ok(output)
            } => result,
        }
    }

    async fn terraform(
        &self,
        binary: &Binary,
        args: &[&str],
        failure: Failure,
    ) -> Result<Vec<u8>, Failure> {
        let mut command = Vec::new();
        if binary.tool == Tool::Terragrunt {
            command.extend(["run", "--no-auto-init", "--no-hooks", "--"]);
        }
        command.extend(args);
        self.output(&binary.path, &command, failure).await
    }
}

impl Profile {
    pub(super) async fn plan(
        &self,
        request: &api::PlanStack,
        cancel: &CancellationToken,
    ) -> Result<StackPlan, Failure> {
        let stack = self
            .stacks
            .get(&request.stack_id)
            .ok_or(Failure::StackNotPinned)?;
        let checkout = tempfile::tempdir().map_err(|_| Failure::Setup)?;
        let backend = checkout.path().join("backend.hcl");
        fs::copy(&stack.backend_config, &backend).map_err(|_| Failure::Setup)?;
        config_check::match_saved_backend(
            &backend,
            stack.workspace.as_deref().unwrap_or("default"),
            &request.backend,
        )?;
        let refresh_only = request.op == api::PlanStackOperation::Refresh;
        let repo = checkout.path().join("repo");
        let home = checkout.path().join("home");
        fs::create_dir(&home).map_err(|_| Failure::Setup)?;
        let commands = Commands {
            cwd: checkout.path(),
            home: &home,
            git_config: self.git_config.as_deref(),
            cancel,
            terragrunt_engine: stack.engine.as_ref().map(|binary| binary.path.as_path()),
            module_fetch: None,
            workspace: stack.workspace.as_deref(),
        };
        stack.binary.verify(&commands).await?;
        if stack.binary.tool == Tool::Terragrunt {
            let engine = stack.engine.as_ref().ok_or(Failure::Setup)?;
            if engine.tool == Tool::Terragrunt {
                return Err(Failure::Setup);
            }
            engine.verify(&commands).await?;
        }
        let repo_arg = repo.to_str().ok_or(Failure::Setup)?;
        commands
            .output(
                "git",
                &[
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.https.allow=always",
                    "clone",
                    "--depth",
                    "1",
                    "--no-tags",
                    "--",
                    &stack.repo_url,
                    repo_arg,
                ],
                Failure::Checkout,
            )
            .await?;
        let commands = Commands {
            cwd: &repo,
            ..commands
        };
        let branch = commands
            .output("git", &["symbolic-ref", "--short", "HEAD"], Failure::Branch)
            .await?;
        if std::str::from_utf8(&branch)
            .map_err(|_| Failure::Branch)?
            .trim_end()
            != stack.branch
        {
            return Err(Failure::Branch);
        }
        let root = repo
            .join(&stack.root)
            .canonicalize()
            .map_err(|_| Failure::Setup)?;
        if !root.starts_with(&repo) || !root.is_dir() {
            return Err(Failure::Setup);
        }
        let mut units = UnitOrder {
            repo: &repo,
            stack,
            policy: &self.modules,
            pending: BTreeSet::new(),
            ready: BTreeSet::new(),
            order: Vec::new(),
        };
        units.visit(&root, &backend)?;
        let fetch = if units.order.iter().any(|(_, _, unit)| unit.has_modules) {
            Some(self.modules.start(&home).await?)
        } else {
            None
        };
        for (unit, backend, candidate) in units.order {
            let unit_commands = Commands {
                cwd: &unit,
                ..commands
            };
            if candidate.has_modules {
                let get = Commands {
                    module_fetch: fetch.as_ref(),
                    ..unit_commands
                };
                get.terraform(&stack.binary, &["get"], Failure::Init)
                    .await?;
                config_check::validate_downloads(&repo, &unit, stack, &self.modules)?;
            }
            unit_commands.init(&stack.binary, backend).await?;
        }
        let commands = Commands {
            cwd: &root,
            ..commands
        };
        commands
            .run_plan(stack, checkout.path(), refresh_only)
            .await
    }
}

struct UnitOrder<'a> {
    repo: &'a Path,
    stack: &'a Stack,
    policy: &'a modules::Policy,
    pending: BTreeSet<PathBuf>,
    ready: BTreeSet<PathBuf>,
    order: Vec<(PathBuf, &'a Path, config_check::Unit)>,
}

impl<'a> UnitOrder<'a> {
    fn visit(&mut self, root: &Path, backend: &'a Path) -> Result<(), Failure> {
        if self.ready.contains(root) {
            return Ok(());
        }
        if self.pending.len() >= 32 || !self.pending.insert(root.to_path_buf()) {
            return Err(Failure::UnsupportedConfig);
        }
        let unit = config_check::validate(self.repo, root, self.stack, backend, self.policy)?;
        for dependency in &unit.dependencies {
            let relative = dependency
                .strip_prefix(self.repo)
                .map_err(|_| Failure::Setup)?;
            let config = self
                .stack
                .dependency_backends
                .get(relative)
                .ok_or(Failure::Setup)?;
            self.visit(dependency, config)?;
        }
        self.pending.remove(root);
        self.ready.insert(root.to_path_buf());
        self.order.push((root.to_path_buf(), backend, unit));
        Ok(())
    }
}

impl Commands<'_> {
    async fn init(&self, binary: &Binary, backend: &Path) -> Result<(), Failure> {
        let backend = backend.to_str().ok_or(Failure::Setup)?;
        let backend_arg = format!("-backend-config={backend}");
        self.terraform(
            binary,
            &[
                "init",
                "-input=false",
                "-lock=false",
                "-lockfile=readonly",
                "-get=false",
                &backend_arg,
            ],
            Failure::Init,
        )
        .await?;
        Ok(())
    }

    async fn run_plan(
        &self,
        stack: &Stack,
        state: &Path,
        refresh_only: bool,
    ) -> Result<StackPlan, Failure> {
        let binary = &stack.binary;
        let plan_file = state.join("check.tfplan");
        let path = plan_file.to_str().ok_or(Failure::Setup)?;
        let plan_arg = format!("-out={path}");
        let mut args = vec![
            "plan",
            "-input=false",
            "-lock=false",
            "-no-color",
            &plan_arg,
        ];
        if refresh_only {
            args.push("-refresh-only");
        }
        self.terraform(binary, &args, Failure::Plan).await?;
        let bytes = self
            .terraform(binary, &["show", "-json", path], Failure::Show)
            .await?;
        infra_plan::strip(&bytes).map_err(|_| Failure::Show)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Terraform and network access to the public registry"]
    async fn drift_runner_downloads_a_pinned_registry_module()
    -> Result<(), Box<dyn std::error::Error>> {
        let terraform = std::env::var("DRIFT_TEST_TERRAFORM")?;
        let root = tempfile::tempdir()?;
        let cancel = CancellationToken::new();
        let policy: modules::Policy = serde_json::from_str(
            r#"{
                "registry_hosts":["registry.terraform.io"],
                "download_hosts":["api.github.com","codeload.github.com","github.com"]
            }"#,
        )?;
        let stack: Stack = serde_json::from_value(serde_json::json!({
            "repo_url": "https://git.example.com/team/test",
            "branch": "main",
            "root": ".",
            "backend_config": "/config/s3.hcl",
            "pipeline_role_arn": "arn:aws:iam::123456789012:role/pipeline",
            "binary": {"tool": "terraform","path": terraform,"version":"test","sha256":"test"},
            "providers": ["registry.terraform.io/hashicorp/aws"],
        }))?;
        fs::write(
            root.path().join("main.tf"),
            r#"
module "vpc" {
  source = "terraform-aws-modules/vpc/aws"
  version = "5.19.0"
}
"#,
        )?;
        let fetch = policy.start(root.path()).await.map_err(|e| e.code())?;
        let commands = Commands {
            cwd: root.path(),
            home: root.path(),
            git_config: None,
            cancel: &cancel,
            terragrunt_engine: None,
            module_fetch: Some(&fetch),
            workspace: None,
        };
        commands
            .terraform(&stack.binary, &["get"], Failure::Init)
            .await
            .map_err(|e| e.code())?;
        config_check::validate_downloads(root.path(), root.path(), &stack, &policy)
            .map_err(|e| e.code())?;
        Ok(())
    }

    #[tokio::test]
    async fn drift_runner_rejects_unpinned_stacks_and_a_wrong_checksum()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let file = home.path().join("binary");
        fs::write(&file, b"fixture for checksum validation")?;
        let id = Uuid::new_v4();
        let backend = home.path().join("s3.hcl");
        fs::write(
            &backend,
            "bucket = \"state\"\nkey = \"team.tfstate\"\nregion = \"us-east-1\"\n",
        )?;
        let stack: Stack = serde_json::from_value(serde_json::json!({
            "repo_url": "https://git.example.com/team/test",
            "branch": "main",
            "root": ".",
            "backend_config": backend,
            "pipeline_role_arn": "arn:aws:iam::123456789012:role/pipeline",
            "binary": {
                "tool": "terraform", "path": file,
                "version": "1.13.5", "sha256": "0".repeat(64),
            },
            "providers": [],
        }))?;
        let profile = Profile {
            stacks: BTreeMap::from([(id, stack)]),
            git_config: None,
            modules: modules::Policy::default(),
        };
        let cancel = CancellationToken::new();
        let job = |stack_id| api::PlanStack {
            stack_id,
            op: api::PlanStackOperation::Plan,
            kind: api::PlanStackKind::PlanStack,
            backend: api::PlanStackStateLocation {
                bucket: "state".into(),
                key: "team.tfstate".into(),
                region: "us-east-1".into(),
                workspace: None,
            },
        };
        match profile.plan(&job(Uuid::new_v4()), &cancel).await {
            Err(Failure::StackNotPinned) => {}
            _ => return Err("the runner accepted an unpinned stack".into()),
        }
        match profile.plan(&job(id), &cancel).await {
            Err(Failure::Checksum) => {}
            _ => return Err("the runner accepted a binary with the wrong checksum".into()),
        }
        Ok(())
    }
}
