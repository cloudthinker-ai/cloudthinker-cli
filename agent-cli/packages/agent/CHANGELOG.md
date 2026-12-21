## [0.13.16]

- Internal cleanup: cache derived render and scan work in the agent CLI; no behaviour change.

## [0.13.15]

- Run natively on Windows: ship the `.exe` bundle with its native terminal helper, use PowerShell for shell commands when Git Bash is missing, and skip the Unix-only remote attach signals (APT-6105).
- Internal cleanup: shared error, settings and skill helpers; no behaviour change.
- On Windows, the agent signs in with your saved login when Git for Windows is installed, uses PowerShell when only the WSL `bash.exe` launcher is present, reads and edits UTF-16 files, such as logs written by Windows PowerShell 5.1, in their own encoding, and finds files by folder pattern, such as `src/**/*.cs`, with `fd` 10.5.1 and newer (APT-6105).

## [0.13.10]

- `cloudthinker agent` no longer prints a warning about the tool search extension on every run.

## [0.13.6]

- A blank `agent -p` prompt now asks you to enter a question.

## [0.13.3]

- Internal cleanup: shared helpers replace duplicated code; no behaviour change.
- Copy the session ID and resume command from your terminal when the agent closes or pauses.

## [0.13.2]

- Internal: shared row, header, mirror and transcript helpers; no behavior change.

## [0.13.1]

- The agent bundle now ships the `doctor` skill that `/doctor` loads to explain a problem and offer its fix.
- Get a bell and a desktop notification when a turn ends or an approval waits while the terminal window is in the background; `/settings` → Notifications turns it off. Terminals that do not report focus get none.
- Add `--add-dir <path>` to work in extra folders in one session (their AGENTS.md or CLAUDE.md load too) and `--max-turns <n>` to stop a headless `-p` run after n model turns with exit code 1.

## [0.13.0]

- Expose linked worker execution receipts to pentest workflows and preserve them when completed work is replayed.
- Precompile startup bytecode to reduce local editor startup work, limiting nested bytecode generation to control archive growth.
- Over SSH and `cloudthinker remote`, the task pane spinner ticks every 400 ms instead of 80 ms; `CLOUDTHINKER_CLI_MOTION=1` restores it.
- Add `/rewind` to take back the last turn: it restores the files the agent edited or created, rewinds the conversation, and refuses when a file changed since.
- Stop shipping pi's `docs/` and `examples/` in the agent bundle, and drop pi's documentation section from the system prompt.
- Remove pi's `/reload`, `/import` and `/clone` commands; each answers with one line naming its replacement.
- Paste a laptop clipboard image over plain SSH with Ctrl+V in kitty, and name the next step (`cloudthinker remote <host>` or scp) in other terminals and in tmux instead of doing nothing.
- Draw compact tool calls without padding rows or a gap between consecutive calls, and show a path inside the working folder relative to it, so a read, shell command and edit take two rows each instead of five.
- Write each background task's full output to `<task id>.log` beside the task record, readable only by you and capped at 256 MiB, and show its path in the output and status.
- Size the running-command view to the terminal, follow the tail until scrolled, wrap long lines, scroll with ↑/↓, PgUp/PgDn and Home/End (End follows again), and search with `/` and `n`/`N`.
- Search the whole text of a capped transcript block and open a 400-line window around a match past the cap.
- Rows without styling no longer end with a reset, and styled rows without hyperlinks end with a plain reset, so each repaint sends fewer bytes.
- Keep the launcher's garbage-collector tuning out of commands the agent runs.
- Share one `/` search-overlay state machine between the transcript and the command pane.
- Ctrl+R prompt search lowercases each past prompt once when it opens, so typing and moving the selection no longer redo that work on every repaint.
- Internal refactor in this package: shared helpers replace duplicated code, with no user-visible change.

## [0.11.1]

- The resume line printed when the agent exits now reads `cloudthinker agent --session <id>`, a command that works. It used to print `cloudthinker --session <id>`, which the CLI rejected.

## [0.11.0]

- Bundle the Review setup Skill with the agent release.

## [0.10.0]

- The bundled agent uses undici 8.12.2, which fixes two denial-of-service flaws and a Subresource Integrity bypass (GHSA-xjj6-f33q-929c, GHSA-4qv8-2p9j-2685, GHSA-f72v-6w45-q472).

## [0.9.0]

- Under `cloudthinker remote`, the agent redraws its full screen when you reattach, at the new window size, with mouse and keys working.
- A turn that takes 10 seconds or more ends with a desktop notification, in a local session and under `cloudthinker remote` (OSC 9, or OSC 99 on kitty, also through tmux); set `CLOUDTHINKER_NOTIFY=0` to turn it off.
- Under `cloudthinker remote`, leaving never kills work by accident: Ctrl+Z and the new `/detach` command detach while the agent keeps running, and Ctrl+D on an empty prompt, Ctrl+C twice, `/quit`, and `/exit` first ask `Leave the agent on <machine>?`, where Enter detaches, Quit stops the agent, and Esc returns to it.

## [0.8.3-dev.1]

- A drag over several rows of an answer pastes Markdown: table rows as a Markdown table with its header, code as plain code with wrapped lines joined (fenced when other text is selected too), and paragraphs and links as their Markdown source. The note says what was copied, such as "Copied table (2 rows) as Markdown". A plain-text code block shows only its number, `[1]`.

## [0.8.2-dev.4]

- The agent opens fullscreen on remote machines again, as in 0.8.1; the regular-view default from 0.8.2-dev.3 is gone. A copy there now says `Sent N chars via OSC 52` and, if the paste fails, which key to hold for your terminal's own selection: Fn in Terminal.app, Option in iTerm2, Shift elsewhere. On your own computer a copy says `Copied N chars to clipboard` instead of `Copied!`.

## [0.8.2-dev.3]

- The background task status refresh now uses the summary snapshot already supplied by the manager callback. Session setup and the one-second refresh still read a fresh task list, and task-pane output and controls still read live manager state.
- On a remote or headless machine (SSH, AWS SSM, or Linux without a display), the agent now starts in the regular view, so you select text with the mouse and copy it with your terminal as usual. On your own computer it still starts fullscreen. `--tui-mode` or a saved TUI mode still wins.
- Code blocks and quotes in an answer no longer draw a `▎` or `│` bar, so copied text pastes without it. A code block keeps its `[N] lang` label for `/copy N`.
- In fullscreen on a remote machine, a copy now says `Sent to your terminal` and to hold Shift (Option on Mac) while selecting if the paste is empty, instead of `Copied!`.

## [0.8.2-dev.1]

- `/share`, `/login`, `/logout`, `/changelog`, `/bug`, and `/session` run the matching `/cloudthinker:<name>` command.

## [0.8.0-dev.5]

- The agent's glob matching picks up brace-expansion 5.0.12, which fixes three denial-of-service issues (CPU and stack exhaustion on crafted brace patterns).
- Select text in the prompt with the mouse in fullscreen mode: drag over it, double-click a word, or triple-click to select the whole prompt. Backspace or Delete removes the selection, typing replaces it, and a dragged selection still copies to the clipboard.

## [0.8.0-dev.4]

- The agent introduces itself to the model as CloudThinker Agent instead of pi's coding assistant, and its messages name CloudThinker Agent the same way everywhere.
- Resuming a session after a `-p` run that waited on background commands draws each completion as one row, not as a raw completion event.
- Keep built-in specialist visibility separate from temporary subagents: child sessions, workflows, and ct_ask remain available with specialists disabled. Keep runtime flag names out of model prompts and preserve selected custom-agent identity.
- In `/verbosity preview` and in the Ctrl+O transcript, an edit or write shows a diff with a hunk header, line numbers, and word-level highlights: unified when narrow, split (old left, new right) when each side gets 60 columns; `diffStyle` in settings.json sets `auto` (default), `unified`, or `split`, and on a wide terminal `s` in the transcript switches between split and unified for the session.
- In `/verbosity preview` and the transcript, a long shell command is drawn one segment per row (split at newlines, `&&`, `||`, `;`, `|`) behind a `│` gutter, with a heredoc body dimmed and folded to 4 lines in preview.
- The Ctrl+O transcript strips terminal escape sequences from tool names, file paths, and message text, so a model-written path can no longer set the clipboard or redraw the screen.
- The tour names the cloud agent CloudThinker.

## [0.8.0]

- Open the terminal in fullscreen by default; `--tui-mode regular` or a saved TUI mode in `/settings` keeps the classic view.
- Ctrl+O opens a full-height transcript you can search with `/`, step through with `n`/`N`, and open in your editor with `e`, instead of expanding tool output in place.
- Scrolling up shows a `↓ N new` pill for the output that arrived below.
- Queued messages wait above the editor in gray, each marked to send after this step or after this turn.
- Ctrl+L clears the screen instead of opening the model picker, which stays on `/model`; a running shell command shows one `⋯ running` line in compact output; `/exit`, `/clear`, and `/config` describe themselves with their target command's words.
- Thinking no longer takes chat rows: the working line reads `Thinking 4s` while the model thinks, Ctrl+T or `/settings` shows every thought, and the Ctrl+O transcript includes it.
- Adjacent `read`/`grep`/`find`/`ls` calls fold into one clickable row; `edit` and `write` show `+added −removed` until clicked; answer code blocks are numbered so `/copy N` copies one; the transcript copies a block with `y` or everything with `Y`; Ctrl+R searches past prompts; `@` ranks git files fuzzily with changed and recent files first.
- Ctrl+L refuses while a task runs; a shell command fits on one row and a stopped one reads `stopped`; `/copy` rejects a bad argument instead of sending it to the model; Ctrl+R starts from your draft; `@` skips deleted files.
- When the agent modes cannot load, the agent starts with no model instead of a vendor model, and a message sent before the cloud returns says to run `/cloud retry` instead of pointing at vendor login.
- A workflow under heavy CPU load no longer fails with a false "`meta` must be a literal" error: the `meta` evaluation bound is 1s instead of 100ms, and a runaway `meta` is still rejected.
- Tool and task rows say what happened in words instead of tick and cross marks: a success shows only its line count, a stop reads `stopped`, a failure reads `failed` or `error:`; a long command row keeps the tool box background behind its `...` and `+N lines`.
- The `[L] your machine - [C] CloudThinker Sandbox` legend line no longer repeats above the first tool call; the startup block explains both tags.
- Running agents and commands take one row above the editor; ↓ at an empty prompt opens the task panel, where Enter views a task and `x` stops it.
- Agents always run in the background in the terminal, and their launch and completion each take one row.
- A shell command still running after 10 seconds moves to the background without restarting; Ctrl+B moves one at once, and `CLOUDTHINKER_AUTO_BACKGROUND_SECONDS` sets the wait (`0` turns it off).
- Sub-agents and workflows now build from CloudThinker's own source package instead of a patched npm package; their behavior is unchanged.
- `@` lists your workspace Connections beside files and agents; ←/→ switches between All, Files, Connections, and Agents, and `#` opens Connections alone.
- A Connection inserts the web app's `#connection/…` token and a file always inserts as `@./path`, so a bare `@name` is always an agent.
- Mentions are drawn in the primary color in the editor and in sent messages, and a Connection the workspace lacks shows red.
- Ctrl+U and other kill edits close an `@` list they made stale.
- Imports the CloudThinker extension from its new name, `@cloudthinker/cloud`; behavior is unchanged.
- A finished background command shows as one row in chat (`pnpm test · finished in 16s`), and so does its queued preview.
- Background status, output, and cancel calls each take one row in `compact` output; click a row for the full view.
- Stopping a command with `x` tells the agent it was stopped by you, so it no longer waits for it or runs it again.
- Built on pi 1.0.0 (from 0.85.1), with pi's fixes from 15 releases.
- Startup still counts errors and warnings in its one-line summary, and large skill sets still list the full catalog for the agent.
- `cloudthinker agent --help` shows CloudThinker's own short help: the CloudThinker agent in your terminal, its modes, and real examples, with no third-party providers or API keys.
- Flags and commands a CloudThinker user does not need now stop with a clear next step (exit 2) instead of running or being sent to the model as a prompt: `--provider`, `--api-key`, a vendor `--model`, `--thinking`, `--system-prompt`, `--no-session`, `install`, `list`, `config`, `auth`, `mcp`, and `update` (use `cloudthinker update`).
- `-p` with no prompt in a terminal says how to pass one instead of exiting silently.
- The agent no longer sends pi's install ping to pi.dev.
- `/thinking` and `/scoped-models` are gone from the command list; `/model` picks light, pro, or ultra.
- The release bundle ships this agent's CHANGELOG.md.
- A test keeps the agent's `--help` text equal to the copy that `cloudthinker agent --help` prints without starting the agent.

## [0.7.7]

- Render completed Mermaid flowcharts as themed terminal diagrams with authored node border colors; keep interiors and text in terminal theme colors. Preserve source while streaming and when a preview cannot fit or uses unsupported syntax.
- Make authored Mermaid border colors configurable through `markdown.mermaidBorderColors` in settings.json, defaulting to false. Suppress colored fallback notices when color is disabled.
- Resolve the workflow source from the installed patched package so the parity test works across pnpm layouts.
- Show running agents and running background commands together in one Tasks pane, each with a spinner, elapsed time, and its latest activity.
- Render a background start as one line, show command output as a 5-line preview, and list completions with a status mark and duration.
- Fold successful local tool output to a one-line summary by default; `/verbosity` or the `toolOutput` setting switches to the 5-line preview.
- Draw Markdown code blocks with a language label and a bar instead of fence lines.
- Ask a side question with `/btw` while the agent works. The side thread answers from the conversation so far, including finished tool output, and the main turn keeps running.
- `/btw` now opens in the right half of the terminal beside the running agent, and Esc or Ctrl+C closes it at any time, with the hint shown in its footer.

## Additional changes for 0.7.6

- Replace the fixed tour command with a bundled /skill:tour that explains Local and Cloud and helps users choose a first task.
- Keep automatic skill metadata within an 8 KiB context budget while preserving search and explicit invocation of every discovered skill.

## [0.7.6]

- Adds session-owned local background shell commands with bounded output cursors, status, cancellation, timeout, recovery, and event-driven completion.
- Report execution errors as failed tool calls so agents can recover and session traces retain the outcome.
- An active workflow start with the same source and JSON arguments reuses its task ID; completed workflows remain rerunnable.
- Stabilize background recovery coverage by waiting for the running task's output to be persisted before restoring its snapshot.
- Remove completed commands from the background widget as they finish, clearing it after the final running command; retain task status, output, and completion events.
- Expose the shared workflow engine as `ct_workflow`, share a configurable limit across each workflow and its nested steps (eight by default), and recover interrupted work from its saved script and journal.
- Record failed headless workflows as tool errors so retries and session history reflect the actual outcome.
- Start requested workflows directly and choose advertised Light, Pro, or Ultra tiers to fit each worker's task.
- Require optional `ct_workflow` arguments to be objects and reject invalid values before any workflow agents start.
- Set the workflow concurrency default to 8, cap validated session overrides at 8, and share the configured limit with nested workflows.

## [0.7.3]

- Add a private local review launch mode that runs without cloud tools or subagents.
- Add `/exit`, `/clear`, and `/config` aliases for `/quit`, `/new`, and `/settings` in the interactive agent.

## [0.7.1]

- Render Markdown tables in the terminal with open columns and restrained separators.

## [0.5.9]

- A new session now starts with Cloud off when the agent's `settings.json` sets `cloudDefault` to false, and a delegated child inherits that state even without a recorded session choice.
- Startup now names the two machines beside the inventory line, and every local tool call carries an ASCII `[L]` tag.
- Local tool calls draw their `[L]` legend from the rendering session's own state, so a delegated child and its parent never claim or suppress each other's first legend.

## [0.5.8]

- The agent now starts in pi's regular inline TUI by default instead of fullscreen; pass `--tui-mode fullscreen` or set the pi `tuiMode` setting to keep the fullscreen layout.

## [0.5.5]

- Validated bundled assets before packaging and checked pi integration contracts.
- Embedded the source build identity and added opt-in startup phase timing.
- Reduced measured local editor startup time with bytecode compilation.
- Bundled pi-subagents with CloudThinker-only agent modes, inherited defaults, and independent child session tracking.
- Waited for delegated work in print and JSON mode so CLI exit cannot cancel unfinished background children.
- Kept Pi at 0.85.1, the latest published release at verification.
- Preserved Cloud On for mention-clone children and saved child modes on reopen; made upstream description changes fail explicitly.
