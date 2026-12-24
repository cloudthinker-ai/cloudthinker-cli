## [0.13.18]

- Agent CLI retries loading session memory while the sandbox starts, without delaying your first prompt (APT-6552).

## [0.13.16]

- Internal cleanup: cache derived render and scan work in the agent CLI; no behaviour change.

## [0.13.15]

- On Windows, accept the CLI's drive-letter path, open links with the system URL handler, and tell the model to use PowerShell when it is the shell (APT-6105).
- Internal cleanup: shared settings and skill helpers and dead exports; no behaviour change.

## [0.13.10]

- Terminal agents can now check a Connection's saved status without running a live Test, and run Test by UUID, short ID, alias, name, unique prefix, batch list, or failed-only filter.

## [0.13.6]

- Keep approved background writes ready to run when background execution is temporarily unavailable.
- Ask the terminal agent to check a Connection. It includes Failed Connections and runs the same Test as Settings.

## [0.13.4]

- Find Connection tools and read their guides from the terminal.
- Approve or decline a Connection write from an interactive `cloudthinker agent -p` terminal, or follow the browser link to decide there.

## [0.13.3]

- Internal cleanup: shared helpers replace duplicated code; no behaviour change.
- Type /session to see your session ID and commands for returning to a session.

## [0.13.2]

- Internal: shared row, header, mirror and transcript helpers; no behavior change.

## [0.13.1]

- The agent can now read and change a short list of your agent settings, such as Cloud on at start, tool output and diff style. Each change shows the old and new value and waits for your approval, even in Auto mode, and the agent can undo its last change. The tool does not expose login, keys or the server address. A change applies after you restart the agent.
- New `/doctor` command: it runs `cloudthinker doctor`, shows one line when all is well or one row per problem, and the agent explains each problem and offers the fix. It works with Cloud off.
- Send a notification only while the terminal window is known to be in the background, as a bell plus OSC 9, OSC 99 (kitty) or OSC 777 (foot, rxvt), and follow `/settings` → Notifications.

## [0.13.0]

- `cloudthinker review` names its purpose (`X-CloudThinker-Purpose: review`) on every model call, so the review runs on the workspace's Code Review model instead of the chat model.
- Show the approved centered Cutout only on the first empty CLI boot, with the product title below it and the original bright/dim dot pattern.
- Keep the small Cloud outline after the first message and during `/new`, resume, reload and session switches; do not replay the launch banner.
- Keep account details, attribution, editor, footer and startup diagnostics accessible, with compact fallback for short terminals, warnings or long metadata. Ordinary startup summaries yield to the hero without changing saved preferences.
- Preserve quiet-startup and header-only preferences, and keep Tour and keyboard hints in the expanded details.
- Add an optional brief outline highlight with four scheduled 50 ms steps and no idle animation loop; colorless, dumb and noninteractive output stay static, and reset, disposal and shutdown cancel pending frames.
- Play a 1.4 s Decode intro on the first launch after each install or update that fits the hero; noise veils the editor and footer until the cloud settles, input works from the first frame, any key skips it, and `/settings` → Intro animation turns it off.
- Draw the cloud in the calmer Mist palette: a near-monochrome slate blue with a white star rim, darkened on light themes to keep 3:1 contrast.
- `CLOUDTHINKER_CLI_MOTION=1` also replays the intro each launch; `CLOUDTHINKER_CLI_MOTION=0` keeps the launch static.
- Over SSH, Mosh and inside `cloudthinker remote`, the CLI redraws less: the launch intro draws every fourth frame with no editor veil, and the working spinner, task pane and sub-agent spinners tick every 400 ms instead of 80 ms. `CLOUDTHINKER_CLI_MOTION=1` restores full motion.
- Fold the model and context share into the footer's first row when nothing else needs the second line and the width allows.
- Approve, decline or hand to the browser a `ct_ask` run that stops for approval, from the terminal; `ct_run_status` offers the same for a paused run.
- Keep an oversized mirrored entry's structure and cut only its longest text, with a marker naming the bytes cut.
- Over SSH the header and the status line show `on <host>`; a narrow footer drops the folder first, then the branch, and keeps the host.
- Fit the cloud write approval to the terminal height, keep the title, choices and key hints on screen, and scroll the reasoning and whole script with PgUp/PgDn, Home/End and the wheel; Enter scrolls to the end of an unread script before it confirms.
- Remove "Approve and trust this command" from the cloud write approval; a command an active workspace Rule allows runs at once, and every other command waits for approval.
- The start-up logo now uses 256 colours when the terminal does not report 24-bit colour, as over SSH or in tmux. On the Linux text console (`TERM=linux`), it draws the logo in ASCII and skips the intro animation.
- In Manual approval mode, the agent now asks before a local command that may change something, a PowerShell command, or any file edit or write, in the same approval card as a cloud write. Read-only commands such as `ls`, `cat`, `rg`, `git status`, `kubectl get` and `aws describe`/`list`/`get` run without asking. Under `agent -p`, Manual blocks those calls and tells the agent why. Auto mode is unchanged.
- A cold skill refresh downloads up to four workspace skills at a time instead of one after another, and reports each failure in the same order as before.
- Unpacking a workspace skill creates each folder once and writes its files in parallel instead of one after another, with the same installed files.
- Internal refactor in this package: shared helpers replace duplicated code, with no user-visible change.
- When the model's reply is cut off at its output limit, the agent now continues the same run instead of stopping half done, up to two times per prompt; after that it says the run ended unfinished and how to resume. The agent is also told to finish and check the work, or name the blocker, before it ends its turn.
- When the model returns an answer that cannot be used (a malformed tool call or an answer the provider cut short), the agent now retries it instead of stopping as if the task were done. A print or JSON run that still stops at the output limit after two continues now exits with an error and says the run ended unfinished.

## [0.11.0]

- Make the Review setup Skill available to the local agent.
- Show the CloudThinker server's message when the model gateway refuses a call, for example when the workspace has no credits left, instead of the raw HTTP status and JSON body.
- Running out of credits now says so and points to buying credits, instead of showing a generic error.

## [0.9.0]

- A cloud write that waits for your approval now sends a desktop notification, so you can switch away while the agent works; set `CLOUDTHINKER_NOTIFY=0` to turn it off.
- Under `cloudthinker remote`, the key line reads `ctrl+z detach · ctrl+d quit`, the full key list says Ctrl+Z detaches while the agent keeps running, and the status line names the machine the agent runs on, for example `~/app (main) · on product-team-4`.

## [0.8.3-dev.1]

- Persist each flush snapshot before delivery, including entries from later flushes while an earlier append is in flight, so shutdown timeouts leave a retryable outbox.

## [0.8.2-dev.4]

- A failed workspace skill update keeps the installed copy and retries the newer revision on the next refresh.

## [0.8.2-dev.3]

- Keep pending token commands and cached tokens scoped to the selected workspace. A command that finishes after a workspace change or invalidation cannot replace the current token cache.
- Ignore detached mirror-link results from an earlier session so its entries cannot be sent to the active conversation.

## [0.8.2-dev.1]

- Each CloudThinker command is now its own slash command: `/cloudthinker:workspace`, `/cloudthinker:auto`, `/cloudthinker:notify`, `/cloudthinker:session`, and the rest show in the slash picker with a description. `/cloudthinker workspace` and the other spaced forms still work.
- `/cloudthinker:workspace` on a workspace you have not signed in to asks to sign in from the agent and then switches, instead of sending you to a shell. A CLI login covers one workspace, so each new workspace still needs one browser approval.

## [0.8.0-dev.5]

- Name each prompt's turn in `X-CloudThinker-Turn` on every model call, so Langfuse shows one trace per turn instead of one per model call.

## [0.8.0-dev.4]

- Messages and tool descriptions name CloudThinker Agent the same way everywhere; the cloud agent behind `ct_ask` is CloudThinker Agent in the cloud.
- Keep temporary subagents and ct_ask independent of specialist visibility; remove unused mode capability polling and session state while preserving selected custom-agent UUID inheritance.

## [0.8.0]

- Each `#connection/…` in a message resolves against the workspace's Connections, and the agent gets a short note saying which are connected, ambiguous, or missing.
- The prompt explains the three mention forms: `#connection/…`, `@` with a relative path, and a bare `@name` for an agent.
- `/new` and `/clear` show the new session at once instead of after about a second: the token and agent modes carry over, the cloud link finishes in the background under `linking cloud…`, and a prompt sent before then waits for the link.
- The CloudThinker extension package is now `@cloudthinker/cloud` in `packages/cloud`; behavior is unchanged.
- The footer is now a status line: workspace, Auto or Manual, credits, and Connections, with the folder and branch on the right and the agent mode and context use below.
- A cloud write waiting for approval opens one modal with the reasoning, Connections, full command, and browser link; `y` approves, `a` approves and trusts, `n` declines, `b` hands off to the browser, and Esc declines.
- The expanded startup help lists Ctrl+L to clear the screen and `/model` to select a model.
- The header shows `ctrl+o transcript` once, without a second startup-details line.
- The expanded startup help lists Ctrl+T to show or hide thinking.
- A failed cloud link says why (signed out, access denied, can't reach a host, server error) and what to do; offline and server failures retry automatically, and `/cloud retry` retries now.
- The status line, approvals, and mirror status say what happened in words instead of cross and pause marks: `offline: can't reach <host>`, `approval needed:`, `mirror offline (n pending)`.
- Cloud tool calls no longer draw the `[L]`/`[C]` legend line above the first call; the startup block explains both tags.
- `/cloudthinker workspace` lists every workspace you belong to, grouped by organization, with the current one and the ones you have no login for marked; picking a logged-in workspace switches the models and token, saves it as your default, and starts a new session there. An older server lists only your logged-in workspaces.
- Runs on pi 1.0.0; Cloud tools behave as before.
- `/share` copies this conversation's CloudThinker link, which only members of your workspace can open.
- `/login` and `/logout` sign in and out of CloudThinker; `/login` shows the sign-in link and code, relinks the session when it finishes, and Esc cancels it.
- `/changelog` shows the latest releases of this agent and links to docs.cloudthinker.io/changelog.
- `/bug [title]` opens a new issue on the cloudthinker-cli GitHub repository with your versions filled in and no conversation attached.
- The agent reads CloudThinker incidents with `list_incidents` and `get_incident`, the same tools the Claude connector uses. They load from the workspace after the session links; an older CloudThinker server without them keeps the current cloud tools.

## Additional changes for 0.7.6

- Replace the fixed tour command with a bundled /skill:tour that explains Local and Cloud and helps users choose a first task.

## [0.7.6]

- The agent asks the `cloudthinker` binary that started it for a token, instead of the first `cloudthinker` on `PATH`, and waits up to 2 minutes for a token refresh to finish.
- Route local pentest requests through the Cyber skill and the shared workflow runner, with session-bound runs and progress in the terminal.
- Resolve API credentials without blocking the terminal client, sharing concurrent refreshes and preserving safe failure messages.
- Distinguish local files from cloud workspace files and remote paths returned by APIs.
- Direct local shell searches to `rg` for contents and `fd` for file and directory names in the internal system prompt, with Cloud on or off; use scoped searches with ignore rules and fall back only when the preferred command is unavailable.

## [0.7.4]

- Upgrade fflate to 0.8.3 so a malformed ZIP64 skill archive cannot hang skill sync (GHSA-px8p-9vwx-vf98).

## [0.7.3]

- Add a local review session mode that uses CloudThinker inference without mirroring local review content, and confine its file tools and results to existing, non-ignored paths inside the checkout.

## [0.7.2]

- A collapsed `ct_sandbox_read` or `ct_sandbox_write` result now shows only the reasoning and a line count; press ctrl+o to see the output. An error result still previews its last lines.

## [0.5.9]

- New sessions now start with Cloud off when the agent's `settings.json` sets `cloudDefault` to false; a `/cloud on|off` in a session still overrides it, and delegated children inherit the parent's effective state.
- Cloud tools render under an ASCII `[C]` tag beside the `[L]` local tag, with one legend line per session and a `/tour` that runs one local read and one read-only sandbox read.
- A brand-new session with Cloud off performs no remote startup work: the conversation link the gateway needs is established lazily on the first model turn, once, while identity, Connections, mirror, memory and skills initialize in the background, so chat still works while Cloud stays off, and `/cloud on` initializes them on demand. Terminal control sequences and zero-width or bidi format characters are stripped from directory names, workspace names, identity fields, session URLs, and `/tour` output before they are drawn, every session including a delegated child draws its own one-time `[L]`/`[C]` legend, and `/tour` runs exactly one local read.

## [0.5.7]

- Reported an unconfirmed Sandbox write as `outcome_unknown` and told the agent not to replay it automatically.
- Every cloud tool call now names its side: the ct_ call lines lead with a `cloud` word instead of the cloud glyph, `/where` prints what the agent can see on your machine and in the cloud workspace, the session title and header mark the local and cloud sides, and the copy says the workspace machine instead of the Sandbox.

## [0.5.6]

- The startup banner renders the CLOUD THINKER wordmark in the brand gradient, stacked above the session identity lines, replacing the stretched quadrant cloud.
- On light themes the wordmark gradient darkens so every row stays readable against the light background.

## [0.5.5]

- Displayed the source build identity in the about panel.
- Added opt-in timing for model registration and session startup.
- Use the active header theme for the startup cloud logo while preserving monochrome output.
- Linked child sessions to their parent conversation and inherited Cloud Off while keeping independent transcripts and credit records.
