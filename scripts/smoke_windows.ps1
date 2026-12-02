param(
    [Parameter(Mandatory = $true)]
    [string]$DistribDir
)

$ErrorActionPreference = "Stop"

$dist = (Resolve-Path $DistribDir).Path
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$installer = Join-Path $dist "cloudthinker-cli-installer.ps1"
if (-not (Test-Path $installer)) {
    throw "missing $installer"
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("ct-smoke-" + [System.Guid]::NewGuid().ToString("N"))
$installDir = Join-Path $work "bin"
$fakeHome = Join-Path $work "home"
New-Item -ItemType Directory -Force -Path $installDir, $fakeHome | Out-Null

# Generate a self-signed CA + leaf cert with SAN IP:127.0.0.1 via openssl (present on GitHub windows-2022 via Git).
$openssl = (Get-Command openssl -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Source)
if (-not $openssl) {
    $gitOpenssl = "C:\Program Files\Git\usr\bin\openssl.exe"
    if (Test-Path $gitOpenssl) { $openssl = $gitOpenssl }
}
if (-not $openssl) {
    throw "openssl is required for Windows TLS smoke"
}

$caKey = Join-Path $work "ca.key"
$caPem = Join-Path $work "ca.pem"
$keyPem = Join-Path $work "key.pem"
$leafCsr = Join-Path $work "leaf.csr"
$leafExt = Join-Path $work "leaf.ext"
$certPem = Join-Path $work "cert.pem"

# Windows PowerShell treats redirected native stderr as errors. Check process
# exit codes so successful OpenSSL status output and the expected 407 can run.
function Invoke-OpenSsl {
    $ErrorActionPreference = "Continue"
    & $openssl @args 2>$null
    if ($LASTEXITCODE -ne 0) { throw "OpenSSL exited with $LASTEXITCODE" }
}

Invoke-OpenSsl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=smoke-ca" -keyout $caKey -out $caPem
Invoke-OpenSsl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" -keyout $keyPem -out $leafCsr
Set-Content -Path $leafExt -Value "subjectAltName=IP:127.0.0.1`nbasicConstraints=CA:FALSE`nextendedKeyUsage=serverAuth" -Encoding Ascii
Invoke-OpenSsl x509 -req -in $leafCsr -CA $caPem -CAkey $caKey -CAcreateserial -days 1 -extfile $leafExt -out $certPem

$portsFile = Join-Path $work "ports.txt"
$serverScript = Join-Path $scriptDir "smoke_linux_server.py"
$serverProc = Start-Process -FilePath "python" -ArgumentList @("-I", $serverScript, "--drills", $dist, $certPem, $keyPem) -RedirectStandardOutput $portsFile -NoNewWindow -PassThru

try {
    $ports = @()
    for ($i = 0; $i -lt 50; $i++) {
        if (Test-Path $portsFile) {
            $ports = @(Get-Content $portsFile | Where-Object { $_ -match '^\d+$' })
            if ($ports.Count -ge 4) { break }
        }
        Start-Sleep -Milliseconds 100
    }
    if ($ports.Count -lt 4) {
        throw "smoke server did not publish ports"
    }
    $httpPort = $ports[0]
    $tlsPort = $ports[1]
    $proxyPort = $ports[2]
    $skewPort = $ports[3]

    # Run the patched PowerShell installer under Windows PowerShell 5.1 with no admin rights.
    $env:CI = "1"
    $env:CLOUDTHINKER_CLI_NO_MODIFY_PATH = "1"
    $env:CLOUDTHINKER_CLI_INSTALL_DIR = $installDir
    $env:CLOUDTHINKER_URL = "http://127.0.0.1:$httpPort"
    $env:CLOUDTHINKER_CLI_DOWNLOAD_URL = "http://127.0.0.1:$httpPort/missing"
    & {
        $ErrorActionPreference = "Continue"
        $missing = (& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $installer 2>&1) | Out-String
        if ($LASTEXITCODE -eq 0 -or $missing -notmatch 'Could not download.+\(HTTP 404\)') {
            throw "expected missing release asset message, got (exit $LASTEXITCODE): $missing"
        }
    }
    $env:CLOUDTHINKER_CLI_DOWNLOAD_URL = "http://127.0.0.1:$httpPort"
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $installer
    if ($LASTEXITCODE -ne 0) {
        throw "installer exited with $LASTEXITCODE"
    }

    $bin = Join-Path $installDir "cloudthinker.exe"
    if (-not (Test-Path $bin)) {
        throw "cloudthinker.exe was not installed to $installDir"
    }
    if ($env:SIGNED_RELEASE_TAG) {
        $version = $env:SIGNED_RELEASE_TAG.Substring(1)
        foreach ($file in @("cloudthinker-cli-installer.sh", "cloudthinker-cli-installer.ps1", "cloudthinker-agent-sha256.sum")) {
            & $bin update verify --version $version (Join-Path $dist $file)
            if ($LASTEXITCODE -ne 0) { throw "Release signature verification failed for $file." }
        }
    }
    Write-Host ("cli: " + (& $bin --version))

    $env:SSL_CERT_FILE = $caPem
    $env:CLOUDTHINKER_TOKEN = "smoke"
    $env:CLOUDTHINKER_NO_UPDATE_CHECK = "1"
    $env:CLOUDTHINKER_CONFIG_DIR = (Join-Path $fakeHome "config")

    & $bin --url "https://127.0.0.1:$tlsPort" whoami | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "HTTPS whoami failed" }

    $doc = (& $bin --url "https://127.0.0.1:$tlsPort" doctor --json) | Out-String
    if ($doc -notmatch '"id"\s*:\s*"os"' -or $doc -notmatch 'Windows') {
        throw "doctor --json missing Windows OS row: $doc"
    }
    if ($doc -notmatch 'Windows MSVC') {
        throw "doctor --json missing Windows MSVC runtime row: $doc"
    }

    # 407 proxy auth failure line + authenticated CONNECT tunnel pass
    $env:HTTPS_PROXY = "http://127.0.0.1:$proxyPort"
    & {
        $ErrorActionPreference = "Continue"
        $out407 = (& $bin --url "https://127.0.0.1:$tlsPort" whoami 2>&1) | Out-String
        if ($LASTEXITCODE -eq 0 -or $out407 -notmatch 'needs a username and password') {
            throw "expected 407 proxy auth message, got (exit $LASTEXITCODE): $out407"
        }
    }
    $env:HTTPS_PROXY = "http://smoke:pass@127.0.0.1:$proxyPort"
    & $bin --url "https://127.0.0.1:$tlsPort" whoami | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "authenticated CONNECT proxy tunnel failed" }
    Remove-Item Env:HTTPS_PROXY

    # Clock skew detection
    $skewDoc = (& $bin --url "http://127.0.0.1:$skewPort" doctor --json) | Out-String
    if ($skewDoc -notmatch 'clock is off by') {
        throw "expected clock skew detection in doctor --json: $skewDoc"
    }

    Write-Host "PASS Windows (PowerShell $($PSVersionTable.PSVersion))"
} finally {
    if ($serverProc -and -not $serverProc.HasExited) {
        Stop-Process -Id $serverProc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
