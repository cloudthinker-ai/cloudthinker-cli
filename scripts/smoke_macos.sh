#!/usr/bin/env bash
set -euo pipefail

[ "$#" -eq 1 ] || { echo "usage: smoke_macos.sh <distrib-dir>" >&2; exit 2; }
DIST="$(cd "$1" && pwd)"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$DIST/cloudthinker-cli-installer.sh"
[ -f "$INSTALLER" ] || { echo "missing $INSTALLER" >&2; exit 2; }

WORK="$(mktemp -d)"
INSTALL_DIR="$WORK/bin"
mkdir -p "$INSTALL_DIR"
trap 'rm -rf "$WORK" 2>/dev/null || true' EXIT

HOST_ARCH="$(uname -m)"
if [ "${SMOKE_TARGET:-}" = "aarch64-apple-darwin" ] && [ "$HOST_ARCH" != "arm64" ]; then
  TARBALL="$DIST/cloudthinker-cli-aarch64-apple-darwin.tar.xz"
  [ -f "$TARBALL" ] || { echo "missing $TARBALL" >&2; exit 2; }
  if [ -f "$TARBALL.sha256" ]; then
    (cd "$DIST" && shasum -a 256 -c "$(basename "$TARBALL.sha256")")
  fi
  mkdir -p "$WORK/extract"
  tar -xJf "$TARBALL" -C "$WORK/extract"
  BIN="$(find "$WORK/extract" -type f -name cloudthinker | head -n 1)"
  [ -n "$BIN" ] || { echo "missing cloudthinker binary in $TARBALL" >&2; exit 2; }
  lipo -archs "$BIN" | grep -qw "arm64" || { echo "expected arm64 slice in $BIN" >&2; exit 1; }
  minos="$(otool -l "$BIN" | awk '
    $1 == "cmd" { command = $2 }
    command == "LC_BUILD_VERSION" && $1 == "minos" { print $2; exit }
    command == "LC_VERSION_MIN_MACOSX" && $1 == "version" { print $2; exit }
  ')"
  echo "mach-o floor (arm64): $minos"
  [ -n "$minos" ] || { echo "could not read macOS minos from $BIN" >&2; exit 1; }
  python3 - "$minos" <<'EOF'
import sys
minos = sys.argv[1]
parts = tuple(int(p) for p in minos.split(".")[:2])
if parts > (11, 0):
    sys.exit(f"macOS deployment target {minos} exceeds floor 11.0 for arm64")
EOF
  echo "PASS macOS cross-check (arm64, floor $minos)"
  exit 0
fi

openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=smoke-ca \
  -keyout "$WORK/ca.key" -out "$WORK/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=127.0.0.1 -keyout "$WORK/key.pem" -out "$WORK/leaf.csr" 2>/dev/null
printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' > "$WORK/leaf.ext"
openssl x509 -req -in "$WORK/leaf.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial \
  -days 1 -extfile "$WORK/leaf.ext" -out "$WORK/cert.pem" 2>/dev/null

python3 -I "$SCRIPT_DIR/smoke_linux_server.py" --drills "$DIST" "$WORK/cert.pem" "$WORK/key.pem" >"$WORK/ports" &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true; rm -rf "$WORK" 2>/dev/null || true' EXIT

for _ in $(seq 1 600); do
  [ "$(wc -l < "$WORK/ports")" -ge 4 ] && break
  kill -0 "$SERVER_PID" 2>/dev/null || break
  sleep 0.1
done
PORT="$(sed -n '1p' "$WORK/ports")"
TLS_PORT="$(sed -n '2p' "$WORK/ports")"
PROXY_PORT="$(sed -n '3p' "$WORK/ports")"
SKEW_PORT="$(sed -n '4p' "$WORK/ports")"
[ -n "$SKEW_PORT" ] || { echo "smoke server failed to start" >&2; exit 1; }

export HOME="$WORK/home"
mkdir -p "$HOME"
export CI=1 CLOUDTHINKER_CLI_NO_LOGIN=1 CLOUDTHINKER_CLI_NO_MODIFY_PATH=1
export CLOUDTHINKER_CLI_INSTALL_DIR="$INSTALL_DIR"
export CLOUDTHINKER_CLI_DOWNLOAD_URL="http://127.0.0.1:$PORT"
export CLOUDTHINKER_URL="http://127.0.0.1:$PORT"
sh "$INSTALLER"

BIN="$INSTALL_DIR/cloudthinker"
if [ -n "${SIGNED_RELEASE_TAG:-}" ]; then
  for file in cloudthinker-cli-installer.sh cloudthinker-cli-installer.ps1 cloudthinker-agent-sha256.sum; do
    "$BIN" update verify --version "${SIGNED_RELEASE_TAG#v}" "$DIST/$file"
  done
fi
echo "cli: $("$BIN" --version)"

arch="$(uname -m)"
minos="$(otool -l "$BIN" | awk '
  $1 == "cmd" { command = $2 }
  command == "LC_BUILD_VERSION" && $1 == "minos" { print $2; exit }
  command == "LC_VERSION_MIN_MACOSX" && $1 == "version" { print $2; exit }
')"
echo "mach-o floor ($arch): $minos"
python3 - "$arch" "$minos" <<'EOF'
import sys
arch, minos = sys.argv[1], sys.argv[2]
parts = tuple(int(p) for p in minos.split(".")[:2])
limit = (11, 0) if arch in ("arm64", "aarch64") else (10, 12)
if parts > limit:
    sys.exit(f"macOS deployment target {minos} exceeds floor {limit[0]}.{limit[1]} for {arch}")
EOF

export SSL_CERT_FILE="$WORK/ca.pem" CLOUDTHINKER_TOKEN=smoke CLOUDTHINKER_NO_UPDATE_CHECK=1
"$BIN" --url "https://127.0.0.1:$TLS_PORT" whoami >/dev/null
doc="$("$BIN" --url "https://127.0.0.1:$TLS_PORT" doctor --json || true)"
echo "$doc" | grep -Eq '"id"[[:space:]]*:[[:space:]]*"os"'
echo "$doc" | grep -q 'macOS '

out="$(HTTPS_PROXY="http://127.0.0.1:$PROXY_PORT" "$BIN" --url "https://127.0.0.1:$TLS_PORT" whoami 2>&1 || true)"
echo "$out" | grep -q "needs a username and password"
HTTPS_PROXY="http://smoke:pass@127.0.0.1:$PROXY_PORT" "$BIN" --url "https://127.0.0.1:$TLS_PORT" whoami >/dev/null

skew_doc="$("$BIN" --url "http://127.0.0.1:$SKEW_PORT" doctor --json || true)"
echo "$skew_doc" | grep -q "clock is off by"

echo "PASS macOS ($arch, floor $minos)"
