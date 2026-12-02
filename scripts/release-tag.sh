#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REPOSITORY=cloudthinker-ai/cloudthinker-cli

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

usage() {
  fail "Use release-tag.sh [--check] vX.Y.Z <full mirror commit SHA>."
}

generate_app_openapi() (
  set -euo pipefail
  trap 'tail -n 15 "$work/generation.log" >&3; printf "Could not read the API from app %s. Fix the error above and rerun the check.\n" "$app_tag" >&3' ERR
  git -C "$ROOT" archive "$app_commit" backend rust-toolchain.toml | tar -x -C "$work"
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$work/openapi-key.pem"
  jwt_private_key="$(openssl base64 -A -in "$work/openapi-key.pem")"
  jwt_public_key="$(openssl pkey -in "$work/openapi-key.pem" -pubout | openssl base64 -A)"
  mfa_key="$(openssl rand -base64 32 | tr '/+' '_-')"
  cd "$work/backend"
  build=(cargo build --locked --release --manifest-path rust/Cargo.toml -p toon)
  if command -v pt-work >/dev/null; then build=(pt-work check -- "${build[@]}"); fi
  PYO3_NO_PYTHON=1 CARGO_TARGET_DIR="$work/rust-target" "${build[@]}"
  extension=so
  if [ "$(uname -s)" = Darwin ]; then extension=dylib; fi
  cp "$work/rust-target/release/libtoon_rs.$extension" "$work/toon_rs.so"
  env -i PATH="$PATH" HOME="$HOME" UV_PROJECT_ENVIRONMENT="$work/backend/.venv" \
    uv sync --python 3.12 --frozen --no-dev --no-install-project
  env -i PATH="$PATH" HOME="$HOME" \
    JWT_PRIVATE_KEY_BASE64="$jwt_private_key" JWT_PUBLIC_KEY_BASE64="$jwt_public_key" MFA_ENCRYPTION_KEY="$mfa_key" \
    POSTGRES_SERVER=localhost REDIS_SERVER=localhost EXECUTOR_HOST=http://localhost:8000 \
    SECRET_KEY=release-openapi-fixture PROJECT_NAME=cloudthinker POSTGRES_USER=fixture \
    FIRST_SUPERUSER=fixture@example.com FIRST_SUPERUSER_PASSWORD=release-openapi-fixture \
    AWS_DEFAULT_REGION=us-east-1 ENABLE_OPENAPI=true PYTHONPATH="$work" \
    "$work/backend/.venv/bin/python" -c '
import json
from pathlib import Path
import sys

from app.main import app

Path(sys.argv[1]).write_text(json.dumps(app.openapi()))
' "$work/app.json"
)

check_only=false
if [ "${1:-}" = --check ]; then
  check_only=true
  shift
fi
[ "$#" -eq 2 ] || usage
[ -f "$ROOT/scripts/ci/check_stable_cli.py" ] || fail "Run release-tag.sh from the CloudThinker app checkout."
tag="$1"
mirror_sha="$2"
[[ "$mirror_sha" =~ ^[0-9a-f]{40}$ ]] || usage
bash "$ROOT/cli/scripts/release-signing.sh" validate-tag "$tag"
version="${tag#v}"

mirror_file() {
  gh api -H 'Accept: application/vnd.github.raw+json' "repos/$REPOSITORY/contents/$1?ref=$mirror_sha"
}

mirror_version="$(mirror_file crates/cloudthinker-cli/Cargo.toml \
  | python3 -c 'import sys, tomllib; print(tomllib.loads(sys.stdin.read())["package"]["version"])')"
[ "$version" = "$mirror_version" ] ||
  fail "Mirror commit $mirror_sha builds CLI $mirror_version. Use the commit that builds $version."

if [[ "$version" != *-* ]]; then
  git -C "$ROOT" fetch --quiet --no-tags origin 'refs/tags/0.*:refs/tags/0.*'
  app_tag="$(git -C "$ROOT" tag -l '0.*' --sort=-v:refname | awk '/^0\.[0-9]+\.[0-9]+$/ && !found { print; found = 1 }')"
  [ -n "$app_tag" ] || fail "No stable app release tag was found. Fetch the app tags and rerun the check."
  remote_ref="$(git -C "$ROOT" ls-remote --exit-code --refs origin "refs/tags/$app_tag" | cut -f1)" ||
    fail "Could not verify app tag $app_tag on origin. Check your GitLab access and rerun."
  [ "$(git -C "$ROOT" rev-parse "refs/tags/$app_tag")" = "$remote_ref" ] ||
    fail "App tag $app_tag differs from origin. Fetch the app tags and rerun the check."
  app_commit="$(git -C "$ROOT" rev-parse "refs/tags/$app_tag^{commit}")"
  umask 077
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  mirror_file openapi/cloudthinker-cli.json > "$work/cli.json"
  generate_app_openapi 3>&2 > "$work/generation.log" 2>&1
  if ! result="$(python3 "$ROOT/scripts/ci/check_stable_cli.py" --routes-only "$work/cli.json" "$work/app.json")"; then
    first_failure="${result%%$'\n'*}"
    [[ "$first_failure" == 'FAIL '* ]] || fail "Could not compare the CLI routes with app $app_tag. Check both snapshots and rerun."
    route="${first_failure#FAIL }"
    route="${route%: stable route is missing}"
    fail "App $app_tag is missing $route. Wait for the next app release or backport it."
  fi
  printf 'App %s (%s) has every route in CLI %s at %s.\n' "$app_tag" "$app_commit" "$version" "$mirror_sha"
fi

if [ "$check_only" = true ]; then
  exit 0
fi
annotated_tag="$(gh api --method POST "repos/$REPOSITORY/git/tags" --jq .sha \
  -f tag="$tag" -f message="Release $tag" -f object="$mirror_sha" -f type=commit)"
gh api --method POST "repos/$REPOSITORY/git/refs" --silent \
  -f ref="refs/tags/$tag" -f sha="$annotated_tag"
printf 'Created CLI tag %s at %s.\n' "$tag" "$mirror_sha"
