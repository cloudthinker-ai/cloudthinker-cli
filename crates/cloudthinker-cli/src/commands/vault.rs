use std::collections::BTreeSet;
use std::io::{self, IsTerminal, Read};
use std::path::Path;

use cloudthinker_client::{CtError, VaultListScope, VaultScope};
use serde::Serialize;

use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::engine::render::{self, TableSpec};

use super::{build_client, render_fetched};

const MAX_VAULT_VALUE_BYTES: usize = 65_536;

pub async fn run_list(
    base_url: &str,
    workspace: Option<&str>,
    scope: VaultListScope,
    search: Option<&str>,
    json: bool,
) -> ExitCode {
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    match client.list_vault_keys(scope, search).await {
        Ok(listed) => {
            let spec = TableSpec {
                name: "vault_keys",
                columns: &["KEY", "SCOPE", "KIND", "ALLOWED HOSTS", "DESCRIPTION"],
                rows: listed
                    .keys
                    .iter()
                    .map(|row| {
                        let kind = if row.is_secret { "secret" } else { "plain" };
                        let hosts = if !row.allowed_hosts.is_empty() {
                            row.allowed_hosts.join(", ")
                        } else if row.is_secret {
                            "Needs hosts".into()
                        } else {
                            "-".into()
                        };
                        let desc = row.description.as_deref().unwrap_or("-");
                        vec![
                            row.key.clone(),
                            row.scope.label().into(),
                            kind.into(),
                            hosts,
                            desc.into(),
                        ]
                    })
                    .collect(),
                total: None,
                empty_hint: "No Vault keys found.",
            };
            exit::finish_output(render::render_list(&spec, &listed, json))
        }
        Err(error) => exit::report(&error),
    }
}

pub struct SetOptions<'a> {
    pub scope: VaultScope,
    pub key: &'a str,
    pub value_stdin: bool,
    pub from_env: Option<&'a str>,
    pub description: Option<&'a str>,
    pub plain: bool,
    pub allowed_hosts: &'a [String],
    pub yes: bool,
    pub json: bool,
}

pub async fn run_set(base_url: &str, workspace: Option<&str>, options: SetOptions<'_>) -> ExitCode {
    let value = match read_secret_value(options.value_stdin, options.from_env) {
        Ok(v) => v,
        Err(error) => return exit::report(&error),
    };
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    if !options.yes {
        let list_scope = match options.scope {
            VaultScope::Personal => VaultListScope::Personal,
            VaultScope::Shared => VaultListScope::Shared,
        };
        if let Ok(listed) = client.list_vault_keys(list_scope, Some(options.key)).await
            && listed.keys.iter().any(|k| k.key == options.key)
        {
            let safe_key = output::terminal_text(options.key);
            if !crate::engine::confirm::interactive() {
                return exit::report(&CtError::Usage(format!(
                    "{safe_key} already exists in {} Vault. Pass --yes to overwrite without a terminal.",
                    options.scope.label()
                )));
            }
            let prompt = format!(
                "Warning: {safe_key} already exists in {} Vault and will be overwritten. Continue? [y/N] ",
                options.scope.label()
            );
            let mut stdin = io::stdin().lock();
            if !crate::engine::confirm::ask(&prompt, "Vault key was not overwritten", &mut stdin) {
                output::progress("Cancelled.");
                return ExitCode::JobFailed;
            }
        }
    }
    let is_secret = if options.plain { Some(false) } else { None };
    let allowed_hosts = if options.allowed_hosts.is_empty() {
        None
    } else {
        Some(options.allowed_hosts)
    };
    let result = client
        .set_vault_key(
            options.scope,
            options.key,
            &value,
            options.description,
            is_secret,
            allowed_hosts,
        )
        .await;
    render_fetched(result, options.json, |saved| {
        let safe_key = output::terminal_text(&saved.key);
        println!("Saved {safe_key} to {} Vault.", saved.scope.label());
        if let Some(hint) = saved.hint.as_deref() {
            println!("{}", output::terminal_text(hint));
        }
        Ok(())
    })
}

pub async fn run_delete(
    base_url: &str,
    workspace: Option<&str>,
    scope: VaultScope,
    key: &str,
    yes: bool,
    json: bool,
) -> ExitCode {
    if let Err(err) = cloudthinker_client::validate_vault_key(key) {
        return exit::report(&err);
    }
    if !yes {
        if !crate::engine::confirm::interactive() {
            return exit::report(&CtError::Usage(
                "Pass --yes to delete a Vault key without a terminal.".into(),
            ));
        }
        let safe_key = output::terminal_text(key);
        let prompt = format!("Delete {safe_key} from {} Vault? [y/N] ", scope.label());
        let mut stdin = io::stdin().lock();
        if !crate::engine::confirm::ask(&prompt, "Vault key was not deleted", &mut stdin) {
            output::progress("Cancelled.");
            return ExitCode::JobFailed;
        }
    }
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let result = client.delete_vault_key(scope, key).await;
    render_fetched(result, json, |deleted| {
        println!("{}", output::terminal_text(&deleted.message));
        Ok(())
    })
}

fn read_secret_value(value_stdin: bool, from_env: Option<&str>) -> Result<String, CtError> {
    if value_stdin && from_env.is_some() {
        return Err(CtError::Usage(
            "Pass either --value-stdin or --from-env, not both.".into(),
        ));
    }
    if let Some(var_name) = from_env {
        let value = std::env::var(var_name).map_err(|_| {
            CtError::Usage(format!("Environment variable '{var_name}' is not set."))
        })?;
        return check_value_size(value);
    }
    if value_stdin || !io::stdin().is_terminal() {
        let mut buf = Vec::new();
        io::stdin()
            .take(MAX_VAULT_VALUE_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| CtError::Usage(format!("Could not read value from stdin: {e}")))?;
        if buf.len() > MAX_VAULT_VALUE_BYTES {
            return Err(CtError::Usage(format!(
                "Vault value exceeds {MAX_VAULT_VALUE_BYTES} bytes."
            )));
        }
        let text = String::from_utf8(buf)
            .map_err(|_| CtError::Usage("Vault value must be valid UTF-8.".into()))?;
        let trimmed = text.trim_end_matches(&['\r', '\n'][..]).to_string();
        return check_value_size(trimmed);
    }
    Err(CtError::Usage(
        "Provide the value via --value-stdin (e.g. printf '%s' \"$KEY\" | cloudthinker vault set KEY --value-stdin; PowerShell: $env:KEY | cloudthinker vault set KEY --value-stdin) or --from-env VAR.".into(),
    ))
}

fn check_value_size(value: String) -> Result<String, CtError> {
    if value.is_empty() {
        return Err(CtError::Usage("Vault value cannot be empty.".into()));
    }
    if value.len() > MAX_VAULT_VALUE_BYTES {
        return Err(CtError::Usage(format!(
            "Vault value exceeds {MAX_VAULT_VALUE_BYTES} bytes."
        )));
    }
    if value.contains('\0') {
        return Err(CtError::Usage(
            "Vault value must not contain NUL bytes.".into(),
        ));
    }
    Ok(value)
}

pub struct ImportOptions<'a> {
    pub path: &'a Path,
    pub scope: VaultScope,
    pub allowed_hosts: &'a [String],
    pub dry_run: bool,
    pub yes: bool,
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct ImportReport {
    scope: &'static str,
    dry_run: bool,
    created: Vec<String>,
    updated: Vec<String>,
    failed: Vec<ImportFailure>,
}

#[derive(Debug, Serialize)]
struct ImportFailure {
    key: String,
    error: String,
}

pub async fn run_import(
    base_url: &str,
    workspace: Option<&str>,
    options: ImportOptions<'_>,
) -> ExitCode {
    let raw = match cloudthinker_client::text_file::read_text_file(options.path) {
        Ok(content) => content,
        Err(error) => {
            return exit::report(&CtError::Usage(format!(
                "Could not read {}: {error}",
                options.path.display()
            )));
        }
    };
    let entries = match parse_dotenv(&raw) {
        Ok(entries) => entries,
        Err(error) => return exit::report(&CtError::Usage(error)),
    };
    if entries.is_empty() {
        let report = ImportReport {
            scope: options.scope.label(),
            dry_run: options.dry_run,
            created: Vec::new(),
            updated: Vec::new(),
            failed: Vec::new(),
        };
        return render_fetched(Ok(report), options.json, |_| {
            println!("No key=value entries found in {}.", options.path.display());
            Ok(())
        });
    }
    let client = match build_client(base_url, workspace) {
        Ok(client) => client,
        Err(error) => return exit::report(&error),
    };
    let list_scope = match options.scope {
        VaultScope::Personal => VaultListScope::Personal,
        VaultScope::Shared => VaultListScope::Shared,
    };
    let (existing, existing_plain): (BTreeSet<String>, BTreeSet<String>) =
        match client.list_vault_keys(list_scope, None).await {
            Ok(listed) => {
                let mut all = BTreeSet::new();
                let mut plain = BTreeSet::new();
                for row in listed.keys {
                    if !row.is_secret {
                        plain.insert(row.key.clone());
                    }
                    all.insert(row.key);
                }
                (all, plain)
            }
            Err(error) => return exit::report(&error),
        };
    let mut to_create = Vec::new();
    let mut to_update = Vec::new();
    for (key, _) in &entries {
        if existing.contains(key) {
            to_update.push(key.clone());
        } else {
            to_create.push(key.clone());
        }
    }
    if options.dry_run {
        let report = ImportReport {
            scope: options.scope.label(),
            dry_run: true,
            created: to_create,
            updated: to_update,
            failed: Vec::new(),
        };
        return render_fetched(Ok(report), options.json, |r| {
            println!(
                "Dry run ({} Vault): {} create, {} overwrite.",
                r.scope,
                r.created.len(),
                r.updated.len()
            );
            for key in &r.created {
                println!("  + {key}");
            }
            for key in &r.updated {
                println!("  ~ {key} (overwrite)");
            }
            Ok(())
        });
    }
    if !to_update.is_empty() && !options.yes {
        if !crate::engine::confirm::interactive() {
            return exit::report(&CtError::Usage(format!(
                "Import would overwrite {} existing key(s) in {} Vault ({}). Pass --yes to confirm or --dry-run to preview.",
                to_update.len(),
                options.scope.label(),
                to_update.join(", ")
            )));
        }
        let prompt = format!(
            "Warning: {} existing key(s) in {} Vault will be overwritten ({}). Continue? [y/N] ",
            to_update.len(),
            options.scope.label(),
            to_update.join(", ")
        );
        let mut stdin = io::stdin().lock();
        if !crate::engine::confirm::ask(&prompt, "Vault import was cancelled", &mut stdin) {
            output::progress("Cancelled.");
            return ExitCode::JobFailed;
        }
    }
    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut failed = Vec::new();
    for (key, value) in entries {
        let checked = match check_value_size(value) {
            Ok(v) => v,
            Err(err) => {
                failed.push(ImportFailure {
                    key,
                    error: err.to_string(),
                });
                continue;
            }
        };
        let is_existing = existing.contains(&key);
        let is_existing_plain = existing_plain.contains(&key);
        let (is_secret, allowed_hosts) = if is_existing_plain {
            (Some(false), None)
        } else if options.allowed_hosts.is_empty() {
            (None, None)
        } else {
            (None, Some(options.allowed_hosts))
        };
        match client
            .set_vault_key(
                options.scope,
                &key,
                &checked,
                None,
                is_secret,
                allowed_hosts,
            )
            .await
        {
            Ok(_) => {
                if is_existing {
                    updated.push(key);
                } else {
                    created.push(key);
                }
            }
            Err(err) => failed.push(ImportFailure {
                key,
                error: err.to_string(),
            }),
        }
    }
    let had_failures = !failed.is_empty();
    let report = ImportReport {
        scope: options.scope.label(),
        dry_run: false,
        created,
        updated,
        failed,
    };
    let code = render_fetched(Ok(report), options.json, |r| {
        println!(
            "Imported into {} Vault: {} created, {} updated, {} failed.",
            r.scope,
            r.created.len(),
            r.updated.len(),
            r.failed.len()
        );
        for item in &r.failed {
            eprintln!("  ! {}: {}", item.key, item.error);
        }
        Ok(())
    });
    if had_failures && code == ExitCode::Ok {
        ExitCode::JobFailed
    } else {
        code
    }
}

pub fn parse_dotenv(content: &str) -> Result<Vec<(String, String)>, String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            return Err(format!("Line {} is not a KEY=VALUE assignment.", idx + 1));
        };
        let key = raw_key.trim();
        if let Err(err) = cloudthinker_client::validate_vault_key(key) {
            return Err(format!("Line {}: {err}", idx + 1));
        }
        let val =
            parse_dotenv_value(raw_val.trim()).map_err(|msg| format!("Line {}: {msg}", idx + 1))?;
        if let Some(slot) = entries.iter_mut().find(|(k, _)| k == key) {
            slot.1 = val;
        } else {
            entries.push((key.to_string(), val));
        }
    }
    Ok(entries)
}

fn parse_dotenv_value(raw: &str) -> Result<String, &'static str> {
    if let Some(rest) = raw.strip_prefix('\'') {
        let Some(end) = rest.rfind('\'') else {
            return Err("unterminated single-quoted value.");
        };
        let trailing = rest[end + 1..].trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err("unexpected characters after closing single quote.");
        }
        return Ok(rest[..end].to_string());
    }
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                let trailing = chars.as_str().trim();
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return Err("unexpected characters after closing double quote.");
                }
                return Ok(out);
            }
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                continue;
            }
            out.push(ch);
        }
        return Err("unterminated double-quoted value.");
    }
    Ok(raw.split(" #").next().unwrap_or(raw).trim_end().to_string())
}
