use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use cloudthinker_client::{CloudExecutionInput, CloudResult, CtClient, CtError};
use uuid::Uuid;

use crate::commands::build_client;
use crate::engine::{
    exit::{self, ExitCode},
    output,
};

#[derive(Debug, Args)]
pub struct CloudArgs {
    #[command(subcommand)]
    command: CloudCommand,
}

#[derive(Debug, Subcommand)]
enum CloudCommand {
    #[command(about = "Open a cloud session that groups this agent's work")]
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    #[command(about = "List the workspace's Connections and the guides each one offers")]
    Connections {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Load a Connection's guide; without --name, list an MCP Connection's tools")]
    LoadSkill {
        #[arg(help = "The session ID that `cloud session create` printed")]
        #[arg(long)]
        session: Uuid,
        #[arg(help = "The Connection prefix that `cloud connections` lists")]
        #[arg(long)]
        connection: String,
        #[arg(help = "A guide name the Connection lists. May be repeated")]
        #[arg(long)]
        name: Vec<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Search the tools your Connections offer. Plain words rank matching tools; exact tool names (SDK tools as `prefix.tool`) return full schemas"
    )]
    ToolSearch {
        #[arg(help = "The session ID that `cloud session create` printed")]
        #[arg(long)]
        session: Uuid,
        #[arg(help = "Words to search for, or exact tool names. Joined with spaces")]
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(help = "Most results to return")]
        #[arg(long)]
        limit: Option<i64>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Run a command or script in the cloud with the chosen Connections")]
    Exec(ExecArgs),
    #[command(about = "Read a background task's output, or a write's approval status")]
    Status {
        #[arg(help = "The session ID that `cloud session create` printed")]
        #[arg(long)]
        session: Uuid,
        #[arg(help = "The task ID that `cloud exec --background` printed")]
        #[arg(long, group = "operation")]
        task: Option<String>,
        #[arg(help = "The write ID that a write-mode `cloud exec` printed")]
        #[arg(long, group = "operation")]
        write: Option<Uuid>,
        #[arg(help = "List every write in the session")]
        #[arg(long, group = "operation")]
        writes: bool,
        #[arg(help = "Read task output after this cursor; use the last `next_cursor`")]
        #[arg(long, default_value_t = 0, requires = "task")]
        since: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    #[command(about = "Create a session; it runs no model")]
    Create {
        #[arg(help = "A title for the session in the web app")]
        #[arg(long)]
        title: Option<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum Mode {
    #[default]
    Read,
    Write,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("input").required(true).args(["command", "script_file", "write"])))]
struct ExecArgs {
    #[arg(help = "The session ID that `cloud session create` printed")]
    #[arg(long)]
    session: Uuid,
    #[arg(help = "A shell command to run in the cloud")]
    #[arg(long)]
    command: Option<String>,
    #[arg(help = "A local script whose bytes run in the cloud")]
    #[arg(long)]
    script_file: Option<PathBuf>,
    #[arg(help = "Resume an approved write by its ID; nothing else may change")]
    #[arg(long, conflicts_with_all = ["mode", "connection", "background", "reason", "request_id", "timeout"])]
    write: Option<Uuid>,
    #[arg(help = "read (the default) or write; a write waits for approval")]
    #[arg(long, value_enum)]
    mode: Option<Mode>,
    #[arg(help = "A Connection prefix the command needs. May be repeated")]
    #[arg(long)]
    connection: Vec<String>,
    #[arg(help = "Stop waiting after this many seconds")]
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=120))]
    timeout: u16,
    #[arg(help = "Return a task ID at once; read its output with `cloud status --task`")]
    #[arg(long)]
    background: bool,
    #[arg(help = "Why this write is needed, shown to the approver")]
    #[arg(long)]
    reason: Option<String>,
    #[arg(
        help = "Your own ID for a write, to find it again with `cloud status --writes`; one is generated when omitted"
    )]
    #[arg(long)]
    request_id: Option<Uuid>,
    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    json: bool,
}

pub async fn run(base_url: &str, workspace: Option<&str>, args: CloudArgs) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let (result, json) = dispatch(&client, args.command).await;
    match result {
        Ok(result) => match output::emit_cloud(&result, json) {
            Ok(()) => cloud_exit(&result),
            Err(error) => exit::report(&CtError::Transport(error)),
        },
        Err(error) => exit::report(&error),
    }
}

async fn dispatch(
    client: &CtClient,
    command: CloudCommand,
) -> (Result<CloudResult, CtError>, bool) {
    match command {
        CloudCommand::Session {
            command: SessionCommand::Create { title, json },
        } => {
            let cwd = std::env::current_dir().map_err(|error| CtError::Usage(error.to_string()));
            let result = match cwd {
                Ok(cwd) => {
                    client
                        .cloud_create_session(&cwd.to_string_lossy(), title.as_deref())
                        .await
                }
                Err(error) => Err(error),
            };
            (result, json)
        }
        CloudCommand::Connections { json } => (client.cloud_connections().await, json),
        CloudCommand::LoadSkill {
            session,
            connection,
            name,
            json,
        } => (
            client.cloud_load_skill(session, &connection, name).await,
            json,
        ),
        CloudCommand::ToolSearch {
            session,
            query,
            limit,
            json,
        } => (
            client
                .cloud_tool_search(session, query.join(" "), limit)
                .await,
            json,
        ),
        CloudCommand::Exec(args) => {
            let json = args.json;
            (execute(client, args).await, json)
        }
        CloudCommand::Status {
            session,
            task,
            write,
            writes,
            since,
            json,
        } => {
            let result = match (task, write, writes) {
                (Some(task), None, false) => client.cloud_task_status(session, &task, since).await,
                (None, Some(write), false) => client.cloud_write_status(session, write).await,
                (None, None, true) => client.cloud_writes(session).await,
                _ => Err(CtError::Usage(
                    "Select --task, --write, or --writes.".into(),
                )),
            };
            (result, json)
        }
    }
}

async fn execute(client: &CtClient, args: ExecArgs) -> Result<CloudResult, CtError> {
    const MAX_SCRIPT_BYTES: usize = 1_048_576;

    if let Some(write) = args.write {
        return client.cloud_run_write(args.session, write).await;
    }
    let script_bytes = match (args.command, args.script_file) {
        (Some(script), None) => script.into_bytes(),
        (None, Some(path)) => {
            let file = tokio::fs::File::open(&path)
                .await
                .map_err(|error| CtError::Usage(format!("Cannot read script file: {error}")))?;
            let mut script = Vec::new();
            use tokio::io::AsyncReadExt;
            file.take((MAX_SCRIPT_BYTES + 1) as u64)
                .read_to_end(&mut script)
                .await
                .map_err(|error| CtError::Usage(format!("Cannot read script file: {error}")))?;
            script
        }
        _ => return Err(CtError::Usage("Select --command or --script-file.".into())),
    };
    if script_bytes.len() > MAX_SCRIPT_BYTES {
        return Err(CtError::Usage("Use a script of at most 1 MiB.".into()));
    }
    let script = String::from_utf8(script_bytes)
        .map_err(|_| CtError::Usage("Save the script file as UTF-8 and try again.".into()))?;
    if script.trim().is_empty() {
        return Err(CtError::Usage(
            "Enter a command with --command or put one in the file passed to --script-file.".into(),
        ));
    }
    let write = matches!(args.mode.unwrap_or_default(), Mode::Write);
    if !write && (args.reason.is_some() || args.request_id.is_some()) {
        return Err(CtError::Usage(
            "--reason and --request-id require --mode write.".into(),
        ));
    }
    let reason = if write {
        Some(args.reason.ok_or_else(|| {
            CtError::Usage("Write requests require --reason describing the intended change.".into())
        })?)
    } else {
        None
    };
    let input = CloudExecutionInput {
        session: args.session,
        script,
        connections: args.connection,
        timeout: args.timeout,
        background: args.background,
    };
    if let Some(reason) = reason {
        let request_id = args.request_id.unwrap_or_else(Uuid::new_v4);
        eprintln!(
            "Write request {request_id}; retain it to reconcile an uncertain submission with cloud status --session {} --writes.",
            args.session
        );
        client.cloud_request_write(input, &reason, request_id).await
    } else {
        client.cloud_read(input).await
    }
}

fn cloud_exit(result: &CloudResult) -> ExitCode {
    match result.outcome() {
        cloudthinker_client::CloudOutcome::Success => ExitCode::Ok,
        cloudthinker_client::CloudOutcome::Failed => ExitCode::JobFailed,
        cloudthinker_client::CloudOutcome::Approval => ExitCode::ApprovalRequired,
    }
}
