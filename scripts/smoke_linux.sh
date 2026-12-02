#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: smoke_linux.sh <distrib-dir> <image>..." >&2
  echo "Installs the CLI from <distrib-dir> with its shell installer in each image," >&2
  echo "then starts the signed agent bundle or stages the build-only bundle against a local stub." >&2
  echo "Each install then talks HTTPS to the stub under a seccomp profile where" >&2
  echo "getrandom returns ENOSYS, as on kernels older than 3.17, and runs network" >&2
  echo "failure drills (407 proxy auth, broken IPv6 first, clock skew)." >&2
  exit 2
}

[ "$#" -ge 2 ] || usage
DIST="$(cd "$1" && pwd)"
shift
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$DIST/cloudthinker-cli-installer.sh"
[ -f "$INSTALLER" ] || { echo "missing $INSTALLER" >&2; exit 2; }

WORK="$(mktemp -d)"
VERSION="$(sed -n 's/^APP_VERSION="\(.*\)"$/\1/p' "$INSTALLER")"
[ -n "$VERSION" ] || { echo "no APP_VERSION in $INSTALLER" >&2; exit 2; }
AGENT_VERSION="${CLOUDTHINKER_HOTBUILD_AGENT_VERSION:-$VERSION}"
agent_mount=()
if [ "$AGENT_VERSION" != "$VERSION" ]; then
  agent_mount=(-v "$DIST:/dist/v$AGENT_VERSION:ro")
fi
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=smoke-ca \
  -keyout "$WORK/ca.key" -out "$WORK/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=127.0.0.1 -keyout "$WORK/key.pem" -out "$WORK/leaf.csr" 2>/dev/null
printf 'subjectAltName=IP:127.0.0.1,DNS:ipv6first.test\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' > "$WORK/leaf.ext"
openssl x509 -req -in "$WORK/leaf.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial \
  -days 1 -extfile "$WORK/leaf.ext" -out "$WORK/cert.pem" 2>/dev/null

# Also issue an already-expired certificate to prove clock-skew TLS classification in Docker.
mkdir -p "$WORK/ca"
touch "$WORK/ca/index.txt"
echo 1000 > "$WORK/ca/serial"
cat > "$WORK/ca/openssl.cnf" <<EOF
[ ca ]
default_ca = CA_default
[ CA_default ]
dir = $WORK/ca
database = \$dir/index.txt
new_certs_dir = \$dir
serial = \$dir/serial
certificate = $WORK/ca.pem
private_key = $WORK/ca.key
default_md = sha256
policy = policy_any
copy_extensions = copy
[ policy_any ]
commonName = supplied
EOF
openssl ca -batch -config "$WORK/ca/openssl.cnf" \
  -startdate 20200101000000Z -enddate 20200102000000Z \
  -extfile "$WORK/leaf.ext" -in "$WORK/leaf.csr" -out "$WORK/expired-cert.pem" 2>/dev/null

printf '%s\n' '{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["getrandom"],"action":"SCMP_ACT_ERRNO","errnoRet":38}]}' \
  > "$WORK/no-getrandom.json"

coproc SERVER { exec python3 -I "$SCRIPT_DIR/smoke_linux_server.py" --drills "$DIST" "$WORK/cert.pem" "$WORK/key.pem" "$WORK/expired-cert.pem" "$WORK/key.pem"; }
SERVER_PID="$SERVER_PID"
trap 'kill "$SERVER_PID" 2>/dev/null || true; rm -rf "$WORK" 2>/dev/null || true' EXIT
read -r PORT <&"${SERVER[0]}"
read -r TLS_PORT <&"${SERVER[0]}"
read -r PROXY_PORT <&"${SERVER[0]}"
read -r SKEW_PORT <&"${SERVER[0]}"
read -r EXPIRED_TLS_PORT <&"${SERVER[0]}"

# End-of-life releases keep their packages on archive mirrors only.
INNER='
set -eu
missing=
for tool in awk curl tar xz; do command -v "$tool" >/dev/null 2>&1 || missing=1; done
if [ -z "$missing" ]; then
  :
elif command -v apk >/dev/null 2>&1; then
  apk add --no-cache -q curl xz libstdc++ >/dev/null
elif command -v apt-get >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  printf "Acquire::Retries 1;\nAcquire::http::Timeout 15;\n" >/etc/apt/apt.conf.d/99-cloudthinker-smoke
  for list in /etc/apt/sources.list /etc/apt/sources.list.d/ubuntu.sources; do
    [ -f "$list" ] || continue
    sed -i -e "s#//archive.ubuntu.com#//azure.archive.ubuntu.com#g" \
      -e "s#//security.ubuntu.com#//azure.archive.ubuntu.com#g" "$list"
  done
  apt-get update -qq >/tmp/apt.log 2>&1 || :
  if ! apt-get install -s -qq curl ca-certificates xz-utils >/dev/null 2>&1; then
    if [ -f /etc/apt/sources.list ]; then
      sed -i -e "s#//security.debian.org/debian-security#//archive.debian.org/debian-security#g" \
        -e "s#//security.debian.org#//archive.debian.org/debian-security#g" \
        -e "s#//deb.debian.org#//archive.debian.org#g" -e "/-updates/d" /etc/apt/sources.list
    fi
    apt-get -o Acquire::Check-Valid-Until=false update -qq >/tmp/apt.log 2>&1 \
      || { echo "apt-get update failed:"; tail -n 5 /tmp/apt.log; exit 1; }
  fi
  apt-get install -y -qq --force-yes curl ca-certificates xz-utils >/tmp/apt.log 2>&1 \
    || { echo "apt-get install failed:"; tail -n 5 /tmp/apt.log; exit 1; }
elif command -v zypper >/dev/null 2>&1; then
  zypper --non-interactive --quiet install --no-recommends curl tar xz gzip gawk >/dev/null
elif command -v dnf >/dev/null 2>&1; then
  dnf install -y -q --allowerasing curl tar xz gzip gawk >/dev/null
elif command -v yum >/dev/null 2>&1; then
  yum install -y -q curl tar xz gzip gawk >/dev/null
fi
export HOME=/root CI=1 CLOUDTHINKER_CLI_NO_LOGIN=1 CLOUDTHINKER_CLI_NO_MODIFY_PATH=1
export CLOUDTHINKER_CLI_INSTALL_DIR=/opt/cloudthinker
export CLOUDTHINKER_CLI_DOWNLOAD_URL="http://127.0.0.1:$PORT"
export CLOUDTHINKER_URL="http://127.0.0.1:$PORT"
sh "/dist/v$CLI_VERSION/cloudthinker-cli-installer.sh"
echo "cli: $(/opt/cloudthinker/cloudthinker --version)"
if [ -n "$SIGNED_RELEASE_TAG" ]; then
  for file in cloudthinker-cli-installer.sh cloudthinker-cli-installer.ps1 cloudthinker-agent-sha256.sum; do
    /opt/cloudthinker/cloudthinker update verify --version "${SIGNED_RELEASE_TAG#v}" "/dist/$SIGNED_RELEASE_TAG/$file"
  done
fi
export CLOUDTHINKER_TOKEN=smoke CLOUDTHINKER_NO_UPDATE_CHECK=1 CLOUDTHINKER_RELEASE_URL=/dist
if [ ! -f "/dist/v$AGENT_VERSION/cloudthinker-agent-sha256.sum.minisig" ]; then
  libc=gnu
  if [ -e "/lib/ld-musl-$ARCH.so.1" ]; then libc=musl; fi
  stage="$(mktemp -d)"
  tar -xzf "/dist/v$AGENT_VERSION/cloudthinker-agent-$ARCH-unknown-linux-$libc.tar.gz" -C "$stage"
  export CLOUDTHINKER_AGENT_BIN="$stage/cloudthinker-agent/cloudthinker-agent"
fi
agent="$(/opt/cloudthinker/cloudthinker agent --version </dev/null)"
echo "agent: $agent"
'

case "$(uname -m)" in
  x86_64 | amd64) PLATFORM=linux/amd64; ARCH=x86_64 ;;
  aarch64 | arm64) PLATFORM=linux/arm64; ARCH=aarch64 ;;
  *) echo "unsupported host $(uname -m)" >&2; exit 2 ;;
esac

GNU_ARCHIVE="$DIST/cloudthinker-cli-${ARCH}-unknown-linux-gnu.tar.xz"

failed=0
tested=0
signed_verified=0
drill_image=""
drill_install=""
for image in "$@"; do
  log="$WORK/log"
  install="$(mktemp -d "$WORK/install.XXXXXX")"
  if ! pulled="$(docker pull -q --platform "$PLATFORM" "$image" 2>&1)"; then
    case "$pulled" in
      *"no matching manifest"*)
        printf 'SKIP %-38s no %s image\n' "$image" "$PLATFORM"
        continue
        ;;
    esac
    failed=1
    printf 'FAIL %-38s pull failed: %s\n' "$image" "$(printf '%s' "$pulled" | tail -n 1)"
    continue
  fi
  arch="$(docker image inspect -f '{{.Architecture}}' "$image")"
  if [ "linux/$arch" != "$PLATFORM" ]; then
    printf 'SKIP %-38s no %s image (got %s)\n' "$image" "$PLATFORM" "$arch"
    continue
  fi
  tested=$((tested + 1))

  # Unregistered SLES 12 containers have no public zypper repo for curl/xz; unpack
  # the glibc 2.17 build on the host and prove binary, doctor OS row, and TLS inside SLES 12.
  direct_mode=0
  case "$image" in
    *sles12*) direct_mode=1 ;;
  esac

  if [ "$direct_mode" = 1 ]; then
    if [ ! -f "$GNU_ARCHIVE" ]; then
      printf 'SKIP %-38s missing %s\n' "$image" "$(basename "$GNU_ARCHIVE")"
      continue
    fi
    unpack="$(mktemp -d "$WORK/unpack.XXXXXX")"
    tar -xJf "$GNU_ARCHIVE" -C "$unpack"
    cp "$(find "$unpack" -type f -name cloudthinker | head -n 1)" "$install/cloudthinker"
    chmod 755 "$install/cloudthinker"
    if docker run --rm --platform "$PLATFORM" --network host --security-opt "seccomp=$WORK/no-getrandom.json" \
        -v "$install:/opt/cloudthinker:ro" -v "$WORK/ca.pem:/ca.pem:ro" \
        -e HOME=/tmp -e SSL_CERT_FILE=/ca.pem -e CLOUDTHINKER_TOKEN=smoke \
        -e CLOUDTHINKER_NO_UPDATE_CHECK=1 -e CLOUDTHINKER_URL="https://127.0.0.1:$TLS_PORT" \
        "$image" sh -c '
          set -eu
          echo "cli: $(/opt/cloudthinker/cloudthinker --version)"
          /opt/cloudthinker/cloudthinker doctor --json | grep -Eq "\"id\"[[:space:]]*:[[:space:]]*\"os\""
          /opt/cloudthinker/cloudthinker whoami
        ' >"$log" 2>&1; then
      printf 'PASS %-38s %s direct-bin tls-enosys\n' "$image" "$(grep -E '^cli:' "$log" | tr '\n' ' ')"
    else
      failed=1
      printf 'FAIL %-38s\n' "$image"
      tail -n 12 "$log" | sed 's/^/     /'
    fi
    continue
  fi

  if docker run --rm --platform "$PLATFORM" --network host -e PORT="$PORT" -e ARCH="$ARCH" \
      -e CLI_VERSION="$VERSION" -e AGENT_VERSION="$AGENT_VERSION" -e SIGNED_RELEASE_TAG="${SIGNED_RELEASE_TAG:-}" \
      -v "$DIST:/dist/v$VERSION:ro" "${agent_mount[@]}" \
      -v "$install:/opt/cloudthinker" "$image" sh -c "$INNER" >"$log" 2>&1 \
    && docker run --rm --platform "$PLATFORM" --network host --security-opt "seccomp=$WORK/no-getrandom.json" \
      -v "$install:/opt/cloudthinker:ro" -v "$WORK/ca.pem:/ca.pem:ro" \
      -e HOME=/tmp -e SSL_CERT_FILE=/ca.pem -e CLOUDTHINKER_TOKEN=smoke \
      -e CLOUDTHINKER_NO_UPDATE_CHECK=1 -e CLOUDTHINKER_URL="https://127.0.0.1:$TLS_PORT" \
      "$image" sh -c '
        set -eu
        /opt/cloudthinker/cloudthinker doctor --json | grep -Eq "\"id\"[[:space:]]*:[[:space:]]*\"os\""
        /opt/cloudthinker/cloudthinker whoami
      ' >>"$log" 2>&1; then
    printf 'PASS %-38s %s tls-enosys\n' "$image" "$(grep -E '^(cli|agent):' "$log" | tr '\n' ' ')"
    signed_verified=1
    if [ -z "$drill_image" ]; then
      drill_image="$image"
      drill_install="$install"
    fi
  else
    failed=1
    printf 'FAIL %-38s\n' "$image"
    tail -n 12 "$log" | sed 's/^/     /'
  fi
done

if [ -n "$drill_image" ]; then
  drill_log="$WORK/drills.log"
  if docker run --rm --platform "$PLATFORM" --network host --security-opt "seccomp=$WORK/no-getrandom.json" \
      -v "$drill_install:/opt/cloudthinker:ro" -v "$WORK/ca.pem:/ca.pem:ro" \
      -e HOME=/tmp -e SSL_CERT_FILE=/ca.pem -e CLOUDTHINKER_TOKEN=smoke \
      -e CLOUDTHINKER_NO_UPDATE_CHECK=1 \
      -e TLS_PORT="$TLS_PORT" -e PROXY_PORT="$PROXY_PORT" \
      -e SKEW_PORT="$SKEW_PORT" -e EXPIRED_TLS_PORT="$EXPIRED_TLS_PORT" \
      "$drill_image" sh -c '
        set -eu
        # 1. 407 proxy auth rejected with one-line fix
        out=$(HTTPS_PROXY="http://127.0.0.1:$PROXY_PORT" /opt/cloudthinker/cloudthinker --url "https://127.0.0.1:$TLS_PORT" whoami 2>&1 || true)
        echo "drill-407: $out"
        echo "$out" | grep -q "needs a username and password"

        # 2. Authenticated HTTPS CONNECT proxy tunnel succeeds
        HTTPS_PROXY="http://smoke:pass@127.0.0.1:$PROXY_PORT" /opt/cloudthinker/cloudthinker --url "https://127.0.0.1:$TLS_PORT" whoami >/dev/null
        echo "drill-proxy-ok: pass"

        # 3. Broken IPv6 first falls back to IPv4 without hanging
        printf "::1 ipv6first.test\n127.0.0.1 ipv6first.test\n" >> /etc/hosts
        /opt/cloudthinker/cloudthinker --url "https://ipv6first.test:$TLS_PORT" whoami >/dev/null
        echo "drill-ipv6-fallback: pass"

        # 4. Clock skew: doctor clock check + 401 NTP hint + expired cert CertTime
        doc=$(/opt/cloudthinker/cloudthinker --url "http://127.0.0.1:$SKEW_PORT" doctor --json || true)
        echo "$doc" | grep -q "clock is off by"
        skew401=$(/opt/cloudthinker/cloudthinker --url "http://127.0.0.1:$SKEW_PORT" whoami 2>&1 || true)
        echo "drill-skew-401: $skew401"
        echo "$skew401" | grep -q "fix NTP"
        exp=$(/opt/cloudthinker/cloudthinker --url "https://127.0.0.1:$EXPIRED_TLS_PORT" whoami 2>&1 || true)
        echo "drill-skew-cert: $exp"
        echo "$exp" | grep -q "check the clock (NTP)"
      ' >"$drill_log" 2>&1; then
    printf 'PASS %-38s 407-proxy proxy-tunnel ipv6-fallback clock-skew\n' "drills ($drill_image)"
  else
    failed=1
    printf 'FAIL %-38s\n' "drills ($drill_image)"
    cat "$drill_log" | sed 's/^/     /'
  fi
fi

[ "$tested" -gt 0 ] || { echo "no image was tested" >&2; exit 1; }
if [ -n "${SIGNED_RELEASE_TAG:-}" ] && [ "$signed_verified" -ne 1 ]; then
  echo "No installed CLI verified the release signatures." >&2
  exit 1
fi
exit "$failed"
