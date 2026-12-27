# CloudThinker CLI

[![Latest release](https://img.shields.io/github/v/release/cloudthinker-ai/cloudthinker-cli?label=release)](https://github.com/cloudthinker-ai/cloudthinker-cli/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Platforms: macOS | Linux | Windows](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)

`cloudthinker` brings [CloudThinker](https://cloudthinker.io) to your terminal.
Type `cloudthinker`, describe what you want in plain language, and watch the
agent work in your current directory. For example, ask it to review your
changes, investigate a failing deployment, or explain a cloud bill; CloudThinker
checks and repairs its local setup, runs the work, and shows progress and
results in the terminal. Headless chat and focused commands remain available
for scripts and automation.

```sh
curl -fsSL https://cloudthinker.io/install.sh | sh
cloudthinker login
cloudthinker
```

## What you can do

| Task | Command |
| --- | --- |
| Start work in the current directory | `cloudthinker`, then describe the task |
| Investigate a cloud or deployment problem | `cloudthinker`, then say “Why is the checkout service returning 500s?” |
| Ask CloudThinker one question and pipe the answer | `cloudthinker chat -p "Check production health"` |
| Review local Git changes with CloudThinker | `cloudthinker review [--base <REF>]` |
| Follow a CloudThinker review on a merge request or pull request | `cloudthinker review watch <MR_URL>` |
| Let CloudThinker conversations work in a local folder | `cloudthinker worker start --outpost <name> --workdir "$PWD"` |
| Diagnose CLI login, workspace, API access, and Connection status | `cloudthinker doctor` |
| Export workspace Policy or preview a Policy file | `cloudthinker policy export`, `cloudthinker policy import policy.yaml` |
| Give an AI agent the CLI's internal operating guide | `cloudthinker --skill` |

## Install

**macOS, Linux, and WSL:**

```sh
curl -fsSL https://cloudthinker.io/install.sh | sh
```

**Windows (PowerShell 5.1+, no admin rights needed):**

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://cloudthinker.io/install.ps1 | iex"
```

The installer puts `cloudthinker` (`cloudthinker.exe` on Windows) in `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows) and adds that folder to your user `PATH`. Open a new shell after the install.

### Supported platforms and minimums

| OS | Architectures | Minimum version | Notes |
| --- | --- | --- | --- |
| **Linux** | `x86_64`, `arm64` | Kernel **3.2+**, glibc **2.17+** or musl | On Alpine, run `apk add libstdc++` before using `cloudthinker agent`. |
| **WSL** | `x86_64`, `arm64` | WSL 1 or WSL 2 | Use the Linux installer. |
| **macOS** | Apple Silicon (`arm64`), Intel (`x86_64`) | **11 (Big Sur)+** on Apple Silicon, **10.12+** on Intel | The release checks run on macOS 15 on both architectures. |
| **Windows** | `x86_64`, `ARM64` through x64 emulation on Windows 11 | **Windows 10** or **Server 2016** and later, with PowerShell **5.1+** | `cloudthinker agent` runs natively on Windows 10 1809+ or Server 2019+. It runs shell commands in Git Bash when installed, otherwise in PowerShell. Every other command runs natively too, except `worker` and `remote`: use WSL for those. |

On Linux, the installer picks the glibc build on systems with glibc 2.17 or newer (including RHEL/CentOS 7, SLES 12, Ubuntu 14.04, and Debian 8), and the static musl build on Alpine or systems without glibc 2.17. `cloudthinker update` picks the same way.

The installer sends startup failure reports to CloudThinker by default. Set `CLOUDTHINKER_URL` to send them to your server or `CLOUDTHINKER_CLI_NO_REPORTS=1` to turn them off.

### Corporate proxies and custom CAs

If your network uses a proxy or TLS inspection, set the proxy and CA bundle before installing or logging in:

```sh
# macOS / Linux / WSL
export HTTPS_PROXY="http://user:password@proxy.company:8080"
export SSL_CERT_FILE="/path/to/company-ca.pem"
export CURL_CA_BUNDLE="$SSL_CERT_FILE"
```

```powershell
# Windows PowerShell
$env:HTTPS_PROXY = "http://user:password@proxy.company:8080"
$env:SSL_CERT_FILE = "C:\path\to\company-ca.pem"
```

On Windows, the installer also uses your system WinINET proxy with your Windows sign-in when `HTTPS_PROXY` is unset, and `cloudthinker` trusts certificates from the Windows Trusted Root store automatically.

Both `cloudthinker` and the agent trust your system's certificate store and read the standard proxy and CA variables:

| Variable | Effect |
| --- | --- |
| `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` | Send requests through a proxy, except to the hosts `NO_PROXY` lists. |
| `SSL_CERT_FILE`, `SSL_CERT_DIR` | Trust the CA certificates in this file or folder as well as the system store. |
| `NODE_EXTRA_CA_CERTS` | Adds CA certificates for the agent only. |

The agent build downloads from GitHub on first run. On a host that cannot reach GitHub, set `CLOUDTHINKER_RELEASE_URL` (see [Environment](#environment)). Run `cloudthinker doctor` to verify OS, proxy, DNS, TCP, TLS, and clock sync in one check.

In a terminal, the installer asks once whether to use `ct` as a shortcut for
`cloudthinker`, before opening login. Press Enter to keep `cloudthinker`.
Choose Yes to add a persistent alias for Bash, Zsh, or Fish, then open a new
terminal. Both names work. Existing `ct` commands, aliases, and functions in
your shell settings stay unchanged. Updates and automated installs skip the prompt.
Other shells show a hint for setting up the shortcut yourself.

Every release is on the [releases page](https://github.com/cloudthinker-ai/cloudthinker-cli/releases),
with a SHA-256 checksum for each archive.

Run `cloudthinker update` to update. On an interactive terminal, the CLI also
offers the update when a newer release exists, and other commands end with one
line that names it. It checks at most every 20 hours.
Answer `s` to skip that version until a newer one ships. Set
`CLOUDTHINKER_NO_UPDATE_CHECK=1` to turn off the offer.

Starting with 0.13.9, the CLI checks CloudThinker's signature before running
an update. If the check fails, try again later. Self-hosted servers follow
stable releases. CloudThinker Dev, staging, and local servers can get
prereleases. If the CLI warns that your version was withdrawn, run
`cloudthinker update` to install the safe version, even if it is older.

If GitHub limits update checks from your network, use the stable installer
listed under [Install](#install).

Run `cloudthinker update --version VERSION` to install a specific release.
An older version rolls back. Before 0.13.9, installers were unsigned. The CLI
requires an explicit version and prints a warning before running one.

## Quick start

```sh
cloudthinker
```

On first use, CloudThinker verifies your login and opens the interactive agent.
Describe the task there, for example “Review my staged changes” or “Why did
last night's deploy fail?”. The agent works in your directory and asks before
it changes anything that matters.

```sh
cloudthinker review                                      # review your local Git changes
cloudthinker chat -p "Check production health"           # one question, answer on stdout
cloudthinker review watch <MR_URL>                       # follow a review on a merge request
```

Pentesting is gated. It is available to workspaces where it is enabled; ask your
CloudThinker contact to turn it on. See [Pentest](#pentest-gated).

Over SSH, or on Linux with no display, `login` shows a short code to enter in
any browser instead of waiting for a loopback callback. `login --device-auth`
forces the code, and `CLOUDTHINKER_LOGIN=browser` forces the browser callback.
`login --no-browser` prints the consent URL without opening a browser.

`login --url <origin>` remembers that address, so later commands need no
`--url`. Log in with `--url https://app.cloudthinker.io` to return to
production. A logout that removes the last login for the remembered address
also returns the default to production.

Shell completion:

```sh
cloudthinker completion bash > ~/.local/share/bash-completion/completions/cloudthinker
cloudthinker completion zsh > "${fpath[1]}/_cloudthinker"
cloudthinker completion fish > ~/.config/fish/completions/cloudthinker.fish
```


## Pentest (gated)

Local pentesting runs only in workspaces where CloudThinker has enabled it. Ask
your CloudThinker contact for access. Once enabled, run `cloudthinker`, then say
“Pentest http://localhost:3000”. The agent checks its Cyber setup, repairs its
pinned tools, saves confirmed project settings in `.cloudthinker/config.toml`,
runs the pentest, and reports progress and results. It asks only when required
target or authorization details cannot be determined safely.

## Diagnose CLI setup

```sh
cloudthinker doctor
cloudthinker doctor --json
cloudthinker --url https://dev.cloudthinker.io --workspace '<workspace-id>' doctor
```

Doctor reports the installed CLI version, the server and where its address came
from, the selected credential source, public API reachability, the signed-in
account and workspace, and recorded Connection test status. It prints one row
per check, lists only the Connections that need attention, and ends with an
overall verdict and one action for each problem. It warns when
`CLOUDTHINKER_URL` points away from the default that `login --url` saved. JSON
mode writes one object on stdout, including failed checks and `exit_code`.

Doctor reads status only. It starts no provider test, retry, repair, browser,
login, agent, or model. A stored login may refresh through the normal guarded
flow, which saves rotated credentials without changing the active workspace.
`CLOUDTHINKER_TOKEN` stays read-only and cannot combine with `--workspace`.

Doctor does not inspect or migrate legacy keyring credentials. If no compatible
file credential is selected, that is missing evidence, not proof that an older
login expired. Run `cloudthinker whoami` first to inspect or migrate that login.
Use the host-aware command doctor prints, then sign in only if needed.

Each check has one of these statuses:

| Status | Meaning |
| --- | --- |
| `healthy` | The stated observation succeeded; read its evidence limit |
| `warn` | An observed condition needs attention, such as pending tests or no installed Connections |
| `error` | A check or recorded Connection test failed |
| `skipped` | A prerequisite was unavailable, or an optional check was not attempted |
| `unknown` | Available evidence cannot establish the result |

The JSON object contains `cli_version`, `origin`, `origin_source` (`flag`,
`environment`, `saved`, or `built_in`), `overall`, `user_id`,
`workspace_id`, `checks`, `connections`, and `exit_code`. Each check includes its
`id`, `status`, `summary`, optional `action` and `cause`, optional `connection_id`,
`connection_name`, and `kind`, optional `connection_status` and `test_phase`, and optional
`http_status`. New server status or phase values project to `unknown`, without
echoing their raw contents. Unavailable values are JSON `null`.
The Connection counters report `installed`, `checked` snapshots, and `omitted`
snapshots without a result. An unavailable inventory has null counts, not zero.

Requests time out after 3 seconds. Credential locks wait up to 1 second.
Connection reads share 15 seconds, with at most 4 requests active and 20 IDs
selected in sorted order. Network work has a 70-second budget; a stuck local
filesystem is outside that bound. Missing snapshots remain unknown.

A successful snapshot may come from persisted Connection status. It does not
prove a fresh provider request succeeded. The public health probe only proves
that endpoint answered. If whoami succeeds while the public probe is unavailable,
doctor reports the probe limitation as a warning. The Release row shows
available updates and tells you what to run if your version was withdrawn.

Output omits tokens, URL userinfo/query/path, private configuration, arbitrary
labels, and raw provider errors. Use the reported Connection IDs to inspect
individual rows in the app.

| Exit | Meaning |
| ---: | --- |
| 0 | Checks succeeded, possibly with warnings |
| 1 | Failed or incomplete evidence, including unknown phases, omitted snapshots, or transport errors |
| 2 | Invalid configuration, credential selection, or rejected request |
| 3 | Authentication unavailable/rejected, or permission denied |
| 4 | An explicit diagnostic deadline elapsed |
| 130 | Connection reads were interrupted |

With several causes, selection/request errors take priority, followed by auth,
deadlines, and other failures. An interrupt exits 130. A recorded server test
timeout exits 1; a native transport timeout retains exit 1. Neither is an expired
login. The `review doctor`, `cyber doctor`, and `worker doctor` commands retain
their existing behavior.

## Report a problem

Crash reports are on by default. When the CLI crashes, or the server sends a
reply it cannot read, the CLI sends a short report to the server it uses
(self-hosted servers keep their own) and prints `Crash report sent: cr_...`.
Quote that reference to support. Offline, it saves the report and prints how
to send it later. The first run prints one line saying reports are on.

Turn automatic reports off:

```sh
cloudthinker config set reports.auto false   # this machine
export CLOUDTHINKER_CLI_NO_REPORTS=1          # never send any report (CI, fleets)
```

```powershell
cloudthinker config set reports.auto false
$env:CLOUDTHINKER_CLI_NO_REPORTS = "1"
```

Send a report yourself:

```sh
cloudthinker doctor --report                       # show the report, then ask y/N
cloudthinker doctor --report --message "chat hangs on my VPN"
cloudthinker doctor --report --out report.json     # save it, then email support@cloudthinker.io
```

Let a coding agent fix it:

```sh
cloudthinker doctor --fix                # CloudThinker Agent, else the first installed of
                                         # claude, codex, gemini, copilot, opencode, pi, droid, agy, kiro-cli
cloudthinker doctor --fix --agent codex  # pick the agent
cloudthinker doctor --fix --print        # print a block to paste into any agent
```

`--fix` runs the same checks, writes them with your last crash and a fix
playbook to `doctor-fix/<time>/` in the settings folder (home folder, tokens and
environment values removed), and starts the agent there. The agent asks what
went wrong, runs a fix only after you say yes, and ends with
`doctor --report` when it cannot fix the problem. An outside agent sends the facts
to its own model provider, so `--fix` asks before it starts one; the playbook
tells every agent never to read your login file. The newest 5 sessions are kept.

`doctor --report` shows the exact report before it asks, and adds the recent
CLI log only if you also say yes to that. Without a terminal it needs `--yes`
and never adds the log.

A report holds only what finds or reproduces the failure: the CLI version,
build, install method and target; the OS, kernel, libc, architecture, CPU
count, memory band and free-disk band; the shell and version, whether a
terminal is attached, the locale, and whether it runs in Docker, WSL or CI
(and which CI), behind a proxy or with a custom CA; the command and the names
of the flags you used; the failed step, exit code, error lines and our own
code frames; the last 20 steps before the crash; the failed API call (method,
route template, status, time, retries, network error kind, request ID);
whether the server is CloudThinker cloud or your own; the names of the
settings and `CLOUDTHINKER_*` variables you set; and the time. It never holds
flag or argument values, tokens, cookies, environment values, file contents,
host names, user names, home paths, IP addresses, workspace names or chat
text. Every API call also sends the CLI version and command name.

Add `--verbose` to any command to print the log lines as they happen
(`cli.log` in the state folder, rotated at 1 MiB, two old copies kept). Every
API error line ends with `(request id: ...)` when the server sent one.

## CloudThinker Agent

`cloudthinker` opens the interactive CloudThinker Agent in your directory. The
agent can edit files, run shell commands, and operate supported CloudThinker
workflows such as local Cyber pentests. It configures and repairs workflow
settings itself when the required facts are available. The model and your
workspace Connections stay in the cloud.

```sh
cloudthinker agent
cloudthinker agent -p "Add a health check to main.tf" --model cloudthinker/pro
cloudthinker --workspace Production agent          # the CLI's own options come first
cloudthinker agent -- --url http://localhost:3000  # after `--`, every argument goes to the agent
```

When `agent -p` shows an approval in your terminal, review the action and
press `y` to approve or `n` to decline. Enter `n <text>` to decline and tell the
agent what to do instead. Press Enter and follow the link to decide in your browser.

The agent receives every argument after `agent` without change. On the first
run, the CLI downloads the agent build for your platform from the same GitHub
release as the binary. On Linux, that is the musl build when the system has no
glibc, as on Alpine, and the glibc build otherwise. The CLI verifies the
signed list of checksums before checking the download, then installs the
agent under `~/.cloudthinker/agent/bin/<version>/`. Later runs
reuse that build, and a new version replaces it.

The interactive agent is the one command that starts a login by itself. Focused
commands continue to print a login hint when authentication is missing.

The first empty boot opens with the centered Cutout cloud artwork. After your
first message, the small Cloud outline keeps the session details visible.
`/new`, resume, reload and session switches use the compact header immediately;
they do not replay the large banner.

The artwork adapts to the terminal and the space needed by startup warnings.
Short terminals or long account details use the compact header. Ctrl+O before
the first message expands startup details and key hints; after a message it
opens the transcript. `/cloudthinker:about` shows versions and attribution. `/skill:tour` starts the guided tour. Startup
warnings stay visible even when the large artwork is shown. Ordinary startup
resource summaries yield to the artwork and remain available in the expanded
details. Saved quiet-startup preferences remain supported.

The first launch after you install or update plays a short intro: the cloud
gathers from scattered dots in about 1.4 seconds, then the prompt and status
line appear. You can type at once, and any key skips the intro. Later launches show the still cloud. To turn the intro
off, open `/settings` and set **Intro animation** to `false`.

`CLOUDTHINKER_CLI_MOTION=1 cloudthinker agent` plays the intro on every launch
and adds a brief highlight on the session outline. `CLOUDTHINKER_CLI_MOTION=0`,
`NO_COLOR`, `TERM=dumb`, and redirected output show no motion.

Over SSH, Mosh, and `cloudthinker remote`, the CLI redraws less to save
bandwidth: the intro draws every fourth frame, and spinners tick every 400 ms
instead of 80 ms. `CLOUDTHINKER_CLI_MOTION=1` restores full motion.

### MCP servers

The agent connects to MCP servers that you list in an `mcp.json` file:

- `~/.cloudthinker/agent/mcp.json` applies to every project.
- `.cloudthinker/mcp.json` in a project applies there once you trust the project.

```json
{
  "mcpServers": {
    "github": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"], "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" } },
    "docs": { "url": "https://mcp.example.com/mcp" }
  }
}
```

A server runs as a local command (`command`, `args`, `env`, `cwd`) or answers
at a streamable HTTP `url`; a plain `http://` URL must be on localhost. In the
agent, `/mcp` shows each server's state and signs in, reconnects, enables, or
disables it. You can also ask the agent to add a server for you.

## Paste a screenshot over SSH

Ctrl+V in the agent reads the clipboard of the machine the agent runs on. Over
plain SSH that is the server, so in kitty the agent asks the terminal for the
clipboard image (kitty asks once to allow it) and pastes the saved PNG's path.
In iTerm2, Terminal.app, WezTerm, Windows Terminal, and inside tmux there is no
route over a plain SSH session: Ctrl+V says so and names the next step, `scp`
the image and paste its path, or use `cloudthinker remote <host>`, where Ctrl+V
reads your laptop clipboard.

## Discover workspace agents

Find an agent's UUID or alias before selecting a custom agent for a chat turn:

```sh
cloudthinker agents ls
cloudthinker agents show <uuid-or-alias>
cloudthinker agents ls --json
cloudthinker agents show <uuid-or-alias> --json
cloudthinker chat -p "Review the rollout plan" --agent <custom-agent-uuid>
```

These reads require login and permission to view agents in the selected workspace.
Use the global `--workspace <id-or-name>` when needed. They start no agent or model call.
Aliases match exactly, ignoring ASCII case. Duplicate aliases require a UUID.

`CHAT` is `eligible` for active custom agents, `inactive` for inactive custom agents,
and `default` for the primary default agent. Use chat without `--agent` for the default.
Chat checks its own permissions and runtime requirements when you submit a turn.
The roster shows the primary default agent and custom agents; it excludes other built-in specialists.

JSON list output is an array; show output is one object. Both use these fields:

| Field | Meaning |
| --- | --- |
| `id`, `alias`, `name` | Agent UUID, exact alias, and display name. |
| `agent_type`, `is_active` | `default` or `custom`, and current activity. |
| `description`, `description_truncated` | Agent purpose, capped at 2048 Unicode scalar values, and whether it was clipped. |
| `chat_selection` | `eligible`, `inactive`, or `default`; selection eligibility does not guarantee a successful chat. |

Output excludes prompts, instructions, souls, configuration, avatars, and tool payloads.
Human output removes terminal controls and bidi controls. JSON escapes control characters.
Names and aliases over 255 Unicode scalar values fail the read instead of hiding an identifier.
Lists sort by ASCII-case-insensitive alias, original alias, then UUID. An empty list succeeds with `[]` in JSON.
The API has no pagination. More than 1000 rows or an inconsistent roster fails the read; use Agents in the browser.
Missing, deleted, and foreign-workspace IDs return 404 and exit 1. Invalid or ambiguous references exit 2.
Authentication failures and a refused workspace exit 3; a missing permission exits 7. These commands do not open a login or fall back to public defaults.

## Headless chat

`chat -p` sends a prompt to CloudThinker and waits for the answer. stdout carries only
the final answer, so you can pipe it. Progress and continuation hints go to
stderr.

```sh
cloudthinker chat -p "Check production health"
cloudthinker chat -p "Draft the rollout plan" --json
kubectl logs deploy/api --tail 200 | cloudthinker chat -p "Why does this crash?"
cloudthinker chat -p - < prompt.md
```

Piped stdin joins the prompt. `-p -` reads the whole prompt from stdin. Piped
input is a finite batch: the CLI reads it to the end, up to 50,000 characters,
and then sends the prompt. It never streams. If the input has not ended after a
few seconds, the CLI says so on stderr; pipe a snapshot such as `tail -n 200 app.log`,
not `tail -f`. Input past the limit stops the read at once with an error. On a
terminal a spinner shows the run status while you wait. Ctrl-C stops the wait
and prints the command that resumes it; the run continues on the server.

If a run asks to take an action, review it and enter `y` to approve or `n` to
decline. Enter `n <text>` to decline and tell the agent what to do instead. Chat keeps
waiting for the answer. A script can run
`cloudthinker chat decline <run-uuid> --reason '<text>'`. Press Enter and follow the link to
decide in your browser. For browser-only requests, piped input, or `--json`, the command exits
with code 5. Open the run in your browser to decide.

Continue a thread with a run UUID or a conversation UUID. After each finished
run, the CLI prints `continue_with=<conversation_id>` on stderr:

```sh
cloudthinker chat -p "Remove the risky step" --continue <run-or-conversation-uuid>
```

If a reply is already running in that conversation, your message joins it. The agent reads it
at its next step, and the CLI follows that run. Add `--when-busy fail` to stop with a
`conversation_busy` error that names the active run instead.

Submit without a wait, collect the run later, or find an ID in recent runs:

```sh
cloudthinker chat -p "Audit production" --no-wait --json
cloudthinker chat status <run-uuid> --wait
cloudthinker chat ls --limit 10
cloudthinker chat ls --conversation <conversation-uuid> --json
cloudthinker chat trace <conversation-uuid>
cloudthinker chat trace <conversation-uuid> --limit 20 --json
```

`--no-wait` prints the IDs of the submitted run, because no answer exists yet.
`--timeout <secs>` limits only the client's wait. The run continues on the
server.

`chat trace` reads a bounded persisted snapshot of messages, tool metadata, recorded
message failures, tokens and credits. It starts no work. Unknown usage stays null;
tool completion does not establish success. Inspect `truncation` in JSON before
treating the returned window as complete. Tool arguments, outputs and thinking
are excluded. Mirrored Agent CLI sessions are unsupported. The source budget
covers the full conversation, so reducing `--limit` may not resolve overflow.

Search earlier conversations in the selected workspace:

```sh
cloudthinker chat search "lifecycle policy"
cloudthinker chat search OOMKilled --since 2026-10-01 --type rca --limit 20 --json
cloudthinker chat search --regex 'eks-[0-9]+'
cloudthinker chat search --fuzzy "kubernets upgrade" --min-score 80
cloudthinker chat search "lifecycle policy" --cursor <next_cursor>
cloudthinker chat search -- "--force"
```

`chat search` searches only conversation titles, message text, tool names,
tool inputs, tool outputs and attachment names. JSON keys, IDs, thinking,
hidden prompts and attachment contents are never searched. Matching ignores
case. Pick at most one mode:

| Mode | Matches |
|---|---|
| default | The exact text, punctuation included. |
| `--regex` | A Python regular expression. `^` and `$` match at each line in a field. An invalid pattern exits 2. |
| `--fuzzy` | Approximate text by string similarity, not by meaning. `--min-score` (60 to 100, default 85) sets the cutoff. |

The fuzzy score is the best similarity, from 0 to 100, between the query and
a same-length stretch of the field, after lowercasing. A field shorter than
the query is compared whole. Each match shows the title, the full
conversation UUID, the field, a redacted excerpt, the fuzzy score and a web
link. Search starts no agent run or model call.
The status is `complete`, `limit_reached` or `partial`. A partial page lists
its reasons and, when it can continue, a `next_cursor` to pass to `--cursor`
with the same query and filters. A partial search with no matches exits 1,
because it does not prove there are none.

## Code review

Review local changes through CloudThinker and print the findings in your terminal:

```sh
cloudthinker review                         # staged, unstaged, and untracked changes vs HEAD
cloudthinker review --base origin/develop   # branch diff from the merge base, including dirty edits
cloudthinker review --json                  # one machine-readable result on stdout
cloudthinker review --fail-on high          # exit 6 when a high or critical finding exists
cloudthinker review --no-upload             # keep the findings on this machine
```

The command requires `cloudthinker login`. It starts the bundled local Pi agent in the checkout with read-only `read`, `grep`, `find`, and `ls` tools. CloudThinker supplies model inference, so model requests and responses pass through its gateway and normal observability traces. The local Pi transcript and findings are not mirrored as Agent CLI session entries or saved chat messages; the session metadata uses a generic title and cwd. Findings are validated against changed paths and lines and printed here. It does not create a source-control review, post comments, apply fixes, or change the Git index or worktree. `--timeout <secs>` limits each local agent run; rerun the command after a timeout.

A diff over 40 KiB is reviewed in parts of up to 40 KiB, split by file. The review runs on the workspace's Code Review model. When the `origin` remote is a repository connected to CloudThinker, the review also uses that repository's review instructions, Learnings and Convention Rules, and sends the findings to CloudThinker so the first review of the pull request for this branch can credit them: fixed findings are not reported again, and open ones are checked. `--no-upload` keeps the findings on this machine. `--json` reports `uploaded` and `dropped_findings` (findings that did not point at a changed line).

Use it from Claude Code as a skill that reviews, confirms, and fixes your changes before you open a pull request:

```sh
mkdir -p .claude/skills/cloudthinker-review && cloudthinker --skill review > .claude/skills/cloudthinker-review/SKILL.md
```

Then run `/cloudthinker-review` in Claude Code.

Prepare Loupe on a shared Worker:

```sh
cloudthinker review setup --worker <WORKER_NAME_OR_ID>
cloudthinker review doctor --worker <WORKER_ID>
```

Setup starts or resumes a Worker-bound CloudThinker conversation. Follow its link to see the agent's work and answer questions. If the workspace has one shared Worker, you can omit `--worker`. Doctor checks Worker prerequisites; pass `--connection <ID> --provider <PROVIDER> --repository <PATH>` with `--worker` to also see the stored setup observations for that repository.

Inspect a CloudThinker review of a merge request or pull request by its URL:

```sh
cloudthinker review status <MR_URL>
cloudthinker review findings <MR_URL>          # worst severity first; a finding ID reads one
cloudthinker review watch <MR_URL> --json      # poll until the review finishes
cloudthinker review watch <MR_URL> --fail-on high
```

Run `cloudthinker review status <MR_URL> --json` to see up to 20 attempts, their phase times, and recorded retry bookings.

Except for `review setup`, every `cloudthinker review` command in this section treats
`--format json` the same as `--json`. Any other `--format` value or `--quiet` exits 2 before
the review or a request starts, even with `--json`. A saved `default.format`, or
`format` in `.cloudthinker.yaml`, does not change their output.

## Policy files

Export your workspace's Policy, edit the file, and preview its changes before applying:

```sh
cloudthinker policy export --output policy.yaml
cloudthinker policy import policy.yaml
cloudthinker policy import policy.yaml --apply --json
```

Export without `--output` prints only YAML by default, or JSON with `--format json`
or `--json`. Other `--format` values and `--quiet` exit 2. An output file must not exist;
the CLI publishes it privately after the download completes. Relative paths
use your current directory, and parent directories must already exist.

Import accepts UTF-8 YAML or JSON. It previews by default and writes only
with `--apply`. Export needs `agent_policy:view`; preview and apply both
need `agent_policy:edit` in the selected workspace.

`--prune` dismisses absent slugged Rules and clears omitted overrides when
the file includes `origin_levels`. `--activate` activates new or changed
Allow Rules; otherwise those Rules wait as proposals. Both flags default
to false. Preview either flag first, then repeat it explicitly with `--apply`.

The report lists mode, applied status, counts, Rule and section changes,
and document issues. `--json` prints one object, including validation failures.
Document errors exit 2 even when the server returns HTTP 200; forbidden
requests exit 7. Output, transport, conflict, and protocol failures exit 1.

Apply recomputes the plan under server locks against current state.
A preview does not freeze a revision. If apply loses its response, export
and preview again before applying another time. A report output error does
not undo a successful server apply.

## Outposts

An outpost lets a CloudThinker conversation work in a directory on your
machine. The worker connects outward over HTTPS and opens no inbound port.

```sh
cloudthinker worker outpost create my-project
cloudthinker worker start --outpost my-project --workdir "$PWD" --concurrency 4
```

File tools stay inside the selected directory. Shell commands run under your OS
account and are not sandboxed. To keep an outpost available after the terminal
closes, add `--background` to `worker start`, or run `cloudthinker worker
service install`. It writes a systemd user unit
on Linux or a LaunchAgent on macOS. `cloudthinker --skill worker` gives the full
guide.

## Use with coding agents

The binary carries an internal operating guide for AI agents that matches its
release. People start with `cloudthinker`; agents can read the guide when they
need to operate the CLI themselves:

```sh
cloudthinker --skill
cloudthinker --skill chat
```

The hub holds shared rules and routes an agent task to a module: `auth`, `chat`,
`review`, `cyber`, or `worker`. Each command prints Markdown and exits. It needs
no login, no network access, and no local agent. Users do not need to run these
commands or learn the Cyber command sequence. To make the skill available to a
coding agent, save the hub in that agent's skill directory:

```sh
mkdir -p .agents/skills/cloudthinker-cli
cloudthinker --skill > .agents/skills/cloudthinker-cli/SKILL.md
```

The source of the skill is `crates/cloudthinker-cli/skills/cloudthinker-cli/`.

## Workspaces and credentials

When your account can reach more than one workspace, login asks which one to
authorize. Each workspace credential stays available for the same host.
`--workspace` selects a credential by workspace ID or exact name:

```sh
cloudthinker --workspace Production whoami
cloudthinker --workspace 11111111-1111-4111-8111-111111111111 chat -p "..."
cloudthinker logout                 # the selected or active workspace only
cloudthinker logout --all           # every workspace for this host
```

For CI and scripts, sign in with a workspace API token (`ct_sat_...`, or `ct_wit_...` from CI) from **Settings → Workspace → Access**. Pipe it on stdin; the CLI refuses a token typed on screen:

```sh
cloudthinker login --token < token.txt
```

The CLI checks the token with the server, saves it for every workspace it
covers, and makes the first one active (`auth switch` picks another). It never
refreshes; make a new token when it expires.

List the workspaces you can reach, checked live, before you pick one:

```sh
cloudthinker workspace ls
cloudthinker workspace ls --json
```

The list covers only the organization of your current login. To reach a
workspace in another organization, run `cloudthinker login` and choose it in
the browser. `*` marks the selected workspace: `--workspace`, else the active
saved login. `SAVED LOGIN` says whether this machine holds a login for that
workspace, so `--workspace <ID>` or `auth switch <ID>` works with it. Listing
never changes the active login. JSON output is an array of objects with `id`,
`name`, `role`, `organization_name`, `is_default`, `selected`, and
`saved_login` (`null` when local logins cannot be read). An empty list succeeds
with `[]`. Authentication failures exit 3; a missing permission exits 7. While
`CLOUDTHINKER_TOKEN` is set, commands use that token and reject `--workspace`,
so the command warns instead of suggesting it. The list is a point-in-time
snapshot: a workspace created or deleted while it is read can be missed, so
run it again before you conclude that a workspace is absent.

A tool that needs its own bearer can read one from the CLI. `auth token` prints
the current access token on stdout and nothing else. It refreshes the token
first when the token is close to expiry:

```sh
cloudthinker auth token
```

Keep that value secret. It authenticates as you until it expires.

The CLI stores credentials in `cloudthinker/credentials.json` under the
operating system's config directory, with mode 0600.

## Public API

Every CloudThinker public API operation is a command. The CLI reads the
operation list from the server's public API spec, so a new operation needs no
CLI update. Set `WORKSPACE_ID` and `REVIEW_ID` to the IDs you want to use.

```sh
cloudthinker api --list
cloudthinker resolve incidents list --status OPEN --all
cloudthinker review reviews get "$REVIEW_ID" -w "$WORKSPACE_ID"
cloudthinker chat runs list --status running
cloudthinker api GET "/v1/workspaces/$WORKSPACE_ID/resolve/incidents" --query status=OPEN
```

To resolve an incident, set `INCIDENT_ID` to its ID. Run the first command
and set `ETAG` to the value it prints, including the quotes if shown.

```sh
cloudthinker resolve incidents get "$INCIDENT_ID"
cloudthinker resolve incidents update "$INCIDENT_ID" --set status=RESOLVED --etag "$ETAG"
```

- Path IDs are positional; query parameters are flags. `--all` follows
  `next_cursor` (at most 10,000 items). Output is the response JSON.
- `-w <workspace-id>` picks the workspace; without it, the workspace of your
  login is used.
- Writes send an `Idempotency-Key` (pass `--key` to retry safely).
  A response `ETag` is printed on stderr; pass it back with `--etag`.
- A write runs when your token's role and your workspace role allow it. An operation the server
  marks for confirmation (`x-confirm` in the spec, every delete by default)
  asks `Run <METHOD> <path> (<operation>)? [y/N]` on a terminal; any answer
  but `y` or `yes` cancels it (exit 1). Pass `--yes` (`-y`) to skip the
  question. Without a terminal the command refuses unless `--yes` is given
  (exit 2).
- `cloudthinker api METHOD PATH` accepts only `/v1/` paths that match a public
  operation, and never follows a redirect.
- The spec is saved under `~/.cloudthinker/public-api/` and checked again after
  6 hours; when the server is unreachable the saved copy is used with a warning.
- `chat`, `review`, `cyber` and `workspace` hold both their own commands and
  the public API resources: `cloudthinker review --help` lists both.
- `cloudthinker review findings <MR_URL>` lists a merge request's findings;
  `cloudthinker review findings <finding-id>` reads one finding.

## Environment

| Variable | Effect |
| --- | --- |
| `CLOUDTHINKER_URL` | API base URL. Defaults to the origin of your last `login --url`, else `https://app.cloudthinker.io`. Pass the bare origin. |
| `CLOUDTHINKER_LOGIN` | `browser` or `device` overrides the login flow that `login` picks for this machine. |
| `CLOUDTHINKER_WORKSPACE` | Same as `--workspace`. |
| `CLOUDTHINKER_CONFIG_DIR` | Folder for this CLI's credentials and worker state. Defaults to the platform's `cloudthinker` config folder. Set it per person when several people share one Unix account. `whoami` prints the credentials path when it is set. |
| `CLOUDTHINKER_TOKEN` | Uses this bearer instead of stored credentials. Cannot be combined with `--workspace`. |
| `CLOUDTHINKER_RELEASE_URL` | Downloads the agent build from this mirror instead of GitHub: an `https://` URL, a `file://` URL, or a folder laid out as `<mirror>/v<version>/<file>` with the release's file names and checksum files. |
| `CLOUDTHINKER_CLI_NO_REPORTS` | `1` never sends a crash or issue report. `doctor --report --out` still saves one. |
| `CLOUDTHINKER_NO_UPDATE_CHECK` | Turns off the start-up update offer and the update notice. `CLOUDTHINKER_CLI_DISABLE_UPDATE` does the same. |
| `CLOUDTHINKER_CLI_MOTION` | `0` turns off the launch intro. `1` plays it on every launch and adds a brief session-outline highlight. Applies only in an interactive color terminal. Default: the intro plays once after each install or update, with reduced motion over SSH, Mosh, and `cloudthinker remote`. |

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | The job failed: a FAILED run, an unknown run, exhausted transport retries, a malformed or 5xx server reply, or a local store error. |
| 2 | Bad usage, or a server-side validation or secret-gate rejection. |
| 3 | Not logged in, the credential expired, or you have no access to the selected workspace. |
| 4 | A client deadline elapsed. The run continues server-side. |
| 5 | The run paused for human approval in the browser. |
| 6 | A review found an issue at or above its `--fail-on` severity. |
| 7 | The server refused the action (403) for another reason, such as a missing permission. The server's reason is on stderr. |
| 8 | `--continue` joined a reply that has no run to follow. Read the answer at the printed link. |
| 130 | Ctrl-C stopped a `chat` wait. The run continues server-side. |
| 101 | The CLI hit a bug and stopped. It sent or saved a crash report; see "Report a problem". |

Any command that needs a yes and has no terminal to ask exits 2 and names `--yes`.

`cloudthinker agent -p` prints only the answer on stdout and exits with its own codes:

| Code | Meaning |
| --- | --- |
| 0 | The agent answered. |
| 1 | The model request failed or was stopped; the reason is on stderr. |
| 2 | A flag or command the agent does not support; stderr names the one to use. |
| 3 | Not logged in, and no terminal to log in from. Run `cloudthinker login`, or set `CLOUDTHINKER_TOKEN`. |
| 129, 143 | The agent received SIGHUP or SIGTERM. |

## Build from source

The workspace needs Rust 1.90 or later.

```sh
cargo build --release -p cloudthinker-cli   # the binary is target/release/cloudthinker
make check                                  # fmt, clippy -D warnings, and tests
```

The `crates/` directory holds three crates:

- `cloudthinker-cli` is the binary, its commands, and the bundled skill.
- `cloudthinker-client` owns the HTTP client, login, and the token store.
- `cloudthinker-api` is generated from `openapi/cloudthinker-cli.json`. Do not edit it by hand.

`agent-cli/` holds the source of CloudThinker Agent that `cloudthinker agent`
downloads.

## Contributing

Report a bug or request a feature in
[GitHub Issues](https://github.com/cloudthinker-ai/cloudthinker-cli/issues).
This repository is a publish mirror of the CLI tree in CloudThinker's internal
monorepo. Each sync replaces the tree, so a maintainer applies an accepted pull
request upstream instead of merging it here.

## Documentation

Read the product documentation at <https://docs.cloudthinker.io>.
[CHANGELOG.md](CHANGELOG.md) lists the changes in each release.

## License

The CloudThinker CLI is licensed under the [Apache License, Version 2.0](LICENSE).

CloudThinker Agent (`cloudthinker agent`) is built on the
[pi](https://github.com/earendil-works/pi) agent harness by Mario Zechner, which
is licensed under the MIT License. [NOTICE](NOTICE) lists pi and the other
third-party components with their license texts.

### Prepare a Terraform plan for Infra

Run `terraform show -json plan.tfplan | cloudthinker infra strip-plan` in your CI job or runner. Upload the cleaned JSON to Infra. To read a plan from HCP Terraform in your account, set `TFC_TOKEN` on the runner and run `cloudthinker infra fetch-plan --help`. [Runner setup](deploy/infra-drift-runner/README.md)
