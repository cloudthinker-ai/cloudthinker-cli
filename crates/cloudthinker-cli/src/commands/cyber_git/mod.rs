pub mod guardrails;
pub mod hooks;
pub mod integrator;
pub mod workspace;

use std::fs;
use std::path::PathBuf;

use serde::Serialize;

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

use self::hooks::install_managed_hooks;
use self::integrator::{ClusterIndex, IntegrateOutput, MomentumState};
use self::workspace::{
    FS_NEXT, GitWorkspaceError, Workspace, create_private_dir, io_err, read_json,
    remove_path_if_present, validate_worker_name,
};

const WORKER_DIRECTORIES: &[&str] = &["surface", "findings", "notes", "evidence"];
const EMPTY_BOARD: &str =
    "# Investigation Board (auto-generated on main)\n\nNo commits merged yet.\n";

#[derive(Debug, Clone, Serialize)]
pub struct JoinResult {
    pub status: String,
    pub worker: String,
    pub branch: String,
    pub worktree: String,
    pub root: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClustersView {
    pub clusters: ClusterIndex,
    pub momentum: Option<MomentumState>,
}

fn ensure_repository_locked(ws: &Workspace) -> Result<(), GitWorkspaceError> {
    ws.ensure_aux_dirs()?;
    if !ws.has_repository() {
        let repository = ws.repository.to_string_lossy();
        ws.git_in(
            &ws.root,
            &["init", "--bare", "--initial-branch=main", "--", &repository],
        )?;
    }
    if !ws.git_test(
        None,
        &["rev-parse", "--verify", "--quiet", "refs/heads/main"],
    )? {
        let tree = ws.git_raw(&["mktree"], None, Some(b""), None, &[0])?.text();
        let commit = ws
            .git(&[
                "commit-tree",
                &tree,
                "-m",
                "Initialize local investigation history",
            ])?
            .text();
        ws.git(&[
            "update-ref",
            "refs/heads/main",
            &commit,
            "0000000000000000000000000000000000000000",
        ])?;
    }
    if !ws.integration.join(".git").exists() {
        ws.add_worktree(&ws.integration, None, "main")?;
    }
    for dir in WORKER_DIRECTORIES {
        let target = ws.integration.join(dir);
        fs::create_dir_all(&target).map_err(io_err(
            format!("Could not create '{}'", target.display()),
            FS_NEXT,
        ))?;
    }
    install_managed_hooks(ws)
}

fn worktree_valid(ws: &Workspace) -> bool {
    ws.working.join(".git").exists()
        && ws
            .git_raw(
                &["rev-parse", "--is-inside-work-tree"],
                Some(&ws.working),
                None,
                None,
                &[0, 128],
            )
            .is_ok_and(|out| out.code == 0 && out.text() == "true")
}

pub fn join_workspace(ws: &Workspace) -> Result<JoinResult, GitWorkspaceError> {
    let _lock = ws.repo_lock()?;
    if !ws.has_repository() || !ws.integration.join(".git").exists() {
        ensure_repository_locked(ws)?;
    } else {
        install_managed_hooks(ws)?;
    }
    let branch = ws.branch_name();
    if !worktree_valid(ws) {
        remove_path_if_present(&ws.working)?;
        let _ = ws.git_test(None, &["worktree", "prune"]);
        let ref_name = format!("refs/heads/{branch}");
        if ws.git_test(None, &["show-ref", "--verify", "--quiet", &ref_name])? {
            ws.add_worktree(&ws.working, None, &branch)?;
        } else {
            ws.add_worktree(&ws.working, Some(&branch), "main")?;
        }
    }
    for dir in WORKER_DIRECTORIES {
        create_private_dir(&ws.working.join(dir).join(&ws.worker))?;
    }
    Ok(JoinResult {
        status: "ready".to_string(),
        worker: ws.worker.clone(),
        branch,
        worktree: ws.working.display().to_string(),
        root: ws.root.display().to_string(),
    })
}

pub fn exit_code_for_error(err: &GitWorkspaceError) -> ExitCode {
    match err.code.as_str() {
        "CYBER_GIT_TIMEOUT" | "CYBER_GIT_LOCK_TIMEOUT" => ExitCode::Timeout,
        "CYBER_GIT_ROOT_REQUIRED"
        | "CYBER_GIT_ROOT_INVALID"
        | "CYBER_GIT_WORKER_INVALID"
        | "CYBER_GIT_COMMIT_INVALID"
        | "CYBER_GIT_NOT_INITIALIZED"
        | "CYBER_GIT_BLOB_MISSING"
        | "CYBER_GIT_BLOB_TOO_LARGE"
        | "CYBER_GIT_BUNDLE_MISSING"
        | "CYBER_GIT_BUNDLE_INVALID"
        | "CYBER_GIT_SYMLINK_FORBIDDEN"
        | "CYBER_GIT_MODE_FORBIDDEN"
        | "CYBER_GIT_BINARY_FORBIDDEN"
        | "CYBER_GIT_FILE_TOO_LARGE"
        | "CYBER_GIT_SECRET_BLOCKED"
        | "CYBER_GIT_MAIN_DIRECT_COMMIT_FORBIDDEN"
        | "CYBER_GIT_UNKNOWN_HOOK" => ExitCode::Usage,
        _ => ExitCode::JobFailed,
    }
}

pub fn report_error(err: &GitWorkspaceError) -> ExitCode {
    output::eprintln_error(&err.to_string());
    exit_code_for_error(err)
}

fn finish<T>(
    result: Result<T, GitWorkspaceError>,
    emit: impl FnOnce(&T) -> Result<(), String>,
) -> ExitCode {
    match result {
        Ok(value) => exit::finish_output(emit(&value)),
        Err(err) => report_error(&err),
    }
}

fn open_repository(root: Option<PathBuf>) -> Result<Workspace, GitWorkspaceError> {
    let ws = Workspace::resolve(root, None)?;
    ws.require_repository()?;
    Ok(ws)
}

pub fn cmd_join(root: Option<PathBuf>, worker: Option<String>, json: bool) -> ExitCode {
    finish(
        Workspace::resolve(root, worker).and_then(|ws| join_workspace(&ws)),
        |result| output::emit_cyber_git_join(result, json),
    )
}

pub fn cmd_blob_put(
    root: Option<PathBuf>,
    file: PathBuf,
    media_type: String,
    json: bool,
) -> ExitCode {
    finish(
        open_repository(root).and_then(|ws| guardrails::blob_put(&ws, &file, &media_type)),
        |result| output::emit_cyber_git_blob(result, json),
    )
}

fn integrate(
    root: Option<PathBuf>,
    worker: Option<String>,
    commit: Option<String>,
) -> Result<IntegrateOutput, GitWorkspaceError> {
    let ws = open_repository(root)?;
    let worker = worker.map(|raw| validate_worker_name(&raw)).transpose()?;
    if commit.is_some() && worker.is_none() {
        return Err(GitWorkspaceError::new(
            "CYBER_GIT_WORKER_INVALID",
            "--commit requires --worker.",
            "pass both --worker <id> and --commit <sha>",
        ));
    }
    let commit = commit.map(|raw| ws.resolve_commit_sha(&raw)).transpose()?;
    let _lock = ws.repo_lock()?;
    integrator::integrate_all_locked(&ws, worker.as_deref(), commit.as_deref())
}

pub fn cmd_integrate(
    root: Option<PathBuf>,
    worker: Option<String>,
    commit: Option<String>,
    json: bool,
) -> ExitCode {
    let result = integrate(root, worker, commit);
    let failed = match &result {
        Ok(IntegrateOutput::Single(one)) => {
            one.status != "auto_merged" && one.status != "already_merged"
        }
        Ok(IntegrateOutput::Sweep(sweep)) => sweep.status != "integrated",
        Err(_) => false,
    };
    let code = finish(result, |result| {
        output::emit_cyber_git_integrate(result, json)
    });
    if code == ExitCode::Ok && failed {
        ExitCode::JobFailed
    } else {
        code
    }
}

pub fn cmd_restore(root: Option<PathBuf>, bundle: PathBuf, json: bool) -> ExitCode {
    finish(
        Workspace::resolve(root, None).and_then(|ws| integrator::restore_from_bundle(&ws, &bundle)),
        |result| output::emit_cyber_git_restore(result, json),
    )
}

pub fn cmd_hook(hook_name: &str) -> ExitCode {
    match hooks::run_hook(hook_name) {
        Ok(0) => ExitCode::Ok,
        Ok(_) => ExitCode::JobFailed,
        Err(err) => {
            output::eprintln_error(&err.to_string());
            ExitCode::JobFailed
        }
    }
}

pub fn cmd_board(root: Option<PathBuf>, json: bool) -> ExitCode {
    let result = open_repository(root).map(|ws| {
        let board = fs::read_to_string(ws.integration.join("BOARD.md"))
            .unwrap_or_else(|_| EMPTY_BOARD.to_string());
        (ws.root.display().to_string(), board)
    });
    finish(result, |(root, board)| {
        output::emit_cyber_git_board(root, board, json)
    })
}

fn clusters_view(root: Option<PathBuf>) -> Result<ClustersView, GitWorkspaceError> {
    let ws = open_repository(root)?;
    let clusters = match read_json(&ws.projection_dir.join("clusters.json")) {
        Some(parsed) => parsed,
        None => {
            let _lock = ws.repo_lock()?;
            integrator::build_cluster_index(&ws, false)?
        }
    };
    Ok(ClustersView {
        clusters,
        momentum: read_json(&ws.projection_dir.join("momentum.json")),
    })
}

pub fn cmd_clusters(root: Option<PathBuf>, json: bool) -> ExitCode {
    finish(clusters_view(root), |view| {
        output::emit_cyber_git_clusters(view, json)
    })
}

pub fn cmd_check_novelty(
    root: Option<PathBuf>,
    endpoint: String,
    vuln_class: String,
    auth_context: String,
    json: bool,
) -> ExitCode {
    finish(
        open_repository(root)
            .and_then(|ws| integrator::check_novelty(&ws, &endpoint, &vuln_class, &auth_context)),
        |result| output::emit_cyber_git_novelty(result, json),
    )
}
