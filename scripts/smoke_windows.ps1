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

    $skewDoc = (& $bin --url "http://127.0.0.1:$skewPort" doctor --json) | Out-String
    if ($skewDoc -notmatch 'clock is off by') {
        throw "expected clock skew detection in doctor --json: $skewDoc"
    }

    $agentVersion = ((& $bin --version) -split '\s+')[-1]
    $agentAsset = "cloudthinker-agent-x86_64-pc-windows-msvc.tar.gz"
    $sum = Join-Path $dist "cloudthinker-agent-sha256.sum"
    if (Test-Path "$sum.minisig") {
        $release = Join-Path $work "release"
        $versionDir = Join-Path $release "v$agentVersion"
        New-Item -ItemType Directory -Force -Path $versionDir | Out-Null
        foreach ($file in @($agentAsset, "$agentAsset.sha256", "cloudthinker-agent-sha256.sum", "cloudthinker-agent-sha256.sum.minisig")) {
            Copy-Item (Join-Path $dist $file) -Destination $versionDir
        }
        $env:CLOUDTHINKER_RELEASE_URL = $release
    } else {
        $stage = Join-Path $work "agent"
        New-Item -ItemType Directory -Force -Path $stage | Out-Null
        & tar.exe -xzf (Join-Path $dist $agentAsset) -C $stage
        if ($LASTEXITCODE -ne 0) { throw "could not unpack $agentAsset" }
        $env:CLOUDTHINKER_AGENT_BIN = Join-Path $stage "cloudthinker-agent\cloudthinker-agent.exe"
    }
    $agent = & {
        $ErrorActionPreference = "Continue"
        (& $bin --url "https://127.0.0.1:$tlsPort" agent --version) | Out-String
    }
    if ($LASTEXITCODE -ne 0 -or $agent -notmatch [regex]::Escape($agentVersion)) {
        throw "agent --version failed (exit $LASTEXITCODE): $agent"
    }
    Write-Host ("agent: " + $agent.Trim())

    $turn = Join-Path $work "agent turn"
    New-Item -ItemType Directory -Force -Path $turn | Out-Null
    $note = Join-Path $turn "note.txt"
    $origin = "http://127.0.0.1:$httpPort"
    $workspaceId = "00000000-0000-4000-8000-000000000002"
    $login = @{
        access_token = "smoke"; refresh_token = "smoke"; expires_at = "2099-01-01T00:00:00Z"
        workspace_id = $workspaceId; workspace_name = "Smoke"
    }
    $store = @{ version = 2; origins = @{ $origin = @{ active_workspace_id = $workspaceId; workspaces = @{ $workspaceId = $login } } } }
    New-Item -ItemType Directory -Force -Path $env:CLOUDTHINKER_CONFIG_DIR | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $env:CLOUDTHINKER_CONFIG_DIR "credentials.json"), ($store | ConvertTo-Json -Depth 8))
    $savedPath = $env:Path
    $savedProgramFiles = $env:ProgramFiles
    $savedProgramFilesX86 = ${env:ProgramFiles(x86)}
    Push-Location $turn
    try {
        Remove-Item Env:CLOUDTHINKER_TOKEN -ErrorAction SilentlyContinue
        $msysBash = "C:\msys64\usr\bin\bash.exe"
        $gitDirs = @($savedProgramFiles, $savedProgramFilesX86) | Where-Object { $_ } | ForEach-Object { Join-Path $_ "Git" } | Where-Object { Test-Path $_ }
        $cases = @(
            @{ name = "Git Bash"; shell = "bash"; expect = "shell=bash" },
            @{ name = "MSYS2 Bash"; shell = "bash"; expect = "shell=bash"; msys = $true },
            @{ name = "PowerShell 7"; shell = "powershell"; expect = "shell=powershell ps7" },
            @{ name = "Windows PowerShell 5.1"; shell = "powershell"; expect = "shell=powershell ps5"; noPwsh = $true }
        )
        foreach ($case in $cases) {
            $env:Path = $savedPath
            foreach ($dir in $gitDirs) { if (Test-Path "$dir.smoke-off") { Rename-Item "$dir.smoke-off" (Split-Path $dir -Leaf) } }
            if ($case.msys -and -not (Test-Path $msysBash)) {
                Write-Host "agent turn: $($case.name) skipped, MSYS2 is not on this runner"
                continue
            }
            if ($case.shell -eq "powershell" -or $case.msys) {
                foreach ($dir in $gitDirs) { Rename-Item $dir "$(Split-Path $dir -Leaf).smoke-off" }
                $env:Path = (($env:Path -split ';') | Where-Object {
                    $_ -and $_ -notmatch '\\(Git|msys64|cygwin64)\\' -and ($_ -match '\\System32$' -or -not (Test-Path (Join-Path $_ "bash.exe")))
                }) -join ';'
            }
            if ($case.msys) { $env:Path = (Split-Path $msysBash) + ";" + $env:Path }
            if ($case.noPwsh) {
                $env:Path = (($env:Path -split ';') | Where-Object { $_ -and $_ -notmatch '\\PowerShell\\' }) -join ';'
                if (Get-Command pwsh.exe -ErrorAction SilentlyContinue) { throw "pwsh.exe is still on PATH for the Windows PowerShell 5.1 turn" }
            }
            $shell = $case.shell
            [System.IO.File]::WriteAllText($note, "first`r`nstate=old`r`n")
            $answer = & {
                $ErrorActionPreference = "Continue"
                (& $bin --url $origin agent -p "smoke-start" 2>&1) | Out-String
            }
            if ($LASTEXITCODE -ne 0 -or $answer -notmatch [regex]::Escape("smoke-agent-ok $($case.expect)")) {
                $seen = (& where.exe bash.exe pwsh.exe powershell.exe 2>$null) -join ", "
                $settings = Join-Path $env:USERPROFILE ".cloudthinker\agent\settings.json"
                Write-Host "ProgramFiles=$env:ProgramFiles; Git Bash there: $(Test-Path (Join-Path $env:ProgramFiles 'Git\bin\bash.exe')); PATH=$env:Path"
                if (Test-Path $settings) { Write-Host ("agent settings: " + (Get-Content -Raw $settings)) }
                throw "agent turn in $($case.name) failed (exit $LASTEXITCODE; on PATH: $seen): $answer"
            }
            if ([System.IO.File]::ReadAllText($note) -cne "first`r`nstate=new`r`n") {
                throw "the agent's edit did not keep CRLF line endings in $($case.name)"
            }
            $background = & {
                $ErrorActionPreference = "Continue"
                (& $bin --url $origin agent -p "smoke-background" 2>&1) | Out-String
            }
            if ($LASTEXITCODE -ne 0 -or $background -notmatch "smoke-background-ok") {
                throw "background command in $($case.name) failed (exit $LASTEXITCODE): $background"
            }
            Write-Host "agent turn: saved login, $($case.name) command, background command, CRLF edit"
        }
        $env:Path = $savedPath
        foreach ($dir in $gitDirs) { if (Test-Path "$dir.smoke-off") { Rename-Item "$dir.smoke-off" (Split-Path $dir -Leaf) } }
        New-Item -ItemType Directory -Force -Path (Join-Path $turn "src\deep") | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $turn "src\deep\App.cs"), "class App {}`r`n")
        $found = & {
            $ErrorActionPreference = "Continue"
            (& $bin --url $origin agent --tools "read,grep,find,ls" -p "smoke-find" 2>&1) | Out-String
        }
        if ($LASTEXITCODE -ne 0 -or $found -notmatch "smoke-search-ok") {
            throw "the agent could not find a file by path (exit $LASTEXITCODE): $found"
        }
        Write-Host "agent turn: file search by path"
    } finally {
        Pop-Location
        $env:CLOUDTHINKER_TOKEN = "smoke"
        $env:Path = $savedPath
        foreach ($dir in $gitDirs) { if (Test-Path "$dir.smoke-off") { Rename-Item "$dir.smoke-off" (Split-Path $dir -Leaf) } }
    }

    if ($env:SIGNED_RELEASE_TAG) {
        $env:CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL = "http://127.0.0.1:$httpPort"
        $updated = & {
            $ErrorActionPreference = "Continue"
            (& $bin update --version $version --force 2>&1) | Out-String
        }
        if ($LASTEXITCODE -ne 0) { throw "cloudthinker update failed (exit $LASTEXITCODE): $updated" }
        Remove-Item Env:CLOUDTHINKER_CLI_INSTALLER_GHE_BASE_URL
        if ((& $bin --version) -notmatch [regex]::Escape($version)) { throw "cloudthinker does not run after update" }
        Write-Host "update: reinstalled $version with the signed installer"
    }

    $completion = (& $bin completion powershell) | Out-String
    if ($LASTEXITCODE -ne 0) { throw "completion powershell failed" }
    Invoke-Expression $completion

    $project = Join-Path $work "project"
    New-Item -ItemType Directory -Force -Path $project | Out-Null
    Push-Location $project
    try {
        & $bin cyber config set target https://example.test | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "cyber config set failed" }
        $target = (& $bin cyber config get target) | Out-String
        if ($target -notmatch 'example\.test') { throw "cyber config get did not read the setting back: $target" }
        Set-Content -Path (Join-Path $project ".cloudthinker\config.toml") -Value @('[cyber]', 'target = "https://utf16.test"') -Encoding Unicode
        $target = (& $bin cyber config get target) | Out-String
        if ($target -notmatch 'utf16\.test') { throw "cyber config did not read a UTF-16 file: $target" }
    } finally {
        Pop-Location
    }

    foreach ($unsupported in @(@("worker", "doctor"), @("remote", "ls"))) {
        $out = & {
            $ErrorActionPreference = "Continue"
            (& $bin @unsupported 2>&1) | Out-String
        }
        if ($LASTEXITCODE -eq 0 -or $out -notmatch 'WSL') {
            throw "cloudthinker $($unsupported -join ' ') should point to WSL (exit $LASTEXITCODE): $out"
        }
    }
    Write-Host "commands: completion, cyber config, worker and remote guidance"

    Write-Host "PASS Windows (PowerShell $($PSVersionTable.PSVersion))"
} finally {
    if ($serverProc -and -not $serverProc.HasExited) {
        Stop-Process -Id $serverProc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
