# Check, repair, and remove workspace Connections

Use this module when the user asks which Connections a workspace has, whether one works, why its test failed, or how to add one. Establish the intended identity with the auth module first, and pass the same global `--url` and `--workspace` on every call.

`connections` manages a Connection's lifecycle by id and test status. `cloud connections` is different: it lists the prefixes and skills your own agent can execute through.

## Read

```bash
cloudthinker connections list --json
cloudthinker connections show <target> --json
cloudthinker connections status <target> --json
```

A `<target>` is a connection id, alias, or prefix. An id is safest: when a prefix matches several rows, the command exits 2 and prints the candidate ids. Pick one with the user; never guess production. Exit 1 with "no connection matches" means this workspace has none; ask whether another workspace was intended.

`list` returns only Connections added to the workspace, never the catalog. Output never carries credentials, environment values, or headers. Read `status` (`connected`, `testing`, `disconnecting`, `error`) and `status_message`. A newer server can send another value; report it as given.

## Follow a test

```bash
cloudthinker connections status <id> --wait --timeout 300 --json
```

`phase` ends as `succeeded`, `failed`, `timeout`, or `cancelled`; any other phase means the test is still running. Exit 0 means the latest test succeeded or is still running without `--wait`; exit 1 means it failed, with `last_error` in the JSON and the reason on stderr. Exit 4 means your wait ended, not the test; resume with the printed `status <id> --wait` command.

## Retry

```bash
cloudthinker connections retry <id> --wait --json
```

Retry re-tests a built-in Connection with the credentials it already stores; it needs a workspace admin, and exit 7 says the permission is missing. It does not retry an MCP Connection (exit 2). An OAuth Connection cannot retry (exit 1); give the user the `connect-url` link to reconnect. Exit 1 "already testing" means a test is running: follow it with `status --wait` instead of retrying again.

## Add or reconnect

```bash
cloudthinker connections connect-url <prefix> --json
cloudthinker connections connect-url <prefix> --wait --json
```

The command prints the web page that adds that Connection type in the selected workspace, and opens it on a desktop. Give the URL to the user: they enter credentials in the browser. Never ask for, accept, or pass a credential through the CLI or chat. `--wait` returns once a new Connection of that type appears and its first test ends, with `connection` and `test` in the JSON. An unknown prefix exits 2.

## Disconnect

```bash
cloudthinker connections disconnect <id> --yes --json
```

Disconnect deletes a built-in or MCP Connection and its saved credentials from the workspace; agents can no longer use it. Run it only when the user asked to remove that exact Connection, and pass its id. On a terminal it asks first and names the Connection; without a terminal it exits 2 unless you pass `--yes`, and it sends nothing. Pass `--yes` only after the user confirmed the id. A declined question exits 1 and changes nothing.

The server accepts the request and finishes the disconnect in the background: exit 0 means it started, with `status` `disconnecting` and `disconnect_phase` in the JSON. The Connection leaves `connections list` when it is done. Exit 7 means only a workspace admin can disconnect it. Exit 1 with the server's reason means it cannot be disconnected now, for example while a Review setup still uses it.

## Direct execution

Direct Connection execution runs read or write operations on a workspace Connection through the public API without starting a chat session. With `CLOUDTHINKER_TOKEN`, pass `--workspace <workspace-uuid>` when the token spans multiple workspaces.

### List executable targets

```bash
cloudthinker connections targets list --json
```

Use `targets list` to see the Connections and actions available for direct execution in the selected workspace.

### Run a read

```bash
cloudthinker connections reads create --body '{"connection_id":"<id>","command":"<read-command>","timeout":120}' --wait --json
```

Reads run synchronously up to `timeout` seconds (default 120, max 600); the CLI extends its HTTP timeout automatically to cover the execution. Exit 0 means the read succeeded; exit 4 means the request or wait timed out.

### Run a write (and resume after approval)

```bash
cloudthinker connections writes create --key <idempotency-key> --body '{"connection_id":"<id>","command":"<write-command>"}' --wait --json
cloudthinker connections writes resume <execution-id> --key <resume-key> --wait --json
```

Writes that require human approval exit 5 with `status: "awaiting_approval"`. List and decide pending write approvals with:

```bash
cloudthinker approvals list --kind connection_exec_write --json
cloudthinker approvals approve <request-id> --yes --json
```

Once approved, `--wait` stops cleanly with `status: "approved"` (exit 0); run `connections writes resume <execution-id>` to execute the approved write. If a write or resume times out (exit 4), check the execution first with `connections executions get <id>` or reuse the printed `--key` instead of retrying blindly.

### Inspect or cancel an execution

```bash
cloudthinker connections executions get <execution-id> --since <cursor> --wait --json
cloudthinker connections executions cancel <execution-id> --json
```

`executions get --wait` polls until the execution reaches a terminal status (`succeeded`, `failed`, `cancelled`, `awaiting_approval`, or `approved`), preserving `--since` and advancing it from `next_cursor` across polls. Use `executions cancel <execution-id>` to stop an in-progress execution.
