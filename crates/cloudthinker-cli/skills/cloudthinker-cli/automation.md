---
name: cloudthinker-cli-automation
description: 'List, create, export/import Markdown or YAML (Automation-as-Code), dry-run test, trigger, watch, trace, pause, resume, or delete CloudThinker Automations from the CLI.'
---

# Automation

Use `cloudthinker automation` (alias: `automations`) to manage scheduled and event-driven automations in the active workspace — including Markdown-first Automation-as-Code (`.cloudthinker/automations/*.md`), local dry-run testing, and safe agent self-configuration.

## Commands

- List automations:
  - `cloudthinker automation ls`
  - `cloudthinker automation ls --enabled` or `--paused`
  - `cloudthinker automation ls --search "nightly" --format toon`
- View recent runs across all automations in the workspace:
  - `cloudthinker automation runs`
  - `cloudthinker automation runs --status failed --limit 20 --json`
- Show details, trigger kinds, target session, approval level, and prompt:
  - `cloudthinker automation show <id-or-title>`
- Create an automation directly:
  - `cloudthinker automation create --title "Nightly audit" --prompt "Check cluster health" --schedule "0 2 * * *" --disabled`
  - `cloudthinker automation create --title "Cost check" --prompt-file ./prompt.md --schedule "@daily" --approval-level auto_rules_ask`
- Automation-as-Code (Markdown folder recommended; single `.md` or `.yaml` also supported):
  - `cloudthinker automation export --dir .cloudthinker/automations` (one `.md` file per automation with YAML frontmatter + Markdown prompt body)
  - `cloudthinker automation export "Nightly audit" -o .cloudthinker/automations/nightly-audit.md`
  - `cloudthinker automation test .cloudthinker/automations/nightly-audit.md` (validates frontmatter/cron and runs the prompt once without touching live schedules)
  - `cloudthinker automation import .cloudthinker/automations` (safe dry-run preview by default — writes nothing)
  - `cloudthinker automation import .cloudthinker/automations --apply` (creates/updates only declared fields; preserves untouched UI fields)
  - `cloudthinker automation import .cloudthinker/automations --apply --prune --yes` (also deletes workspace automations missing from the folder/manifest)
  - `cloudthinker automation schema` (prints the JSON Schema for manifests)
- Trigger a run now and read the agent's final answer:
  - `cloudthinker automation run <id-or-title>`
  - `cloudthinker automation run <id-or-title> --wait` (prints the agent's final answer; exits 0 on `succeeded`, 5 on `required_approval`, 1 on `failed`/`cancelled`, 4 on timeout)
- Inspect run history or jump straight to the latest run's trace:
  - `cloudthinker automation logs <id-or-title> --limit 10`
  - `cloudthinker automation logs <id-or-title> --trace` (renders the latest run's full conversation trace directly)
- Pause, resume, or delete:
  - `cloudthinker automation pause <id-or-title>`
  - `cloudthinker automation resume <id-or-title>`
  - `cloudthinker automation delete <id-or-title> --yes`

## Safe Self-Config Workflow (for AI Agents)

When configuring automations or CLI defaults on a user's behalf:

1. **Back up first:** `cloudthinker automation export --dir .cloudthinker/automations` before bulk edits.
2. **Test before activating:** Draft or edit a `.md` file, run `cloudthinker automation test <file.md>` to prove the prompt works, then run `cloudthinker automation import <path>` (offline cron/schema validation + field-level diff). Only run `--apply` after confirming with the user.
3. **Create paused when unattended:** Use `--disabled` on `automation create` (or `enabled: false` in frontmatter) so a human can review and run `automation resume` before the first scheduled run fires.
4. **Never hand-edit CLI settings files:** Use `cloudthinker config set <key> <value>` and `cloudthinker config validate` (atomic, validated writes), or repo-scoped `.cloudthinker.yaml` (`workspace`, `agent`, `format`, `url`) for per-repo defaults.

## Rules

- Pass an automation UUID or exact case-insensitive title. When multiple automations share a title, pass the UUID shown by `cloudthinker automation ls`.
- Automations run on Shared Vault keys, not Personal keys. If a triggered run fails with missing credentials, save the key in Shared scope (`cloudthinker vault set <KEY> --scope shared`).
- Use `--json` only when another program parses the output; use `--format toon` for token-efficient agent list reads.
