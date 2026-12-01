#!/usr/bin/env bash
# Point cargo at zig for the gnu targets so the release links against glibc 2.17
# (RHEL/CentOS 7 era) instead of the runner's glibc. Run before `dist build`;
# writes the toolchain variables to $GITHUB_ENV.
set -euo pipefail

GLIBC="${GLIBC:-2.17}"
[ "$#" -ge 1 ] || { echo "usage: zig_glibc.sh <target>..." >&2; exit 2; }

python3 -m pip install --quiet --user "cargo-zigbuild==0.24.1" "ziglang==0.17.1"
zigbuild="$(python3 -m site --user-base)/bin/cargo-zigbuild"
"$zigbuild" --version >/dev/null

dir="${RUNNER_TEMP:-$(mktemp -d)}/zig-glibc"
mkdir -p "$dir"
printf '#!/bin/sh\nexec "%s" zig ar -- "$@"\n' "$zigbuild" > "$dir/ar"
chmod +x "$dir/ar"

for target in "$@"; do
  case "$target" in
    *-unknown-linux-gnu) ;;
    *) continue ;;
  esac
  arch="${target%%-*}"
  for tool in cc c++; do
    printf '#!/bin/sh\nexec "%s" zig %s -- -g -fno-sanitize=all -target %s-linux-gnu.%s "$@"\n' \
      "$zigbuild" "$tool" "$arch" "$GLIBC" > "$dir/$tool-$arch"
    chmod +x "$dir/$tool-$arch"
  done
  var="${target//-/_}"
  upper="$(printf '%s' "$var" | tr '[:lower:]' '[:upper:]')"
  {
    echo "CC_$var=$dir/cc-$arch"
    echo "CXX_$var=$dir/c++-$arch"
    echo "AR_$var=$dir/ar"
    echo "CARGO_TARGET_${upper}_LINKER=$dir/cc-$arch"
  } >> "${GITHUB_ENV:-/dev/stdout}"
done
