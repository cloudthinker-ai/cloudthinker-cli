use std::collections::BTreeSet;

use cloudthinker_client::{CtError, WorkspaceSelector, login_command, persistent_store};
use uuid::Uuid;

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;

use super::{build_client, env_token_is_set};

pub async fn run_list(base_url: &str, workspace: Option<&str>, json: bool) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let saved = match persistent_store(base_url, None).and_then(|store| store.workspaces()) {
        Ok(stored) => Some(
            stored
                .into_iter()
                .map(|row| row.workspace_id)
                .collect::<BTreeSet<_>>(),
        ),
        Err(error) => {
            output::warn(&format!(
                "could not read the workspace logins saved on this machine: {error}"
            ));
            None
        }
    };
    let env_token = env_token_is_set();
    match client.list_workspaces(saved.as_ref()).await {
        Ok(workspaces) => {
            if env_token {
                output::warn(
                    "CLOUDTHINKER_TOKEN is set, so commands keep using it until you unset it; --workspace and auth switch apply only after that.",
                );
            }
            exit::finish_output(output::emit_workspaces(
                &workspaces,
                &login_command(base_url),
                !env_token,
                json,
            ))
        }
        Err(error) => exit::report(&error),
    }
}

pub async fn run_use(base_url: &str, selection: &str) -> ExitCode {
    let selector = WorkspaceSelector::IdOrName(selection.to_string());
    if let Ok(store) = persistent_store(base_url, None)
        && let Ok(activated) = store.activate(&selector)
    {
        output::progress(&format!(
            "Switched to {}.",
            output::workspace_label(&activated)
        ));
        if env_token_is_set() {
            output::warn(
                "CLOUDTHINKER_TOKEN is set, so commands keep using it until you unset it.",
            );
        }
        return ExitCode::Ok;
    }
    let client = match build_client(base_url, None) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let workspaces = match client.list_workspaces(None).await {
        Ok(list) => list,
        Err(error) => return exit::report(&error),
    };
    let parsed_id = Uuid::parse_str(selection.trim()).ok();
    let matches: Vec<_> = workspaces
        .data
        .iter()
        .filter(|ws| {
            if let Some(id) = parsed_id {
                ws.id == id
            } else {
                ws.name.eq_ignore_ascii_case(selection.trim())
            }
        })
        .collect();
    let target = match matches.as_slice() {
        [single] => *single,
        [] => {
            return exit::report(&CtError::Usage(format!(
                "Workspace '{selection}' not found in your organization. Run `cloudthinker workspace ls` to see accessible workspaces."
            )));
        }
        _ => {
            return exit::report(&CtError::Usage(format!(
                "Multiple workspaces match '{selection}'. Pass the workspace UUID from `cloudthinker workspace ls`."
            )));
        }
    };
    match client
        .switch_workspace_via_refresh(target.id, &target.name)
        .await
    {
        Ok(_) => {
            output::progress(&format!("Switched to {} ({}).", target.name, target.id));
            if env_token_is_set() {
                output::warn(
                    "CLOUDTHINKER_TOKEN is set, so commands keep using it until you unset it.",
                );
            }
            ExitCode::Ok
        }
        Err(error) => exit::report(&error),
    }
}
