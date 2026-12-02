#!/usr/bin/env bash
set -euo pipefail

CLI_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PUBLIC_KEYS=("$CLI_DIR/release-signing.pub" "$CLI_DIR/release-signing-next.pub")
RELEASE_ASSETS=(cloudthinker-cli-installer.sh cloudthinker-cli-installer.ps1 cloudthinker-agent-sha256.sum)
ADVISORY_ASSET=revoked.json
ADVISORY_CONTEXT="cloudthinker-advisories $ADVISORY_ASSET"

fail() {
  printf '%s\n' "::error::$1" >&2
  exit 1
}

valid_version() {
  local number='(0|[1-9][0-9]*)'
  local identifier="($number|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
  [[ "$1" =~ ^$number\.$number\.$number(-$identifier(\.$identifier)*)?$ ]]
}

key_workspace() {
  [ -n "${CLI_SIGNING_KEY:-}" ] || fail "Add CLI_SIGNING_KEY to the cli-signing environment and rerun this job."
  umask 077
  WORK="$(mktemp -d)"
  trap 'rm -rf "$WORK"' EXIT
  printf '%s\n' "$CLI_SIGNING_KEY" > "$WORK/key"
  unset CLI_SIGNING_KEY
}

verify() {
  local asset="$1" signature="$2" context="$3"
  local key
  [ -f "$signature" ] && [ "$(sed -n '3p' "$signature")" = "trusted comment: $context" ] || return 1
  for key in "${PUBLIC_KEYS[@]}"; do
    if minisign -V -q -p "$key" -m "$asset" -x "$signature" 2>/dev/null; then
      return 0
    fi
  done
  return 1
}

sign() {
  local asset="$1" signature="$2" context="$3"
  minisign -S -s "$WORK/key" -m "$asset" -x "$signature" -t "$context" < /dev/null &&
    verify "$asset" "$signature" "$context" ||
    fail "Signing failed for $(basename "$asset"). Check that the signing key matches a public release key."
}

sign_release() {
  local tag="$1" artifacts="$2" signatures="$3"
  local asset
  mkdir "$signatures"
  for asset in "${RELEASE_ASSETS[@]}"; do
    [ -f "$artifacts/$asset" ] && [ ! -L "$artifacts/$asset" ] ||
      fail "Missing release asset $asset. Check the release build and rerun this job."
    sign "$artifacts/$asset" "$signatures/$asset.minisig" "cloudthinker-release $tag $asset"
  done
}

publish_advisory() {
  local action="$1" version="$2" safe="$3" reason="$4"
  local repo="${GITHUB_REPOSITORY:?}" asset releases
  mkdir "$WORK/current" "$WORK/next"
  releases="$(gh api --paginate "repos/$repo/releases?per_page=100" --jq '.[] | select(.tag_name == "advisories") | .id')"
  if [ -n "$releases" ]; then
    gh release download advisories --repo "$repo" --dir "$WORK/current" \
      --pattern "$ADVISORY_ASSET" --pattern "$ADVISORY_ASSET.minisig"
    verify "$WORK/current/$ADVISORY_ASSET" "$WORK/current/$ADVISORY_ASSET.minisig" "$ADVISORY_CONTEXT" ||
      fail "The current advisory list did not pass verification. Restore its signed files and rerun this job."
  else
    printf '%s\n' '{"issued_at":0,"versions":{}}' > "$WORK/current/$ADVISORY_ASSET"
  fi

  case "$action" in
    revoke)
      valid_version "$safe" && [[ "$safe" != *-* ]] && [ "$version" != "$safe" ] ||
        fail "Enter a different stable release version without a leading v."
      jq -en --arg safe "$safe" '$safe | split(".") | map(tonumber) | . >= [0,13,9]' > /dev/null ||
        fail "Choose a signed stable release starting with 0.13.9."
      jq -en --arg reason "$reason" '$reason | test("\\S") and length <= 160 and (test("\\p{Cc}|\\p{Cf}") | not)' > /dev/null ||
        fail "Enter one short line explaining why users should update."
      mkdir "$WORK/safe"
      for asset in "${RELEASE_ASSETS[@]}"; do
        gh release download "v$safe" --repo "$repo" --dir "$WORK/safe" \
          --pattern "$asset" --pattern "$asset.minisig"
        verify "$WORK/safe/$asset" "$WORK/safe/$asset.minisig" "cloudthinker-release v$safe $asset" ||
          fail "Safe release $safe did not pass verification. Choose a signed release."
      done
      ;;
    clear)
      [ -z "$safe$reason" ] || fail "Leave the safe version and reason blank when clearing a withdrawal."
      ;;
    *) fail "Choose revoke or clear." ;;
  esac

  jq -e --arg action "$action" --arg version "$version" --arg safe "$safe" --arg reason "$reason" '
    .issued_at = ([(now | floor), (.issued_at + 1)] | max)
    | if $action == "clear" then del(.versions[$version])
      else .versions[$version] = {safe_version: $safe, reason: $reason} end
    | . as $list
    | select(all(.versions[]; $list.versions[.safe_version] == null))
  ' "$WORK/current/$ADVISORY_ASSET" > "$WORK/next/$ADVISORY_ASSET" ||
    fail "A safe release is also withdrawn. Choose a safe release that users can install."
  [ "$(wc -c < "$WORK/next/$ADVISORY_ASSET")" -le 65536 ] ||
    fail "The advisory list is too long. Clear withdrawals users no longer need and rerun this job."
  sign "$WORK/next/$ADVISORY_ASSET" "$WORK/next/$ADVISORY_ASSET.minisig" "$ADVISORY_CONTEXT"

  if [ -z "$releases" ]; then
    gh release create advisories --repo "$repo" --target "${GITHUB_SHA:?}" --prerelease --latest=false \
      --title "CLI release advisories" --notes "Use cloudthinker update to install a safe version." \
      "$WORK/next/$ADVISORY_ASSET" "$WORK/next/$ADVISORY_ASSET.minisig"
  elif ! gh release upload advisories --repo "$repo" --clobber \
      "$WORK/next/$ADVISORY_ASSET" "$WORK/next/$ADVISORY_ASSET.minisig"; then
    gh release upload advisories --repo "$repo" --clobber \
      "$WORK/current/$ADVISORY_ASSET" "$WORK/current/$ADVISORY_ASSET.minisig" ||
      fail "The update and restore both failed. Restore the previous signed advisory files."
    fail "The update failed and the previous advisory list was restored. Rerun this job."
  fi
}

case "${1:-}" in
  validate-tag)
    [[ "$2" == v* ]] && valid_version "${2#v}" ||
      fail "Use a version tag such as v0.13.9 or v0.13.10-dev.1."
    ;;
  release)
    key_workspace
    sign_release "$2" "$3" "$4"
    ;;
  advisory)
    valid_version "$3" || fail "Enter the withdrawn version without a leading v."
    key_workspace
    publish_advisory "$2" "$3" "$4" "$5"
    ;;
  *) fail "Choose validate-tag, release, or advisory." ;;
esac
