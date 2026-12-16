---
name: cloudthinker-cli-automation
description: 'List, inspect, trigger, watch, pause, resume, or delete CloudThinker Automations from the CLI.'
---

# Automation

Use `cloudthinker automation` (alias: `automations`) to manage scheduled and event-driven automations in the active workspace.

## Commands

- List automations:
  - `cloudthinker automation ls`
  - `cloudthinker automation ls --enabled` or `--paused`
  - `cloudthinker automation ls --search "nightly" --json`
- View recent runs across all automations in the workspace:
  - `cloudthinker automation runs`
  - `cloudthinker automation runs --status failed --limit 20 --json`
- Show details, trigger kinds, target session, approval level, and prompt:
  - `cloudthinker automation show <id-or-title>`
- Trigger a run now:
  - `cloudthinker automation run <id-or-title>`
  - `cloudthinker automation run <id-or-title> --wait` (exits 0 on `succeeded`, 1 on `failed`/`cancelled`/`required_approval`, 4 on timeout)
- Inspect recent run history for one automation:
  - `cloudthinker automation logs <id-or-title> --limit 10`
  - `cloudthinker automation logs <id-or-title> --status failed --json`
- Pause, resume, or delete:
  - `cloudthinker automation pause <id-or-title>`
  - `cloudthinker automation resume <id-or-title>`
  - `cloudthinker automation delete <id-or-title> --yes`

## Rules

- Pass an automation UUID or exact case-insensitive title. When multiple automations share a title, pass the UUID shown by `cloudthinker automation ls`.
- Automations run on Shared Vault keys, not Personal keys. If a triggered run fails with missing credentials, save the key in Shared scope (`cloudthinker vault set <KEY> --scope shared`).
- Use `--json` only when another program parses the output.
