# Throttled multi-connection download benchmark for Magic Down.
#
# Starts scripts/bench-throttle.py (per-connection rate cap), then measures
# `magicdown-cli add --wait` at n=1 and n=8 and prints MiB/s plus the speedup.
#
#   pwsh -File scripts/bench-speed.ps1                       # localhost, 200 MiB @ 4 MiB/s
#   pwsh -File scripts/bench-speed.ps1 -HostName 127.0.0.1
#   pwsh -File scripts/bench-speed.ps1 -Isolate              # private daemon DB (no other daemon may run)
#
# Requires built binaries: cargo build -p magicdown-daemon -p magicdown-cli
param(
    [int]$Port = 8099,
    [double]$SizeMB = 200,
    [double]$RateMiB = 4,
    [string]$HostName = "localhost",
    [string]$Python = "",
    [string]$CliPath = "",
    [string]$DaemonPath = "",
    [int]$TimeoutSecs = 900,
    [switch]$Isolate,
    [switch]$KeepFiles
)

$ErrorActionPreference = "Stop"
$Root = Resolve-Path (Join-Path $PSScriptRoot "..")

function Resolve-Binary([string]$Explicit, [string]$Name) {
    if ($Explicit) {
        if (-not (Test-Path $Explicit)) { throw "Missing $Name at $Explicit" }
        return (Resolve-Path $Explicit).Path
    }
    $targetDir = (cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $Root "Cargo.toml") | ConvertFrom-Json).target_directory
    foreach ($profile in @("release", "debug")) {
        $candidate = Join-Path $targetDir "$profile\$Name.exe"
        if (Test-Path $candidate) { return $candidate }
    }
    throw "Missing $Name.exe; run: cargo build -p magicdown-daemon -p magicdown-cli"
}

if (-not $Python) {
    $Python = (Get-Command python -ErrorAction SilentlyContinue).Source
    if (-not $Python) { throw "python not found on PATH; pass -Python <path>" }
}
$CliPath = Resolve-Binary $CliPath "magicdown-cli"
$DaemonPath = Resolve-Binary $DaemonPath "magicdown-daemon"

$server = $null
$startedDaemon = $null
$benchDir = Join-Path $env:TEMP ("magicdown-bench-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Path $benchDir -Force | Out-Null
$serverLog = Join-Path $benchDir "server.log"

try {
    $runningDaemon = Get-Process magicdown-daemon -ErrorAction SilentlyContinue
    if ($Isolate) {
        if ($runningDaemon) {
            throw "Isolate requires no running daemon; quit it first (magicdown-daemon --quit)"
        }
        # Isolate the SQLite DB: the daemon derives its app-data path from LOCALAPPDATA.
        $env:LOCALAPPDATA = Join-Path $benchDir "appdata"
        New-Item -ItemType Directory -Path $env:LOCALAPPDATA -Force | Out-Null
    }
    if (-not $runningDaemon) {
        $startedDaemon = Start-Process -FilePath $DaemonPath -ArgumentList "--minimized" -PassThru
        Start-Sleep -Seconds 2
    }

    $server = Start-Process -FilePath $Python `
        -ArgumentList @((Join-Path $PSScriptRoot "bench-throttle.py"), "--size-mb", $SizeMB, "--rate-mib", $RateMiB, "--port", $Port) `
        -RedirectStandardOutput $serverLog -RedirectStandardError (Join-Path $benchDir "server.err") `
        -PassThru -WindowStyle Hidden

    $ready = $false
    foreach ($attempt in 1..60) {
        try {
            $probe = [System.Net.Sockets.TcpClient]::new()
            $probe.Connect("127.0.0.1", $Port)
            $probe.Close()
            $ready = $true
            break
        } catch {
            Start-Sleep -Milliseconds 250
        }
    }
    if (-not $ready) { throw "bench-throttle.py did not listen on port $Port; see $serverLog" }

    $url = "http://${HostName}:$Port/file.bin"
    Write-Host ("bench: {0} | {1:g} MiB @ {2:g} MiB/s per connection" -f $url, $SizeMB, $RateMiB)

    $results = @{}
    $createdIds = @()
    foreach ($n in @(1, 8)) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $json = (& $CliPath --json add $url -n $n --wait --timeout $TimeoutSecs -d $benchDir -o ("bench-n{0}.bin" -f $n) 2>&1) -join "`n"
        $sw.Stop()
        if ($LASTEXITCODE -ne 0) { throw "magicdown-cli add -n $n failed: $json" }
        $details = $json | ConvertFrom-Json
        $seconds = $sw.Elapsed.TotalSeconds
        $mibPerSec = $SizeMB / [math]::Max($seconds, 0.001)
        $effective = $details.snapshot.connections_effective
        $clamped = [bool]$details.snapshot.connections_clamped_by_host_cap
        $results[$n] = $seconds
        $createdIds += $details.snapshot.id
        Write-Host ("n={0,-2} {1,8:N2} s  {2,7:N1} MiB/s  connections_effective={3} clamped_by_host_cap={4}" -f `
                $n, $seconds, $mibPerSec, $effective, $clamped)
    }

    $speedup = $results[1] / [math]::Max($results[8], 0.001)
    Write-Host ("multi-connection speedup (n=8 vs n=1): {0:N1}x" -f $speedup)

    # Drop the download history rows this run created; the files live in $benchDir.
    foreach ($id in $createdIds) {
        & $CliPath remove $id 2>&1 | Out-Null
    }

    if (-not $KeepFiles) {
        Get-ChildItem -Path $benchDir -Filter "bench-n*.bin" | Remove-Item -Force -ErrorAction SilentlyContinue
    }
} finally {
    if ($server -and -not $server.HasExited) { Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue }
    if ($startedDaemon -and -not $startedDaemon.HasExited) {
        Stop-Process -Id $startedDaemon.Id -Force -ErrorAction SilentlyContinue
    }
    if (-not $KeepFiles) {
        Remove-Item -Path $benchDir -Recurse -Force -ErrorAction SilentlyContinue
    } else {
        Write-Host "kept: $benchDir"
    }
}
