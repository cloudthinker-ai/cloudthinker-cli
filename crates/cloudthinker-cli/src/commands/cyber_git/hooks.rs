use std::collections::HashMap;
use std::path::Path;

use crate::engine::output;

use super::guardrails::validate_staged_index;
use super::integrator::auto_integrate_locked;
use super::workspace::{
    GitWorkspaceError, Workspace, atomic_write_bytes, create_private_dir, shell_quote, short_sha,
};

const HOOK_NAMES: &[&str] = &["pre-commit", "post-commit"];

fn git_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw
    }
}

fn read_local_git_config(workspace: &Workspace) -> HashMap<String, String> {
    let Ok(out) = workspace.git_raw(
        &["config", "--local", "--list", "--null"],
        None,
        None,
        None,
        &[0, 1],
    ) else {
        return HashMap::new();
    };
    out.stdout
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let text = String::from_utf8_lossy(entry);
            let (key, val) = text.split_once('\n')?;
            Some((key.to_ascii_lowercase(), val.to_string()))
        })
        .collect()
}

pub fn install_managed_hooks(workspace: &Workspace) -> Result<(), GitWorkspaceError> {
    let hooks_dir = workspace.repository.join("cyber-hooks");
    create_private_dir(&hooks_dir)?;
    let exe = std::env::current_exe().map_err(|err| {
        GitWorkspaceError::new(
            "CYBER_GIT_HOOK_INSTALL_FAILED",
            format!("Could not locate current cloudthinker executable: {err}"),
            "run via the installed cloudthinker binary",
        )
    })?;
    let exe_str = shell_quote(&git_path(&exe));
    for hook_name in HOOK_NAMES {
        let payload =
            format!("#!/bin/sh\nset -e\nexec {exe_str} cyber git hook {hook_name} \"$@\"\n");
        atomic_write_bytes(&hooks_dir.join(hook_name), payload.as_bytes(), Some(0o700))?;
    }
    let hooks_str = git_path(&hooks_dir);
    let existing = read_local_git_config(workspace);
    for (key, value) in [
        ("core.hooksPath", hooks_str.as_str()),
        ("core.quotePath", "false"),
        ("commit.gpgsign", "false"),
        ("user.name", "CloudThinker Cyber"),
        ("user.email", "cyber@localhost"),
    ] {
        if existing.get(&key.to_ascii_lowercase()).map(String::as_str) != Some(value) {
            workspace.git(&["config", "--", key, value])?;
        }
    }
    Ok(())
}

pub fn run_hook(hook_name: &str) -> Result<i32, GitWorkspaceError> {
    if std::env::var("CYBER_GIT_ENABLED").ok().as_deref() == Some("0") {
        return Ok(0);
    }
    let workspace = Workspace::resolve_for_hook()?;
    match hook_name {
        "pre-commit" => {
            let idx = std::env::var("GIT_INDEX_FILE").ok();
            validate_staged_index(&workspace, idx.as_deref())?;
            return Ok(0);
        }
        "post-commit" => {}
        other => {
            return Err(GitWorkspaceError::new(
                "CYBER_GIT_UNKNOWN_HOOK",
                format!("Unknown hook '{other}'."),
                "use pre-commit or post-commit",
            ));
        }
    }
    let head = workspace
        .git_in(&workspace.working, &["rev-parse", "HEAD"])?
        .text();
    let _lock = workspace.repo_lock()?;
    let result = auto_integrate_locked(&workspace, &workspace.worker, &head)?;
    if result.status != "conflict" && result.status != "merge_pending" {
        return Ok(0);
    }
    let conflicts = if result.conflicts.is_empty() {
        "unknown path".to_string()
    } else {
        result.conflicts.join(", ")
    };
    output::eprintln_error(&format!(
        "CYBER_GIT_MERGE_CONFLICT: Commit {} succeeded on {} \
         but could not auto-merge into main due to conflicts in: {conflicts}. main was kept clean.\n\
         NEXT_ACTIONS: Move your file under {{surface,findings,notes,evidence}}/{}/ \
         (never edit BOARD.md directly) or run `git -C {} merge main`, \
         resolve the conflict, and commit again.",
        short_sha(&head),
        workspace.branch_name(),
        workspace.worker,
        shell_quote(&workspace.working.display().to_string()),
    ));
    Ok(1)
}
