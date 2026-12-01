import sys
from pathlib import Path

INSTALLED = """    say "everything's installed!"
"""

RECORD_BIN = """    CLOUDTHINKER_INSTALLED_BIN="$_install_dir/cloudthinker"
"""

RUN = """download_binary_and_run_installer "$@" || exit 1
"""

RUN_REPORTED = """download_binary_and_run_installer "$@" || cloudthinker_install_failed
"""

PREFLIGHT = r"""
cloudthinker_install_failed() {
    say "Install failed. Run it again with CLOUDTHINKER_CLI_PRINT_VERBOSE=1 and send the output to support@cloudthinker.io." 1>&2
    exit 1
}

cloudthinker_install_report() (
    case "${CLOUDTHINKER_CLI_NO_REPORTS:-0}" in 0) ;; *) return 0 ;; esac
    _ref=$(od -An -N8 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
    [ "${#_ref}" = 16 ] || return 0
    _at=$(date -u '+%Y-%m-%dT%H:%M:%SZ') || return 0
    _version=$(printf '%s' "${APP_VERSION:-unknown}" | LC_ALL=C tr -cd 'a-zA-Z0-9._+-' | cut -c1-64)
    _target=$(printf '%s' "$2" | LC_ALL=C tr -cd 'a-zA-Z0-9._+-' | cut -c1-64)
    _os=$(uname -s 2>/dev/null | LC_ALL=C tr -cd 'a-zA-Z0-9._+-' | cut -c1-120)
    _kernel=$(uname -r 2>/dev/null | LC_ALL=C tr -cd 'a-zA-Z0-9._+-' | cut -c1-120)
    _arch=$(uname -m 2>/dev/null | LC_ALL=C tr -cd 'a-zA-Z0-9._+-' | cut -c1-32)
    _libc=""
    if [ "$_os" = Linux ]; then
        _libc=$(getconf GNU_LIBC_VERSION 2>/dev/null | LC_ALL=C tr -cd 'a-zA-Z0-9. ' | cut -c1-64)
        case "$_target" in *-musl*) _libc=musl ;; esac
    fi
    # Only send recognized loader diagnostics. Raw output may contain paths or secrets.
    _error=$(printf '%s\n' "$3" | LC_ALL=C sed -n 's/^.*\(GLIBC_[0-9][0-9.]*\).*not found.*$/\1 not found/p')
    if [ -z "$_error" ]; then
        case "$3" in
            *getentropy*) _error="getentropy failed" ;;
            *"Permission denied"*) _error="Permission denied" ;;
            *"Exec format error"*) _error="Exec format error" ;;
            *"not found"*) _error="A required file was not found" ;;
            *) _error="The installed CLI could not start" ;;
        esac
    fi
    _url="${CLOUDTHINKER_URL:-https://app.cloudthinker.io}"
    case "$_url" in https://*) ;; *) return 0 ;; esac
    _server=custom
    case "${_url%/}" in https://cloudthinker.io|https://*.cloudthinker.io) _server=cloud ;; esac
    _payload=$(printf '{"ref":"cr_%s","kind":"install","at":"%s","cli":{"version":"%s","target":"%s","install":"installer"},"machine":{"os":"%s","kernel":"%s","libc":"%s","arch":"%s"},"setup":{"tty":false,"docker":false,"wsl":false,"proxy_set":false,"custom_ca":false},"run":{"exit_code":%s,"ms_to_crash":0,"first_run_after_update":false},"error":["%s"],"server":"%s","set":{}}' \
        "$_ref" "$_at" "${_version:-unknown}" "${_target:-unknown}" "$_os" "$_kernel" "$_libc" "${_arch:-unknown}" "$1" "$_error" "$_server")
    _endpoint="${_url%/}/api/v1/client-events/cli-report"
    if command -v curl >/dev/null 2>&1; then
        curl -fsS --connect-timeout 2 --max-time 4 -H 'Content-Type: application/json' \
            --data-binary "$_payload" "$_endpoint" >/dev/null 2>&1 || :
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 3 -t 1 --max-redirect=0 --header='Content-Type: application/json' \
            --post-data="$_payload" -O /dev/null "$_endpoint" >/dev/null 2>&1 || :
    fi
)

cloudthinker_verify_install() {
    _ct_status=0
    _ct_output=$(cloudthinker_version "$1" 2>&1) || _ct_status=$?
    [ "$_ct_status" = 0 ] && return 0
    _ct_first=$(printf '%s\n' "$_ct_output" | LC_ALL=C tr -d '\000-\011\013-\037\177' | head -n 1 | cut -c1-300)
    case "$_ct_first" in
        *GLIBC_*"not found"*) _ct_fix="Use the musl build or install on a newer system." ;;
        *getentropy*) _ct_fix="Use the latest installer on a supported Linux system." ;;
        *) if [ "$_ct_status" = 126 ]; then
               _ct_fix="This folder does not allow running programs. Set CLOUDTHINKER_CLI_INSTALL_DIR to a folder that does and install again."
           else
               _ct_fix="Check your system with the install requirements, then try again."
           fi ;;
    esac
    printf 'error: CloudThinker could not start (exit %s). %s %s\n' "$_ct_status" "${_ct_first:-No error details.}" "$_ct_fix" >&2
    cloudthinker_install_report "$_ct_status" "$2" "$_ct_first"
    exit 1
}

cloudthinker_version() (
    _ct_dir=$(mktemp -d "${TMPDIR:-/tmp}/cloudthinker-version.XXXXXX") || return 1
    trap 'rm -rf "$_ct_dir"' EXIT
    "$1" --version >"$_ct_dir/output" 2>&1 &
    _ct_pid=$!
    (sleep 15; kill -KILL "$_ct_pid") >/dev/null 2>&1 &
    _ct_timer=$!
    _ct_status=0
    wait "$_ct_pid" 2>/dev/null || _ct_status=$?
    kill "$_ct_timer" >/dev/null 2>&1 || :
    head -n 1 "$_ct_dir/output"
    return "$_ct_status"
)

cloudthinker_fail() {
    say "error: $1" 1>&2
    exit 1
}

cloudthinker_host() {
    _h="${1#*://}"
    printf '%s\n' "${_h%%/*}"
}

cloudthinker_reach() (
    _url="$1"
    _host=$(cloudthinker_host "$_url")
    _name="${_host%%:*}"
    _port=443
    case "$_host" in *:*) _port="${_host##*:}" ;; esac
    case "$_url" in http://*) [ "$_host" != "$_name" ] || _port=80 ;; esac
    _fix="Allow outbound HTTPS to $_name:$_port, or set HTTPS_PROXY to your proxy."
    if ! command -v curl >/dev/null 2>&1; then
        command -v wget >/dev/null 2>&1 || return 0
        wget -q -T 15 -t 1 --spider "$_url" 2>/dev/null
        case $? in
            0|8) return 0 ;;
        esac
        echo "Could not confirm that $_name is reachable over HTTPS. If the download fails: $_fix"
        return 2
    fi
    _log=$(curl -sS -I -o /dev/null --connect-timeout 10 --max-time 30 "$_url" 2>&1)
    case $? in
        0) return 0 ;;
        5) echo "Cannot find the proxy host in HTTPS_PROXY. Check the proxy address." ;;
        6) echo "Cannot find $_name (DNS lookup failed). Check this server's DNS settings, or set HTTPS_PROXY to your proxy." ;;
        7) echo "Cannot connect to $_name:$_port (refused or blocked). $_fix" ;;
        28) echo "Timed out connecting to $_name:$_port. $_fix" ;;
        35) echo "The secure connection to $_name failed; your network may block HTTPS. $_fix" ;;
        51|60|77|83) echo "The certificate for $_name is not trusted here; your network may replace certificates. Add your company CA with CURL_CA_BUNDLE=/path/ca.pem (and SSL_CERT_FILE for cloudthinker), and check the clock ($(date -u '+%Y-%m-%d %H:%M UTC'))." ;;
        56) case "$_log" in
                *407*) echo "The proxy needs a username and password. Put them in HTTPS_PROXY as http://user:password@host:port." ;;
                *) echo "The connection to $_name was cut. Check your proxy or firewall. $_fix" ;;
            esac ;;
        *) echo "Cannot reach $_name over HTTPS ($_log). $_fix" ;;
    esac
    return 1
)

cloudthinker_clock() {
    command -v curl >/dev/null 2>&1 || return 0
    _date=$(curl -sSI --connect-timeout 10 --max-time 30 "$1" 2>/dev/null | tr -d '\r' | sed -n 's/^[Dd]ate: //p' | head -n 1)
    [ -n "$_date" ] || return 0
    _remote=$(date -u -d "$_date" +%s 2>/dev/null || date -ju -f "%a, %d %b %Y %H:%M:%S GMT" "$_date" +%s 2>/dev/null) || return 0
    _skew=$(( $(date -u +%s) - _remote ))
    [ "$_skew" -lt 0 ] && _skew=$(( 0 - _skew ))
    [ "$_skew" -ge 300 ] || return 0
    say "warning: this server's clock is off by about $(( _skew / 60 )) min; fix NTP, or secure connections and login will fail."
}

cloudthinker_preflight() {
    [ -z "${CLOUDTHINKER_CLI_SKIP_PREFLIGHT:-}" ] || return 0
    _os=$(uname -s 2>/dev/null || echo unknown)
    _arch=$(uname -m 2>/dev/null || echo unknown)
    _kernel=$(uname -r 2>/dev/null || echo unknown)
    if [ "$_os" = Darwin ]; then
        _macos=$(sw_vers -productVersion 2>/dev/null || echo "")
        if [ -n "$_macos" ]; then
            say "checking this system: macOS $_macos $_arch, kernel $_kernel"
            _mac_major="${_macos%%.*}"
            _mac_rest="${_macos#*.}"
            _mac_minor="${_mac_rest%%.*}"
            case "$_mac_major$_mac_minor" in *[!0-9]*|'') ;; *)
                if [ "$_arch" = arm64 ] || [ "$_arch" = aarch64 ]; then
                    if [ "$_mac_major" -lt 11 ]; then
                        cloudthinker_fail "macOS $_macos is older than macOS 11 (Big Sur), which CloudThinker needs on Apple Silicon. Upgrade macOS and run this again."
                    fi
                elif [ "$_mac_major" -lt 10 ] || { [ "$_mac_major" -eq 10 ] && [ "$_mac_minor" -lt 12 ]; }; then
                    cloudthinker_fail "macOS $_macos is older than macOS 10.12, which CloudThinker needs on Intel Macs. Upgrade macOS and run this again."
                fi ;;
            esac
        else
            say "checking this system: $_os $_arch, kernel $_kernel"
        fi
    elif [ "$_os" = Linux ]; then
        _wsl=""
        case "$_kernel" in
            *WSL2*|*wsl2*|*microsoft-standard*) _wsl=" (WSL 2)" ;;
            *Microsoft*|*microsoft*) _wsl=" (WSL 1)" ;;
            *)
                if [ -n "${WSL_INTEROP:-}" ]; then _wsl=" (WSL 2)"
                elif [ -n "${WSL_DISTRO_NAME:-}" ]; then _wsl=" (WSL)"
                fi ;;
        esac
        say "checking this system: $_os $_arch$_wsl, kernel $_kernel"
        _major="${_kernel%%.*}"
        _minor="${_kernel#*.}"
        _minor="${_minor%%[!0-9]*}"
        case "$_major$_minor" in *[!0-9]*|'') ;; *)
            if [ "$_major" -lt 3 ] || { [ "$_major" -eq 3 ] && [ "$_minor" -lt 2 ]; }; then
                cloudthinker_fail "This Linux kernel ($_kernel) is older than 3.2, which CloudThinker needs. Install it on a newer server."
            fi ;;
        esac
        _libc=$(ldd --version 2>&1 | head -n 1)
        case "$_libc" in
            *musl*) say "libc: musl" ;;
            *GLIBC*|*glibc*|*"GNU libc"*) say "libc: glibc ${_libc##* }" ;;
        esac
        command -v xz >/dev/null 2>&1 || cloudthinker_fail "This server has no xz, which unpacks CloudThinker. Install it (yum install xz, apt-get install xz-utils, or zypper install xz) and run this again."
    else
        say "checking this system: $_os $_arch, kernel $_kernel"
    fi
    _proxy="${HTTPS_PROXY:-${https_proxy:-${ALL_PROXY:-${all_proxy:-}}}}"
    [ -z "$_proxy" ] || say "proxy: $(printf '%s' "$_proxy" | sed 's#//[^@/]*@#//***@#')"
    for _base in ${ARTIFACT_DOWNLOAD_URLS:-}; do
        _problem=$(cloudthinker_reach "$_base/")
        case $? in
            0) ;;
            2) say "warning: $_problem" ;;
            *) cloudthinker_fail "$_problem" ;;
        esac
        cloudthinker_clock "$_base/"
        break
    done
    _app="${CLOUDTHINKER_URL:-https://app.cloudthinker.io}"
    _problem=$(cloudthinker_reach "$_app/") || say "warning: $_problem You need it to log in."
    return 0
}

cloudthinker_preflight
"""

LEGACY_INSTALL_DIR_CHECK = r"""    if [ -n "${CLOUDTHINKER_INSTALLED_BIN:-}" ]; then
        "$CLOUDTHINKER_INSTALLED_BIN" --version >/dev/null 2>&1
        if [ "$?" = 126 ]; then
            cloudthinker_fail "$_install_dir does not allow running programs (mounted noexec). Install again with CLOUDTHINKER_CLI_INSTALL_DIR set to a folder that does."
        fi
        case ":$PATH:" in
            *":$_install_dir:"*) ;;
            *) if [ "${NO_MODIFY_PATH:-0}" = "1" ]; then
                   say "To run cloudthinker, add it to your PATH: export PATH=\"$_install_dir:\$PATH\""
               fi ;;
        esac
    fi
"""

INSTALL_DIR_CHECK = r"""    cloudthinker_verify_install "$CLOUDTHINKER_INSTALLED_BIN" "${_arch:-unknown}"
    case ":$PATH:" in
        *":$_install_dir:"*) ;;
        *) if [ "${NO_MODIFY_PATH:-0}" = "1" ]; then
               say "To run cloudthinker, add it to your PATH: export PATH=\"$_install_dir:\$PATH\""
           fi ;;
    esac
"""

FIRST_RUN = r"""
cloudthinker_offer_alias() (
    [ -n "${HOME:-}" ] && [ -n "${SHELL:-}" ] || return 0
    _config="${XDG_CONFIG_HOME:-$HOME/.config}"
    _state="$_config/cloudthinker/install-ct-alias"
    [ ! -e "$_state" ] || return 0
    _login=
    _jobs=
    case "${SHELL##*/}" in
        bash)
            _profile="$HOME/.bashrc"
            _login="$HOME/.bash_profile"
            for _candidate in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
                if [ -f "$_candidate" ]; then _login="$_candidate"; break; fi
            done
            _check='command -v ct >/dev/null 2>&1 && exit 42; if [ -f "$_CLOUDTHINKER_LOGIN_PROFILE" ]; then . "$_CLOUDTHINKER_LOGIN_PROFILE"; fi; command -v ct >/dev/null 2>&1 && exit 42; exit 0'
            ;;
        zsh) _jobs=+m; _profile="${ZDOTDIR:-$HOME}/.zshrc"; _check='command -v ct >/dev/null 2>&1 && exit 42; printf "%s\n" "${ZDOTDIR:-$HOME}/.zshrc" >&3; exit 0' ;;
        fish) _profile="$_config/fish/config.fish"; _check='if type -q ct; exit 42; end; exit 0' ;;
        *) say 'To use ct, add a shortcut for cloudthinker in your shell settings.'; return 0 ;;
    esac
    umask 077
    _profile_file=$(mktemp "${TMPDIR:-/tmp}/cloudthinker-alias.XXXXXX") || {
        say 'Could not check your shell for ct. Continue with cloudthinker.'
        return 0
    }
    trap 'rm -f "$_profile_file"' 0
    _CLOUDTHINKER_LOGIN_PROFILE="$_login" "$SHELL" $_jobs -ic "$_check" </dev/null >/dev/null 2>&1 3>"$_profile_file" &
    _probe=$!
    (sleep 5; kill -KILL "$_probe" 2>/dev/null) &
    _watchdog=$!
    _result=0
    wait "$_probe" 2>/dev/null || _result=$?
    kill "$_watchdog" 2>/dev/null || :
    wait "$_watchdog" 2>/dev/null || :
    case "$_result" in
        0) ;;
        42) say 'ct already exists in your shell. Keeping your current command.'; return 0 ;;
        *) say 'Could not check your shell for ct. Continue with cloudthinker.'; return 0 ;;
    esac
    if [ "${SHELL##*/}" = zsh ]; then
        IFS= read -r _profile <"$_profile_file" || {
            say 'Could not find your shell settings. Continue with cloudthinker.'
            return 0
        }
    fi
    if ! mkdir -p "${_state%/*}"; then
        say 'Could not save your shortcut preference. Continue with cloudthinker.'
        return 0
    fi
    printf '\nUse `ct` as a shortcut for `cloudthinker`? [y/N] ' >/dev/tty
    _answer=
    IFS= read -r _answer </dev/tty || return 0
    case "$_answer" in
        y|Y|yes|Yes|YES)
            for _target in "$_profile" "$_login"; do
                [ -n "$_target" ] || continue
                if { [ -e "$_target" ] && { [ ! -f "$_target" ] || [ ! -w "$_target" ]; }; } || ! mkdir -p "${_target%/*}"; then
                    say "Could not update $_target. Continue with cloudthinker."
                    return 0
                fi
            done
            for _target in "$_profile" "$_login"; do
                [ -n "$_target" ] || continue
                if ! printf '\nalias ct="cloudthinker"\n' >>"$_target"; then
                    say "Could not update $_target. Continue with cloudthinker."
                    return 0
                fi
                say "Added ct to $_target."
            done
            say 'Open a new terminal to use it. Both ct and cloudthinker are available.'
            _choice=accepted
            ;;
        *) say 'Keeping cloudthinker as your command.'; _choice=declined ;;
    esac
    if ! printf '%s\n' "$_choice" >"$_state"; then
        say 'Could not save your shortcut preference. A reinstall may ask again.'
    fi
    return 0
)

cloudthinker_first_run() {
    _bin="${CLOUDTHINKER_INSTALLED_BIN:-}"
    [ -n "$_bin" ] && [ -x "$_bin" ] || return 0
    [ -z "${CARGO_DIST_FORCE_INSTALL_DIR:-}" ] || return 0
    [ -z "${CI:-}" ] || return 0
    [ "$PRINT_QUIET" = "0" ] || return 0
    [ -t 1 ] || return 0
    (exec </dev/tty) 2>/dev/null || return 0
    cloudthinker_offer_alias
    [ "${CLOUDTHINKER_CLI_NO_LOGIN:-0}" = "0" ] || return 0
    "$_bin" whoami </dev/null >/dev/null 2>&1 && return 0
    if "$_bin" login </dev/tty; then
        say ""
        say "Run cloudthinker to start the agent."
    fi
    return 0
}

cloudthinker_first_run
"""


PS_EXEC_POLICY_BLOCK = """  # show notification to change execution policy:
  $allowedExecutionPolicy = @('Unrestricted', 'RemoteSigned', 'Bypass')
  If ((Get-ExecutionPolicy).ToString() -notin $allowedExecutionPolicy) {
    throw @"
Error: PowerShell requires an execution policy in [$($allowedExecutionPolicy -join ", ")] to run $app_name. For example, to set the execution policy to 'RemoteSigned' please run:

    Set-ExecutionPolicy RemoteSigned -scope CurrentUser

"@
  }"""

PS_EXEC_POLICY_REPLACEMENT = """  # cloudthinker.exe is a native binary; allow in-memory `irm | iex` installs even under Restricted policy."""

PS_TLS_BLOCK = """  # GitHub requires TLS 1.2
  If ([System.Enum]::GetNames([System.Net.SecurityProtocolType]) -notcontains 'Tls12') {
    throw @"
Error: Installing $app_name requires at least .NET Framework 4.5
Please download and install it first:

    https://www.microsoft.com/net/download

"@
  }"""

PS_TLS_REPLACEMENT = """  # GitHub requires TLS 1.2
  If ([System.Enum]::GetNames([System.Net.SecurityProtocolType]) -notcontains 'Tls12') {
    throw "Error: Installing $app_name requires at least .NET Framework 4.5 (TLS 1.2). Upgrade .NET Framework and try again."
  }
  [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls12
  if ([System.Enum]::GetNames([System.Net.SecurityProtocolType]) -contains 'Tls13') {
    [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls13
  }
  try {
    if ($null -ne [System.Net.WebRequest]::DefaultWebProxy) {
      [System.Net.WebRequest]::DefaultWebProxy.Credentials = [System.Net.CredentialCache]::DefaultNetworkCredentials
    }
  } catch { }
  CloudThinker-Preflight"""

PS_PROXY_BLOCK = """function WebProxyFromUrl {
    param([string]$ProxyUrl)

    if ([string]::IsNullOrWhiteSpace($ProxyUrl)) {
        return $null
    }

    try {
        # Parse the proxy URL
        $uri = [System.Uri]$ProxyUrl

        # Create WebProxy instance
        $webProxy = New-Object System.Net.WebProxy($uri)

        # Set credentials if provided in URL
        if (-not [string]::IsNullOrEmpty($uri.UserInfo)) {
            $userInfo = $uri.UserInfo.Split(':')
            $username = [System.Uri]::UnescapeDataString($userInfo[0])
            $password = if ($null -eq $userInfo[1]) { "" } else { [System.Uri]::UnescapeDataString($userInfo[1]) }
            $webProxy.Credentials = New-Object System.Net.NetworkCredential($username, $password)
        }

        return $webProxy
    }
    catch {
        Write-Verbose("Failed to parse proxy URL '$ProxyUrl': $($_.Exception.Message)")
        return $null
    }
}

function WebProxyFromEnvironment {
    $httpsProxy = [System.Environment]::GetEnvironmentVariable("HTTPS_PROXY")
    $allProxy = [System.Environment]::GetEnvironmentVariable("ALL_PROXY")
    $proxyUrl = if (-not [string]::IsNullOrWhiteSpace($httpsProxy)) { $httpsProxy } else { $allProxy }
    $webProxy = WebProxyFromUrl -ProxyUrl $proxyUrl
    return $webProxy
}"""

PS_PROXY_REPLACEMENT = r"""function CloudThinker-IsNoProxy([string]$TargetHost) {
    $noProxy = [System.Environment]::GetEnvironmentVariable("NO_PROXY")
    if ([string]::IsNullOrWhiteSpace($noProxy) -or [string]::IsNullOrWhiteSpace($TargetHost)) {
        return $false
    }
    foreach ($raw in $noProxy.Split(',')) {
        $entry = $raw.Trim().TrimStart('.')
        if ([string]::IsNullOrWhiteSpace($entry)) { continue }
        if ($entry -eq '*' -or $TargetHost -ieq $entry -or $TargetHost.EndsWith(".$entry", [System.StringComparison]::OrdinalIgnoreCase)) {
            return $true
        }
    }
    return $false
}

function WebProxyFromUrl {
    param([string]$ProxyUrl)

    if ([string]::IsNullOrWhiteSpace($ProxyUrl)) {
        return $null
    }

    try {
        $normalized = $ProxyUrl.Trim()
        if ($normalized -notmatch '^[a-zA-Z][a-zA-Z0-9+.-]*://') {
            $normalized = "http://$normalized"
        }
        $uri = [System.Uri]$normalized
        $webProxy = New-Object System.Net.WebProxy($uri)
        if (-not [string]::IsNullOrEmpty($uri.UserInfo)) {
            $userInfo = $uri.UserInfo.Split(':', 2)
            $username = [System.Uri]::UnescapeDataString($userInfo[0])
            $password = if ($userInfo.Length -lt 2) { "" } else { [System.Uri]::UnescapeDataString($userInfo[1]) }
            $webProxy.Credentials = New-Object System.Net.NetworkCredential($username, $password)
        }
        return $webProxy
    }
    catch {
        Write-Verbose "Could not read the proxy address. Check HTTPS_PROXY."
        return $null
    }
}

function WebProxyFromEnvironment {
    param([string]$TargetUrl = "")
    if (-not [string]::IsNullOrWhiteSpace($TargetUrl)) {
        try {
            $targetUri = [System.Uri]$TargetUrl
            if (CloudThinker-IsNoProxy $targetUri.Host) {
                return [System.Net.GlobalProxySelection]::GetEmptyWebProxy()
            }
            if ($targetUri.Scheme -eq 'http') {
                $httpProxy = [System.Environment]::GetEnvironmentVariable("HTTP_PROXY")
                if (-not [string]::IsNullOrWhiteSpace($httpProxy)) {
                    return WebProxyFromUrl -ProxyUrl $httpProxy
                }
            }
        } catch { }
    }
    $httpsProxy = [System.Environment]::GetEnvironmentVariable("HTTPS_PROXY")
    $allProxy = [System.Environment]::GetEnvironmentVariable("ALL_PROXY")
    $proxyUrl = if (-not [string]::IsNullOrWhiteSpace($httpsProxy)) { $httpsProxy } else { $allProxy }
    return WebProxyFromUrl -ProxyUrl $proxyUrl
}

function CloudThinker-FormatNetError([string]$Url, $Exception, [string]$DownloadPath) {
    $name = 'the download server'
    $port = 443
    $asset = $null
    try {
        $u = [System.Uri]$Url
        $name = $u.Host
        $port = $u.Port
        $asset = $name + $u.AbsolutePath
    } catch { }
    $fix = "Allow outbound HTTPS to ${name}:${port}, or set `$env:HTTPS_PROXY='http://host:port'."
    $webEx = $Exception
    while ($null -ne $webEx -and -not ($webEx -is [System.Net.WebException])) {
        $webEx = $webEx.InnerException
    }
    if ($null -ne $webEx) {
        if ($null -ne $webEx.Response -and $webEx.Response -is [System.Net.HttpWebResponse]) {
            $code = [int]$webEx.Response.StatusCode
            if ($code -eq 407) {
                return "The proxy needs a username and password. Put them in `$env:HTTPS_PROXY='http://user:password@host:port'."
            }
            if ($DownloadPath) {
                return "Could not download $asset (HTTP $code). Check the release URL and try again."
            }
        }
        switch ($webEx.Status) {
            'NameResolutionFailure' { return "Cannot find $name (DNS lookup failed). Check this machine's DNS settings, or set `$env:HTTPS_PROXY='http://host:port'." }
            'ProxyNameResolutionFailure' { return "Cannot find the proxy host in HTTPS_PROXY. Check `$env:HTTPS_PROXY." }
            'ConnectFailure' { return "Cannot connect to ${name}:${port} (refused or blocked). $fix" }
            'Timeout' { return "Timed out connecting to ${name}:${port}. $fix" }
            'TrustFailure' { return "The certificate for $name is not trusted here; your network may replace certificates. Import your company CA into the Windows Trusted Root store (or set `$env:SSL_CERT_FILE for cloudthinker), and check the clock." }
            'SecureChannelFailure' { return "The secure connection to $name failed; your network may block TLS 1.2 or replace certificates. $fix" }
        }
    }
    $msg = Get-ExceptionMessage $Exception
    if ($msg -match 'Proxy Authentication Required') {
        return "The proxy needs a username and password. Put them in `$env:HTTPS_PROXY='http://user:password@host:port'."
    }
    if ($DownloadPath) {
        if ($Exception.GetBaseException() -is [System.IO.IOException] -or
            $Exception.GetBaseException() -is [System.UnauthorizedAccessException]) {
            return "Could not save the download to $DownloadPath. Check that you can write there, or try another folder."
        }
        return "Could not download $asset to $DownloadPath. Check the release URL and that you can write to the folder, then try again."
    }
    return "Cannot reach $name over HTTPS ($msg). $fix"
}

function CloudThinker-ProbeUrl([string]$Url, [switch]$CheckClock) {
    $req = [System.Net.HttpWebRequest]::Create($Url)
    $req.Method = "HEAD"
    $req.Timeout = 10000
    $req.ReadWriteTimeout = 10000
    $req.AllowAutoRedirect = $true
    $proxy = WebProxyFromEnvironment -TargetUrl $Url
    if ($null -ne $proxy) {
        $req.Proxy = $proxy
    }
    $dateHeader = $null
    try {
        $resp = $req.GetResponse()
        $dateHeader = $resp.Headers["Date"]
        $resp.Close()
    } catch [System.Net.WebException] {
        $resp = $_.Exception.Response
        if ($null -ne $resp -and $resp -is [System.Net.HttpWebResponse]) {
            $code = [int]$resp.StatusCode
            $dateHeader = $resp.Headers["Date"]
            $resp.Close()
            if ($code -eq 407) {
                return (CloudThinker-FormatNetError $Url $_.Exception)
            }
            # Any non-407 HTTP status proves DNS, TCP, proxy, and TLS succeeded.
        } else {
            return (CloudThinker-FormatNetError $Url $_.Exception)
        }
    }
    if ($CheckClock -and -not [string]::IsNullOrWhiteSpace($dateHeader)) {
        try {
            $remoteUtc = [System.DateTimeOffset]::Parse($dateHeader).UtcDateTime
            $skew = [Math]::Abs(([System.DateTime]::UtcNow - $remoteUtc).TotalSeconds)
            if ($skew -ge 300) {
                $mins = [int][Math]::Floor($skew / 60)
                Write-Information "warning: this machine's clock is off by about $mins min; run 'w32tm /resync' or fix time sync, or TLS and login will fail."
            }
        } catch { }
    }
    return $null
}

function CloudThinker-Preflight {
    if ($env:CLOUDTHINKER_CLI_SKIP_PREFLIGHT) { return }
    $registered = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' -ErrorAction SilentlyContinue
    $osVer = [System.Environment]::OSVersion.Version
    if ($registered.CurrentMajorVersionNumber -and $registered.CurrentBuildNumber -match '^\d+$') {
        $osVer = [Version]::new($registered.CurrentMajorVersionNumber, $registered.CurrentMinorVersionNumber, [int]$registered.CurrentBuildNumber)
    }
    Write-Information "checking this system: Windows $($osVer.Major).$($osVer.Minor).$($osVer.Build), PowerShell $($PSVersionTable.PSVersion)"
    if ($osVer.Major -lt 10) {
        throw "error: Windows $($osVer.Major).$($osVer.Minor) is older than Windows 10 / Server 2016, which CloudThinker needs. Install it on Windows 10, Windows 11, or Windows Server 2016 or newer."
    }
    $rawProxy = $env:HTTPS_PROXY
    if ([string]::IsNullOrWhiteSpace($rawProxy)) { $rawProxy = $env:ALL_PROXY }
    if (-not [string]::IsNullOrWhiteSpace($rawProxy)) {
        $redacted = $rawProxy -replace '^(?<scheme>[a-zA-Z][a-zA-Z0-9+.-]*://)?[^@/]*@', '$1***@'
        Write-Information "proxy: $redacted"
    }
    foreach ($base in $ArtifactDownloadUrls) {
        $problem = CloudThinker-ProbeUrl -Url "$base/" -CheckClock
        if ($problem) {
            throw "error: $problem"
        }
        break
    }
    $app = if ($env:CLOUDTHINKER_URL) { $env:CLOUDTHINKER_URL } else { "https://app.cloudthinker.io" }
    $appProblem = CloudThinker-ProbeUrl -Url "$app/"
    if ($appProblem) {
        Write-Information "warning: $appProblem You need it to log in."
    }
}"""

PS_DOWNLOAD_PROXY_LINE = "  $proxy = WebProxyFromEnvironment\n"
PS_DOWNLOAD_PROXY_REPLACEMENT = "  $proxy = WebProxyFromEnvironment -TargetUrl $url\n"

PS_DOWNLOAD_ERR_BLOCK = """function Invoke-DownloadFile($client, $url, $path) {
  try {
    $client.DownloadFile($url, $path)
  } catch {
    $message = Get-ExceptionMessage $_.Exception
    throw "failed to download $url to ${path}: $message"
  }
}"""

PS_DOWNLOAD_ERR_REPLACEMENT = """function Invoke-DownloadFile($client, $url, $path) {
  try {
    $client.DownloadFile($url, $path)
  } catch {
    $friendly = CloudThinker-FormatNetError $url $_.Exception -DownloadPath $path
    throw "error: $friendly"
  }
}"""

PS_INSTALLED_BLOCK = """  Write-Information "everything's installed!"
  if (-not $NoModifyPath) {
    Add-Ci-Path $dest_dir
    if (Add-Path $dest_dir) {
        Write-Information ""
        Write-Information "To add $dest_dir to your PATH, either restart your shell or run:"
        Write-Information ""
        Write-Information "    set Path=$dest_dir;%Path%   (cmd)"
        Write-Information "    `$env:Path = `"$dest_dir;`$env:Path`"   (powershell)"
    }
  }"""

PS_INSTALLED_REPLACEMENT = r"""  $installed_exe = Join-Path $dest_dir "cloudthinker.exe"
  CloudThinker-VerifyInstall $installed_exe
  Write-Information "everything's installed!"
  if (-not $NoModifyPath) {
    Add-Ci-Path $dest_dir
    try {
      if (Add-Path $dest_dir) {
          Write-Information ""
          Write-Information "To add $dest_dir to your PATH, either restart your shell or run:"
          Write-Information ""
          Write-Information "    set Path=$dest_dir;%Path%   (cmd)"
          Write-Information "    `$env:Path = `"$dest_dir;`$env:Path`"   (powershell)"
      }
    } catch {
      Write-Information "warning: could not update your user PATH ($($_.Exception.Message)). Add it manually:"
      Write-Information "    `$env:Path = `"$dest_dir;`$env:Path`"   (powershell)"
    }
  }"""

PS_INSTALL_REPORT = r"""
function CloudThinker-InstallReport($ExitCode, [string]$Detail) {
  if ($env:CLOUDTHINKER_CLI_NO_REPORTS -and $env:CLOUDTHINKER_CLI_NO_REPORTS -ne '0') { return }
  try {
    $origin = $env:CLOUDTHINKER_URL
    if (-not $origin) { $origin = 'https://app.cloudthinker.io' }
    $uri = [Uri]($origin.TrimEnd('/') + '/api/v1/client-events/cli-report')
    if ($uri.Scheme -ne 'https') { return }
    $server = 'custom'
    if ($uri.Host -eq 'cloudthinker.io' -or $uri.Host.EndsWith('.cloudthinker.io')) { $server = 'cloud' }
    $summary = switch -Regex ($Detail) {
      'access is denied' { 'Access is denied'; break }
      'not a valid Win32 application' { 'Not a valid Win32 application'; break }
      'DLL.+not found' { 'A required DLL was not found'; break }
      'did not respond' { 'The installed CLI did not respond'; break }
      default { 'The installed CLI could not start' }
    }
    $architecture = $env:PROCESSOR_ARCHITEW6432
    if (-not $architecture) { $architecture = $env:PROCESSOR_ARCHITECTURE }
    if ($architecture -notmatch '^[a-zA-Z0-9._+-]{1,32}$') { $architecture = 'unknown' }
    $code = $null
    if ($null -ne $ExitCode -and $ExitCode -ge 0 -and $ExitCode -le 255) { $code = $ExitCode }
    $body = @{
      ref = 'cr_' + [Guid]::NewGuid().ToString('N').Substring(0, 16)
      kind = 'install'
      at = [DateTime]::UtcNow.ToString('o')
      cli = @{version = $app_version; target = 'x86_64-pc-windows-msvc'; install = 'installer'}
      machine = @{os = 'Windows'; kernel = [Environment]::OSVersion.Version.ToString(); libc = 'MSVC'; arch = $architecture}
      setup = @{tty = $false; docker = $false; wsl = $false; proxy_set = $false; custom_ca = $false}
      run = @{exit_code = $code; ms_to_crash = 0; first_run_after_update = $false}
      error = @($summary)
      server = $server
      set = @{}
    } | ConvertTo-Json -Compress -Depth 5
    $request = [System.Net.WebRequest]::Create($uri)
    $proxy = WebProxyFromEnvironment -TargetUrl $uri.AbsoluteUri
    if ($null -ne $proxy) { $request.Proxy = $proxy }
    $request.Method = 'POST'
    $request.ContentType = 'application/json'
    $request.AllowAutoRedirect = $false
    $request.Timeout = 4000
    $request.ReadWriteTimeout = 4000
    $bytes = [Text.Encoding]::UTF8.GetBytes($body)
    $request.ContentLength = $bytes.Length
    $stream = $request.GetRequestStream()
    try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Dispose() }
    $response = $request.GetResponse()
    $response.Dispose()
  } catch {
    # Reporting is best-effort and cannot hide the install error.
  }
}

function CloudThinker-VerifyInstall([string]$Executable) {
  $process = New-Object System.Diagnostics.Process
  $process.StartInfo.FileName = $Executable
  $process.StartInfo.Arguments = '--version'
  $process.StartInfo.UseShellExecute = $false
  $process.StartInfo.CreateNoWindow = $true
  $process.StartInfo.RedirectStandardOutput = $true
  $process.StartInfo.RedirectStandardError = $true
  $code = $null
  $detail = ''
  try {
    [void]$process.Start()
    $process.BeginOutputReadLine()
    $stderr = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit(15000)) {
      $process.Kill()
      throw 'The installed CLI did not respond within 15 seconds.'
    }
    $code = $process.ExitCode
    if ($code -eq 0) { return }
    if ($stderr.Wait(500)) { $detail = $stderr.Result }
  } catch {
    $detail = $_.Exception.GetBaseException().Message
  } finally {
    $process.Dispose()
  }
  $first = (($detail -split '\r?\n', 2)[0] -replace '[\x00-\x1f\x7f]', '').Trim()
  if ($first.Length -gt 300) { $first = $first.Substring(0, 300) }
  $exitText = if ($null -ne $code) { " (exit $code)" } else { '' }
  CloudThinker-InstallReport $code $first
  throw "CloudThinker could not start$exitText. $first Check if Windows blocked it, then install again in a folder where you can run programs."
}
"""


def patch(text):
    if "cloudthinker_first_run" in text:
        raise ValueError("installer is already patched")
    for anchor in (INSTALLED, RUN):
        if text.count(anchor) != 1:
            raise ValueError(f"installer anchor not found exactly once: {anchor.strip()}")
    if not text.endswith(RUN):
        raise ValueError("installer no longer ends with its run line")
    text = text.replace(INSTALLED, RECORD_BIN + INSTALL_DIR_CHECK + INSTALLED)
    return text.removesuffix(RUN) + PREFLIGHT + RUN_REPORTED + FIRST_RUN


def unpatch(text):
    """Return the stock dist installer from one this script (any version) patched.

    hotbuild uses it to put today's patch on an older release's installer.
    """
    markers = ("\ncloudthinker_install_failed() {", "\ncloudthinker_offer_alias() (")
    cuts = [text.index(marker) for marker in markers if marker in text]
    if not cuts:
        return text
    head = text[: min(cuts)].rstrip("\n") + "\n"
    head = head.removesuffix(RUN).rstrip("\n") + "\n\n"
    head = head.replace(RECORD_BIN + INSTALL_DIR_CHECK, "")
    head = head.replace(RECORD_BIN + LEGACY_INSTALL_DIR_CHECK, "").replace(RECORD_BIN, "")
    return head + RUN


def patch_powershell(text):
    if "CloudThinker-Preflight" in text:
        raise ValueError("powershell installer is already patched")
    replacements = (
        (PS_EXEC_POLICY_BLOCK, PS_EXEC_POLICY_REPLACEMENT, "execution policy block"),
        (PS_TLS_BLOCK, PS_TLS_REPLACEMENT, "TLS 1.2 check block"),
        (PS_PROXY_BLOCK, PS_PROXY_REPLACEMENT + PS_INSTALL_REPORT, "proxy helper block"),
        (PS_DOWNLOAD_PROXY_LINE, PS_DOWNLOAD_PROXY_REPLACEMENT, "download proxy line"),
        (PS_DOWNLOAD_ERR_BLOCK, PS_DOWNLOAD_ERR_REPLACEMENT, "Invoke-DownloadFile block"),
        (PS_INSTALLED_BLOCK, PS_INSTALLED_REPLACEMENT, "installed PATH block"),
    )
    for target, replacement, label in replacements:
        if text.count(target) != 1:
            raise ValueError(f"powershell installer anchor not found exactly once: {label}")
        text = text.replace(target, replacement, 1)
    return text


def main(argv):
    if len(argv) != 2:
        print(
            "usage: patch_installer.py <cloudthinker-cli-installer.sh|cloudthinker-cli-installer.ps1>",
            file=sys.stderr,
        )
        return 2
    path = Path(argv[1])
    try:
        patcher = patch_powershell if path.suffix == ".ps1" else patch
        path.write_text(patcher(path.read_text()))
    except ValueError as error:
        print(f"patch_installer: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
