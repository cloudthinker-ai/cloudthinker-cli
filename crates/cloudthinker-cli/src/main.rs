#[cfg(test)]
use assert_cmd as _;
#[cfg(test)]
use base64 as _;
#[cfg(test)]
use blake2 as _;
#[cfg(test)]
use predicates as _;
#[cfg(test)]
use ring as _;

mod commands;
mod engine;
mod infra_plan;
mod skill;
#[cfg(unix)]
mod worker;

use std::ffi::OsString;
use std::path::PathBuf;

use clap::parser::ValueSource;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use cloudthinker_client::OriginSource;
use cloudthinker_client::{
    APPROVALS_DEFAULT_LIMIT, APPROVALS_MAX_LIMIT, ApprovalKind, ApprovalListQuery,
    ConversationSearchMatchMode, ConversationSearchQuery, ConversationSearchTimeField,
    CyberFindingStatus, CyberIntensity, CyberSeverity, CyberTriageState, IncidentStatus,
    PolicyImportMode, PolicyImportOptions, RecommendationStatus,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum IntensityArg {
    Safe,
    Aggressive,
    Full,
    Ultra,
}

impl From<IntensityArg> for CyberIntensity {
    fn from(value: IntensityArg) -> Self {
        match value {
            IntensityArg::Safe => CyberIntensity::Safe,
            IntensityArg::Aggressive => CyberIntensity::Aggressive,
            IntensityArg::Full => CyberIntensity::Full,
            IntensityArg::Ultra => CyberIntensity::Ultra,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SearchTimeFieldArg {
    Created,
    Updated,
}

impl From<SearchTimeFieldArg> for ConversationSearchTimeField {
    fn from(value: SearchTimeFieldArg) -> Self {
        match value {
            SearchTimeFieldArg::Created => ConversationSearchTimeField::Created,
            SearchTimeFieldArg::Updated => ConversationSearchTimeField::Updated,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum IncidentStatusArg {
    Open,
    Acknowledged,
    Investigating,
    Identified,
    OnHold,
    NotFound,
    FalseAlarm,
    Resolved,
    AutoResolved,
}

impl From<IncidentStatusArg> for IncidentStatus {
    fn from(value: IncidentStatusArg) -> Self {
        match value {
            IncidentStatusArg::Open => IncidentStatus::Open,
            IncidentStatusArg::Acknowledged => IncidentStatus::Acknowledged,
            IncidentStatusArg::Investigating => IncidentStatus::Investigating,
            IncidentStatusArg::Identified => IncidentStatus::Identified,
            IncidentStatusArg::OnHold => IncidentStatus::OnHold,
            IncidentStatusArg::NotFound => IncidentStatus::NotFound,
            IncidentStatusArg::FalseAlarm => IncidentStatus::FalseAlarm,
            IncidentStatusArg::Resolved => IncidentStatus::Resolved,
            IncidentStatusArg::AutoResolved => IncidentStatus::AutoResolved,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ApprovalKindArg {
    AgentCliWrite,
    ChatToolCall,
    Subagent,
    RunbookExecution,
    #[value(name = "connection_exec_write", alias = "connection-exec-write")]
    ConnectionExecWrite,
}

impl From<ApprovalKindArg> for ApprovalKind {
    fn from(value: ApprovalKindArg) -> Self {
        match value {
            ApprovalKindArg::AgentCliWrite => ApprovalKind::AgentCliWrite,
            ApprovalKindArg::ChatToolCall => ApprovalKind::ChatToolCall,
            ApprovalKindArg::Subagent => ApprovalKind::Subagent,
            ApprovalKindArg::RunbookExecution => ApprovalKind::RunbookExecution,
            ApprovalKindArg::ConnectionExecWrite => ApprovalKind::ConnectionExecWrite,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RecommendationStatusArg {
    Pending,
    InProgress,
    Implemented,
    Ignored,
}

impl From<RecommendationStatusArg> for RecommendationStatus {
    fn from(value: RecommendationStatusArg) -> Self {
        match value {
            RecommendationStatusArg::Pending => RecommendationStatus::Pending,
            RecommendationStatusArg::InProgress => RecommendationStatus::InProgress,
            RecommendationStatusArg::Implemented => RecommendationStatus::Implemented,
            RecommendationStatusArg::Ignored => RecommendationStatus::Ignored,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FindingStatusArg {
    Confirmed,
    Fixed,
    Dismissed,
    NeedsVerification,
    Accepted,
}

impl From<FindingStatusArg> for CyberFindingStatus {
    fn from(value: FindingStatusArg) -> Self {
        match value {
            FindingStatusArg::Confirmed => CyberFindingStatus::Confirmed,
            FindingStatusArg::Fixed => CyberFindingStatus::Fixed,
            FindingStatusArg::Dismissed => CyberFindingStatus::Dismissed,
            FindingStatusArg::NeedsVerification => CyberFindingStatus::NeedsVerification,
            FindingStatusArg::Accepted => CyberFindingStatus::Accepted,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TriageStateArg {
    None,
    InProgress,
    AwaitingRetest,
}

impl From<TriageStateArg> for CyberTriageState {
    fn from(value: TriageStateArg) -> Self {
        match value {
            TriageStateArg::None => CyberTriageState::None,
            TriageStateArg::InProgress => CyberTriageState::InProgress,
            TriageStateArg::AwaitingRetest => CyberTriageState::AwaitingRetest,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SeverityArg {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl From<SeverityArg> for CyberSeverity {
    fn from(value: SeverityArg) -> Self {
        match value {
            SeverityArg::Critical => CyberSeverity::Critical,
            SeverityArg::High => CyberSeverity::High,
            SeverityArg::Medium => CyberSeverity::Medium,
            SeverityArg::Low => CyberSeverity::Low,
            SeverityArg::Info => CyberSeverity::Info,
        }
    }
}

use engine::exit::ExitCode;

const DEFAULT_BASE_URL: &str = cloudthinker_client::DEFAULT_BASE_URL;
const DEFAULT_TIMEOUT_SECS: u64 = 2400;
const CONNECTION_TEST_TIMEOUT_SECS: u64 = 300;
const CONNECT_WAIT_TIMEOUT_SECS: u64 = 900;

#[derive(Debug, Parser)]
#[command(
    name = "cloudthinker",
    version,
    about = "CloudThinker in your terminal: the agent, code review, Cyber pentests, and self-hosted sandboxes",
    disable_help_subcommand = true,
    after_help = "Get started:\n  cloudthinker login                  Sign in; over SSH it shows a short code instead of a browser\n  cloudthinker                        Start CloudThinker Agent in this folder\n  cloudthinker chat -p 'Check prod'   Ask CloudThinker Agent in the cloud; stdout gets only the answer\n  cloudthinker agent -p 'Explain src' Ask CloudThinker Agent about this folder, headless\n\nAgent guidance: cloudthinker --skill (then --skill <module> as needed)."
)]
struct Cli {
    #[arg(long, num_args = 0..=1, default_missing_value = "index", value_name = "MODULE",
        help = "Print the internal operating guide for AI agents and exit")]
    skill: Option<skill::Module>,

    #[arg(
        help = "CloudThinker address, for example https://app.cloudthinker.io. Defaults to the address of your last `login --url`, else https://app.cloudthinker.io"
    )]
    #[arg(long, env = cloudthinker_client::URL_ENV_VAR, global = true, value_name = "URL")]
    url: Option<String>,

    #[arg(help = "Use stored credentials for this workspace ID or exact name")]
    #[arg(long, env = commands::WORKSPACE_ENV_VAR, global = true)]
    workspace: Option<String>,

    #[arg(
        help = "Run a command that asks first without asking; required when no terminal can answer, such as in scripts and CI"
    )]
    #[arg(long, short = 'y', global = true)]
    yes: bool,

    #[arg(
        help = "Also print what the CLI logs to this terminal, for example while you work out why a command fails"
    )]
    #[arg(long, global = true)]
    verbose: bool,

    #[arg(
        long,
        value_enum,
        global = true,
        value_name = "FORMAT",
        help = "List output format: table (default on TTY), tsv (default when piped), csv, json, toon (token-efficient for agents), or id."
    )]
    format: Option<engine::render::OutputFormat>,

    #[arg(
        short = 'q',
        long,
        global = true,
        help = "Print only primary IDs or keys, one per line with no header; ideal for xargs and pipes."
    )]
    quiet: bool,

    #[arg(
        long = "no-header",
        global = true,
        help = "Omit the column header row in table, tsv, and csv list outputs."
    )]
    no_header: bool,

    #[arg(
        help = "Agent screen for a bare `cloudthinker`: fullscreen (the default) or regular, which keeps the chat in terminal scrollback"
    )]
    #[arg(long, value_name = "MODE", value_parser = ["fullscreen", "regular"])]
    tui_mode: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Args)]
struct ApiArgs {
    #[arg(help = "List every public operation with its command, name, method and permission")]
    #[arg(long, conflicts_with = "args")]
    list: bool,
    #[arg(help = "Print JSON on stdout")]
    #[arg(long)]
    json: bool,
    #[arg(
        help = "Check a public API spec file for command collisions with hand-made commands, then exit"
    )]
    #[arg(long, value_name = "FILE", hide = true, conflicts_with_all = ["list", "args"])]
    check: Option<std::path::PathBuf>,
    #[arg(
        help = "An operation name (resolve.incidents.list) or a method and path, then that operation's arguments"
    )]
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "OPERATION|METHOD PATH"
    )]
    args: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Start CloudThinker Agent in this folder; a bare `cloudthinker` does too")]
    Agent(AgentArgs),
    #[command(
        about = "Let another AI agent use your workspace's Connections; `cloudthinker --skill cloud` is its guide"
    )]
    #[command(hide = true)]
    Cloud(commands::cloud::CloudArgs),
    #[command(about = "Ask CloudThinker Agent in the cloud; it keeps running if you disconnect")]
    Chat(ChatArgs),
    #[command(about = "Review local changes or inspect a tracked review by its merge-request URL")]
    Review(ReviewArgs),
    #[command(about = "List incidents, or wait for one to be resolved; for on-call scripts and CI")]
    #[command(visible_alias = "incidents")]
    Incident(IncidentArgs),
    #[command(
        about = "List the approval requests that wait for you, or follow one until a person decides"
    )]
    #[command(visible_alias = "approval")]
    Approvals(ApprovalsArgs),
    #[command(about = "List cost and efficiency recommendations with their monthly savings")]
    #[command(visible_aliases = ["recommendation", "rec"])]
    Recommendations(RecommendationsArgs),
    #[command(
        about = "List your workspace's Connections, check their tests, retry or disconnect one, or open the page to add one"
    )]
    #[command(visible_aliases = ["connection", "conn"])]
    Connections(ConnectionsArgs),
    #[command(about = "Discover workspace agents and custom agents available for chat selection.")]
    Agents(AgentsArgs),
    #[command(
        about = "List the workspaces you can access in your current login's organization.",
        visible_alias = "workspaces"
    )]
    Workspace(WorkspaceArgs),
    #[command(about = "Export your workspace Policy, preview an import, or explicitly apply it.")]
    Policy(PolicyArgs),
    #[command(
        about = "List, set, import, or delete Personal and Shared Vault keys in your workspace."
    )]
    Vault(VaultArgs),
    #[command(
        about = "List, inspect, trigger, watch, pause, resume, or delete workspace Automations.",
        visible_alias = "automations"
    )]
    Automation(AutomationArgs),
    #[command(
        about = "Open your active CloudThinker workspace or a specific page in your browser."
    )]
    Open(OpenArgs),
    #[command(
        about = "Log in. Over SSH or without a display, it shows a short code instead of a browser"
    )]
    Login(LoginArgs),
    #[command(about = "Log out and clear stored credentials")]
    Logout(LogoutArgs),
    #[command(about = "Show which account and workspace you are signed in as, checked live")]
    Whoami {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Diagnose this machine: login, API access, Connections, the agent, releases, terminal, and install paths",
        long_about = "Read the server address and its source, the selected credential source, the signed-in account and workspace, API reachability, and up to 20 recorded Connection test snapshots. Also read the installed agent version, the skills the agent will load, the newest release on your update channel (stable on app.cloudthinker.io, dev elsewhere; skipped when offline), what your terminal supports from its environment, AGENTS.md or CLAUDE.md in this folder, and every install path with the steps to remove CloudThinker. No provider test, retry, repair, browser, login, or model is started.\n\nStored credentials may refresh through the normal guarded authentication flow. Doctor does not inspect or migrate legacy keyring logins. If compatible file credentials are absent, run cloudthinker whoami to inspect or migrate an older login before signing in again. Workspace selection never changes the active login.\n\nRequests use a 3-second timeout, credential locks wait up to 1 second, and Connection reads share a 15-second budget with concurrency 4. Network work is budgeted to finish within 70 seconds; local filesystem stalls are outside this bound. A recorded success can come from persisted Connection status and is not a fresh provider test. Server version compatibility is not checked. A CLOUDTHINKER_URL that differs from the default saved by login --url warns.\n\nStatuses: healthy, warn, error, skipped, unknown. Pending tests and no installed Connections warn without failing. Unknown phases or omitted snapshots fail with exit 1. Exits retain the CLI contract: 0 success/warnings, 1 failed/incomplete checks or transport errors, 2 invalid selection/request, 3 authentication/permission, 4 an explicit diagnostic deadline, 130 interrupted Connection reads.\n\nSomething broke? Run doctor --report to see exactly what would be sent (your last crash, these checks and your --message, with no tokens, environment values, paths or names), then answer y to send it; the recent log goes only if you also say y to that. --out <FILE> saves the report for you to share with CloudThinker support (or your install administrator on a self-hosted install) instead.\n\nWant it fixed? Run doctor --fix to start a coding agent on this machine (CloudThinker Agent first, then the first installed of Claude Code, Codex, Gemini CLI, GitHub Copilot CLI, OpenCode, Pi, Droid, Antigravity and Kiro; pick one with --agent) with these checks, your last crash and a fix playbook. It asks what went wrong, investigates, runs fixes only after you say yes, and ends with doctor --report when it cannot fix the problem. The session files go to doctor-fix/<time>/ in the CloudThinker settings folder, with your home folder, tokens and environment values removed. --print prints the playbook and facts to paste into any agent instead. Crash reports send by themselves; turn that off with cloudthinker config set reports.auto false, or set CLOUDTHINKER_CLI_NO_REPORTS=1 to never send any."
    )]
    Doctor {
        #[arg(
            long,
            help = "Print one diagnostic JSON object on stdout, including failed checks and the exit code"
        )]
        json: bool,
        #[command(flatten)]
        report: commands::doctor::ReportArgs,
        #[command(flatten)]
        fix: commands::doctor_fix::FixArgs,
    },
    #[command(about = "List or switch the workspace logins saved on this machine")]
    Auth(AuthArgs),
    #[command(
        about = "Show or change CLI settings, such as whether crash reports send by themselves"
    )]
    Config(commands::config::ConfigArgs),
    #[command(about = "Cyber Apps, domains, runs, and findings; ask the agent to start a pentest")]
    Cyber(CyberArgs),
    #[command(about = "Call any CloudThinker public API operation by name, or by method and path")]
    #[command(
        after_help = "Examples:\n  cloudthinker api --list\n  cloudthinker api resolve.incidents.list --status OPEN\n  cloudthinker api GET \"/v1/workspaces/$WORKSPACE_ID/resolve/incidents\" --query status=OPEN\n  cloudthinker api resolve.incidents.update --help\n\nSet WORKSPACE_ID to your workspace ID before running the GET example.\n\nPublic API commands also run as cloudthinker <module> <resource> <verb>, for example cloudthinker resolve incidents list --all. An operation the server marks for confirmation, such as a delete, asks [y/N] on a terminal; pass --yes to skip the question, and without a terminal it refuses unless --yes is given (exit 2)."
    )]
    Api(ApiArgs),
    #[command(external_subcommand)]
    Public(Vec<String>),
    #[command(about = "Prepare Terraform plans for Infra")]
    Infra(commands::infra::InfraArgs),
    #[command(about = "Run the worker on this machine and manage self-hosted sandboxes")]
    Worker(commands::worker::WorkerArgs),
    #[command(
        about = "Run the agent on a remote machine over SSH; it keeps running when the connection drops"
    )]
    Remote(commands::remote::RemoteArgs),
    #[command(
        about = "Relay one SSH connection to the remote agent host; started by `cloudthinker remote`"
    )]
    #[command(hide = true)]
    RemoteBridge(commands::remote::RemoteSideArgs),
    #[command(
        about = "Keep a remote agent running across SSH connections; started by `remote-bridge`"
    )]
    #[command(hide = true)]
    RemoteHost(commands::remote::RemoteSideArgs),
    #[command(
        about = "Update `cloudthinker` to the latest GitHub release, or to the one `--version` names"
    )]
    Update(UpdateArgs),
    #[command(about = "Print a shell completion script")]
    #[command(
        after_help = "Examples:\n  cloudthinker completion bash > ~/.local/share/bash-completion/completions/cloudthinker\n  cloudthinker completion zsh > \"${fpath[1]}/_cloudthinker\"\n  cloudthinker completion fish > ~/.config/fish/completions/cloudthinker.fish\n  cloudthinker completion powershell | Out-String | Invoke-Expression  (add the line to $PROFILE to keep it)"
    )]
    Completion {
        #[arg(help = "The shell to print the script for")]
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Debug, Args)]
#[command(
    trailing_var_arg = true,
    allow_hyphen_values = true,
    disable_help_flag = true
)]
struct AgentArgs {
    #[arg(help = "Arguments passed to the local agent verbatim")]
    #[arg(value_name = "AGENT_ARGS")]
    args: Vec<OsString>,
}

#[derive(Debug, Args)]
struct LoginArgs {
    #[arg(
        help = "Sign in with a short code you enter in any browser, for SSH or a machine without one"
    )]
    #[arg(long)]
    device_auth: bool,

    #[arg(help = "Print the sign-in URL without opening a browser")]
    #[arg(long, hide = true)]
    no_browser: bool,

    #[arg(
        help = "Read a workspace API token (ct_sat_... or ct_wit_...) from stdin instead of signing in; for CI and scripts"
    )]
    #[arg(long, conflicts_with_all = ["device_auth", "no_browser"])]
    token: bool,

    #[arg(
        long = "scope",
        value_name = "SCOPE",
        help = "Request an additional destructive CLI scope (e.g. vault:delete, connections:delete)."
    )]
    scopes: Vec<String>,
}

#[derive(Debug, Args)]
struct AuthArgs {
    #[command(subcommand)]
    command: AuthSub,
}

#[derive(Debug, Subcommand)]
enum AuthSub {
    #[command(about = "Log in (alias for `cloudthinker login`).")]
    Login(LoginArgs),
    #[command(about = "Log out and clear stored credentials (alias for `cloudthinker logout`).")]
    Logout(LogoutArgs),
    #[command(
        about = "Print the current access token for a tool that shells out for a bearer; it is a secret"
    )]
    Token,
    #[command(
        about = "List the workspace logins saved on this machine and mark the active one; `whoami` checks it live"
    )]
    #[command(visible_aliases = ["list", "ls"])]
    Status {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Make a stored workspace login the active one for this host")]
    Switch {
        #[arg(help = "Workspace ID or exact name")]
        workspace: String,
    },
    #[command(
        about = "Re-authenticate in your browser to add or reset CLI step-up scopes (e.g. vault:delete)."
    )]
    Refresh {
        #[arg(
            long = "scope",
            value_name = "SCOPE",
            help = "Step-up scope to approve in your browser (vault:delete or connections:delete)."
        )]
        scopes: Vec<String>,
        #[arg(
            long,
            help = "Drop all step-up scopes and return to the default safe CLI scope."
        )]
        reset_scopes: bool,
        #[arg(
            long,
            help = "Use the headless device-code flow instead of opening a local browser callback."
        )]
        device_auth: bool,
        #[arg(
            long,
            hide = true,
            help = "Print the consent URL instead of opening a browser."
        )]
        no_browser: bool,
    },
}

#[derive(Debug, Args)]
struct LogoutArgs {
    #[arg(help = "Clear every stored workspace credential for this host")]
    #[arg(long)]
    all: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum WhenBusyArg {
    Steer,
    Fail,
}

impl From<WhenBusyArg> for cloudthinker_client::WhenBusy {
    fn from(value: WhenBusyArg) -> Self {
        match value {
            WhenBusyArg::Steer => Self::Steer,
            WhenBusyArg::Fail => Self::Fail,
        }
    }
}

#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Examples:\n  cloudthinker chat -p 'Check production health'\n  cloudthinker chat -p 'Explain this crash' -f error.log --stream\n  kubectl logs deploy/api --tail 200 | cloudthinker chat -p 'Why does this crash?'\n  cloudthinker chat -p - < prompt.md\n  cloudthinker chat -p 'Now inspect the database' --continue <run-or-conversation-uuid>\n  cloudthinker chat -p 'Start an audit' --no-wait --json\n  cloudthinker chat status <run-uuid> --wait\n  cloudthinker chat ls --limit 10\n  cloudthinker chat search 'lifecycle policy'"
)]
struct ChatArgs {
    #[command(subcommand)]
    command: Option<ChatSub>,

    #[arg(
        help = "Prompt to send to CloudThinker Agent in the cloud. `-` reads the prompt from stdin; other piped stdin is added to the prompt"
    )]
    #[arg(short = 'p', long = "prompt")]
    prompt: Option<String>,

    #[arg(
        short = 'f',
        long = "file",
        value_name = "PATH",
        help = "Attach a local UTF-8 text file to the prompt. Repeat for multiple files."
    )]
    files: Vec<std::path::PathBuf>,

    #[arg(help = "Continue the conversation identified by a run or conversation UUID")]
    #[arg(long = "continue", value_name = "UUID")]
    continue_id: Option<Uuid>,

    #[arg(
        long,
        value_enum,
        requires = "continue_id",
        default_value_t = WhenBusyArg::Steer,
        help = "When a reply is already running in that conversation: `steer` adds your message to it, `fail` stops with `conversation_busy`"
    )]
    when_busy: WhenBusyArg,

    #[arg(
        long = "agent",
        value_name = "UUID_OR_ALIAS",
        help = "Use an authorized custom agent UUID or alias from `cloudthinker agents ls` for this turn."
    )]
    agent: Option<String>,

    #[arg(help = "Return immediately after submission instead of polling the run")]
    #[arg(long)]
    no_wait: bool,

    #[arg(
        long,
        conflicts_with = "no_wait",
        help = "Stream tool progress and answer text live while waiting for the run."
    )]
    stream: bool,

    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    json: bool,

    #[arg(help = "Stop waiting after this many seconds (the run continues server-side)")]
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    timeout: u64,
}

#[derive(Debug, Subcommand)]
enum ChatSub {
    #[command(
        about = "Inspect persisted conversation messages, tool metadata, failures and usage.",
        long_about = "Inspect a bounded persisted snapshot of a conversation you can view in the selected workspace. Tool arguments, output and thinking are excluded, and only the most recent messages are returned, so this is not a complete record. Mirrored Agent CLI sessions are unsupported. Completion does not establish tool success; missing usage stays unknown."
    )]
    Trace {
        #[arg(help = "Conversation UUID, rather than a run UUID.")]
        conversation_id: Uuid,
        #[arg(long, default_value_t = cloudthinker_client::TRACE_MAX_MESSAGES, value_parser = clap::value_parser!(u64).range(1..=cloudthinker_client::TRACE_MAX_MESSAGES), help = "Maximum recent source messages to inspect; the full source must fit the read budget.")]
        limit: u64,
        #[arg(
            long,
            help = "Print one JSON snapshot with explicit truncation metadata."
        )]
        json: bool,
    },
    #[command(
        about = "Search prior conversations in the selected workspace by text, regex or fuzzy match.",
        long_about = "Search prior conversations you can view in the selected workspace. Only conversation titles, message text, tool names, tool inputs, tool outputs and attachment names are searched; JSON keys, IDs, thinking, hidden prompts and attachment contents are not. Matching ignores case and never runs shell syntax. By default the query is exact literal text. --regex reads it as a Python regular expression, and --fuzzy finds approximate text whose similarity score (0 to 100) reaches --min-score. Each match shows the conversation title, full UUID, a redacted excerpt and a web link. The command starts no agent run or model call. Output always states whether the search was complete, stopped at --limit, or partial; a partial search with no matches exits 1 because it does not prove absence.",
        after_help = "Examples:\n  cloudthinker chat search 'lifecycle policy'\n  cloudthinker chat search OOMKilled --since 2026-10-01 --type rca --limit 20\n  cloudthinker chat search --regex 'eks-[0-9]+'\n  cloudthinker chat search --fuzzy 'kubernets upgrade' --min-score 80\n  cloudthinker chat search 'timeout' --json\n  cloudthinker chat search 'timeout' --cursor <next_cursor>\n  cloudthinker chat search -- '--force'"
    )]
    Search {
        #[arg(
            value_name = "QUERY",
            help = "Text to find, at most 200 characters. Literal unless --regex or --fuzzy is set. Put `--` before text that starts with a dash."
        )]
        query: String,
        #[arg(
            long,
            conflicts_with = "fuzzy",
            help = "Read QUERY as a Python regular expression. ^ and $ match at each line inside a field. An invalid pattern exits 2."
        )]
        regex: bool,
        #[arg(
            long,
            help = "Find approximate text, such as a typo, by string similarity. This is not semantic search."
        )]
        fuzzy: bool,
        #[arg(
            long = "min-score",
            value_name = "SCORE",
            requires = "fuzzy",
            value_parser = clap::value_parser!(u64).range(cloudthinker_client::CONVERSATION_SEARCH_FUZZY_MIN_SCORE..=cloudthinker_client::CONVERSATION_SEARCH_FUZZY_MAX_SCORE),
            help = "Lowest similarity score, 60 through 100, that counts as a fuzzy match. Default 85."
        )]
        min_score: Option<u64>,
        #[arg(
            long,
            default_value_t = cloudthinker_client::CONVERSATION_SEARCH_DEFAULT_LIMIT,
            value_parser = clap::value_parser!(u64).range(1..=cloudthinker_client::CONVERSATION_SEARCH_MAX_LIMIT),
            help = "Maximum matching conversations to show, 1 through 50."
        )]
        limit: u64,
        #[arg(
            long,
            value_name = "DATE",
            help = "Only conversations at or after this date: YYYY-MM-DD in the server search timezone, or a datetime with Z or an offset."
        )]
        since: Option<String>,
        #[arg(
            long,
            value_name = "DATE",
            help = "Only conversations before this date, in the same formats as --since."
        )]
        until: Option<String>,
        #[arg(
            long = "time-field",
            value_enum,
            default_value_t = SearchTimeFieldArg::Updated,
            help = "Which conversation time --since and --until compare."
        )]
        time_field: SearchTimeFieldArg,
        #[arg(
            long = "type",
            value_name = "TYPE",
            help = "Only search this conversation type, such as chat, headless or rca. Repeat for more types."
        )]
        types: Vec<String>,
        #[arg(
            long,
            value_name = "TOKEN",
            help = "Continue a partial search with the next_cursor it printed. Keep the same query and filters."
        )]
        cursor: Option<String>,
        #[arg(
            long,
            help = "Print one JSON result with hits, coverage status, reasons and next_cursor."
        )]
        json: bool,
    },
    #[command(about = "Show the status (and answer, if finished) of a run")]
    Status {
        #[arg(help = "The run id returned by a previous `chat -p`")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
        #[arg(help = "Poll until the run reaches a terminal state")]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds (the run continues server-side)")]
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
    },
    #[command(
        about = "Decline the action a run waits on, and tell the agent what to do instead",
        after_help = "Example:\n  cloudthinker chat decline <run-uuid> --reason 'Use the connected database. Do not read any password.'"
    )]
    Decline {
        #[arg(help = "The run id of a run that waits for approval.")]
        run_id: Uuid,
        #[arg(
            long,
            value_name = "TEXT",
            help = "What the agent should do instead. It reads this as your next message."
        )]
        reason: Option<String>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "List recent headless runs in the selected workspace")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Only show runs in this conversation")]
        #[arg(long)]
        conversation: Option<Uuid>,
        #[arg(help = "Maximum number of runs to show")]
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=50))]
        limit: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Examples:\n  cloudthinker review\n  cloudthinker review --base origin/develop\n  cloudthinker review setup\n  cloudthinker review doctor\n  cloudthinker review --json --timeout 300\n  cloudthinker review --base origin/main --fail-on high\n  cloudthinker review --no-upload\n  cloudthinker review status <MR_URL> --json"
)]
struct ReviewArgs {
    #[command(subcommand)]
    command: Option<ReviewSub>,

    #[arg(help = "Review changes since the merge base with this ref, including dirty edits")]
    #[arg(long)]
    base: Option<String>,

    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    json: bool,

    #[arg(
        help = "Stop the local review after this many seconds in total, across every part of the diff"
    )]
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS, value_parser = clap::value_parser!(u64).range(1..=7200))]
    timeout: u64,

    #[arg(help = "Exit 6 when a finding has this severity or a worse one")]
    #[arg(long, value_enum, value_name = "SEVERITY")]
    fail_on: Option<commands::review::FailOn>,

    #[arg(
        help = "Keep the findings on this machine instead of sending them to CloudThinker for the pull request review"
    )]
    #[arg(long)]
    no_upload: bool,
}

#[derive(Debug, Args)]
struct CyberArgs {
    #[command(subcommand)]
    command: CyberSub,
}

#[derive(Debug, Args)]
struct CyberConfigArgs {
    #[command(subcommand)]
    command: CyberConfigSub,
}

#[derive(Debug, Args)]
struct CyberAppArgs {
    #[command(subcommand)]
    command: CyberAppSub,
}

#[derive(Debug, Subcommand)]
enum CyberAppSub {
    #[command(about = "List Apps visible in the selected workspace")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct CyberDomainArgs {
    #[command(subcommand)]
    command: CyberDomainSub,
}

#[derive(Debug, Subcommand)]
enum CyberDomainSub {
    #[command(about = "List workspace domains and their ownership proof")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Add a domain to prove ownership of")]
    Add {
        #[arg(help = "The domain name, for example example.com")]
        domain: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Re-check a domain's ownership proof")]
    Verify {
        #[arg(help = "The domain ID that `cyber domain ls` prints")]
        domain_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CyberConfigSub {
    #[command(about = "Print the resolved project-over-user configuration")]
    Show {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Print one resolved setting")]
    Get {
        #[arg(help = "The setting name, for example target")]
        key: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Set one project setting, or a user default with --user")]
    Set {
        #[arg(help = "The setting name, for example target")]
        key: String,
        #[arg(help = "The new value")]
        value: String,
        #[arg(help = "Save it as your default for every project instead of this project only")]
        #[arg(long)]
        user: bool,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct CyberRunArgs {
    #[command(subcommand)]
    command: CyberRunSub,
}

#[derive(Debug, Subcommand)]
enum CyberRunSub {
    #[command(
        hide = true,
        about = "Save a joined pass and read continuation or report readiness"
    )]
    Checkpoint {
        #[arg(help = "The local pentest run ID")]
        run_id: Uuid,
        #[arg(
            long,
            value_name = "FILE",
            help = "JSON checkpoint request with generation and verification evidence"
        )]
        input: std::path::PathBuf,
        #[arg(long, help = "Print the checkpoint result as JSON")]
        json: bool,
    },
    #[command(
        about = "Resolve or create an App, check setup, start a local run, and attach this agent session"
    )]
    #[command(hide = true)]
    Open(commands::cyber::RunOpenArgs),
    #[command(about = "Start a local run for an App without attaching an agent session")]
    #[command(hide = true)]
    Launch {
        #[arg(help = "The App ID; `cyber app ls` lists them")]
        app_id: Uuid,
        #[arg(help = "How far a probe may push. Mode and scan-focus are derived, not set")]
        #[arg(long, value_enum)]
        intensity: Option<IntensityArg>,
        #[command(flatten)]
        scope: commands::cyber::RunScopeOptions,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Attach an agent session to a local run and print the run brief")]
    #[command(hide = true)]
    Bind {
        #[arg(help = "The run ID that `cyber run launch` printed")]
        run_id: Uuid,
        #[arg(help = "The agent session's conversation ID")]
        conversation_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Show a run's state, host, agent session, and finding counts; --wait follows it to the end"
    )]
    Status {
        #[arg(help = "The pentest run's ID")]
        run_id: Uuid,
        #[arg(help = "Poll until the run reaches a terminal state")]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds (the run continues server-side)")]
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Stop a running pentest")]
    Cancel {
        #[arg(help = "The pentest run's ID")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Close a finished run as succeeded or failed; the first close wins")]
    #[command(hide = true)]
    Settle {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Settle as failed instead of succeeded")]
        #[arg(long)]
        failed: bool,
        #[arg(help = "A short closing note recorded with the settlement (max 2000 chars)")]
        #[arg(long, value_name = "TEXT")]
        message: Option<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Replay the agent transcript of a local run")]
    #[command(hide = true)]
    Session {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Upload text files or binary artifacts as the run's evidence")]
    #[command(hide = true)]
    Evidence {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Evidence files to upload, by path (relative paths upload under that name)")]
        #[arg(value_name = "FILE", num_args = 1..)]
        paths: Vec<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CyberSub {
    #[command(about = "Crawl the run's target from this machine to map its attack surface")]
    #[command(hide = true)]
    Discover {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Stop after this many URLs")]
        #[arg(long, default_value_t = 5000, value_parser = clap::value_parser!(u64).range(1..=20000))]
        max_urls: u64,
        #[arg(help = "Stop after this many seconds")]
        #[arg(long, default_value_t = 720, value_parser = clap::value_parser!(u64).range(1..=720))]
        timeout: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "The Apps this workspace tests")]
    App(CyberAppArgs),
    #[command(about = "Prove you own a domain before testing it")]
    Domain(CyberDomainArgs),
    #[command(about = "Check or stop a pentest run on this machine")]
    Run(CyberRunArgs),
    #[command(about = "The run's probe plan and its coverage; the agent drives these")]
    #[command(hide = true)]
    Probe(CyberProbeArgs),
    #[command(about = "List, read, or export an App's findings")]
    Finding(CyberFindingArgs),
    #[command(about = "Download an App's findings and surface for a local run")]
    #[command(hide = true)]
    Memory(CyberMemoryArgs),
    #[command(about = "Read or change Cyber settings for this project or as your default")]
    Config(CyberConfigArgs),
    #[command(
        about = "Check this machine is ready to run a pentest; `--fix` installs missing tools"
    )]
    Doctor {
        #[arg(help = "Download every missing or outdated pinned tool for this platform")]
        #[arg(long)]
        fix: bool,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Start a local security pentest against a reachable web or API target.")]
    Pentest {
        #[arg(help = "Target URL (http:// or https://).")]
        target: String,
        #[arg(
            long,
            value_enum,
            default_value_t = commands::cyber_pentest::PentestMode::Aggressive,
            help = "Testing depth and HTTP method policy (safe, aggressive, full, ultra, fortress)."
        )]
        mode: commands::cyber_pentest::PentestMode,
        #[arg(
            long,
            value_parser = clap::value_parser!(u8).range(1..=16),
            help = "Number of teammate worktrees to prepare (fortress mode only; defaults to 3)."
        )]
        teammates: Option<u8>,
        #[arg(long, help = "Run UUID (generated automatically if omitted).")]
        run_id: Option<Uuid>,
        #[arg(long, help = "Directory to store the local investigation history.")]
        state_dir: Option<std::path::PathBuf>,
        #[arg(long, help = "Source repository path for white-box analysis.")]
        repo: Option<std::path::PathBuf>,
        #[arg(
            long,
            help = "Run the agent non-interactively and print the final summary."
        )]
        headless: bool,
        #[arg(
            long,
            help = "Prepare the local investigation workspace and print the launch plan without starting the agent."
        )]
        dry_run: bool,
        #[arg(
            long,
            help = "Print JSON on stdout instead of text (requires --headless or --dry-run)."
        )]
        json: bool,
    },
    #[command(
        hide = true,
        about = "Manage local Git investigation worktrees, safety hooks, blobs, and board state."
    )]
    Git(CyberGitArgs),
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Args)]
struct CyberGitArgs {
    #[command(subcommand)]
    command: CyberGitSub,
}

#[derive(Debug, Subcommand)]
enum CyberGitSub {
    #[command(about = "Initialize repository/hooks and attach a peer worktree.")]
    Join {
        #[arg(
            long,
            help = "Peer Git root directory (defaults to CYBER_GIT_ROOT or cwd)."
        )]
        root: Option<std::path::PathBuf>,
        #[arg(
            long,
            help = "Worker identifier (defaults to CYBER_GIT_WORKER or 'lead')."
        )]
        worker: Option<String>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        name = "blob-put",
        about = "Offload binary or >256 KiB artifacts to content-addressed blob storage."
    )]
    BlobPut {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Path to the regular file to offload.")]
        file: std::path::PathBuf,
        #[arg(
            long,
            default_value = "application/octet-stream",
            help = "Artifact media type."
        )]
        media_type: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Sweep and merge unmerged worker/* branches into main.")]
    Integrate {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Restrict integration to one worker.")]
        worker: Option<String>,
        #[arg(long, help = "Integrate one specific commit SHA.")]
        commit: Option<String>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Restore main and projections from a recovery bundle.")]
    Restore {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Path to latest.bundle.")]
        bundle: std::path::PathBuf,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Print the auto-generated main:BOARD.md investigation board.")]
    Board {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Inspect deduplicated finding clusters and global novelty Momentum.")]
    Clusters {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        name = "check-novelty",
        about = "Check whether an (endpoint, vuln_class, auth_context) probe is novel before executing."
    )]
    CheckNovelty {
        #[arg(long, help = "Peer Git root directory.")]
        root: Option<std::path::PathBuf>,
        #[arg(long, help = "Endpoint URL or method+path to check.")]
        endpoint: String,
        #[arg(long, help = "Vulnerability class or CWE identifier.")]
        vuln_class: String,
        #[arg(
            long,
            default_value = "anon",
            help = "Auth context label (default: anon)."
        )]
        auth_context: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(hide = true, about = "Internal managed Git hook entrypoint.")]
    Hook {
        #[arg(help = "Hook name (pre-commit or post-commit).")]
        name: String,
    },
}

#[derive(Debug, Args)]
struct CyberMemoryArgs {
    #[command(subcommand)]
    command: CyberMemorySub,
}

#[derive(Debug, Subcommand)]
enum CyberMemorySub {
    #[command(about = "Download an App's findings, surface, and optional context files")]
    Pull {
        #[arg(help = "The App ID; `cyber app ls` lists them")]
        app_id: Uuid,
        #[arg(help = "The directory to write into")]
        #[arg(long, required = true)]
        output: PathBuf,
        #[arg(help = "Download non-credential App context documents into the output directory")]
        #[arg(long)]
        include_context: bool,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct CyberProbeArgs {
    #[command(subcommand)]
    command: CyberProbeSub,
}

#[derive(Debug, Subcommand)]
enum CyberProbeSub {
    #[command(about = "Print the run's probe plan")]
    Plan {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Run the probe plan from this machine and report the results")]
    Exec {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Probe selected rows; omit to probe all executable rows")]
        #[arg(long, value_delimiter = ',')]
        rows: Vec<String>,
        #[arg(help = "Identity role from [cyber.auth], or `anonymous` for no auth header")]
        #[arg(long)]
        identity: Option<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show which plan rows are covered and whether the run may finish")]
    Coverage {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show the attack surface, to plan parallel work")]
    Surface {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Group plan rows for parallel work")]
    Partition {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "Themes doc as JSON, or `@path` to a JSON file. Omit for surface only")]
        #[arg(long)]
        themes: Option<String>,
        #[arg(help = "Put at most this many plan rows in one group")]
        #[arg(long)]
        max_rows_per_shard: Option<i64>,
        #[arg(help = "Group only rows with this coverage status")]
        #[arg(long)]
        only_status: Option<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Report a reasoned observation for one or more plan rows")]
    Ingest {
        #[arg(help = "The run ID that `cyber run open` printed")]
        run_id: Uuid,
        #[arg(help = "The plan ID that `cyber probe plan` printed")]
        plan_id: String,
        #[arg(help = "The plan rows this observation closes (comma-separated row_ids)")]
        #[arg(long = "row", value_delimiter = ',')]
        rows: Vec<String>,
        #[arg(help = "Coverage status, e.g. covered, candidate, blocked, skipped_with_reason")]
        #[arg(long)]
        status: String,
        #[arg(help = "Why this status; required for candidate, blocked, skipped_with_reason")]
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(help = "A ref to the evidence backing the observation")]
        #[arg(long, default_value = "")]
        evidence: String,
        #[arg(help = "The worker that examined the rows")]
        #[arg(long, default_value = "cloudthinker-cli")]
        worker: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct CyberFindingArgs {
    #[command(subcommand)]
    command: CyberFindingSub,
}

#[derive(Debug, Subcommand)]
enum CyberFindingSub {
    #[command(about = "List an App's findings")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "The App ID; `cyber app ls` lists them")]
        app_id: Uuid,
        #[arg(help = "The page to show, from 1")]
        #[arg(long, default_value_t = 1)]
        page: u64,
        #[arg(help = "How many findings one page holds")]
        #[arg(long, default_value_t = 50)]
        take: u64,
        #[arg(help = "Keep only findings on this agent-owned status")]
        #[arg(long, value_enum)]
        status: Option<FindingStatusArg>,
        #[arg(help = "Keep only findings at this human triage state")]
        #[arg(long, value_enum)]
        triage: Option<TriageStateArg>,
        #[arg(help = "Keep only findings at this severity")]
        #[arg(long, value_enum)]
        severity: Option<SeverityArg>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show one finding")]
    Get {
        #[arg(help = "The finding ID that `cyber finding ls` prints")]
        finding_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Export an App's findings as a PDF report, or one finding with --finding-id")]
    Export {
        #[arg(help = "The App ID; `cyber app ls` lists them")]
        app_id: Uuid,
        #[arg(help = "Export only this finding")]
        #[arg(long)]
        finding_id: Option<Uuid>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ReviewSub {
    #[command(about = "Start or resume Loupe setup on a shared Worker")]
    Setup {
        #[arg(
            long,
            help = "Shared Worker name or ID; optional when only one is available."
        )]
        worker: Option<String>,
    },
    #[command(about = "Check Worker prerequisites and optional repository setup observations")]
    Doctor {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
        #[arg(
            long,
            help = "Shared Worker ID; defaults to the saved workspace Worker."
        )]
        worker: Option<Uuid>,
        #[arg(long, requires_all = ["worker", "provider", "repository"], help = "Review Connection ID for the repository.")]
        connection: Option<Uuid>,
        #[arg(long, requires_all = ["worker", "connection", "repository"], help = "Code host: gitlab, github, bitbucket, azure_devops or aws_codecommit.")]
        provider: Option<String>,
        #[arg(long, requires_all = ["worker", "connection", "provider"], help = "Exact repository path configured in Review.")]
        repository: Option<String>,
    },
    #[command(about = "Show the current review status and recent attempts")]
    Status {
        #[arg(help = "The GitLab/GitHub merge-request URL")]
        mr_url: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "List a review's findings, worst-severity first, or read one finding by its ID"
    )]
    Findings {
        #[arg(help = "The GitLab/GitHub merge-request URL, or a finding ID")]
        #[arg(value_name = "MR_URL|FINDING_ID")]
        mr_url: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Poll a review until it reaches a terminal state")]
    Watch {
        #[arg(help = "The GitLab/GitHub merge-request URL")]
        mr_url: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
        #[arg(help = "Stop waiting after this many seconds (the review continues server-side)")]
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(
            help = "Exit 6 when the finished review has a finding of this severity or a worse one"
        )]
        #[arg(long, value_enum, value_name = "SEVERITY")]
        fail_on: Option<commands::review::FailOn>,
    },
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker approvals list\n  cloudthinker approvals list --kind runbook-execution --json\n  cloudthinker approvals watch <REQUEST_ID> --timeout 1800 --json\n\nApprove or decline in CloudThinker: each request carries its web link (url).\n\nExit codes for watch: 0 once a person approves; 1 when the request is declined, expired, or superseded, or no request has that ID; 4 on timeout; 130 when you stop watching (the request stays open)."
)]
struct ApprovalsArgs {
    #[command(subcommand)]
    command: ApprovalsSub,
}

#[derive(Debug, Subcommand)]
enum ApprovalsSub {
    #[command(about = "List the pending approval requests you can answer, oldest first")]
    #[command(visible_alias = "ls")]
    List {
        #[arg(help = "Only show requests of this kind; repeat to allow several")]
        #[arg(long, value_enum)]
        kind: Vec<ApprovalKindArg>,
        #[arg(help = "Maximum number of requests on this page")]
        #[arg(long, default_value_t = APPROVALS_DEFAULT_LIMIT, value_parser = clap::value_parser!(u64).range(1..=APPROVALS_MAX_LIMIT))]
        limit: u64,
        #[arg(
            help = "Show the next page: the next_cursor value from the previous page, with the same filters"
        )]
        #[arg(long)]
        cursor: Option<String>,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Follow one approval request until it is approved, declined, expired, or superseded"
    )]
    Watch {
        #[arg(help = "The request ID shown by `approvals list`")]
        request_id: Uuid,
        #[arg(
            help = "Print one JSON object per line on stdout: the first state, then the decided state"
        )]
        #[arg(long)]
        json: bool,
        #[arg(help = "Stop watching after this many seconds (the request stays open)")]
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(help = "Seconds between checks")]
        #[arg(long, default_value_t = commands::approvals::DEFAULT_POLL_SECS, value_parser = clap::value_parser!(u64).range(commands::approvals::MIN_POLL_SECS..=commands::approvals::MAX_POLL_SECS))]
        interval: u64,
    },
    #[command(about = "Approve a pending approval request as yourself.")]
    Approve {
        #[arg(help = "The approval request ID shown by `approvals list`.")]
        request_id: Uuid,
        #[arg(long, help = "Optional note recorded with your approval.")]
        reason: Option<String>,
        #[arg(
            long,
            short = 'y',
            help = "Approve without asking for interactive confirmation."
        )]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Deny a pending approval request with a required reason.")]
    Deny {
        #[arg(help = "The approval request ID shown by `approvals list`.")]
        request_id: Uuid,
        #[arg(long, help = "Required explanation for denying the approval request.")]
        reason: String,
        #[arg(
            long,
            short = 'y',
            help = "Deny without asking for interactive confirmation."
        )]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker incident ls --status investigating\n  cloudthinker incident status <INCIDENT_ID> --wait --timeout 1800 --json\n\nExit codes: 0 once the incident closes (resolved, auto resolved, false alarm, or the NOT_FOUND status); 4 on timeout; 1 when no incident has that ID."
)]
struct IncidentArgs {
    #[command(subcommand)]
    command: IncidentSub,
}

#[derive(Debug, Subcommand)]
enum IncidentSub {
    #[command(about = "List incidents in the selected workspace, newest first")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Only show incidents with this status")]
        #[arg(long, value_enum)]
        status: Option<IncidentStatusArg>,
        #[arg(help = "Maximum number of incidents to show")]
        #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show an incident's status; `--wait` blocks until it is settled")]
    Status {
        #[arg(help = "The incident id shown by `incident ls`")]
        incident_id: Uuid,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
        #[arg(
            help = "Poll until the incident closes: resolved, auto resolved, false alarm, or the NOT_FOUND status"
        )]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds (the incident is unaffected)")]
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
    },
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker recommendations ls\n  cloudthinker recommendations ls --status pending --limit 100 --json"
)]
struct RecommendationsArgs {
    #[command(subcommand)]
    command: RecommendationsSub,
}

#[derive(Debug, Subcommand)]
enum RecommendationsSub {
    #[command(about = "List recommendations in the selected workspace, in board order")]
    #[command(visible_alias = "list")]
    Ls {
        #[arg(help = "Only show recommendations with this status")]
        #[arg(long, value_enum)]
        status: Option<RecommendationStatusArg>,
        #[arg(help = "Maximum number of recommendations to show")]
        #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker automation ls\n  cloudthinker automation runs --status failed\n  cloudthinker automation show \"Nightly audit\"\n  cloudthinker automation create --title \"Nightly audit\" --prompt \"Check cluster health\" --schedule \"0 2 * * *\" --disabled\n  cloudthinker automation export --dir .cloudthinker/automations\n  cloudthinker automation test .cloudthinker/automations/nightly-audit.md\n  cloudthinker automation import .cloudthinker/automations\n  cloudthinker automation import .cloudthinker/automations --apply\n  cloudthinker automation schema\n  cloudthinker automation run \"Nightly audit\" --wait\n  cloudthinker automation logs \"Nightly audit\" --trace\n  cloudthinker automation pause \"Nightly audit\"\n  cloudthinker automation resume \"Nightly audit\"\n  cloudthinker automation delete \"Nightly audit\" --yes"
)]
struct AutomationArgs {
    #[command(subcommand)]
    command: AutomationSub,
}

#[derive(Debug, Subcommand)]
enum AutomationSub {
    #[command(
        about = "List automations in the active workspace.",
        visible_alias = "list"
    )]
    Ls {
        #[arg(long, help = "Filter automations whose title matches this text.")]
        search: Option<String>,
        #[arg(
            long,
            conflicts_with = "paused",
            help = "Only show enabled automations."
        )]
        enabled: bool,
        #[arg(
            long,
            conflicts_with = "enabled",
            help = "Only show paused automations."
        )]
        paused: bool,
        #[arg(
            long,
            default_value_t = 50,
            value_parser = clap::value_parser!(u64).range(1..=500),
            help = "Maximum number of automations to show (1 to 500)."
        )]
        limit: u64,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "List recent runs across all automations in the workspace.")]
    Runs {
        #[arg(
            long,
            default_value_t = 20,
            value_parser = clap::value_parser!(u64).range(1..=100),
            help = "Maximum number of recent runs to show (1 to 100)."
        )]
        limit: u64,
        #[arg(
            long,
            value_name = "STATUS",
            help = "Filter by run status (e.g. pending, running, succeeded, failed, required_approval)."
        )]
        status: Option<String>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Show an automation's schedule, triggers, target session, and prompt.",
        visible_alias = "get"
    )]
    Show {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Trigger an automation run immediately.")]
    Run {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(
            long,
            help = "Wait until the triggered run finishes and return its exit status."
        )]
        wait: bool,
        #[arg(
            long,
            default_value_t = DEFAULT_TIMEOUT_SECS,
            help = "Stop waiting after this many seconds (the run continues server-side)."
        )]
        timeout: u64,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Show recent run history for one automation.")]
    Logs {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(
            long,
            default_value_t = 10,
            value_parser = clap::value_parser!(u64).range(1..=100),
            help = "Maximum number of runs to show (1 to 100)."
        )]
        limit: u64,
        #[arg(
            long,
            value_name = "STATUS",
            help = "Filter by run status (e.g. pending, running, succeeded, failed, required_approval)."
        )]
        status: Option<String>,
        #[arg(
            long,
            help = "Render the conversation trace of the latest matching run directly."
        )]
        trace: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Create a new workspace automation.")]
    Create {
        #[arg(
            long,
            value_name = "TITLE",
            help = "Unique automation title (1-255 chars)."
        )]
        title: String,
        #[arg(
            long,
            value_name = "TEXT",
            conflicts_with = "prompt_file",
            help = "Instructions the agent executes on each run."
        )]
        prompt: Option<String>,
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with = "prompt",
            help = "Read the automation prompt from a UTF-8 file."
        )]
        prompt_file: Option<PathBuf>,
        #[arg(
            long,
            value_name = "CRON",
            help = "5-field cron expression (e.g. `0 2 * * *`) or macro (`@daily`). Omit for manual/event-only."
        )]
        schedule: Option<String>,
        #[arg(
            long,
            value_name = "LEVEL",
            help = "Approval policy: manual, auto_rules_ask, auto_rules_refuse, auto_ai_ask, or auto_ai_refuse. Omit to inherit workspace policy."
        )]
        approval_level: Option<String>,
        #[arg(
            long,
            value_name = "ACTION",
            help = "Session behavior: start_session (new conversation per run) or message_session (continue one conversation)."
        )]
        action: Option<String>,
        #[arg(
            long,
            help = "Create the automation paused so a human can review and resume it before the first scheduled run."
        )]
        disabled: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Export one or all workspace automations as Markdown files (--dir) or YAML (--output)."
    )]
    Export {
        #[arg(
            value_name = "ID_OR_TITLE",
            help = "Optional automation UUID or exact title; omit to export all workspace automations."
        )]
        automation: Option<String>,
        #[arg(
            long,
            short = 'd',
            value_name = "DIR",
            conflicts_with = "output",
            help = "Write one Markdown file (YAML frontmatter + prompt body) per automation into this folder."
        )]
        dir: Option<PathBuf>,
        #[arg(
            long,
            short = 'o',
            value_name = "PATH",
            conflicts_with = "dir",
            help = "Write YAML (or single-automation `.md`) atomically to this file instead of stdout."
        )]
        output: Option<PathBuf>,
        #[arg(long, help = "Overwrite existing files in --dir or --output.")]
        force: bool,
    },
    #[command(
        about = "Preview an Automation folder (`.md` files) or manifest file; write changes only with --apply."
    )]
    Import {
        #[arg(
            value_name = "PATH",
            help = "Path to a folder of `.md` automations, a single `.md` file, or a `.yaml` manifest."
        )]
        file: PathBuf,
        #[arg(
            long,
            help = "Write the planned changes to the workspace (omitting --apply runs a safe dry-run preview)."
        )]
        apply: bool,
        #[arg(
            long,
            help = "Delete workspace automations not present in the source (requires confirmation or --yes when applying)."
        )]
        prune: bool,
        #[arg(
            long,
            short = 'y',
            help = "Confirm destructive --prune deletions without prompting."
        )]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Validate and dry-run a local automation `.md` file once without changing live schedules."
    )]
    Test {
        #[arg(
            value_name = "FILE",
            help = "Path to a local automation `.md` (or single-entry `.yaml`) file."
        )]
        file: PathBuf,
        #[arg(
            long,
            value_name = "AGENT",
            help = "Optional agent alias or UUID to run the test with."
        )]
        agent: Option<String>,
        #[arg(long, help = "Stream live progress and answer text as the test runs.")]
        stream: bool,
        #[arg(
            long,
            default_value_t = DEFAULT_TIMEOUT_SECS,
            help = "Stop waiting after this many seconds."
        )]
        timeout: u64,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Print the JSON Schema for automations.yaml manifests.")]
    Schema,
    #[command(about = "Pause an automation so scheduled triggers stop firing.")]
    Pause {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Resume a paused automation.")]
    Resume {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Delete an automation.", visible_alias = "rm")]
    Delete {
        #[arg(value_name = "ID_OR_TITLE", help = "Automation UUID or exact title.")]
        automation: String,
        #[arg(long, short = 'y', help = "Delete without asking for confirmation.")]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker vault list\n  cloudthinker vault list --scope personal --json\n  printf '%s' \"$STRIPE_API_KEY\" | cloudthinker vault set STRIPE_API_KEY --value-stdin\n  cloudthinker vault set STRIPE_API_KEY --from-env STRIPE_API_KEY --scope shared\n  cloudthinker vault delete STRIPE_API_KEY --yes\n\nSecret values are never printed by list or passed as command-line arguments.\n\nExit codes: 0 success; 1 transport or server failure; 2 invalid input; 3 login or workspace access denied; 7 permission denied."
)]
struct VaultArgs {
    #[command(subcommand)]
    command: VaultSub,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum VaultListScopeArg {
    All,
    Personal,
    Shared,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum VaultWriteScopeArg {
    Personal,
    Shared,
}

#[derive(Debug, Subcommand)]
enum VaultSub {
    #[command(about = "List Vault key names (never values).", visible_alias = "ls")]
    List {
        #[arg(
            long,
            value_enum,
            default_value_t = VaultListScopeArg::All,
            help = "Filter keys by scope: all, personal, or shared."
        )]
        scope: VaultListScopeArg,
        #[arg(long, help = "Filter keys whose name matches this substring.")]
        search: Option<String>,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Create or replace a Vault key from stdin or an environment variable.")]
    Set {
        #[arg(help = "Environment variable name to save (e.g. STRIPE_API_KEY).")]
        key: String,
        #[arg(
            long,
            value_enum,
            default_value_t = VaultWriteScopeArg::Personal,
            help = "Target Vault scope: personal or shared."
        )]
        scope: VaultWriteScopeArg,
        #[arg(long, help = "Read the key value from stdin.")]
        value_stdin: bool,
        #[arg(
            long,
            help = "Read the key value from this local environment variable."
        )]
        from_env: Option<String>,
        #[arg(long, help = "Optional short description of what this key is for.")]
        description: Option<String>,
        #[arg(long, help = "Store as a plain (non-secret) configuration value.")]
        plain: bool,
        #[arg(
            long = "allowed-hosts",
            value_delimiter = ',',
            value_name = "HOST",
            help = "Public hostnames this secret may be sent to (e.g. api.stripe.com,*.acme.dev). Required for secret keys when host limits are enabled."
        )]
        allowed_hosts: Vec<String>,
        #[arg(
            long,
            short = 'y',
            help = "Overwrite an existing key without prompting."
        )]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Bulk import KEY=VALUE entries from a .env file into Personal or Shared Vault."
    )]
    Import {
        #[arg(help = "Path to a UTF-8 .env file containing KEY=VALUE assignments.")]
        path: PathBuf,
        #[arg(
            long,
            value_enum,
            default_value_t = VaultWriteScopeArg::Personal,
            help = "Target Vault scope: personal or shared."
        )]
        scope: VaultWriteScopeArg,
        #[arg(
            long = "allowed-hosts",
            value_delimiter = ',',
            value_name = "HOST",
            help = "Public hostnames applied to imported secret keys (e.g. api.stripe.com,*.acme.dev)."
        )]
        allowed_hosts: Vec<String>,
        #[arg(
            long,
            help = "Preview creates and overwrites without writing to Vault."
        )]
        dry_run: bool,
        #[arg(long, short = 'y', help = "Overwrite existing keys without prompting.")]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Delete a Vault key from Personal or Shared Vault.",
        visible_alias = "rm"
    )]
    Delete {
        #[arg(help = "Environment variable name to delete.")]
        key: String,
        #[arg(
            long,
            value_enum,
            default_value_t = VaultWriteScopeArg::Personal,
            help = "Vault scope to delete from: personal or shared."
        )]
        scope: VaultWriteScopeArg,
        #[arg(long, short = 'y', help = "Delete without prompting for confirmation.")]
        yes: bool,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum OpenTargetArg {
    Home,
    Vault,
    Connections,
    Chat,
    Review,
    Approvals,
    Incidents,
    Policy,
}

impl From<OpenTargetArg> for cloudthinker_client::WebPage {
    fn from(value: OpenTargetArg) -> Self {
        match value {
            OpenTargetArg::Home => Self::Home,
            OpenTargetArg::Vault => Self::Vault,
            OpenTargetArg::Connections => Self::Connections,
            OpenTargetArg::Chat => Self::Chat,
            OpenTargetArg::Review => Self::Review,
            OpenTargetArg::Approvals => Self::Approvals,
            OpenTargetArg::Incidents => Self::Incidents,
            OpenTargetArg::Policy => Self::Policy,
        }
    }
}

#[derive(Debug, Args)]
struct OpenArgs {
    #[arg(
        value_enum,
        default_value_t = OpenTargetArg::Home,
        help = "Page to open in your workspace: home, vault, connections, chat, review, approvals, incidents, or policy."
    )]
    target: OpenTargetArg,
    #[arg(long, help = "Print the URL without opening a browser.")]
    no_browser: bool,
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker policy export --output policy.yaml\n  cloudthinker policy export --format json\n  cloudthinker policy import policy.yaml\n  cloudthinker policy import policy.yaml --apply --json\n\nImport previews by default. Only --apply writes changes.\n--prune and --activate are explicit and can also be previewed.\nExport writes YAML by default or JSON with --format json / --json; --output requires a new path.\n\nExit codes: 0 success; 1 output, transport, or apply failure; 2 invalid input, format, or document; 3 login or workspace access denied; 7 permission denied."
)]
struct PolicyArgs {
    #[command(subcommand)]
    command: PolicySub,
}

#[derive(Debug, Subcommand)]
enum PolicySub {
    #[command(
        about = "Print the workspace Policy as YAML (or JSON with --format json / --json), or save it to a new file."
    )]
    Export {
        #[arg(
            long,
            value_name = "PATH",
            help = "Write a private Policy file; the path must not exist."
        )]
        output: Option<PathBuf>,
        #[arg(long, help = "Print or write the Policy as JSON instead of YAML.")]
        json: bool,
    },
    #[command(about = "Preview a Policy file import; write changes only with --apply.")]
    Import {
        #[arg(
            value_name = "PATH",
            help = "The UTF-8 Policy YAML or JSON file to import."
        )]
        path: PathBuf,
        #[arg(
            long,
            help = "Apply the import; without this flag, only show the plan."
        )]
        apply: bool,
        #[arg(
            long,
            help = "Dismiss absent slugged Rules and clear omitted overrides in origin_levels."
        )]
        prune: bool,
        #[arg(
            long,
            help = "Activate imported Allow Rules when applying; preview activation otherwise."
        )]
        activate: bool,
        #[arg(long, help = "Print one JSON report on stdout instead of text.")]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker connections list\n  cloudthinker connections status aws --wait\n  cloudthinker connections retry <CONNECTION_ID> --wait --json\n  cloudthinker connections connect-url github --wait\n  cloudthinker connections disconnect <CONNECTION_ID> --yes\n\nA TARGET is a connection id, alias, or prefix from `connections list`.\n\nExit codes: 0 ok; 1 the test or disconnect failed, you declined, or no connection matches; 2 the target matches several connections, the prefix is unknown, or disconnect needs --yes without a terminal; 3 login or workspace access denied; 4 timeout; 7 permission denied; 130 Ctrl-C."
)]
struct ConnectionsArgs {
    #[command(subcommand)]
    command: ConnectionsSub,
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker agents ls\n  cloudthinker agents show <UUID_OR_ALIAS> --json\n\nOnly active custom agents are eligible for explicit chat --agent selection.\nThe default agent is used when --agent is omitted. Chat checks its own access and runtime requirements.\n\nAliases match exactly, ignoring ASCII case. If an alias matches several agents, use a UUID.\nExit codes: 0 read succeeded; 1 no match or read failed; 2 invalid or ambiguous reference; 3 authentication or workspace access denied; 7 permission denied."
)]
struct AgentsArgs {
    #[command(subcommand)]
    command: AgentsSub,
}

#[derive(Debug, Subcommand)]
enum AgentsSub {
    #[command(
        about = "List agents in the selected workspace and their chat-selection eligibility.",
        visible_alias = "list"
    )]
    Ls {
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
    #[command(about = "Show one agent's identity, description, and chat-selection eligibility.")]
    Show {
        #[arg(
            value_name = "UUID_OR_ALIAS",
            help = "An agent UUID or exact alias from `cloudthinker agents ls`."
        )]
        reference: String,
        #[arg(long, help = "Print JSON on stdout instead of text.")]
        json: bool,
    },
}

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  cloudthinker workspace ls\n  cloudthinker workspace ls --json\n\nThe list is read live from CloudThinker and covers only the organization of your current login. It is a point-in-time snapshot: a workspace created or deleted while the list is read can be missed. Run it again to confirm. To reach a workspace in another organization, run cloudthinker login and choose it in the browser.\n\nThe selected workspace is the one your command runs in: --workspace, else the active saved login. SAVED LOGIN shows whether this machine has a login for a workspace; use --workspace <ID> or cloudthinker auth switch <ID> with one. While CLOUDTHINKER_TOKEN is set, commands use that token and reject --workspace. Listing never changes the active login.\n\nExit codes: 0 read succeeded; 1 read failed; 2 invalid selection or request; 3 authentication or workspace access denied; 7 permission denied."
)]
struct WorkspaceArgs {
    #[command(subcommand)]
    command: WorkspaceSub,
}

#[derive(Debug, Subcommand)]
enum WorkspaceSub {
    #[command(
        about = "List the workspaces you can access, with your role, and mark the selected one.",
        visible_alias = "list"
    )]
    Ls {
        #[arg(long, help = "Print a JSON array on stdout instead of text.")]
        json: bool,
    },
    #[command(
        about = "Switch your active workspace by ID or name (exchanges token within your organization without re-opening a browser).",
        visible_alias = "switch"
    )]
    Use {
        #[arg(help = "Workspace ID or exact name from `cloudthinker workspace ls`.")]
        workspace: String,
    },
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Subcommand)]
enum ConnectionsSub {
    #[command(about = "List the connections added to the selected workspace")]
    #[command(visible_alias = "ls")]
    List {
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Show one connection: its type, status, and where it points")]
    Show {
        #[arg(help = "A connection id, alias, or prefix from `connections list`")]
        target: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Show the result of a connection's latest test; `--wait` blocks until the test ends"
    )]
    Status {
        #[arg(help = "A connection id, alias, or prefix from `connections list`")]
        target: String,
        #[arg(help = "Poll until the test succeeds, fails, times out, or is cancelled")]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds (the test keeps running)")]
        #[arg(long, default_value_t = CONNECTION_TEST_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Test a built-in connection again with its saved credentials (workspace admins)"
    )]
    Retry {
        #[arg(help = "A connection id, alias, or prefix from `connections list`")]
        target: String,
        #[arg(help = "Poll until the new test ends")]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds (the test keeps running)")]
        #[arg(long, default_value_t = CONNECTION_TEST_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Remove a connection and its saved credentials from the workspace (workspace admins); asks first unless `--yes`"
    )]
    #[command(visible_aliases = ["rm", "delete"])]
    Disconnect {
        #[arg(help = "A connection id, alias, or prefix from `connections list`")]
        target: String,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Print the web page that adds a connection, and open it on a desktop; credentials stay in the browser"
    )]
    ConnectUrl {
        #[arg(help = "The connection type to add, such as `aws` or `github`")]
        prefix: String,
        #[arg(help = "Poll until a new connection of this type is added and its first test ends")]
        #[arg(long)]
        wait: bool,
        #[arg(help = "Stop waiting after this many seconds")]
        #[arg(long, default_value_t = CONNECT_WAIT_TIMEOUT_SECS)]
        timeout: u64,
        #[arg(help = "Print JSON on stdout instead of text")]
        #[arg(long)]
        json: bool,
    },
    #[command(external_subcommand)]
    Public(Vec<String>),
}

#[derive(Debug, Args)]
struct UpdateArgs {
    #[command(subcommand)]
    command: Option<UpdateSub>,

    #[arg(help = "Install the latest release even when already up to date")]
    #[arg(long)]
    force: bool,

    #[arg(
        help = "Install this release instead of the latest one, for example `0.12.2`; an older release rolls back"
    )]
    #[arg(long, value_name = "VERSION", value_parser = commands::update::parse_version)]
    version: Option<String>,

    #[arg(help = "Print JSON on stdout instead of text")]
    #[arg(long)]
    json: bool,
}

struct LazyCliConfig(std::sync::OnceLock<cloudthinker_client::CliConfig>);

impl LazyCliConfig {
    fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    fn get(&self) -> &cloudthinker_client::CliConfig {
        self.0
            .get_or_init(cloudthinker_client::CliConfig::load_default)
    }
}

#[derive(Debug, Subcommand)]
enum UpdateSub {
    #[command(
        hide = true,
        about = "Check a release file and its signature without installing it."
    )]
    Verify {
        #[arg(long, value_parser = commands::update::parse_version, help = "Version on the release tag.")]
        version: String,
        #[arg(help = "Release file with a matching .minisig file beside it.")]
        path: PathBuf,
    },
}

fn flag_names(command: &clap::Command, matches: &clap::ArgMatches, flags: &mut Vec<String>) {
    for id in matches.ids() {
        let typed =
            matches.value_source(id.as_str()) == Some(clap::parser::ValueSource::CommandLine);
        let Some(arg) = command.get_arguments().find(|arg| arg.get_id() == id) else {
            continue;
        };
        if !typed || arg.is_positional() {
            continue;
        }
        let name = arg
            .get_long()
            .map(|long| format!("--{long}"))
            .or_else(|| arg.get_short().map(|short| format!("-{short}")));
        if let Some(name) = name
            && !flags.contains(&name)
        {
            flags.push(name);
        }
    }
}

fn command_path_and_flags(matches: &clap::ArgMatches) -> (Option<String>, Vec<String>) {
    let root = Cli::command();
    let mut names = Vec::new();
    let mut flags = Vec::new();
    let mut command = Some(&root);
    let mut current = matches;
    loop {
        if let Some(command) = command {
            flag_names(command, current, &mut flags);
        }
        let Some((name, sub)) = current.subcommand() else {
            break;
        };
        command = command.and_then(|command| command.find_subcommand(name));
        names.push(if command.is_some() { name } else { "public" });
        current = sub;
    }
    ((!names.is_empty()).then(|| names.join(" ")), flags)
}

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    let _ = anstyle_query::windows::enable_ansi_colors();
    let cli_config = LazyCliConfig::new();
    let mut command = Cli::command();
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "help"))
    {
        let explicit = extract_help_url(&raw_args).or_else(|| {
            std::env::var(cloudthinker_client::URL_ENV_VAR)
                .ok()
                .filter(|url| !url.trim().is_empty())
        });
        let base_url = resolve_base_url(explicit, &cli_config);
        command = commands::public_api::annotate_help(command, &base_url);
    }
    let matches = command.get_matches();
    let mut cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    if let Some(Command::Update(UpdateArgs {
        command: Some(UpdateSub::Verify { version, path }),
        ..
    })) = &cli.command
    {
        return commands::update::verify_asset(version, path).process();
    }
    cloudthinker_client::install_crypto_provider();
    cloudthinker_client::report::init(
        env!("CARGO_PKG_VERSION"),
        env!("CLOUDTHINKER_BUILD_TARGET"),
        option_env!("CLOUDTHINKER_BUILD_COMMIT"),
    );
    engine::crash::install_hook();
    let mut origin_source = origin_source_with_config(&matches, &cli_config);
    drop_blank_env_selectors(&matches, &mut cli);
    let bypass_project_error = cli.skill.is_some()
        || matches!(
            &cli.command,
            Some(
                Command::Config(_)
                    | Command::Doctor { .. }
                    | Command::Completion { .. }
                    | Command::Update(_)
                    | Command::Login(_)
                    | Command::Logout(_)
                    | Command::Auth(_)
            )
        );
    let project_config = match cloudthinker_client::ProjectConfig::discover() {
        Ok(loaded) => loaded,
        Err(error) => {
            if !bypass_project_error {
                return engine::exit::report(&error).process();
            }
            None
        }
    };
    if cli.url.is_none()
        && let Some(project_url) = project_config
            .as_ref()
            .and_then(|loaded| loaded.config.trimmed_url())
    {
        cli.url = Some(project_url.to_string());
        origin_source = OriginSource::Project;
    }
    let default_format = project_config
        .as_ref()
        .and_then(|loaded| loaded.config.normalized_format())
        .or_else(|| cli_config.get().default_format.clone())
        .as_deref()
        .and_then(engine::render::OutputFormat::parse);
    let default_agent = project_config
        .as_ref()
        .and_then(|loaded| loaded.config.trimmed_agent().map(str::to_string))
        .or_else(|| cli_config.get().default_agent.clone());
    let project_workspace = project_config
        .as_ref()
        .and_then(|loaded| loaded.config.trimmed_workspace().map(str::to_string));
    cloudthinker_client::cli_log::init(cli.verbose);
    let (command_path, flags) = command_path_and_flags(&matches);
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    cloudthinker_client::report::start_command(command_path.as_deref(), &flags);
    let base_url = resolve_base_url(cli.url.take(), &cli_config);
    engine::crash::set_base_url(&base_url);
    engine::crash::first_run_notice();
    let _active_run = engine::crash::track_run(&base_url);
    if let Some(code) = engine::crash::forced_failure() {
        return code.process();
    }
    if let Some(module) = cli.skill {
        if cli.command.is_some() {
            engine::output::eprintln_error("--skill cannot be combined with a command");
            return ExitCode::Usage.process();
        }
        return engine::exit::finish_output(engine::output::print_document(module.document()))
            .process();
    }
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime
            .block_on(dispatch(
                cli,
                base_url,
                origin_source,
                project_workspace,
                default_format,
                default_agent,
            ))
            .process(),
        Err(error) => {
            engine::output::eprintln_error(&format!(
                "CloudThinker could not start ({error}). Try again."
            ));
            ExitCode::JobFailed.process()
        }
    }
}

fn drop_blank_env_selectors(matches: &clap::ArgMatches, cli: &mut Cli) {
    for (id, value) in [("url", &mut cli.url), ("workspace", &mut cli.workspace)] {
        if !value.as_deref().is_some_and(|v| v.trim().is_empty()) {
            continue;
        }
        if matches.value_source(id) == Some(ValueSource::CommandLine) {
            Cli::command()
                .error(
                    clap::error::ErrorKind::InvalidValue,
                    format!("`{id}` needs a non-blank value"),
                )
                .exit();
        }
        *value = None;
    }
}

#[cfg(test)]
fn origin_source(matches: &clap::ArgMatches) -> OriginSource {
    origin_source_with_config(matches, &LazyCliConfig::new())
}

fn origin_source_with_config(
    matches: &clap::ArgMatches,
    cli_config: &LazyCliConfig,
) -> OriginSource {
    match matches.value_source("url") {
        Some(ValueSource::CommandLine) => OriginSource::Flag,
        Some(ValueSource::EnvVariable)
            if matches
                .get_one::<String>("url")
                .is_some_and(|url| !url.trim().is_empty()) =>
        {
            OriginSource::Environment
        }
        _ if cli_config.get().saved_url().is_some() => OriginSource::Saved,
        _ => OriginSource::BuiltIn,
    }
}

fn extract_help_url(args: &[String]) -> Option<String> {
    let mut found = None;
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            break;
        }
        if arg == "--url" {
            if let Some(value) = args.get(idx + 1)
                && !value.trim().is_empty()
            {
                found = Some(value.clone());
            }
            idx += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--url=")
            && !value.trim().is_empty()
        {
            found = Some(value.to_owned());
        }
        idx += 1;
    }
    found
}

fn resolve_base_url(explicit: Option<String>, cli_config: &LazyCliConfig) -> String {
    if let Some(url) = explicit.filter(|url| !url.trim().is_empty()) {
        return url;
    }
    cloudthinker_client::resolve_base_url(None, cli_config.get(), DEFAULT_BASE_URL)
}

fn shows_update_notice(command: &Command) -> bool {
    matches!(
        command,
        Command::Chat(_)
            | Command::Review(_)
            | Command::Incident(_)
            | Command::Approvals(_)
            | Command::Recommendations(_)
            | Command::Connections(_)
            | Command::Agents(_)
            | Command::Workspace(_)
            | Command::Policy(_)
            | Command::Vault(_)
            | Command::Automation(_)
            | Command::Open(_)
            | Command::Login(_)
            | Command::Logout(_)
            | Command::Whoami { .. }
    ) || matches!(command, Command::Auth(args) if !matches!(args.command, AuthSub::Token))
}

async fn public_command(
    base_url: &str,
    workspace: Option<&str>,
    yes: bool,
    module: Option<&str>,
    argv: Vec<String>,
) -> ExitCode {
    let root = Cli::command();
    let hand = match module {
        Some(name) => root.find_subcommand(name).cloned().unwrap_or(root),
        None => root,
    };
    let argv = module.map(str::to_string).into_iter().chain(argv).collect();
    let target = commands::public_api::Target::Command(argv, Box::new(hand));
    commands::public_api::run(base_url, workspace, yes, target).await
}

async fn dispatch(
    cli: Cli,
    base_url: String,
    origin_source: OriginSource,
    project_workspace: Option<String>,
    default_format: Option<engine::render::OutputFormat>,
    default_agent: Option<String>,
) -> ExitCode {
    let output_format = cli.format;
    engine::render::set_global(engine::render::RenderConfig {
        format: output_format,
        default_format,
        no_header: cli.no_header,
        quiet: cli.quiet,
    });
    let yes = cli.yes;
    let command = match (cli.command, cli.tui_mode) {
        (Some(_), Some(_)) => {
            engine::output::eprintln_error(
                "--tui-mode starts the agent and cannot be combined with a command; use `cloudthinker agent --tui-mode <MODE>`",
            );
            return ExitCode::Usage;
        }
        (Some(command), None) => command,
        (None, mode) => Command::Agent(AgentArgs {
            args: mode
                .map(|mode| vec![OsString::from("--tui-mode"), OsString::from(mode)])
                .unwrap_or_default(),
        }),
    };
    let allows_project_workspace = matches!(
        &command,
        Command::Auth(AuthArgs {
            command: AuthSub::Token
        })
    ) || !matches!(
        &command,
        Command::Login(_)
            | Command::Logout(_)
            | Command::Auth(_)
            | Command::Config(_)
            | Command::Doctor { .. }
            | Command::Update(_)
            | Command::Completion { .. }
    );
    let workspace = cli.workspace.or_else(|| {
        if allows_project_workspace && !commands::env_token_is_set() {
            project_workspace
        } else {
            None
        }
    });
    let review_setup = matches!(
        &command,
        Command::Review(ReviewArgs {
            command: Some(ReviewSub::Setup { .. }),
            ..
        })
    );
    if let Some(raw) = workspace.as_deref()
        && commands::env_token_is_set()
        && Uuid::parse_str(raw).is_err()
        && !review_setup
        && !matches!(&command, Command::Doctor { .. })
    {
        engine::output::eprintln_error(&format!(
            "with CLOUDTHINKER_TOKEN, pass the workspace as a UUID, not '{raw}'"
        ));
        return ExitCode::Usage;
    }
    if workspace.is_some()
        && matches!(
            &command,
            Command::Login(_)
                | Command::Auth(AuthArgs {
                    command: AuthSub::Login(_)
                })
        )
    {
        engine::output::eprintln_error(
            "--workspace selects stored credentials and cannot be used with login",
        );
        return ExitCode::Usage;
    }
    let notice = if shows_update_notice(&command) {
        commands::update::start_notice(&base_url)
    } else {
        None
    };
    cloudthinker_client::cli_log::info("command started");
    let code = run_command(
        command,
        &base_url,
        workspace,
        default_agent,
        yes,
        origin_source,
        output_format,
    )
    .await;
    cloudthinker_client::cli_log::info(&format!("command finished, exit code {}", code as u8));
    cloudthinker_client::report::breadcrumb(
        &format!("command finished exit {}", code as u8),
        code == ExitCode::Ok,
        None,
    );
    if let Some(notice) = notice {
        notice.finish().await;
    }
    code
}

async fn run_command(
    command: Command,
    base_url: &str,
    workspace: Option<String>,
    default_agent: Option<String>,
    yes: bool,
    origin_source: OriginSource,
    output_format: Option<engine::render::OutputFormat>,
) -> ExitCode {
    use engine::render::wants_json;
    match command {
        Command::Login(args) if args.token => {
            commands::login::run_token(base_url, origin_source == OriginSource::Flag).await
        }
        Command::Login(args) => {
            commands::login::run(
                base_url,
                commands::login::LoginOptions {
                    no_browser: args.no_browser,
                    device_auth: args.device_auth,
                    remember_url: origin_source == OriginSource::Flag,
                    scopes: args.scopes,
                },
            )
            .await
        }
        Command::Logout(args) => {
            commands::logout::run(base_url, workspace.as_deref(), args.all).await
        }
        Command::Cloud(args) => commands::cloud::run(base_url, workspace.as_deref(), args).await,
        Command::Whoami { json } => {
            commands::whoami::run(
                base_url,
                workspace.as_deref(),
                wants_json(json, output_format),
            )
            .await
        }
        Command::Config(args) => commands::config::run(args),
        Command::Doctor { json, report, fix } => {
            commands::doctor::run(
                base_url,
                origin_source,
                workspace.as_deref(),
                wants_json(json, output_format),
                yes,
                report,
                fix,
            )
            .await
        }
        Command::Api(ApiArgs {
            check: Some(path), ..
        }) => commands::public_api::check(&Cli::command(), &path),
        Command::Api(args) if args.list => {
            commands::public_api::list(
                base_url,
                workspace.as_deref(),
                wants_json(args.json, output_format),
            )
            .await
        }
        Command::Api(args) => {
            let target = commands::public_api::Target::Api(args.args);
            commands::public_api::run(base_url, workspace.as_deref(), yes, target).await
        }
        Command::Public(argv) => {
            public_command(base_url, workspace.as_deref(), yes, None, argv).await
        }
        Command::Auth(args) => match args.command {
            AuthSub::Login(login_args) if login_args.token => {
                commands::login::run_token(base_url, origin_source == OriginSource::Flag).await
            }
            AuthSub::Login(login_args) => {
                commands::login::run(
                    base_url,
                    commands::login::LoginOptions {
                        no_browser: login_args.no_browser,
                        device_auth: login_args.device_auth,
                        remember_url: origin_source == OriginSource::Flag,
                        scopes: login_args.scopes,
                    },
                )
                .await
            }
            AuthSub::Logout(logout_args) => {
                commands::logout::run(base_url, workspace.as_deref(), logout_args.all).await
            }
            AuthSub::Token => commands::auth::run_token(base_url, workspace.as_deref()).await,
            AuthSub::Status { json } => {
                commands::auth::run_status(base_url, wants_json(json, output_format))
            }
            AuthSub::Switch {
                workspace: selection,
            } => commands::auth::run_switch(base_url, &selection),
            AuthSub::Refresh {
                scopes,
                reset_scopes,
                device_auth,
                no_browser,
            } => {
                commands::auth::run_refresh(base_url, scopes, reset_scopes, device_auth, no_browser)
                    .await
            }
        },
        Command::Chat(args) => match args.command {
            Some(ChatSub::Public(argv))
                if argv.len() == 1
                    && !argv[0].starts_with('-')
                    && !matches!(
                        argv[0].as_str(),
                        "conversations" | "runs" | "transcripts" | "help"
                    ) =>
            {
                let prompt =
                    match engine::piped_input::resolve_prompt_with_files(&argv[0], &args.files) {
                        Ok(prompt) => prompt,
                        Err(message) => {
                            engine::output::eprintln_error(&message);
                            return ExitCode::Usage;
                        }
                    };
                commands::chat::run_prompt(commands::chat::PromptOptions {
                    base_url,
                    workspace: workspace.as_deref(),
                    prompt: &prompt,
                    continue_id: args.continue_id,
                    when_busy: args.when_busy.into(),
                    selected_agent_reference: args.agent.as_deref().or(default_agent.as_deref()),
                    no_wait: args.no_wait,
                    stream: args.stream,
                    json: wants_json(args.json, output_format),
                    timeout_secs: args.timeout,
                })
                .await
            }
            Some(ChatSub::Public(argv)) => {
                public_command(base_url, workspace.as_deref(), yes, Some("chat"), argv).await
            }
            Some(ChatSub::Trace {
                conversation_id,
                limit,
                json,
            }) => {
                commands::chat::run_trace(
                    base_url,
                    workspace.as_deref(),
                    conversation_id,
                    limit,
                    wants_json(json, output_format),
                )
                .await
            }
            Some(ChatSub::Search {
                query,
                regex,
                fuzzy,
                min_score,
                limit,
                since,
                until,
                time_field,
                types,
                cursor,
                json,
            }) => {
                let match_mode = if regex {
                    ConversationSearchMatchMode::Regex
                } else if fuzzy {
                    ConversationSearchMatchMode::Fuzzy
                } else {
                    ConversationSearchMatchMode::Literal
                };
                let search = ConversationSearchQuery {
                    query: &query,
                    match_mode,
                    min_score,
                    limit,
                    since: since.as_deref(),
                    until: until.as_deref(),
                    time_field: time_field.into(),
                    conversation_types: &types,
                    cursor: cursor.as_deref(),
                };
                commands::chat::run_search(
                    base_url,
                    workspace.as_deref(),
                    &search,
                    wants_json(json, output_format),
                )
                .await
            }
            Some(ChatSub::Status {
                run_id,
                json,
                wait,
                timeout,
            }) => {
                commands::chat::run_status(
                    base_url,
                    workspace.as_deref(),
                    run_id,
                    wants_json(json, output_format),
                    wait,
                    timeout,
                )
                .await
            }
            Some(ChatSub::Decline {
                run_id,
                reason,
                json,
            }) => {
                commands::chat::run_decline(
                    base_url,
                    workspace.as_deref(),
                    run_id,
                    reason.as_deref(),
                    wants_json(json, output_format),
                )
                .await
            }
            Some(ChatSub::Ls {
                conversation,
                limit,
                json,
            }) => {
                commands::chat::run_list(base_url, workspace.as_deref(), conversation, limit, json)
                    .await
            }
            None => match args.prompt {
                Some(prompt) => {
                    let prompt = match engine::piped_input::resolve_prompt_with_files(
                        &prompt,
                        &args.files,
                    ) {
                        Ok(prompt) => prompt,
                        Err(message) => {
                            engine::output::eprintln_error(&message);
                            return ExitCode::Usage;
                        }
                    };
                    commands::chat::run_prompt(commands::chat::PromptOptions {
                        base_url,
                        workspace: workspace.as_deref(),
                        prompt: &prompt,
                        continue_id: args.continue_id,
                        when_busy: args.when_busy.into(),
                        selected_agent_reference: args
                            .agent
                            .as_deref()
                            .or(default_agent.as_deref()),
                        no_wait: args.no_wait,
                        stream: args.stream,
                        json: wants_json(args.json, output_format),
                        timeout_secs: args.timeout,
                    })
                    .await
                }
                None => {
                    engine::output::eprintln_error(
                        "provide `-p <PROMPT>`, `chat status <run_id>`, `chat ls`, or `chat search <QUERY>`",
                    );
                    ExitCode::Usage
                }
            },
        },
        Command::Incident(args) => match args.command {
            IncidentSub::Ls {
                status,
                limit,
                json,
            } => {
                commands::incident::run_list(
                    base_url,
                    workspace.as_deref(),
                    status.map(IncidentStatus::from),
                    limit,
                    json,
                )
                .await
            }
            IncidentSub::Status {
                incident_id,
                json,
                wait,
                timeout,
            } => {
                commands::incident::run_status(
                    base_url,
                    workspace.as_deref(),
                    incident_id,
                    wants_json(json, output_format),
                    wait,
                    timeout,
                )
                .await
            }
        },
        Command::Approvals(args) => match args.command {
            ApprovalsSub::Public(argv) => {
                public_command(base_url, workspace.as_deref(), yes, Some("approvals"), argv).await
            }
            ApprovalsSub::List {
                kind,
                limit,
                cursor,
                json,
            } => {
                let query = ApprovalListQuery {
                    kinds: kind.into_iter().map(ApprovalKind::from).collect(),
                    limit,
                    cursor,
                };
                commands::approvals::run_list(base_url, workspace.as_deref(), &query, json).await
            }
            ApprovalsSub::Watch {
                request_id,
                json,
                timeout,
                interval,
            } => {
                commands::approvals::run_watch(
                    base_url,
                    workspace.as_deref(),
                    request_id,
                    wants_json(json, output_format),
                    commands::approvals::WatchTiming {
                        timeout_secs: timeout,
                        interval_secs: interval,
                    },
                )
                .await
            }
            ApprovalsSub::Approve {
                request_id,
                reason,
                yes: approve_yes,
                json,
            } => {
                commands::approvals::run_decide(
                    base_url,
                    workspace.as_deref(),
                    request_id,
                    true,
                    reason.as_deref(),
                    yes || approve_yes,
                    wants_json(json, output_format),
                )
                .await
            }
            ApprovalsSub::Deny {
                request_id,
                reason,
                yes: deny_yes,
                json,
            } => {
                commands::approvals::run_decide(
                    base_url,
                    workspace.as_deref(),
                    request_id,
                    false,
                    Some(&reason),
                    yes || deny_yes,
                    wants_json(json, output_format),
                )
                .await
            }
        },
        Command::Agents(args) => match args.command {
            AgentsSub::Ls { json } => {
                commands::agents::run_list(base_url, workspace.as_deref(), json).await
            }
            AgentsSub::Show { reference, json } => {
                commands::agents::run_show(
                    base_url,
                    workspace.as_deref(),
                    &reference,
                    wants_json(json, output_format),
                )
                .await
            }
        },
        Command::Workspace(args) => match args.command {
            WorkspaceSub::Public(argv) => {
                public_command(base_url, workspace.as_deref(), yes, Some("workspace"), argv).await
            }
            WorkspaceSub::Ls { json } => {
                commands::workspace::run_list(base_url, workspace.as_deref(), json).await
            }
            WorkspaceSub::Use {
                workspace: selection,
            } => commands::workspace::run_use(base_url, &selection).await,
        },
        Command::Open(args) => commands::open::run(
            base_url,
            workspace.as_deref(),
            args.target.into(),
            args.no_browser,
        ),
        Command::Automation(args) => match args.command {
            AutomationSub::Ls {
                search,
                enabled,
                paused,
                limit,
                json,
            } => {
                commands::automation::run_list(
                    base_url,
                    workspace.as_deref(),
                    search.as_deref(),
                    enabled,
                    paused,
                    limit,
                    json,
                )
                .await
            }
            AutomationSub::Runs {
                limit,
                status,
                json,
            } => {
                commands::automation::run_runs(
                    base_url,
                    workspace.as_deref(),
                    limit,
                    status.as_deref(),
                    json,
                )
                .await
            }
            AutomationSub::Show { automation, json } => {
                commands::automation::run_show(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Run {
                automation,
                wait,
                timeout,
                json,
            } => {
                commands::automation::run_trigger(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    wait,
                    timeout,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Logs {
                automation,
                limit,
                status,
                trace,
                json,
            } => {
                commands::automation::run_logs(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    limit,
                    status.as_deref(),
                    trace,
                    json,
                )
                .await
            }
            AutomationSub::Create {
                title,
                prompt,
                prompt_file,
                schedule,
                approval_level,
                action,
                disabled,
                json,
            } => {
                let prompt_text = match (prompt, prompt_file) {
                    (Some(text), None) => text,
                    (None, Some(path)) => match commands::automation::read_prompt_file(&path) {
                        Ok(text) => text,
                        Err(err) => return engine::exit::report(&err),
                    },
                    _ => {
                        engine::output::eprintln_error(
                            "Provide either --prompt <TEXT> or --prompt-file <PATH>.",
                        );
                        return ExitCode::Usage;
                    }
                };
                commands::automation::run_create(
                    base_url,
                    workspace.as_deref(),
                    commands::automation::CreateAutomationArgs {
                        title: &title,
                        prompt: &prompt_text,
                        schedule: schedule.as_deref(),
                        approval_level: approval_level.as_deref(),
                        action: action.as_deref(),
                        disabled,
                        json: wants_json(json, output_format),
                    },
                )
                .await
            }
            AutomationSub::Export {
                automation,
                dir,
                output,
                force,
            } => {
                commands::automation::run_export(
                    base_url,
                    workspace.as_deref(),
                    automation.as_deref(),
                    dir.as_deref(),
                    output.as_deref(),
                    force,
                )
                .await
            }
            AutomationSub::Import {
                file,
                apply,
                prune,
                yes: import_yes,
                json,
            } => {
                commands::automation::run_import(
                    base_url,
                    workspace.as_deref(),
                    &file,
                    apply,
                    prune,
                    yes || import_yes,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Test {
                file,
                agent,
                stream,
                timeout,
                json,
            } => {
                commands::automation::run_test_file(
                    base_url,
                    workspace.as_deref(),
                    &file,
                    agent.as_deref().or(default_agent.as_deref()),
                    stream,
                    timeout,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Schema => commands::automation::run_schema(),
            AutomationSub::Pause { automation, json } => {
                commands::automation::run_set_enabled(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    false,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Resume { automation, json } => {
                commands::automation::run_set_enabled(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    true,
                    wants_json(json, output_format),
                )
                .await
            }
            AutomationSub::Delete {
                automation,
                yes: delete_yes,
                json,
            } => {
                commands::automation::run_delete(
                    base_url,
                    workspace.as_deref(),
                    &automation,
                    yes || delete_yes,
                    wants_json(json, output_format),
                )
                .await
            }
        },
        Command::Vault(args) => match args.command {
            VaultSub::List {
                scope,
                search,
                json,
            } => {
                let scope = match scope {
                    VaultListScopeArg::All => cloudthinker_client::VaultListScope::All,
                    VaultListScopeArg::Personal => cloudthinker_client::VaultListScope::Personal,
                    VaultListScopeArg::Shared => cloudthinker_client::VaultListScope::Shared,
                };
                commands::vault::run_list(
                    base_url,
                    workspace.as_deref(),
                    scope,
                    search.as_deref(),
                    json,
                )
                .await
            }
            VaultSub::Set {
                key,
                scope,
                value_stdin,
                from_env,
                description,
                plain,
                allowed_hosts,
                yes: set_yes,
                json,
            } => {
                let scope = match scope {
                    VaultWriteScopeArg::Personal => cloudthinker_client::VaultScope::Personal,
                    VaultWriteScopeArg::Shared => cloudthinker_client::VaultScope::Shared,
                };
                commands::vault::run_set(
                    base_url,
                    workspace.as_deref(),
                    commands::vault::SetOptions {
                        scope,
                        key: &key,
                        value_stdin,
                        from_env: from_env.as_deref(),
                        description: description.as_deref(),
                        plain,
                        allowed_hosts: &allowed_hosts,
                        yes: yes || set_yes,
                        json: wants_json(json, output_format),
                    },
                )
                .await
            }
            VaultSub::Import {
                path,
                scope,
                allowed_hosts,
                dry_run,
                yes: import_yes,
                json,
            } => {
                let scope = match scope {
                    VaultWriteScopeArg::Personal => cloudthinker_client::VaultScope::Personal,
                    VaultWriteScopeArg::Shared => cloudthinker_client::VaultScope::Shared,
                };
                commands::vault::run_import(
                    base_url,
                    workspace.as_deref(),
                    commands::vault::ImportOptions {
                        path: &path,
                        scope,
                        allowed_hosts: &allowed_hosts,
                        dry_run,
                        yes: yes || import_yes,
                        json: wants_json(json, output_format),
                    },
                )
                .await
            }
            VaultSub::Delete {
                key,
                scope,
                yes: delete_yes,
                json,
            } => {
                let scope = match scope {
                    VaultWriteScopeArg::Personal => cloudthinker_client::VaultScope::Personal,
                    VaultWriteScopeArg::Shared => cloudthinker_client::VaultScope::Shared,
                };
                commands::vault::run_delete(
                    base_url,
                    workspace.as_deref(),
                    scope,
                    &key,
                    yes || delete_yes,
                    wants_json(json, output_format),
                )
                .await
            }
        },
        Command::Policy(args) => match args.command {
            PolicySub::Export { output, json } => {
                commands::policy::run_export(
                    base_url,
                    workspace.as_deref(),
                    output.as_deref(),
                    json,
                )
                .await
            }
            PolicySub::Import {
                path,
                apply,
                prune,
                activate,
                json,
            } => {
                let options = PolicyImportOptions {
                    mode: if apply {
                        PolicyImportMode::Apply
                    } else {
                        PolicyImportMode::Plan
                    },
                    prune,
                    activate,
                };
                commands::policy::run_import(
                    base_url,
                    workspace.as_deref(),
                    &path,
                    options,
                    wants_json(json, output_format),
                )
                .await
            }
        },
        Command::Connections(args) => {
            let workspace = workspace.as_deref();
            let wait = |enabled, timeout_secs| commands::connections::Wait {
                enabled,
                timeout_secs,
            };
            match args.command {
                ConnectionsSub::List { json } => {
                    commands::connections::run_list(base_url, workspace, json).await
                }
                ConnectionsSub::Show { target, json } => {
                    commands::connections::run_show(
                        base_url,
                        workspace,
                        &target,
                        wants_json(json, output_format),
                    )
                    .await
                }
                ConnectionsSub::Status {
                    target,
                    wait: enabled,
                    timeout,
                    json,
                } => {
                    commands::connections::run_status(
                        base_url,
                        workspace,
                        &target,
                        wait(enabled, timeout),
                        wants_json(json, output_format),
                    )
                    .await
                }
                ConnectionsSub::Retry {
                    target,
                    wait: enabled,
                    timeout,
                    json,
                } => {
                    commands::connections::run_retry(
                        base_url,
                        workspace,
                        &target,
                        wait(enabled, timeout),
                        wants_json(json, output_format),
                    )
                    .await
                }
                ConnectionsSub::Disconnect { target, json } => {
                    commands::connections::run_disconnect(
                        base_url,
                        workspace,
                        &target,
                        yes,
                        wants_json(json, output_format),
                    )
                    .await
                }
                ConnectionsSub::ConnectUrl {
                    prefix,
                    wait: enabled,
                    timeout,
                    json,
                } => {
                    commands::connections::run_connect_url(
                        base_url,
                        workspace,
                        &prefix,
                        wait(enabled, timeout),
                        wants_json(json, output_format),
                    )
                    .await
                }
                ConnectionsSub::Public(argv) => {
                    public_command(base_url, workspace, yes, Some("connections"), argv).await
                }
            }
        }
        Command::Recommendations(args) => match args.command {
            RecommendationsSub::Ls {
                status,
                limit,
                json,
            } => {
                commands::recommendations::run_list(
                    base_url,
                    workspace.as_deref(),
                    status.map(RecommendationStatus::from),
                    limit,
                    json,
                )
                .await
            }
        },
        Command::Review(args) => match args.command {
            None => {
                commands::review::run_local(commands::review::LocalReviewOptions {
                    base_url,
                    workspace: workspace.as_deref(),
                    base_ref: args.base.as_deref(),
                    json: args.json,
                    timeout_secs: args.timeout,
                    fail_on: args.fail_on,
                    upload: !args.no_upload,
                })
                .await
            }
            Some(ReviewSub::Public(argv)) => {
                public_command(base_url, workspace.as_deref(), yes, Some("review"), argv).await
            }
            Some(ReviewSub::Setup { worker }) => {
                commands::review::run_setup(base_url, workspace.as_deref(), worker.as_deref()).await
            }
            Some(ReviewSub::Doctor {
                json,
                worker,
                connection,
                provider,
                repository,
            }) => {
                commands::review::run_doctor(commands::review::DoctorOptions {
                    base_url,
                    workspace: workspace.as_deref(),
                    json,
                    worker,
                    connection,
                    provider: provider.as_deref(),
                    repository: repository.as_deref(),
                })
                .await
            }
            Some(ReviewSub::Status { mr_url, json }) => {
                commands::review::run_status(base_url, workspace.as_deref(), &mr_url, json).await
            }
            Some(ReviewSub::Findings { mr_url, json }) if Uuid::parse_str(&mr_url).is_ok() => {
                if let Err(error) = commands::review::resolve_output_format(
                    engine::render::current(),
                    json,
                    "review findings",
                ) {
                    return engine::exit::report(&error);
                }
                commands::public_api::run_folded(
                    base_url,
                    workspace.as_deref(),
                    yes,
                    commands::public_api::REVIEW_FINDING,
                    vec![mr_url],
                )
                .await
            }
            Some(ReviewSub::Findings { mr_url, json }) => {
                commands::review::run_findings(base_url, workspace.as_deref(), &mr_url, json).await
            }
            Some(ReviewSub::Watch {
                mr_url,
                json,
                timeout,
                fail_on,
            }) => {
                commands::review::run_watch(
                    base_url,
                    workspace.as_deref(),
                    &mr_url,
                    json,
                    timeout,
                    fail_on,
                )
                .await
            }
        },
        Command::Cyber(args) => match args.command {
            CyberSub::Public(argv) => {
                public_command(base_url, workspace.as_deref(), yes, Some("cyber"), argv).await
            }
            CyberSub::App(args) => {
                commands::cyber::app(base_url, workspace.as_deref(), args.command).await
            }
            CyberSub::Domain(args) => {
                commands::cyber::domain(base_url, workspace.as_deref(), args.command).await
            }
            CyberSub::Run(args) => {
                commands::cyber::run(base_url, workspace.as_deref(), args.command).await
            }
            CyberSub::Discover {
                run_id,
                max_urls,
                timeout,
                json,
            } => {
                commands::cyber_discovery::discover(
                    base_url,
                    workspace.as_deref(),
                    run_id,
                    max_urls,
                    timeout,
                    wants_json(json, output_format),
                )
                .await
            }
            CyberSub::Probe(args) => {
                commands::cyber::probe(base_url, workspace.as_deref(), args.command).await
            }
            CyberSub::Finding(args) => {
                commands::cyber::finding(base_url, workspace.as_deref(), args.command).await
            }
            CyberSub::Memory(args) => match args.command {
                CyberMemorySub::Pull {
                    app_id,
                    output,
                    include_context,
                    json,
                } => {
                    commands::cyber_memory::pull(
                        base_url,
                        workspace.as_deref(),
                        app_id,
                        &output,
                        include_context,
                        wants_json(json, output_format),
                    )
                    .await
                }
            },
            CyberSub::Config(args) => match args.command {
                CyberConfigSub::Show { json } => {
                    commands::cyber_config::show(wants_json(json, output_format))
                }
                CyberConfigSub::Get { key, json } => {
                    commands::cyber_config::get(&key, wants_json(json, output_format))
                }
                CyberConfigSub::Set {
                    key,
                    value,
                    user,
                    json,
                } => {
                    commands::cyber_config::set(&key, &value, user, wants_json(json, output_format))
                }
            },
            CyberSub::Doctor { fix, json } => {
                commands::cyber_doctor::doctor(fix, wants_json(json, output_format)).await
            }
            CyberSub::Pentest {
                target,
                mode,
                teammates,
                run_id,
                state_dir,
                repo,
                headless,
                dry_run,
                json,
            } => {
                commands::cyber_pentest::run(
                    base_url,
                    workspace.as_deref(),
                    commands::cyber_pentest::PentestOptions {
                        target,
                        mode,
                        teammates,
                        run_id,
                        state_dir,
                        repo,
                        headless,
                        dry_run,
                        json: wants_json(json, output_format),
                    },
                )
                .await
            }
            CyberSub::Git(args) => match args.command {
                CyberGitSub::Join { root, worker, json } => {
                    commands::cyber_git::cmd_join(root, worker, wants_json(json, output_format))
                }
                CyberGitSub::BlobPut {
                    root,
                    file,
                    media_type,
                    json,
                } => commands::cyber_git::cmd_blob_put(
                    root,
                    file,
                    media_type,
                    wants_json(json, output_format),
                ),
                CyberGitSub::Integrate {
                    root,
                    worker,
                    commit,
                    json,
                } => commands::cyber_git::cmd_integrate(
                    root,
                    worker,
                    commit,
                    wants_json(json, output_format),
                ),
                CyberGitSub::Restore { root, bundle, json } => {
                    commands::cyber_git::cmd_restore(root, bundle, wants_json(json, output_format))
                }
                CyberGitSub::Board { root, json } => {
                    commands::cyber_git::cmd_board(root, wants_json(json, output_format))
                }
                CyberGitSub::Clusters { root, json } => {
                    commands::cyber_git::cmd_clusters(root, wants_json(json, output_format))
                }
                CyberGitSub::CheckNovelty {
                    root,
                    endpoint,
                    vuln_class,
                    auth_context,
                    json,
                } => commands::cyber_git::cmd_check_novelty(
                    root,
                    endpoint,
                    vuln_class,
                    auth_context,
                    wants_json(json, output_format),
                ),
                CyberGitSub::Hook { name } => commands::cyber_git::cmd_hook(&name),
            },
        },
        Command::Infra(args) => commands::infra::run(args).await,
        Command::Worker(args) => commands::worker::run(base_url, workspace.as_deref(), args).await,
        Command::Update(args) => {
            commands::update::run(
                args.force,
                args.version.as_deref(),
                wants_json(args.json, output_format),
                base_url,
            )
            .await
        }
        Command::Agent(args) => {
            commands::agent::run(base_url, workspace.as_deref(), args.args).await
        }
        Command::Completion { shell } => commands::completion::run(shell, &mut Cli::command()),
        Command::Remote(args) => commands::remote::run(args).await,
        Command::RemoteBridge(args) => commands::remote::bridge(args).await,
        Command::RemoteHost(args) => commands::remote::host(args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_and_argument_explains_itself() {
        fn walk(command: &clap::Command, path: &str, missing: &mut Vec<String>) {
            if command.get_about().is_none() && !path.is_empty() {
                missing.push(path.to_string());
            }
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                if id != "help" && id != "version" && arg.get_help().is_none() {
                    missing.push(format!("{path} <{id}>"));
                }
            }
            for sub in command.get_subcommands() {
                walk(sub, &format!("{path} {}", sub.get_name()), missing);
            }
        }
        let mut missing = Vec::new();
        walk(&Cli::command(), "", &mut missing);
        assert!(missing.is_empty(), "add help text for: {missing:#?}");
    }

    #[test]
    fn no_uninstall_command_and_doctor_stays_listed() {
        let tree = Cli::command();
        let found: Vec<&str> = tree
            .get_subcommands()
            .flat_map(|sub| std::iter::once(sub.get_name()).chain(sub.get_all_aliases()))
            .filter(|name| name.contains("uninstall") || *name == "remove")
            .collect();
        assert!(found.is_empty(), "top-level uninstall commands: {found:?}");
        let doctor = tree.find_subcommand("doctor").expect("doctor");
        assert!(!doctor.is_hide_set());
    }

    #[test]
    fn login_shows_device_auth_and_keeps_no_browser_hidden() {
        let cli = Cli::try_parse_from(["cloudthinker", "login", "--device-auth", "--no-browser"])
            .expect("valid login args");
        match cli.command.expect("a named subcommand") {
            Command::Login(args) => assert!(args.device_auth && args.no_browser),
            _ => panic!("expected login command"),
        }
        let login = Cli::command();
        let login = login.find_subcommand("login").expect("login");
        let shown: Vec<_> = login
            .get_arguments()
            .filter(|arg| !arg.is_hide_set())
            .map(|arg| arg.get_id().as_str().to_string())
            .collect();
        assert!(shown.contains(&"device_auth".to_string()));
        assert!(!shown.contains(&"no_browser".to_string()));
    }

    #[test]
    fn ca_cli_skill_keeps_agent_arguments_verbatim() {
        let cli = Cli::try_parse_from(["cloudthinker", "agent", "--skill", "chat"])
            .expect("valid agent args");
        assert!(cli.skill.is_none());
        match cli.command.expect("a named subcommand") {
            Command::Agent(args) => assert_eq!(args.args, ["--skill", "chat"].map(OsString::from)),
            _ => panic!("expected agent command"),
        }
    }

    #[test]
    fn agent_captures_every_trailing_argument_verbatim() {
        let cli = Cli::try_parse_from([
            "cloudthinker",
            "agent",
            "-p",
            "hello",
            "--model",
            "cloudthinker/pro",
        ])
        .expect("valid agent args");

        match cli.command.expect("a named subcommand") {
            Command::Agent(args) => assert_eq!(
                args.args,
                ["-p", "hello", "--model", "cloudthinker/pro"]
                    .map(OsString::from)
                    .to_vec()
            ),
            _ => panic!("expected agent command"),
        }
    }

    #[test]
    fn agent_hands_the_help_flag_to_the_local_agent() {
        for flag in ["--help", "-h"] {
            let cli = Cli::try_parse_from(["cloudthinker", "agent", flag, "--tui-mode"])
                .expect("valid agent args");

            match cli.command.expect("a named subcommand") {
                Command::Agent(args) => {
                    assert_eq!(args.args, [flag, "--tui-mode"].map(OsString::from).to_vec())
                }
                _ => panic!("expected agent command"),
            }
        }
    }

    #[test]
    fn agent_passes_a_global_option_name_through_after_a_double_dash() {
        let cli = Cli::try_parse_from(["cloudthinker", "agent", "--", "--workspace", "mine"])
            .expect("valid agent args");

        match cli.command.expect("a named subcommand") {
            Command::Agent(args) => assert_eq!(
                args.args,
                ["--workspace", "mine"].map(OsString::from).to_vec()
            ),
            _ => panic!("expected agent command"),
        }
    }

    #[test]
    fn a_bare_invocation_runs_the_agent_with_no_arguments() {
        let cli = Cli::try_parse_from(["cloudthinker"]).expect("a bare invocation parses");

        assert!(cli.command.is_none());
    }

    #[test]
    fn a_bare_invocation_takes_the_agent_screen_mode() {
        let cli = Cli::try_parse_from(["cloudthinker", "--tui-mode", "regular"])
            .expect("a bare invocation with a screen mode parses");

        assert!(cli.command.is_none());
        assert_eq!(cli.tui_mode.as_deref(), Some("regular"));
        assert!(Cli::try_parse_from(["cloudthinker", "--tui-mode", "tiny"]).is_err());
    }

    #[test]
    fn a_bare_invocation_keeps_its_global_options() {
        let cli = Cli::try_parse_from(["cloudthinker", "--workspace", "ops"])
            .expect("a bare invocation with globals parses");

        assert!(cli.command.is_none());
        assert_eq!(cli.workspace.as_deref(), Some("ops"));
    }

    #[test]
    fn only_a_url_flag_counts_as_a_request_to_remember_the_address() {
        for args in [
            [
                "cloudthinker",
                "login",
                "--url",
                "https://dev.cloudthinker.io",
            ],
            [
                "cloudthinker",
                "--url",
                "https://dev.cloudthinker.io",
                "login",
            ],
        ] {
            let matches = Cli::command()
                .try_get_matches_from(args)
                .expect("valid login args");
            assert_eq!(origin_source(&matches), OriginSource::Flag, "{args:?}");
        }
        let matches = Cli::command()
            .try_get_matches_from(["cloudthinker", "login"])
            .expect("valid login args");
        assert_ne!(origin_source(&matches), OriginSource::Flag);
    }

    #[test]
    fn cyber_discovery_defaults_and_bounds() {
        let args = [
            "cloudthinker",
            "cyber",
            "discover",
            "00000000-0000-0000-0000-000000000001",
        ];
        let cli = Cli::try_parse_from(args).unwrap();
        let Some(Command::Cyber(parsed)) = cli.command else {
            panic!("expected Cyber command");
        };
        assert!(matches!(
            parsed.command,
            CyberSub::Discover {
                max_urls: 5000,
                timeout: 720,
                json: false,
                ..
            }
        ));
        for (flag, value) in [
            ("--max-urls", "0"),
            ("--max-urls", "20001"),
            ("--timeout", "0"),
            ("--timeout", "721"),
        ] {
            assert!(Cli::try_parse_from(args.into_iter().chain([flag, value])).is_err());
        }
        assert!(
            Cli::try_parse_from(args.into_iter().chain([
                "--max-urls",
                "20",
                "--timeout",
                "45",
                "--json"
            ]))
            .is_ok()
        );
    }

    #[test]
    fn cyber_operational_surface_parses_canonical_commands() {
        let cases = [
            vec![
                "cyber",
                "run",
                "open",
                "--name",
                "Store",
                "--target",
                "https://store.test",
            ],
            vec![
                "cyber",
                "config",
                "set",
                "auth.primary",
                "CYBER_PRIMARY_AUTH",
            ],
            vec!["cyber", "app", "ls"],
            vec!["cyber", "doctor"],
            vec!["cyber", "doctor", "--fix"],
            vec!["cyber", "domain", "ls"],
            vec!["cyber", "domain", "add", "example.com"],
            vec![
                "cyber",
                "domain",
                "verify",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "cyber",
                "run",
                "cancel",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "cyber",
                "finding",
                "ls",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "cyber",
                "finding",
                "get",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "cyber",
                "finding",
                "export",
                "00000000-0000-0000-0000-000000000001",
            ],
        ];
        for args in cases {
            let mut argv = vec!["cloudthinker"];
            argv.extend(args);
            Cli::try_parse_from(argv).expect("canonical cyber command parses");
        }
    }

    #[test]
    fn global_format_json_resolves_for_json_capable_commands() {
        use engine::render::{OutputFormat, wants_json};
        type JsonFlagCase = (
            &'static str,
            Vec<&'static str>,
            fn(&Command) -> Option<bool>,
        );

        let cases: Vec<JsonFlagCase> = vec![
            (
                "chat prompt",
                vec!["chat", "-p", "hello"],
                |cmd| match cmd {
                    Command::Chat(args) => Some(args.json),
                    _ => None,
                },
            ),
            (
                "chat status",
                vec!["chat", "status", "00000000-0000-0000-0000-000000000001"],
                |cmd| match cmd {
                    Command::Chat(ChatArgs {
                        command: Some(ChatSub::Status { json, .. }),
                        ..
                    }) => Some(*json),
                    _ => None,
                },
            ),
            (
                "chat trace",
                vec!["chat", "trace", "00000000-0000-0000-0000-000000000001"],
                |cmd| match cmd {
                    Command::Chat(ChatArgs {
                        command: Some(ChatSub::Trace { json, .. }),
                        ..
                    }) => Some(*json),
                    _ => None,
                },
            ),
            (
                "chat search",
                vec!["chat", "search", "timeout"],
                |cmd| match cmd {
                    Command::Chat(ChatArgs {
                        command: Some(ChatSub::Search { json, .. }),
                        ..
                    }) => Some(*json),
                    _ => None,
                },
            ),
            (
                "chat decline",
                vec!["chat", "decline", "00000000-0000-0000-0000-000000000001"],
                |cmd| match cmd {
                    Command::Chat(ChatArgs {
                        command: Some(ChatSub::Decline { json, .. }),
                        ..
                    }) => Some(*json),
                    _ => None,
                },
            ),
            ("api list", vec!["api", "--list"], |cmd| match cmd {
                Command::Api(args) => Some(args.json),
                _ => None,
            }),
            ("update", vec!["update"], |cmd| match cmd {
                Command::Update(args) => Some(args.json),
                _ => None,
            }),
            ("whoami", vec!["whoami"], |cmd| match cmd {
                Command::Whoami { json } => Some(*json),
                _ => None,
            }),
            ("doctor", vec!["doctor"], |cmd| match cmd {
                Command::Doctor { json, .. } => Some(*json),
                _ => None,
            }),
            ("auth status", vec!["auth", "status"], |cmd| match cmd {
                Command::Auth(AuthArgs {
                    command: AuthSub::Status { json },
                }) => Some(*json),
                _ => None,
            }),
            (
                "connections show",
                vec!["connections", "show", "aws"],
                |cmd| match cmd {
                    Command::Connections(ConnectionsArgs {
                        command: ConnectionsSub::Show { json, .. },
                    }) => Some(*json),
                    _ => None,
                },
            ),
            (
                "cyber discover",
                vec!["cyber", "discover", "00000000-0000-0000-0000-000000000001"],
                |cmd| match cmd {
                    Command::Cyber(CyberArgs {
                        command: CyberSub::Discover { json, .. },
                    }) => Some(*json),
                    _ => None,
                },
            ),
            (
                "cyber git board",
                vec!["cyber", "git", "board"],
                |cmd| match cmd {
                    Command::Cyber(CyberArgs {
                        command:
                            CyberSub::Git(CyberGitArgs {
                                command: CyberGitSub::Board { json, .. },
                            }),
                    }) => Some(*json),
                    _ => None,
                },
            ),
            ("review local", vec!["review"], |cmd| match cmd {
                Command::Review(args) => Some(args.json),
                _ => None,
            }),
        ];

        for (label, base_args, extract_json) in cases {
            let mut argv_default = vec!["cloudthinker"];
            argv_default.extend(&base_args);
            let parsed = Cli::try_parse_from(argv_default).expect("default args parse");
            let local = extract_json(parsed.command.as_ref().expect("command"))
                .expect("matched expected command");
            assert_eq!(parsed.format, None, "{label}: default format");
            assert!(
                !wants_json(local, parsed.format),
                "{label}: default not json"
            );

            let mut argv_fmt_before = vec!["cloudthinker", "--format", "json"];
            argv_fmt_before.extend(&base_args);
            let parsed = Cli::try_parse_from(argv_fmt_before).expect("format-before args parse");
            let local = extract_json(parsed.command.as_ref().expect("command"))
                .expect("matched expected command");
            assert_eq!(
                parsed.format,
                Some(OutputFormat::Json),
                "{label}: format before"
            );
            assert!(
                wants_json(local, parsed.format),
                "{label}: --format json before"
            );

            let mut argv_fmt_after = vec!["cloudthinker"];
            argv_fmt_after.extend(&base_args);
            argv_fmt_after.extend(["--format", "json"]);
            let parsed = Cli::try_parse_from(argv_fmt_after).expect("format-after args parse");
            let local = extract_json(parsed.command.as_ref().expect("command"))
                .expect("matched expected command");
            assert_eq!(
                parsed.format,
                Some(OutputFormat::Json),
                "{label}: format after"
            );
            assert!(
                wants_json(local, parsed.format),
                "{label}: --format json after"
            );

            let mut argv_local = vec!["cloudthinker"];
            argv_local.extend(&base_args);
            argv_local.push("--json");
            let parsed = Cli::try_parse_from(argv_local).expect("local --json args parse");
            let local = extract_json(parsed.command.as_ref().expect("command"))
                .expect("matched expected command");
            assert!(wants_json(local, parsed.format), "{label}: local --json");

            let mut argv_table = vec!["cloudthinker"];
            argv_table.extend(&base_args);
            argv_table.extend(["--format", "table"]);
            let parsed = Cli::try_parse_from(argv_table).expect("--format table args parse");
            let local = extract_json(parsed.command.as_ref().expect("command"))
                .expect("matched expected command");
            assert!(
                !wants_json(local, parsed.format),
                "{label}: --format table keeps non-json"
            );
        }
    }

    #[test]
    fn extract_help_url_handles_separate_equals_and_double_dash() {
        let to_vec = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            extract_help_url(&to_vec(&["--url", "https://dev.cloudthinker.io", "--help"])).as_deref(),
            Some("https://dev.cloudthinker.io")
        );
        assert_eq!(
            extract_help_url(&to_vec(&["connections", "--help", "--url=https://dev.cloudthinker.io"]))
                .as_deref(),
            Some("https://dev.cloudthinker.io")
        );
        assert_eq!(
            extract_help_url(&to_vec(&["--help", "--", "--url", "https://ignored.example"])),
            None
        );
    }

    #[test]
    fn approval_kind_arg_accepts_connection_exec_write_snake_and_kebab() {
        for flag in ["connection_exec_write", "connection-exec-write"] {
            let parsed = Cli::try_parse_from(["cloudthinker", "approvals", "list", "--kind", flag])
                .expect("parse approval kind");
            match parsed.command {
                Some(Command::Approvals(ApprovalsArgs {
                    command: ApprovalsSub::List { kind, .. },
                })) => {
                    assert_eq!(kind.len(), 1);
                    assert_eq!(
                        ApprovalKind::from(kind[0]),
                        ApprovalKind::ConnectionExecWrite
                    );
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }
}
