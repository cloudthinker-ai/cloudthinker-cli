# Identity and authentication

Read this module when logging in, choosing a host or workspace, or recovering from an authentication error.

## Establish identity

```bash
cloudthinker whoami
cloudthinker whoami --json
cloudthinker --workspace '<workspace-id-or-name>' whoami
```

Check the returned host, account, workspace name, and workspace ID against the task. Keep the selected `--workspace` on every subsequent authenticated command. Duplicate workspace names require the ID. Missing workspace credentials fail instead of falling back to another workspace.

`whoami --json` writes one machine-readable object containing `host`, `user_id`, `user_email`, `workspace_id`, and `workspace_name` for integrations that must compare the CLI identity with another authenticated surface. It does not print the access token.

The host resolves as `--url`, then `CLOUDTHINKER_URL`, then the origin of the user's last `login --url`, then `https://app.cloudthinker.io`. Use `--url '<origin>'` only when the task targets another host; pass the bare origin without `/api/v1`, and keep it consistent. Verify the resolved identity rather than assuming the default.

## Login

If authentication is missing, run the appropriate login flow when needed for the user's task:

```bash
cloudthinker login
cloudthinker login --device-auth
```

Browser login is the default on a desktop. Over SSH or on Linux without a display, `login` uses device login itself, because a loopback browser callback cannot reach the machine. `CLOUDTHINKER_LOGIN=browser` or `device` overrides that choice. `login --url` makes that origin the default for later commands, so use it only when the user asks to switch hosts. Relay the URL and user code that the CLI provides, and let the user complete authentication. Never request a password or access token in chat. After login, run `whoami` again.

Login selects the workspace through its consent flow. `--workspace` selects an existing stored login and cannot be combined with `login`. `CLOUDTHINKER_TOKEN` takes precedence over stored credentials and cannot be combined with `--workspace`; do not silently discard an explicitly supplied credential to switch identity.

A workspace admin may give you a workspace API token (`ct_sat_...` or `ct_wit_...`) for headless work. Have them pipe it, `cloudthinker login --token < token.txt`; never put a token in argv, a prompt or a log. It is saved for each workspace it covers and never refreshes.

## Stored logins

```bash
cloudthinker auth status
cloudthinker auth status --json
cloudthinker auth switch '<workspace-id-or-name>'
cloudthinker workspace use '<workspace-id-or-name>'
cloudthinker auth refresh --scope vault:delete
cloudthinker auth refresh --reset-scopes
```

`auth status` lists the stored workspace logins for the host and marks the active one without a network call or a token. `auth switch` and `workspace use` change the active login (`workspace use` can also switch to another workspace in the same organization without re-opening the browser); prefer `--workspace` for a single command. `auth login` and `auth logout` are aliases for `login` and `logout`. `auth refresh --scope <scope>` adds an opt-in destructive scope (`vault:delete`, `connections:delete`) via browser or headless device-code approval (`--device-auth`), and `whoami` displays the active `scopes`.

## Accessible workspaces

```bash
cloudthinker workspace ls
cloudthinker workspace ls --json
```

`workspace ls` reads, live, every workspace the login can access in its organization. It marks the selected workspace (`selected`), the account's role, and whether this machine holds a saved login (`saved_login`, `null` when unknown). It covers only the current login's organization; a workspace in another organization, or one without a saved login, needs the user to run `cloudthinker login` and choose it in the browser. It never changes the active login. Use the listed ID with `--workspace` only when `saved_login` is true and `CLOUDTHINKER_TOKEN` is unset; the token takes precedence and rejects `--workspace`.

The list is a point-in-time snapshot read page by page. A workspace created or deleted during the read can be missing, and the command still succeeds. Run it again before concluding that a workspace is absent.

## Recovery

Use `cloudthinker doctor` for a read-only diagnosis of credential selection, live
identity, workspace, API reachability, recorded Connection tests, the agent
bundle, loaded skills, the newest release on the update channel, terminal
support, project instruction files, and install paths. The Install check's fix
holds the removal steps; there is no uninstall command. Use
`doctor --json` only for a program that consumes the report. It never starts
login, repairs, or Connection tests; normal stored-token refresh can still save
rotated credentials. Keep the intended `--url` and `--workspace` on this call.

Missing compatible file credentials leave legacy keyring logins uninspected.
Follow doctor's host-aware `whoami` command before requesting a new login.
Skipped or unknown Connection evidence is not a healthy result. Pending tests
and an authenticated empty inventory are warnings. Snapshot success does not
prove a fresh provider request. The release check is skipped offline and does
not check server compatibility.

Exit 3 means authentication is unavailable or rejected. Check the intended identity and login before retrying. Do not loop on rejected credentials. Use `cloudthinker login --help` for supported options. Run the login command that the error names: it carries `--url` for a non-default host.

"You do not have access to this workspace" also exits 3, but a new login does not fix it: pick another workspace with `--workspace`, set `CLOUDTHINKER_TOKEN` to a token for that workspace when using an environment token (do not pass `--workspace` with `CLOUDTHINKER_TOKEN`), or ask a workspace admin. Any other 403 exits 7: the account lacks a permission. Report the server's reason to the user.

Logout changes stored credentials. Use it only when requested or necessary for an authorized authentication repair. Plain `logout` removes the selected login; `logout --all` removes all workspace logins for that host.
