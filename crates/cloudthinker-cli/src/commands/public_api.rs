use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use cloudthinker_client::spec::{Method, Operation, OperationTable, Param, ParamKind};
use cloudthinker_client::{
    BodyField, BodyInput, CtClient, CtError, PublicCall, PublicReply, QueryValue, SpecFreshness,
    operation_summary,
};

use crate::engine::confirm::{self, Consent};
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::engine::render::{self, OutputFormat, RenderConfig};
use crate::engine::watch::{Poll, WatchConfig, watch};

use super::chat::listen_for_interrupt;
use super::{build_client, env_token_is_set};

const BODY_MAX_BYTES: u64 = 256 * 1024;
const ACCUMULATED_OUTPUT_MAX_BYTES: usize = 16 * 1024 * 1024;
const ARG_WORKSPACE: &str = "workspace";
const ARG_BODY: &str = "body";
const ARG_SET: &str = "set";
const ARG_ALL: &str = "all";
const ARG_WAIT: &str = "wait";
const ARG_POLL_INTERVAL: &str = "poll-interval";
const ARG_WAIT_TIMEOUT: &str = "wait-timeout";
const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
const ARG_IDEMPOTENCY: &str = "key";
const ARG_IF_MATCH: &str = "etag";
const ARG_QUERY: &str = "query";
const ARG_YES: &str = "yes";
pub const REVIEW_FINDING: &str = "review.findings.get";
const FOLDED: [&str; 1] = [REVIEW_FINDING];
const HEADER_IF_MATCH: &str = "if-match";
const TYPO_SCORE: f64 = 0.85;

pub enum Target {
    Command(Vec<String>, Box<Command>),
    Api(Vec<String>),
}

#[derive(Debug, Default)]
struct ExtractedGlobals {
    url: Option<String>,
    workspace: Option<String>,
    format: Option<OutputFormat>,
    json: bool,
    quiet: bool,
    verbose: bool,
    no_header: bool,
    rest: Vec<String>,
}

fn is_public_api_boolean_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--all" | "--wait" | "--yes" | "-y" | "--help" | "-h" | "--version" | "-V"
    )
}

fn is_public_api_value_flag(arg: &str) -> bool {
    if arg.contains('=') || is_public_api_boolean_flag(arg) {
        return false;
    }
    // Every non-boolean `--<flag>` on public API commands (static flags like
    // --body/--set/--query/--key/--etag/--poll-interval/--wait-timeout as well as
    // every OpenAPI-generated query parameter like --cursor/--limit/--since)
    // consumes the next token as its value.
    arg.starts_with("--") && arg.len() > 2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublicOutputOptions {
    quiet: bool,
}

fn resolve_output_options(
    extracted: &ExtractedGlobals,
    global: RenderConfig,
) -> Result<PublicOutputOptions, CtError> {
    let format = extracted.format.or(global.format);
    let no_header = extracted.no_header || global.no_header;
    let quiet = extracted.quiet || global.quiet;
    if let Some(other) = format
        && other != OutputFormat::Json
    {
        return Err(CtError::Usage(format!(
            "public API commands return JSON only and do not support --format {}; use --format json or omit --format",
            other.as_str()
        )));
    }
    if no_header {
        return Err(CtError::Usage(
            "public API commands return JSON only and do not support --no-header; remove --no-header"
                .into(),
        ));
    }
    let _ = extracted.json;
    Ok(PublicOutputOptions { quiet })
}

fn extract_global_flags(argv: Vec<String>) -> Result<ExtractedGlobals, CtError> {
    let mut out = ExtractedGlobals::default();
    let mut iter = argv.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.rest.push(arg);
            out.rest.extend(iter);
            break;
        }
        match arg.as_str() {
            "--url" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CtError::Usage("--url requires a value".into()))?;
                if value.trim().is_empty() {
                    return Err(CtError::Usage("`url` needs a non-blank value".into()));
                }
                out.url = Some(value);
            }
            "--workspace" | "-w" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CtError::Usage("--workspace requires a value".into()))?;
                if value.trim().is_empty() {
                    return Err(CtError::Usage(
                        "Pass a workspace ID or leave out --workspace.".into(),
                    ));
                }
                out.workspace = Some(value);
            }
            "--format" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CtError::Usage("--format requires a value".into()))?;
                let parsed = OutputFormat::parse(&value).ok_or_else(|| {
                    CtError::Usage(format!(
                        "invalid value '{value}' for '--format'; expected one of: table, tsv, csv, json, toon, id"
                    ))
                })?;
                out.format = Some(parsed);
            }
            "--json" => {
                out.json = true;
            }
            "--quiet" | "-q" => {
                out.quiet = true;
            }
            "--verbose" => {
                out.verbose = true;
            }
            "--no-header" => {
                out.no_header = true;
            }
            other if other.starts_with("--url=") => {
                let value = &other["--url=".len()..];
                if value.trim().is_empty() {
                    return Err(CtError::Usage("`url` needs a non-blank value".into()));
                }
                out.url = Some(value.to_owned());
            }
            other if other.starts_with("--workspace=") => {
                let value = &other["--workspace=".len()..];
                if value.trim().is_empty() {
                    return Err(CtError::Usage(
                        "Pass a workspace ID or leave out --workspace.".into(),
                    ));
                }
                out.workspace = Some(value.to_owned());
            }
            other if other.starts_with("-w=") => {
                let value = &other["-w=".len()..];
                if value.trim().is_empty() {
                    return Err(CtError::Usage(
                        "Pass a workspace ID or leave out --workspace.".into(),
                    ));
                }
                out.workspace = Some(value.to_owned());
            }
            other if other.starts_with("--format=") => {
                let value = &other["--format=".len()..];
                let parsed = OutputFormat::parse(value).ok_or_else(|| {
                    CtError::Usage(format!(
                        "invalid value '{value}' for '--format'; expected one of: table, tsv, csv, json, toon, id"
                    ))
                })?;
                out.format = Some(parsed);
            }
            other if is_public_api_value_flag(other) => {
                out.rest.push(arg);
                if let Some(value) = iter.next() {
                    out.rest.push(value);
                }
            }
            _ => out.rest.push(arg),
        }
    }
    Ok(out)
}

pub async fn run(base_url: &str, workspace: Option<&str>, yes: bool, target: Target) -> ExitCode {
    if let Target::Command(argv, cli) = &target
        && let Some(usage) = hand_conflict(cli, argv)
    {
        return clap_exit(&usage);
    }
    let (extracted, target) = match target {
        Target::Command(argv, cli) => match extract_global_flags(argv) {
            Ok(mut extracted) => {
                let rest = std::mem::take(&mut extracted.rest);
                (extracted, Target::Command(rest, cli))
            }
            Err(err) => return exit::report(&err),
        },
        Target::Api(argv) => match extract_global_flags(argv) {
            Ok(mut extracted) => {
                let rest = std::mem::take(&mut extracted.rest);
                (extracted, Target::Api(rest))
            }
            Err(err) => return exit::report(&err),
        },
    };
    let output_opts = match resolve_output_options(&extracted, render::current()) {
        Ok(opts) => opts,
        Err(err) => return exit::report(&err),
    };
    if extracted.verbose {
        cloudthinker_client::cli_log::set_verbose(true);
    }
    let effective_url = extracted.url.as_deref().unwrap_or(base_url);
    let effective_workspace = extracted.workspace.as_deref().or(workspace);
    let store_workspace = if env_token_is_set() {
        if let Some(raw) = effective_workspace {
            if uuid::Uuid::parse_str(raw).is_err() {
                return exit::report(&CtError::Usage(format!(
                    "with CLOUDTHINKER_TOKEN, pass the workspace as a UUID, not '{raw}'"
                )));
            }
            Some(raw)
        } else {
            None
        }
    } else {
        effective_workspace
    };
    let client = match build_client(effective_url, store_workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    let spec = match client.public_spec().await {
        Ok(spec) => spec,
        Err(err) => {
            return match target {
                Target::Command(argv, cli) => hand_typo(&cli, &argv)
                    .map_or_else(|| exit::report(&err), |usage| clap_exit(&usage)),
                Target::Api(_) => exit::report(&err),
            };
        }
    };
    if spec.freshness == SpecFreshness::Offline && !output_opts.quiet {
        output::warn("the server is unreachable; using the saved public API spec");
    }
    let parsed = match target {
        Target::Command(argv, _) => parse_command(&spec.table, argv),
        Target::Api(argv) => parse_api(&spec.table, argv),
    };
    let (op, matches, raw_path) = match parsed {
        Ok(parsed) => parsed,
        Err(Stop::Clap(error)) => return clap_exit(&error),
        Err(Stop::Ct(error)) => return exit::report(&error),
    };
    let explicit = matches
        .try_get_one::<String>(ARG_WORKSPACE)
        .ok()
        .flatten()
        .map(String::as_str)
        .or(effective_workspace)
        .map(str::to_string);
    let explicit = match explicit {
        None if op.workspace_scoped && raw_path.is_none() => {
            match client.default_workspace().await {
                Ok(id) => Some(id.to_string()),
                Err(err) => return exit::report(&err),
            }
        }
        explicit => explicit,
    };
    let call = match build_call(&client, op, &matches, raw_path.clone(), explicit.as_deref()) {
        Ok(call) => call,
        Err(err) => return exit::report(&err),
    };
    let wait_opts = parse_wait_options(&matches, output_opts.quiet);
    let yes = yes
        || matches
            .try_get_one::<bool>(ARG_YES)
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false);
    if op.confirm
        && let Some(code) = confirm_call(op, &call, yes)
    {
        return code;
    }
    match wait_opts {
        None => send(&client, &call, output_opts.quiet).await,
        Some(opts) => {
            send_and_wait(
                &client,
                &spec.table,
                op,
                &call,
                raw_path.as_deref(),
                explicit.as_deref(),
                opts,
            )
            .await
        }
    }
}

fn confirm_call(op: &Operation, call: &PublicCall, yes: bool) -> Option<ExitCode> {
    match confirm::consent_gate(yes, confirm::interactive()) {
        Consent::Given => None,
        Consent::Refuse => {
            output::eprintln_error(&format!(
                "{} asks you to confirm, and no terminal can answer. Run it again with --yes.",
                output::terminal_text(&op.id)
            ));
            Some(ExitCode::Usage)
        }
        Consent::Ask => {
            let prompt = format!(
                "Run {} {} ({})? [y/N] ",
                call.method,
                output::terminal_text(&call.path),
                output::terminal_text(&op.id)
            );
            if confirm::ask(&prompt, "nothing was sent", &mut std::io::stdin().lock()) {
                None
            } else {
                output::progress("Cancelled. Nothing was sent.");
                Some(ExitCode::JobFailed)
            }
        }
    }
}

enum Stop {
    Clap(clap::Error),
    Ct(CtError),
}

fn parse_command(
    table: &OperationTable,
    argv: Vec<String>,
) -> Result<(&Operation, ArgMatches, Option<String>), Stop> {
    let tree = targeted_command_tree(table, &argv);
    let matches = tree
        .try_get_matches_from(std::iter::once("cloudthinker".to_string()).chain(argv))
        .map_err(Stop::Clap)?;
    let mut words = Vec::new();
    let mut leaf = &matches;
    while let Some((name, sub)) = leaf.subcommand() {
        words.push(name);
        leaf = sub;
    }
    let op = table
        .operations
        .iter()
        .find(|op| op.cli.words() == words)
        .ok_or_else(unknown)?;
    Ok((op, leaf.clone(), None))
}

fn is_subcommand_token(arg: &str) -> bool {
    !arg.is_empty() && !arg.starts_with('-') && arg != "help"
}

fn targeted_command_tree(table: &OperationTable, argv: &[String]) -> Command {
    let Some(module) = argv.first().filter(|arg| is_subcommand_token(arg)) else {
        return command_tree(table);
    };
    if let (Some(resource), Some(verb)) = (
        argv.get(1).filter(|arg| is_subcommand_token(arg)),
        argv.get(2).filter(|arg| is_subcommand_token(arg)),
    ) && let Some(op) = table.operations.iter().find(|op| {
        op.cli.module == *module
            && op.cli.resource.as_deref() == Some(resource.as_str())
            && op.cli.verb == *verb
    }) {
        let resource_cmd = Command::new(resource.clone())
            .about(format!("{module} {resource}"))
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(verb_command(op, op.cli.verb.clone()));
        let module_cmd = Command::new(module.clone())
            .about(format!("CloudThinker {module} public API"))
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(resource_cmd);
        return Command::new("cloudthinker")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(module_cmd);
    }
    if let Some(second) = argv.get(1).filter(|arg| is_subcommand_token(arg)) {
        if let Some(op) = table.operations.iter().find(|op| {
            op.cli.module == *module && op.cli.resource.is_none() && op.cli.verb == *second
        }) {
            let module_cmd = Command::new(module.clone())
                .about(format!("CloudThinker {module} public API"))
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(verb_command(op, op.cli.verb.clone()));
            return Command::new("cloudthinker")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(module_cmd);
        }
        let resource_ops: Vec<&Operation> = table
            .operations
            .iter()
            .filter(|op| {
                op.cli.module == *module && op.cli.resource.as_deref() == Some(second.as_str())
            })
            .collect();
        if !resource_ops.is_empty() {
            let mut resource_cmd = Command::new(second.clone())
                .about(format!("{module} {second}"))
                .subcommand_required(true)
                .arg_required_else_help(true);
            for op in resource_ops {
                resource_cmd = resource_cmd.subcommand(verb_command(op, op.cli.verb.clone()));
            }
            let module_cmd = Command::new(module.clone())
                .about(format!("CloudThinker {module} public API"))
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(resource_cmd);
            return Command::new("cloudthinker")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(module_cmd);
        }
    }
    if table.operations.iter().any(|op| op.cli.module == *module) {
        return Command::new("cloudthinker")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(module_command(table, module));
    }
    command_tree(table)
}

fn parse_api(
    table: &OperationTable,
    argv: Vec<String>,
) -> Result<(&Operation, ArgMatches, Option<String>), Stop> {
    let mut words = argv.into_iter();
    let first = words.next().ok_or_else(|| {
        Stop::Ct(CtError::Usage(
            "name an operation (`cloudthinker api resolve.incidents.list`) or a method and path (`cloudthinker api GET /v1/workspaces/<id>/resolve/incidents`)".into(),
        ))
    })?;
    if let Some(method) = Method::parse(&first) {
        let path = words
            .next()
            .ok_or_else(|| Stop::Ct(CtError::Usage(format!("give the path after {method}"))))?;
        let op = table
            .match_raw(method, &path)
            .map_err(|e| Stop::Ct(CtError::Usage(e.to_string())))?;
        let matches = raw_command(op)
            .try_get_matches_from(std::iter::once(format!("api {method}")).chain(words))
            .map_err(Stop::Clap)?;
        return Ok((op, matches, Some(path)));
    }
    let op = table.find(&first).ok_or_else(|| {
        Stop::Ct(CtError::Usage(format!(
            "no public operation is named {first}; `cloudthinker api --list` shows them"
        )))
    })?;
    let matches = verb_command(op, op.id.clone())
        .try_get_matches_from(std::iter::once(op.id.clone()).chain(words))
        .map_err(Stop::Clap)?;
    Ok((op, matches, None))
}

fn unknown() -> Stop {
    Stop::Ct(CtError::Usage(
        "unknown command; `cloudthinker --help` lists the commands".into(),
    ))
}

fn hand_word<'a>(cli: &Command, argv: &'a [String]) -> Option<&'a String> {
    argv.iter().find(|word| *word != cli.get_name())
}

fn hand_names(cli: &Command) -> impl Iterator<Item = &str> {
    cli.get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .map(Command::get_name)
}

fn hand_conflict(cli: &Command, argv: &[String]) -> Option<clap::Error> {
    let word = hand_word(cli, argv)?;
    hand_names(cli).any(|name| name == word).then(|| {
        cli.clone().error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("the subcommand '{word}' cannot be used with the options given before it"),
        )
    })
}

fn hand_typo(cli: &Command, argv: &[String]) -> Option<clap::Error> {
    let word = hand_word(cli, argv)?;
    let (score, name) = hand_names(cli)
        .map(|name| (strsim::jaro(word, name), name))
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    (score > TYPO_SCORE).then(|| {
        cli.clone().error(
            clap::error::ErrorKind::InvalidSubcommand,
            format!(
                "unrecognized subcommand '{word}'\n\n  tip: a similar subcommand exists: '{name}'"
            ),
        )
    })
}

fn clap_exit(error: &clap::Error) -> ExitCode {
    if error.print().is_err() {
        return ExitCode::JobFailed;
    }
    match error.kind() {
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
            ExitCode::Ok
        }
        _ => ExitCode::Usage,
    }
}

pub async fn run_folded(
    base_url: &str,
    workspace: Option<&str>,
    yes: bool,
    operation: &str,
    args: Vec<String>,
) -> ExitCode {
    let argv = std::iter::once(operation.to_string()).chain(args).collect();
    run(base_url, workspace, yes, Target::Api(argv)).await
}

pub async fn list(base_url: &str, workspace: Option<&str>, json: bool) -> ExitCode {
    let store_workspace = if env_token_is_set() { None } else { workspace };
    let client = match build_client(base_url, store_workspace) {
        Ok(client) => client,
        Err(err) => return exit::report(&err),
    };
    match client.public_spec().await {
        Ok(spec) => exit::finish_output(output::emit_public_operations(&spec.table, json)),
        Err(err) => exit::report(&err),
    }
}

fn module_command(table: &OperationTable, module: &str) -> Command {
    let mut direct: Vec<&Operation> = Vec::new();
    let mut by_resource: BTreeMap<&str, Vec<&Operation>> = BTreeMap::new();
    for op in table.operations.iter().filter(|op| op.cli.module == module) {
        match op.cli.resource.as_deref() {
            None => direct.push(op),
            Some(resource) => by_resource.entry(resource).or_default().push(op),
        }
    }
    build_module_command(module, &direct, &by_resource)
}

fn build_module_command(
    module: &str,
    direct: &[&Operation],
    by_resource: &BTreeMap<&str, Vec<&Operation>>,
) -> Command {
    let mut module_cmd = Command::new(module.to_string())
        .about(format!("CloudThinker {module} public API"))
        .subcommand_required(true)
        .arg_required_else_help(true);
    for op in direct {
        module_cmd = module_cmd.subcommand(verb_command(op, op.cli.verb.clone()));
    }
    for (resource, ops) in by_resource {
        let mut resource_cmd = Command::new((*resource).to_string())
            .about(format!("{module} {resource}"))
            .subcommand_required(true)
            .arg_required_else_help(true);
        for op in ops {
            resource_cmd = resource_cmd.subcommand(verb_command(op, op.cli.verb.clone()));
        }
        module_cmd = module_cmd.subcommand(resource_cmd);
    }
    module_cmd
}

fn command_tree(table: &OperationTable) -> Command {
    let mut root = Command::new("cloudthinker")
        .subcommand_required(true)
        .arg_required_else_help(true);
    type ModuleGroup<'a> = (Vec<&'a Operation>, BTreeMap<&'a str, Vec<&'a Operation>>);
    let mut grouped: BTreeMap<&str, ModuleGroup<'_>> = BTreeMap::new();
    for op in &table.operations {
        let (direct, by_resource) = grouped.entry(op.cli.module.as_str()).or_default();
        match op.cli.resource.as_deref() {
            None => direct.push(op),
            Some(resource) => by_resource.entry(resource).or_default().push(op),
        }
    }
    for (module, (direct, by_resource)) in grouped {
        root = root.subcommand(build_module_command(module, &direct, &by_resource));
    }
    root
}

fn verb_command(op: &Operation, name: String) -> Command {
    let mut cmd = Command::new(name)
        .about(operation_summary(op))
        .after_help(format!(
            "Operation {} · {} {} · permission {}",
            op.id,
            op.method,
            op.path,
            op.permission.as_deref().unwrap_or("none")
        ));
    if op.workspace_scoped {
        cmd = cmd.arg(workspace_arg());
    }
    for param in &op.path_params {
        cmd = cmd.arg(
            Arg::new(param.name.clone())
                .value_name(param.name.to_ascii_uppercase())
                .required(true)
                .help(param_help(param, "ID")),
        );
    }
    for param in &op.query_params {
        cmd = cmd.arg(query_arg(param));
    }
    with_write_args(cmd, op)
}

fn raw_command(op: &Operation) -> Command {
    let cmd = Command::new("api")
        .about(operation_summary(op))
        .after_help(format!("Matched operation {}", op.id))
        .arg(
            Arg::new(ARG_QUERY)
                .long(ARG_QUERY)
                .value_name("NAME=VALUE")
                .action(ArgAction::Append)
                .help("A query parameter the operation declares; repeat for more"),
        );
    with_write_args(cmd, op)
}

fn with_write_args(mut cmd: Command, op: &Operation) -> Command {
    if op.paginated {
        cmd = cmd.arg(
            Arg::new(ARG_ALL)
                .long(ARG_ALL)
                .action(ArgAction::SetTrue)
                .conflicts_with(ARG_WAIT)
                .help("Follow next_cursor and print every item (at most 10,000)"),
        );
    }
    cmd = cmd
        .arg(
            Arg::new(ARG_WAIT)
                .long(ARG_WAIT)
                .action(ArgAction::SetTrue)
                .help("Poll an async operation returning { id, status } until it reaches a terminal status"),
        )
        .arg(
            Arg::new(ARG_POLL_INTERVAL)
                .long(ARG_POLL_INTERVAL)
                .value_name("SECS")
                .requires(ARG_WAIT)
                .value_parser(value_parser!(u64).range(1..=60))
                .default_value("2")
                .help("Seconds between status polls when --wait is set"),
        )
        .arg(
            Arg::new(ARG_WAIT_TIMEOUT)
                .long(ARG_WAIT_TIMEOUT)
                .value_name("SECS")
                .requires(ARG_WAIT)
                .value_parser(value_parser!(u64).range(1..=86_400))
                .default_value("300")
                .help("Stop waiting after this many seconds when --wait is set"),
        );
    if op.body.is_some() {
        cmd = cmd
            .arg(
                Arg::new(ARG_BODY)
                    .long(ARG_BODY)
                    .value_name("JSON|@FILE|-")
                    .help("Request body as JSON text, @path to a JSON file, or - for stdin"),
            )
            .arg(
                Arg::new(ARG_SET)
                    .long(ARG_SET)
                    .value_name("KEY=VALUE")
                    .action(ArgAction::Append)
                    .help("Set one top-level body field; the value is read as JSON when it parses, else as text"),
            );
    }
    if op.method.is_write() {
        cmd = cmd.arg(
            Arg::new(ARG_IDEMPOTENCY)
                .long(ARG_IDEMPOTENCY)
                .value_name("KEY")
                .allow_hyphen_values(true)
                .help("Retry-safe key for this write; a fresh one is sent when omitted"),
        );
    }
    if op.method == Method::Patch || header(op, HEADER_IF_MATCH).is_some() {
        let required = header(op, HEADER_IF_MATCH).is_some_and(|p| p.required);
        cmd = cmd.arg(
            Arg::new(ARG_IF_MATCH)
                .long(ARG_IF_MATCH)
                .value_name("ETAG")
                .allow_hyphen_values(true)
                .required(required)
                .help("Only write when the resource still has this ETag (from a previous get)"),
        );
    }
    cmd.arg(
        Arg::new(ARG_YES)
            .long(ARG_YES)
            .short('y')
            .action(ArgAction::SetTrue)
            .help("Run without asking when the operation asks first; required without a terminal"),
    )
}

fn workspace_arg() -> Arg {
    Arg::new(ARG_WORKSPACE)
        .short('w')
        .long(ARG_WORKSPACE)
        .value_name("WORKSPACE_ID")
        .value_parser(|value: &str| {
            if value.trim().is_empty() {
                Err("Pass a workspace ID or leave out --workspace.")
            } else {
                Ok(value.to_owned())
            }
        })
        .help("Workspace to call; defaults to the workspace of your login")
}

fn query_arg(param: &Param) -> Arg {
    let arg = Arg::new(param.name.clone())
        .long(param.flag.clone())
        .required(param.required)
        .help(param_help(param, "VALUE"));
    match &param.kind {
        ParamKind::String => arg.value_name("TEXT").allow_hyphen_values(true),
        ParamKind::Integer { .. } => arg.value_name("N").value_parser(value_parser!(i64)),
        ParamKind::Number { .. } => arg.value_name("N").value_parser(value_parser!(f64)),
        ParamKind::Boolean => arg
            .value_name("true|false")
            .value_parser(value_parser!(bool)),
        ParamKind::Enum { values } => arg.value_parser(values.clone()),
        ParamKind::Array { items } => {
            let arg = arg.action(ArgAction::Append);
            match items.as_ref() {
                ParamKind::Enum { values } => arg.value_parser(values.clone()),
                ParamKind::String => arg.value_name("VALUE").allow_hyphen_values(true),
                _ => arg.value_name("VALUE"),
            }
        }
    }
}

fn param_help(param: &Param, fallback: &str) -> String {
    match (&param.description, &param.kind) {
        (Some(text), _) => text.clone(),
        (
            None,
            ParamKind::Integer {
                minimum: Some(min),
                maximum: Some(max),
            },
        ) => {
            format!("{} ({min}-{max})", param.name.replace('_', " "))
        }
        (None, ParamKind::Array { .. }) => format!("{} (repeatable)", param.name.replace('_', " ")),
        (None, _) => format!("{} {fallback}", param.name.replace('_', " ")),
    }
}

fn header<'a>(op: &'a Operation, name: &str) -> Option<&'a Param> {
    op.header_params
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
}

fn build_call(
    client: &CtClient,
    op: &Operation,
    matches: &ArgMatches,
    raw_path: Option<String>,
    workspace: Option<&str>,
) -> Result<PublicCall, CtError> {
    let query = match raw_path {
        Some(_) => raw_query(
            op,
            matches.get_many::<String>(ARG_QUERY).into_iter().flatten(),
        )?,
        None => typed_query(op, matches),
    };
    let path = match raw_path {
        Some(path) => path,
        None => {
            let workspace_id = match op.workspace_scoped {
                true => Some(client.public_workspace(workspace)?.to_string()),
                false => None,
            };
            let values: Vec<&str> = op
                .path_params
                .iter()
                .filter_map(|p| matches.get_one::<String>(&p.name).map(String::as_str))
                .collect();
            op.fill_path(workspace_id.as_deref(), &values)
                .map_err(|e| CtError::Usage(e.to_string()))?
        }
    };
    let body = BodyInput {
        raw: match matches.try_get_one::<String>(ARG_BODY).ok().flatten() {
            Some(value) => Some(read_body(value)?),
            None => None,
        },
        fields: match matches.try_get_many::<String>(ARG_SET).ok().flatten() {
            Some(values) => values
                .map(|v| split_pair(ARG_SET, v))
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        }
        .into_iter()
        .map(|(key, value)| BodyField { key, value })
        .collect(),
    };
    if op.body.as_ref().is_some_and(|b| b.required) && body.raw.is_none() && body.fields.is_empty()
    {
        return Err(CtError::Usage(format!("{} needs --body or --set", op.id)));
    }
    Ok(PublicCall {
        method: op.method,
        path,
        query,
        body,
        idempotency_key: optional(matches, ARG_IDEMPOTENCY),
        if_match: optional(matches, ARG_IF_MATCH),
        all_pages: matches
            .try_get_one::<bool>(ARG_ALL)
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false),
        timeout: None,
    })
}

fn optional(matches: &ArgMatches, id: &str) -> Option<String> {
    matches.try_get_one::<String>(id).ok().flatten().cloned()
}

fn typed_query(op: &Operation, matches: &ArgMatches) -> Vec<QueryValue> {
    let mut query = Vec::new();
    for param in &op.query_params {
        let values: Vec<String> = match &param.kind {
            ParamKind::Integer { .. } => matches
                .get_many::<i64>(&param.name)
                .into_iter()
                .flatten()
                .map(i64::to_string)
                .collect(),
            ParamKind::Number { .. } => matches
                .get_many::<f64>(&param.name)
                .into_iter()
                .flatten()
                .map(f64::to_string)
                .collect(),
            ParamKind::Boolean => matches
                .get_many::<bool>(&param.name)
                .into_iter()
                .flatten()
                .map(bool::to_string)
                .collect(),
            ParamKind::String | ParamKind::Enum { .. } | ParamKind::Array { .. } => matches
                .get_many::<String>(&param.name)
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
        };
        query.extend(values.into_iter().map(|value| QueryValue {
            name: param.name.clone(),
            value,
        }));
    }
    query
}

fn raw_query<'a>(
    op: &Operation,
    raw: impl Iterator<Item = &'a String>,
) -> Result<Vec<QueryValue>, CtError> {
    let mut query = Vec::new();
    for pair in raw {
        let (name, value) = split_pair(ARG_QUERY, pair)?;
        let Some(param) = op.query_params.iter().find(|p| p.name == name) else {
            return Err(CtError::Usage(format!(
                "{} has no query parameter {name}",
                op.id
            )));
        };
        if query.iter().any(|q: &QueryValue| q.name == name)
            && !matches!(param.kind, ParamKind::Array { .. })
        {
            return Err(CtError::Usage(format!("{name} takes one value")));
        }
        query.push(QueryValue { name, value });
    }
    Ok(query)
}

fn split_pair(flag: &str, pair: &str) -> Result<(String, String), CtError> {
    pair.split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .ok_or_else(|| CtError::Usage(format!("--{flag} takes NAME=VALUE, got '{pair}'")))
}

fn read_body(value: &str) -> Result<String, CtError> {
    let read = |reader: &mut dyn Read, source: &str| {
        let mut text = String::new();
        reader
            .take(BODY_MAX_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| CtError::Usage(format!("could not read the body from {source}: {e}")))?;
        if text.len() as u64 > BODY_MAX_BYTES {
            return Err(CtError::Usage(format!(
                "the body is larger than {BODY_MAX_BYTES} bytes"
            )));
        }
        Ok(text)
    };
    match value {
        "-" => read(&mut std::io::stdin().lock(), "stdin"),
        path if path.starts_with('@') => {
            let path = &path[1..];
            let mut file = std::fs::File::open(path)
                .map_err(|e| CtError::Usage(format!("could not open {path}: {e}")))?;
            read(&mut file, path)
        }
        text => Ok(text.to_string()),
    }
}

struct WaitOptions {
    poll_interval: Duration,
    timeout: Duration,
    quiet: bool,
}

fn parse_wait_options(matches: &ArgMatches, quiet: bool) -> Option<WaitOptions> {
    let enabled = matches
        .try_get_one::<bool>(ARG_WAIT)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let interval_secs = matches
        .try_get_one::<u64>(ARG_POLL_INTERVAL)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    let timeout_secs = matches
        .try_get_one::<u64>(ARG_WAIT_TIMEOUT)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS);
    Some(WaitOptions {
        poll_interval: Duration::from_secs(interval_secs),
        timeout: Duration::from_secs(timeout_secs),
        quiet,
    })
}

fn is_pending_status(status: &str) -> bool {
    matches!(
        status,
        "queued" | "pending" | "running" | "in_progress" | "cancelling"
    )
}

fn terminal_exit_code(status: &str) -> ExitCode {
    match status {
        "succeeded" | "completed" | "ok" | "approved" => ExitCode::Ok,
        "awaiting_approval" => ExitCode::ApprovalRequired,
        _ => ExitCode::JobFailed,
    }
}

fn find_poll_operation<'a>(table: &'a OperationTable, op: &Operation) -> Option<&'a Operation> {
    let candidates = [
        op.cli
            .resource
            .as_deref()
            .map(|resource| format!("{}.{resource}.get", op.cli.module)),
        Some(format!("{}.executions.get", op.cli.module)),
    ];
    for id in candidates.into_iter().flatten() {
        if let Some(candidate) = table.find(&id)
            && candidate.method == Method::Get
            && candidate.path_params.len() == 1
        {
            return Some(candidate);
        }
    }
    None
}

fn workspace_from_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/v1/workspaces/")?;
    rest.split('/').next().filter(|id| !id.is_empty())
}

fn emit_reply(reply: &PublicReply, status: Option<&str>, quiet: bool) -> ExitCode {
    let etag = (!quiet).then_some(reply.etag.as_deref()).flatten();
    let code = exit::finish_output(output::emit_public_body(&reply.body, etag));
    if code != ExitCode::Ok {
        return code;
    }
    status.map_or(ExitCode::Ok, terminal_exit_code)
}

async fn send(client: &CtClient, call: &PublicCall, quiet: bool) -> ExitCode {
    match client.public_call(call).await {
        Ok(reply) => emit_reply(&reply, None, quiet),
        Err(err) => exit::report(&err),
    }
}

struct PollState {
    query: Vec<QueryValue>,
    accumulated_output: String,
}

async fn send_and_wait(
    client: &CtClient,
    table: &OperationTable,
    op: &Operation,
    call: &PublicCall,
    raw_path: Option<&str>,
    explicit_workspace: Option<&str>,
    wait_opts: WaitOptions,
) -> ExitCode {
    let quiet = wait_opts.quiet;
    let initial = match client.public_call(call).await {
        Ok(reply) => reply,
        Err(err) => return exit::report(&err),
    };
    let Some(state) = initial.body.operation_status() else {
        if !quiet {
            output::warn(
                "response has no { id, status } fields to wait on; printing it as returned",
            );
        }
        return emit_reply(&initial, None, quiet);
    };
    if !is_pending_status(&state.status) {
        return emit_reply(&initial, Some(&state.status), quiet);
    }
    let Some(poll_op) = find_poll_operation(table, op) else {
        let err = CtError::Usage(format!(
            "{} returned status '{}' (id {}), but no matching get operation was found to poll",
            op.id, state.status, state.id
        ));
        return exit::report(&err);
    };
    let poll_workspace = if poll_op.workspace_scoped {
        match explicit_workspace.or_else(|| raw_path.and_then(workspace_from_path)) {
            Some(id) => Some(id.to_owned()),
            None => match client.default_workspace().await {
                Ok(id) => Some(id.to_string()),
                Err(err) => return exit::report(&err),
            },
        }
    } else {
        None
    };
    let poll_path = match poll_op.fill_path(poll_workspace.as_deref(), &[state.id.as_str()]) {
        Ok(path) => path,
        Err(err) => return exit::report(&CtError::Usage(err.to_string())),
    };
    let supports_since = poll_op
        .query_params
        .iter()
        .any(|param| param.name == "since");
    let mut initial_query: Vec<QueryValue> = call
        .query
        .iter()
        .filter(|q| {
            q.name != "cursor"
                && poll_op.query_params.iter().any(|param| param.name == q.name)
        })
        .cloned()
        .collect();
    let mut accumulated_output = String::new();
    if supports_since
        && let Some(cursor) = initial.body.next_cursor()
        && advance_since(&mut initial_query, cursor)
        && let Some(chunk) = initial.body.output_chunk()
    {
        append_capped(&mut accumulated_output, chunk, ACCUMULATED_OUTPUT_MAX_BYTES);
    }
    let poll_state = Mutex::new(PollState {
        query: initial_query,
        accumulated_output,
    });
    let cfg = WatchConfig::every(wait_opts.poll_interval, wait_opts.timeout);
    let mut interrupted = listen_for_interrupt();
    let result = tokio::select! {
        outcome = watch(
            || async {
                let query = poll_state
                    .lock()
                    .map_err(|_| CtError::Protocol("poll state lock poisoned".into()))?
                    .query
                    .clone();
                let poll_call = PublicCall {
                    method: Method::Get,
                    path: poll_path.clone(),
                    query,
                    body: BodyInput::default(),
                    idempotency_key: None,
                    if_match: None,
                    all_pages: false,
                    timeout: None,
                };
                let mut reply = client.public_call(&poll_call).await?;
                let current = reply.body.operation_status().ok_or_else(|| {
                    CtError::Protocol(format!(
                        "{} answered without {{ id, status }} fields while polling {}",
                        poll_op.id, state.id
                    ))
                })?;
                if is_pending_status(&current.status) {
                    if supports_since
                        && let Some(cursor) = reply.body.next_cursor()
                    {
                        let mut guard = poll_state
                            .lock()
                            .map_err(|_| CtError::Protocol("poll state lock poisoned".into()))?;
                        if advance_since(&mut guard.query, cursor)
                            && let Some(chunk) = reply.body.output_chunk()
                        {
                            append_capped(
                                &mut guard.accumulated_output,
                                chunk,
                                ACCUMULATED_OUTPUT_MAX_BYTES,
                            );
                        }
                    }
                    Ok(Poll::Pending)
                } else {
                    if supports_since {
                        let mut guard = poll_state
                            .lock()
                            .map_err(|_| CtError::Protocol("poll state lock poisoned".into()))?;
                        if !guard.accumulated_output.is_empty() {
                            if let Some(chunk) = reply.body.output_chunk() {
                                append_capped(
                                    &mut guard.accumulated_output,
                                    chunk,
                                    ACCUMULATED_OUTPUT_MAX_BYTES,
                                );
                            }
                            let merged = std::mem::take(&mut guard.accumulated_output);
                            reply.body.set_output(merged);
                        }
                    }
                    Ok(Poll::Terminal((reply, current.status)))
                }
            },
            &cfg,
        ) => Some(outcome),
        () = &mut interrupted => None,
    };
    match result {
        None => {
            output::eprintln_error("Stopped waiting; the operation continues server-side.");
            ExitCode::Interrupted
        }
        Some(Ok((reply, status))) => emit_reply(&reply, Some(&status), quiet),
        Some(Err(err)) => exit::report(&err),
    }
}

fn current_query_param<'a>(query: &'a [QueryValue], name: &str) -> Option<&'a str> {
    query
        .iter()
        .rev()
        .find(|param| param.name == name)
        .map(|param| param.value.as_str())
}

fn should_advance_since(current: Option<&str>, incoming: &str) -> bool {
    match current.and_then(|value| value.parse::<u64>().ok()) {
        Some(cur) => incoming.parse::<u64>().is_ok_and(|next| next >= cur),
        None => true,
    }
}

fn advance_since(query: &mut Vec<QueryValue>, incoming: String) -> bool {
    if !should_advance_since(current_query_param(query, "since"), &incoming) {
        return false;
    }
    set_query_param(query, "since", incoming);
    true
}

fn append_capped(buf: &mut String, chunk: &str, max_bytes: usize) {
    if chunk.is_empty() || buf.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - buf.len();
    if chunk.len() <= remaining {
        buf.push_str(chunk);
        return;
    }
    let mut end = remaining;
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&chunk[..end]);
}

fn set_query_param(query: &mut Vec<QueryValue>, name: &str, value: String) {
    query.retain(|param| param.name != name);
    query.push(QueryValue {
        name: name.to_owned(),
        value,
    });
}

pub fn annotate_help(mut root: Command, base_url: &str) -> Command {
    let Some(table) = cloudthinker_client::cached_public_spec(base_url) else {
        return root.after_long_help(
            "Public API commands (cloudthinker <module> <resource> <verb>) load from the server; run `cloudthinker api --list` to see them.",
        );
    };
    let mut modules: Vec<&str> = table
        .operations
        .iter()
        .map(|op| op.cli.module.as_str())
        .collect();
    modules.sort_unstable();
    modules.dedup();
    for module in &modules {
        let mut resources: Vec<&str> = table
            .operations
            .iter()
            .filter(|op| op.cli.module == *module)
            .map(|op| op.cli.group())
            .collect();
        resources.sort_unstable();
        resources.dedup();
        let line = format!(
            "Public API resources: {} (cloudthinker {module} <resource> --help)",
            resources.join(", ")
        );
        if root.find_subcommand(module).is_some() {
            root = root.mut_subcommand(module, |cmd| {
                let text = match cmd.get_after_help() {
                    Some(existing) => format!("{existing}\n\n{line}"),
                    None => line.clone(),
                };
                cmd.after_help(text)
            });
        }
    }
    root.after_long_help(format!(
        "Public API modules: {}. Run cloudthinker <module> --help, or `cloudthinker api --list` for every command.",
        modules.join(", ")
    ))
}

pub fn check(root: &Command, path: &std::path::Path) -> ExitCode {
    let table = match cloudthinker_client::read_public_spec_file(path) {
        Ok(table) => table,
        Err(err) => return exit::report(&err),
    };
    let mut root = root.clone();
    root.build();
    let collisions = collisions(&root, &table);
    for collision in &collisions {
        output::eprintln_error(collision);
    }
    if collisions.is_empty() {
        println!(
            "{} public operations, no command collisions",
            table.operations.len()
        );
        ExitCode::Ok
    } else {
        ExitCode::JobFailed
    }
}

fn collisions(root: &Command, table: &OperationTable) -> Vec<String> {
    let mut found = Vec::new();
    for op in &table.operations {
        let Some(module) = root.find_subcommand(&op.cli.module) else {
            continue;
        };
        if !module.is_allow_external_subcommands_set() {
            found.push(format!(
                "{}: `cloudthinker {}` is a hand-made command that does not take public API resources",
                op.id, op.cli.module
            ));
        } else if module.find_subcommand(op.cli.group()).is_some()
            && !FOLDED.contains(&op.id.as_str())
        {
            found.push(format!(
                "{}: `cloudthinker {} {}` is already a hand-made command; rename one of them",
                op.id,
                op.cli.module,
                op.cli.group()
            ));
        }
    }
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_global_flags_parses_trailing_globals_and_preserves_rest() {
        let argv = vec![
            "connections",
            "targets",
            "list",
            "--json",
            "--format",
            "json",
            "--url",
            "https://dev.cloudthinker.io",
            "--workspace=11111111-1111-4111-8111-111111111111",
            "-q",
            "--verbose",
            "--no-header",
            "--limit",
            "10",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let extracted = extract_global_flags(argv).unwrap();
        assert!(extracted.json);
        assert_eq!(extracted.format, Some(OutputFormat::Json));
        assert_eq!(
            extracted.url.as_deref(),
            Some("https://dev.cloudthinker.io")
        );
        assert_eq!(
            extracted.workspace.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert!(extracted.quiet);
        assert!(extracted.verbose);
        assert!(extracted.no_header);
        assert_eq!(
            extracted.rest,
            vec!["connections", "targets", "list", "--limit", "10"]
        );
    }

    #[test]
    fn extract_global_flags_rejects_invalid_format_and_missing_values() {
        assert!(extract_global_flags(vec!["api".into(), "--format".into(), "bogus".into()]).is_err());
        assert!(extract_global_flags(vec!["api".into(), "--url".into()]).is_err());
        assert!(extract_global_flags(vec!["api".into(), "--workspace".into()]).is_err());
    }

    #[test]
    fn extract_global_flags_never_steals_values_of_value_taking_flags() {
        let argv = vec![
            "connections",
            "writes",
            "create",
            "--key",
            "-q",
            "--cursor",
            "--json",
            "--etag",
            "-w",
            "--set",
            "x=--url=https://evil.example",
            "--body",
            r#"{"--workspace":"x"}"#,
            "--all",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let extracted = extract_global_flags(argv).unwrap();
        assert!(extracted.json);
        assert!(!extracted.quiet);
        assert!(extracted.url.is_none());
        assert!(extracted.workspace.is_none());
        assert_eq!(
            extracted.rest,
            vec![
                "connections",
                "writes",
                "create",
                "--key",
                "-q",
                "--cursor",
                "--json",
                "--etag",
                "-w",
                "--set",
                "x=--url=https://evil.example",
                "--body",
                r#"{"--workspace":"x"}"#,
                "--all",
            ]
        );

        let url_in_body = extract_global_flags(
            vec!["connections", "reads", "create", "--body", "--url=https://evil.example"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
        .unwrap();
        assert!(url_in_body.url.is_none());
        assert_eq!(
            url_in_body.rest,
            vec![
                "connections",
                "reads",
                "create",
                "--body",
                "--url=https://evil.example"
            ]
        );
    }

    #[test]
    fn resolve_output_options_accepts_json_and_quiet_and_rejects_unsupported_formats() {
        let base_global = RenderConfig {
            format: None,
            default_format: Some(OutputFormat::Table),
            no_header: false,
            quiet: false,
        };
        let ok = resolve_output_options(
            &ExtractedGlobals {
                format: Some(OutputFormat::Json),
                json: true,
                quiet: true,
                ..ExtractedGlobals::default()
            },
            base_global,
        )
        .unwrap();
        assert_eq!(ok, PublicOutputOptions { quiet: true });

        let bad_tsv = resolve_output_options(
            &ExtractedGlobals {
                format: Some(OutputFormat::Tsv),
                ..ExtractedGlobals::default()
            },
            base_global,
        )
        .unwrap_err();
        assert!(matches!(bad_tsv, CtError::Usage(_)), "{bad_tsv:?}");
        assert!(bad_tsv.to_string().contains("--format tsv"), "{bad_tsv}");

        let bad_no_header = resolve_output_options(
            &ExtractedGlobals {
                no_header: true,
                ..ExtractedGlobals::default()
            },
            base_global,
        )
        .unwrap_err();
        assert!(
            matches!(bad_no_header, CtError::Usage(_)),
            "{bad_no_header:?}"
        );
        assert!(
            bad_no_header.to_string().contains("--no-header"),
            "{bad_no_header}"
        );
    }

    #[test]
    fn since_guard_is_monotonic_and_output_cap_respects_utf8_boundaries() {
        assert!(should_advance_since(None, "1"));
        assert!(should_advance_since(None, "opaque"));
        assert!(should_advance_since(Some("10"), "10"));
        assert!(should_advance_since(Some("10"), "25"));
        assert!(!should_advance_since(Some("10"), "9"));
        assert!(!should_advance_since(Some("10"), "opaque"));

        let mut buf = String::new();
        append_capped(&mut buf, "hi", 5);
        append_capped(&mut buf, "éé", 5); // "hi" (2) + "é" (2) = 4 bytes <= 5; second "é" would be 6
        assert_eq!(buf, "hié");
    }

    #[test]
    fn approved_is_terminal_with_ok_exit_code() {
        assert!(!is_pending_status("approved"));
        assert_eq!(terminal_exit_code("approved"), ExitCode::Ok);
        assert_eq!(
            terminal_exit_code("awaiting_approval"),
            ExitCode::ApprovalRequired
        );
        assert!(is_pending_status("running"));
    }
}
