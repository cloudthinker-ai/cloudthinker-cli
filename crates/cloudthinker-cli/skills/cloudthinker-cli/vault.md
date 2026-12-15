# Vault secrets and CLI step-up scopes

Read this module when listing, storing, importing, or deleting Vault keys, or when a destructive CLI command returns a `403` missing-scope error.

## List Vault keys

```bash
cloudthinker vault list
cloudthinker vault list --scope personal --json
cloudthinker vault list --scope shared --search STRIPE
```

`vault list` (alias `ls`) prints key names, scopes, secret/plain flags, and descriptions — never secret values.

## Store or update a key

```bash
printf '%s' "$STRIPE_API_KEY" | cloudthinker vault set STRIPE_API_KEY --scope personal --value-stdin
cloudthinker vault set STRIPE_API_KEY --scope shared --from-env STRIPE_API_KEY --description "Team Stripe key"
```

Never pass a secret value as a CLI argument; always pipe via `--value-stdin` or read from `--from-env`. On an interactive terminal, replacing an existing key asks for confirmation unless `--yes` is passed.

## Bulk import from a `.env` file

```bash
cloudthinker vault import .env --scope personal --dry-run
cloudthinker vault import .env --scope personal --yes
```

`vault import` parses standard `KEY=VALUE` / `export KEY=VALUE` lines, ignores blank lines and comments, previews creates and overwrites with `--dry-run`, and writes each key into the chosen scope.

## Delete a key (step-up scope required)

```bash
cloudthinker auth refresh --scope vault:delete
cloudthinker vault delete OLD_KEY --scope personal --yes
```

Default CLI logins (`scopes=default`) allow reads and non-destructive writes, and block destructive deletes (`vault:delete`, `connections:delete`) with HTTP `403`. Run `cloudthinker auth refresh --scope vault:delete` (or `--scope connections:delete`) to approve the destructive scope in the browser, or `cloudthinker auth refresh --reset-scopes` to drop back to `default`. Check active scopes with `cloudthinker whoami`.
