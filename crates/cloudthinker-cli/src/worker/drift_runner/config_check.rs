use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use cloudthinker_client::worker_types::PlanStackStateLocation;
use hcl::{Body, Expression, ObjectKey, expr::TraversalOperator};
use serde::Deserialize;

use super::{Failure, Stack, Tool, modules::Policy};

pub(super) struct Unit {
    pub(super) dependencies: Vec<PathBuf>,
    pub(super) has_modules: bool,
}

pub(super) fn validate(
    repo: &Path,
    root: &Path,
    stack: &Stack,
    backend_path: &Path,
    policy: &Policy,
) -> Result<Unit, Failure> {
    if [".terraform", ".terragrunt-cache"]
        .iter()
        .any(|name| fs::symlink_metadata(root.join(name)).is_ok())
    {
        return Err(Failure::UnsupportedConfig);
    }
    let lock_path = root.join(".terraform.lock.hcl");
    if lock_path.is_symlink() {
        return Err(Failure::UnpinnedSource);
    }
    let lock = read_body(&lock_path).map_err(|_| Failure::UnpinnedSource)?;
    for provider in lock.blocks() {
        let source = provider.labels.first().map(|label| label.as_str());
        if provider.identifier.as_str() != "provider"
            || !source
                .is_some_and(|source| stack.providers.contains(source) && allowed_source(source))
            || !provider.body.attributes().any(|a| {
                a.key.as_str() == "version"
                    && matches!(&a.expr, Expression::String(v) if !v.is_empty())
            })
            || !provider.body.attributes().any(|a| {
                a.key.as_str() == "hashes"
                    && matches!(&a.expr, Expression::Array(v) if !v.is_empty())
            })
        {
            return Err(Failure::UnpinnedSource);
        }
    }
    read_backend(backend_path)?;
    let mut scan = ModuleScan::new(repo, stack, policy);
    if !scan.walk(root, true)? {
        return Err(Failure::UnsupportedConfig);
    }
    let dependencies = if stack.binary.tool == Tool::Terragrunt {
        validate_terragrunt(repo, root)?
    } else {
        Vec::new()
    };
    Ok(Unit {
        dependencies,
        has_modules: scan.has_modules,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    modules: Vec<DownloadedModule>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DownloadedModule {
    source: String,
    version: Option<String>,
    dir: PathBuf,
}

pub(super) fn validate_downloads(
    repo: &Path,
    root: &Path,
    stack: &Stack,
    policy: &Policy,
) -> Result<(), Failure> {
    let mut workdirs = vec![root.to_path_buf()];
    let cache = root.join(".terragrunt-cache");
    if stack.binary.tool == Tool::Terragrunt && cache.is_dir() {
        for level_one in directories(&cache)? {
            workdirs.extend(directories(&level_one)?);
        }
    }
    let mut found = false;
    let mut scan = ModuleScan::new(repo, stack, policy);
    for workdir in workdirs {
        let path = workdir.join(".terraform/modules/modules.json");
        if !path.is_file() {
            continue;
        }
        if fs::metadata(&path).map_err(|_| Failure::Init)?.len() > 2_097_152 {
            return Err(Failure::Init);
        }
        let contents = fs::read(path).map_err(|_| Failure::Init)?;
        let manifest: Manifest = serde_json::from_slice(&contents).map_err(|_| Failure::Init)?;
        found = true;
        for module in manifest.modules {
            if module.source.is_empty() {
                continue;
            }
            if !(module.source.starts_with("./") || module.source.starts_with("../")) {
                policy.check(
                    &module.source,
                    module.version.as_deref(),
                    default_registry(stack),
                )?;
            }
            let path = confined_path(repo, &workdir.join(module.dir))?;
            scan.walk(&path, false)?;
        }
    }
    if !found {
        return Err(Failure::Init);
    }
    Ok(())
}

fn directories(path: &Path) -> Result<Vec<PathBuf>, Failure> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path).map_err(|_| Failure::Init)? {
        let entry = entry.map_err(|_| Failure::Init)?;
        if entry.file_type().map_err(|_| Failure::Init)?.is_dir() {
            dirs.push(entry.path());
        }
        if dirs.len() > 256 {
            return Err(Failure::Init);
        }
    }
    Ok(dirs)
}

fn default_registry(stack: &Stack) -> &'static str {
    if stack.binary.tool == Tool::Tofu
        || stack
            .engine
            .as_ref()
            .is_some_and(|tool| tool.tool == Tool::Tofu)
    {
        "registry.opentofu.org"
    } else {
        "registry.terraform.io"
    }
}

struct ModuleScan<'a> {
    repo: &'a Path,
    stack: &'a Stack,
    policy: &'a Policy,
    visited: BTreeSet<PathBuf>,
    pending: Vec<PathBuf>,
    has_modules: bool,
}

impl<'a> ModuleScan<'a> {
    fn new(repo: &'a Path, stack: &'a Stack, policy: &'a Policy) -> Self {
        Self {
            repo,
            stack,
            policy,
            visited: BTreeSet::new(),
            pending: Vec::new(),
            has_modules: false,
        }
    }

    fn walk(&mut self, root: &Path, backend_root: bool) -> Result<bool, Failure> {
        self.pending.push(root.to_path_buf());
        let mut s3 = false;
        while let Some(module) = self.pending.pop() {
            if self.visited.insert(module.clone()) {
                if self.visited.len() > 512 {
                    return Err(Failure::UnsupportedConfig);
                }
                s3 |= self.validate_module(&module, backend_root && module == root)?;
            }
        }
        Ok(s3)
    }

    fn check_source(&mut self, module: &Path, body: &Body) -> Result<(), Failure> {
        self.has_modules = true;
        let source = string_attribute(body, "source")?.ok_or(Failure::UnpinnedSource)?;
        let version = string_attribute(body, "version")?;
        if source.starts_with("./") || source.starts_with("../") {
            if version.is_some() {
                return Err(Failure::UnpinnedSource);
            }
            self.pending
                .push(confined_path(self.repo, &module.join(source))?);
            return Ok(());
        }
        self.policy
            .check(source, version, default_registry(self.stack))
    }

    fn validate_module(&mut self, module: &Path, root: bool) -> Result<bool, Failure> {
        let mut s3 = false;
        for entry in fs::read_dir(module).map_err(|_| Failure::UnsupportedConfig)? {
            let path = entry.map_err(|_| Failure::UnsupportedConfig)?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(Failure::UnsupportedConfig)?;
            if name.ends_with(".tf.json") || name.ends_with(".tofu.json") {
                return Err(Failure::UnsupportedConfig);
            }
            if !name.ends_with(".tf") && !name.ends_with(".tofu") {
                continue;
            }
            if path.is_symlink() || !path.is_file() {
                return Err(Failure::UnsupportedConfig);
            }
            for block in read_body(&path)?.blocks() {
                match block.identifier.as_str() {
                    "module" => self.check_source(module, &block.body)?,
                    "data" | "provider"
                        if block
                            .labels
                            .first()
                            .is_some_and(|label| label.as_str() == "external") =>
                    {
                        return Err(Failure::UnsupportedConfig);
                    }
                    "ephemeral" | "action" => return Err(Failure::UnsupportedConfig),
                    "terraform" => {
                        for setting in block.body.blocks() {
                            match setting.identifier.as_str() {
                                "required_providers" => {
                                    validate_providers(&setting.body, self.stack)?
                                }
                                "backend"
                                    if root
                                        && setting
                                            .labels
                                            .first()
                                            .is_some_and(|label| label.as_str() == "s3") =>
                                {
                                    if setting.body.attributes().next().is_some()
                                        || setting.body.blocks().next().is_some()
                                    {
                                        return Err(Failure::UnsupportedConfig);
                                    }
                                    s3 = true;
                                }
                                "backend" | "cloud" => return Err(Failure::UnsupportedConfig),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(s3)
    }
}

fn read_backend(path: &Path) -> Result<Body, Failure> {
    let body = read_body(path)?;
    if body.blocks().next().is_some() {
        return Err(Failure::Setup);
    }
    for field in ["bucket", "key", "region"] {
        if !string_attribute(&body, field)?.is_some_and(|value| !value.is_empty()) {
            return Err(Failure::Setup);
        }
    }
    Ok(body)
}

fn effective_state_key(prefix: &str, workspace: &str, key: &str) -> Result<String, Failure> {
    if workspace == "default" {
        return Ok(key.to_owned());
    }
    if prefix.starts_with('/') || key.starts_with('/') {
        return Err(Failure::Setup);
    }
    let path = [prefix, workspace, key].join("/");
    let mut segments = Vec::new();
    for piece in path.split('/') {
        match piece {
            "" => {}
            "." | ".." => return Err(Failure::Setup),
            _ => segments.push(piece),
        }
    }
    Ok(segments.join("/"))
}

pub(super) fn match_saved_backend(
    path: &Path,
    workspace: &str,
    saved: &PlanStackStateLocation,
) -> Result<(), Failure> {
    let body = read_backend(path)?;
    let prefix = string_attribute(&body, "workspace_key_prefix")?.unwrap_or("env:");
    let key = string_attribute(&body, "key")?.ok_or(Failure::Setup)?;
    if saved
        .workspace
        .as_ref()
        .is_some_and(|value| value != workspace)
        || string_attribute(&body, "bucket")? != Some(saved.bucket.as_str())
        || string_attribute(&body, "region")? != Some(saved.region.as_str())
        || effective_state_key(prefix, workspace, key)? != saved.key
    {
        return Err(Failure::BackendMismatch);
    }
    Ok(())
}

fn read_body(path: &Path) -> Result<Body, Failure> {
    let text = fs::read_to_string(path).map_err(|_| Failure::UnsupportedConfig)?;
    hcl::parse(&text).map_err(|_| Failure::UnsupportedConfig)
}

fn string_attribute<'a>(body: &'a Body, key: &str) -> Result<Option<&'a str>, Failure> {
    match body
        .attributes()
        .find(|attribute| attribute.key.as_str() == key)
    {
        Some(attribute) => match &attribute.expr {
            Expression::String(value) => Ok(Some(value)),
            _ => Err(Failure::UnpinnedSource),
        },
        None => Ok(None),
    }
}

fn confined_path(repo: &Path, path: &Path) -> Result<PathBuf, Failure> {
    let path = path
        .canonicalize()
        .map_err(|_| Failure::UnsupportedConfig)?;
    if !path.is_dir() || !path.starts_with(repo) || path.starts_with(repo.join(".git")) {
        return Err(Failure::UnpinnedSource);
    }
    Ok(path)
}

fn allowed_source(source: &str) -> bool {
    let mut parts = source.rsplit('/');
    let name = parts.next().unwrap_or_default();
    !name.is_empty()
        && name != "external"
        && (source.starts_with("registry.terraform.io/")
            || source.starts_with("registry.opentofu.org/"))
}

fn validate_providers(body: &Body, stack: &Stack) -> Result<(), Failure> {
    for attribute in body.attributes() {
        let Expression::Object(settings) = &attribute.expr else {
            return Err(Failure::UnpinnedSource);
        };
        let declared = settings.iter().find_map(|(key, value)| match (key, value) {
            (ObjectKey::Identifier(key), Expression::String(source))
                if key.as_str() == "source" =>
            {
                Some(source.as_str())
            }
            (ObjectKey::Expression(Expression::String(key)), Expression::String(source))
                if key == "source" =>
            {
                Some(source.as_str())
            }
            _ => None,
        });
        let Some(source) = declared else {
            return Err(Failure::UnpinnedSource);
        };
        if !stack.providers.iter().any(|allowed| {
            allowed
                .rsplit_once('/')
                .is_some_and(|(host_and_namespace, _)| {
                    host_and_namespace
                        .split_once('/')
                        .is_some_and(|(_, namespace)| {
                            source == allowed
                                || source
                                    == format!(
                                        "{namespace}/{}",
                                        allowed.rsplit('/').next().unwrap_or_default()
                                    )
                        })
                })
        }) {
            return Err(Failure::UnpinnedSource);
        }
    }
    Ok(())
}

fn allowed_input(expr: &Expression) -> bool {
    match expr {
        Expression::Null | Expression::Bool(_) | Expression::Number(_) | Expression::String(_) => {
            true
        }
        Expression::Array(values) => values.iter().all(allowed_input),
        Expression::Object(values) => values.iter().all(|(key, value)| {
            matches!(
                key,
                ObjectKey::Identifier(_) | ObjectKey::Expression(Expression::String(_))
            ) && allowed_input(value)
        }),
        Expression::Traversal(access) => {
            matches!(&access.expr, Expression::Variable(name) if name.as_str() == "dependency")
                && matches!(access.operators.get(1), Some(TraversalOperator::GetAttr(key)) if key.as_str() == "outputs")
                && access.operators.len() >= 3
                && access
                    .operators
                    .iter()
                    .all(|op| matches!(op, TraversalOperator::GetAttr(_)))
        }
        _ => false,
    }
}

fn validate_terragrunt(repo: &Path, root: &Path) -> Result<Vec<PathBuf>, Failure> {
    let path = root.join("terragrunt.hcl");
    if path.is_symlink() {
        return Err(Failure::UnsupportedConfig);
    }
    let body = read_body(&path)?;
    if body
        .attributes()
        .any(|attr| attr.key.as_str() != "inputs" || !allowed_input(&attr.expr))
    {
        return Err(Failure::UnsupportedConfig);
    }
    let mut dependencies = Vec::new();
    for block in body.blocks() {
        if block.identifier.as_str() != "dependency"
            || block.labels.len() != 1
            || block.body.blocks().next().is_some()
            || block.body.attributes().count() != 1
        {
            return Err(Failure::UnsupportedConfig);
        }
        let attribute = block
            .body
            .attributes()
            .next()
            .ok_or(Failure::UnsupportedConfig)?;
        let Expression::String(config_path) = &attribute.expr else {
            return Err(Failure::UnsupportedConfig);
        };
        if attribute.key.as_str() != "config_path" || Path::new(config_path).is_absolute() {
            return Err(Failure::UnsupportedConfig);
        }
        let path = root
            .join(config_path)
            .canonicalize()
            .map_err(|_| Failure::UnsupportedConfig)?;
        if !path.is_dir() || !path.starts_with(repo) || path.starts_with(repo.join(".git")) {
            return Err(Failure::UnsupportedConfig);
        }
        dependencies.push(path);
    }
    Ok(dependencies)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_runner_checks_the_saved_s3_object_in_the_pinned_workspace()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("backend.hcl");
        fs::write(
            &config,
            r#"
bucket = "named-state"
key = "team/state.tfstate"
region = "us-east-1"
workspace_key_prefix = "workspaces/"
"#,
        )?;
        for (workspace, saved_key, saved_workspace, bucket, region, matches) in [
            (
                "default",
                "team/state.tfstate",
                None,
                "named-state",
                "us-east-1",
                true,
            ),
            (
                "blue",
                "workspaces/blue/team/state.tfstate",
                Some("blue"),
                "named-state",
                "us-east-1",
                true,
            ),
            (
                "blue",
                "workspaces/blue/team/state.tfstate",
                None,
                "named-state",
                "us-east-1",
                true,
            ),
            (
                "blue",
                "team/state.tfstate",
                Some("blue"),
                "named-state",
                "us-east-1",
                false,
            ),
            (
                "blue",
                "workspaces/blue/team/state.tfstate",
                Some("red"),
                "named-state",
                "us-east-1",
                false,
            ),
            (
                "default",
                "team/state.tfstate",
                None,
                "other-state",
                "us-east-1",
                false,
            ),
            (
                "default",
                "team/state.tfstate",
                None,
                "named-state",
                "us-west-2",
                false,
            ),
        ] {
            let saved = PlanStackStateLocation {
                bucket: bucket.into(),
                key: saved_key.into(),
                region: region.into(),
                workspace: saved_workspace.map(str::to_owned),
            };
            let checked = match_saved_backend(&config, workspace, &saved);
            assert_eq!(
                checked,
                if matches {
                    Ok(())
                } else {
                    Err(Failure::BackendMismatch)
                }
            );
        }
        Ok(())
    }
}
