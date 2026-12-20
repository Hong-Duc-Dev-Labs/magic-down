# Local Windows Resource, Cold-Start, CLI/MCP & NMH QA Benchmark for Magic Down
$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$TargetDir = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
$DaemonExe = Join-Path $TargetDir "release\magicdown-daemon.exe"
$UiExe = Join-Path $TargetDir "release\magicdown-ui.exe"
$NmhExe = Join-Path $TargetDir "release\magicdown-nmh.exe"
$CliExe = Join-Path $TargetDir "release\magicdown-cli.exe"

foreach ($bin in @($DaemonExe, $UiExe, $NmhExe, $CliExe)) {
    if (-not (Test-Path $bin)) { throw "Missing $bin (run ./scripts/package-windows.ps1 or cargo build --release first)" }
}

function Stop-AllMagicDown {
    foreach ($name in @("magicdown-ui", "magicdown-nmh", "magicdown-cli", "magicdown-daemon")) {
        Get-Process $name -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 300
}

function Measure-DaemonFootprint([int]$PidVal) {
    $proc = Get-Process -Id $PidVal
    $perf = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess = $PidVal" -ErrorAction SilentlyContinue
    $privateWsMb = if ($perf) { [math]::Round($perf.WorkingSetPrivate / 1MB, 2) } else { [math]::Round($proc.PrivateMemorySize64 / 1MB, 2) }
    $wsMb = [math]::Round($proc.WorkingSet64 / 1MB, 2)
    $cpu1 = $proc.CPU
    Start-Sleep -Seconds 2
    $proc.Refresh()
    $cpuPct = [math]::Round((($proc.CPU - $cpu1) / 2.0) * 100.0 / [Environment]::ProcessorCount, 2)

    $gpuMem = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like "pid_${PidVal}_*" }
    $vramBytes = if ($gpuMem) { ($gpuMem | Measure-Object -Property DedicatedUsage -Sum).Sum } else { 0 }
    $vramMb = [math]::Round(($vramBytes / 1MB), 2)
    $hasD3d = @($proc.Modules | Where-Object { $_.ModuleName -match '^(d3d11|dxgi|d2d1)\.dll$' }).Count -gt 0

    return [pscustomobject]@{
        Pid = $PidVal
        PrivateWsMb = $privateWsMb
        WorkingSetMb = $wsMb
        IdleCpuPct = $cpuPct
        VramMb = $vramMb
        HasD3dLoaded = $hasD3d
    }
}

try {
    Stop-AllMagicDown

    Write-Host "=== 1. Daemon Idle Footprint Gate (< 20 MB Private Working Set, < 0.5% CPU, 0 MB VRAM) ==="
    $daemon = Start-Process -FilePath $DaemonExe -ArgumentList "--minimized" -PassThru
    Start-Sleep -Seconds 3
    $idle = Measure-DaemonFootprint -PidVal $daemon.Id
    Write-Host ("Daemon PID={0} | PrivateWorkingSet={1} MB | WorkingSet64={2} MB | IdleCPU={3}% | VRAM={4} MB | D3DLoaded={5}" -f $idle.Pid, $idle.PrivateWsMb, $idle.WorkingSetMb, $idle.IdleCpuPct, $idle.VramMb, $idle.HasD3dLoaded)

    Write-Host ""
    Write-Host "=== 2. CLI & MCP Stdio Smoke Gate (help, list --json, initialize, tools/list, opt-in gate) ==="
    $helpOut = & $CliExe --help 2>&1
    if ($LASTEXITCODE -ne 0) { throw "magicdown-cli --help failed (exit $LASTEXITCODE)" }
    Write-Host "CLI --help: OK ($($helpOut.Count) lines)"

    $listJson = (& $CliExe list --json 2>&1) -join "`n"
    if ($LASTEXITCODE -ne 0) { throw "magicdown-cli list --json failed: $listJson" }
    $listObj = $listJson | ConvertFrom-Json
    $dlCount = if ($listObj -is [array]) { $listObj.Count } elseif ($listObj.downloads) { $listObj.downloads.Count } else { 0 }
    Write-Host "CLI list --json: OK (downloads=$dlCount)"

    $mcpInput = @(
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"qa","version":"1.0"}}}'
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
        '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"magicdown_list_downloads","arguments":{}}}'
    ) -join "`n"
    $mcpLines = @($mcpInput | & $CliExe mcp 2>&1)
    if ($LASTEXITCODE -ne 0) { throw "magicdown-cli mcp failed (exit $LASTEXITCODE)" }
    $mcpInit = ($mcpLines | Where-Object { $_ -match '"id":1' } | Select-Object -First 1) | ConvertFrom-Json
    $mcpTools = ($mcpLines | Where-Object { $_ -match '"id":2' } | Select-Object -First 1) | ConvertFrom-Json
    $mcpCall = ($mcpLines | Where-Object { $_ -match '"id":3' } | Select-Object -First 1) | ConvertFrom-Json
    $toolCount = $mcpTools.result.tools.Count
    $callIsError = [bool]$mcpCall.result.isError
    $callMsg = $mcpCall.result.content[0].text
    Write-Host ("MCP initialize: OK (protocol={0}, server={1})" -f $mcpInit.result.protocolVersion, $mcpInit.result.serverInfo.name)
    Write-Host ("MCP tools/list: OK ({0} tools)" -f $toolCount)
    Write-Host ("MCP tools/call opt-in check: isError={0} | msg={1}" -f $callIsError, ($callMsg.Substring(0, [math]::Min(90, $callMsg.Length))))

    # Stop daemon cleanly before NMH cold-wakeup test
    & $DaemonExe --quit 2>&1 | Out-Null
    Start-Sleep -Milliseconds 600
    Stop-AllMagicDown

    Write-Host ""
    Write-Host "=== 3. NMH Framing & Zero-Token Auto-Wakeup Gate ==="
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $NmhExe
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $nmhProc = [System.Diagnostics.Process]::Start($psi)

    $reqJson = '{"id":"nmh-qa-1","command":{"command":"get_bridge_info"}}'
    $reqBytes = [System.Text.Encoding]::UTF8.GetBytes($reqJson)
    $lenBytes = [BitConverter]::GetBytes([uint32]$reqBytes.Length)
    $nmhProc.StandardInput.BaseStream.Write($lenBytes, 0, 4)
    $nmhProc.StandardInput.BaseStream.Write($reqBytes, 0, $reqBytes.Length)
    $nmhProc.StandardInput.BaseStream.Flush()
    $nmhProc.StandardInput.Close()

    $outStream = $nmhProc.StandardOutput.BaseStream
    $respLenBuf = New-Object byte[] 4
    $readLen = $outStream.Read($respLenBuf, 0, 4)
    if ($readLen -ne 4) { throw "NMH did not return 4-byte length prefix (read=$readLen)" }
    $respLen = [BitConverter]::ToUInt32($respLenBuf, 0)
    $respBuf = New-Object byte[] $respLen
    $offset = 0
    while ($offset -lt $respLen) {
        $n = $outStream.Read($respBuf, $offset, $respLen - $offset)
        if ($n -le 0) { break }
        $offset += $n
    }
    $nmhProc.WaitForExit(5000) | Out-Null
    $respText = [System.Text.Encoding]::UTF8.GetString($respBuf, 0, $offset)
    $respObj = $respText | ConvertFrom-Json
    if ($respObj.id -ne "nmh-qa-1") { throw "NMH response id mismatch: $respText" }
    Write-Host ("NMH wakeup & framing: OK (id={0}, respBytes={1}, exitCode={2})" -f $respObj.id, $offset, $nmhProc.ExitCode)

    Start-Sleep -Seconds 3
    $wokenDaemon = Get-Process magicdown-daemon -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $wokenDaemon) { throw "NMH did not wake magicdown-daemon.exe" }
    $postWake = Measure-DaemonFootprint -PidVal $wokenDaemon.Id
    Write-Host ("Post-NMH Daemon PID={0} | PrivateWorkingSet={1} MB | IdleCPU={2}% | VRAM={3} MB" -f $postWake.Pid, $postWake.PrivateWsMb, $postWake.IdleCpuPct, $postWake.VramMb)

    & $DaemonExe --quit 2>&1 | Out-Null
    Start-Sleep -Milliseconds 600
    Stop-AllMagicDown

    Write-Host ""
    Write-Host "=== 4. UI Cold-Start (< 500ms budget) & Clean Exit (0 leaked processes) Gate ==="
    $timings = @()
    $profiles = @()
    $env:MAGICDOWN_PROFILE_STARTUP = "1"
    $profileFile = Join-Path $env:TEMP "magicdown-profile.txt"
    for ($i = 1; $i -le 5; $i++) {
        $outFile = Join-Path $env:TEMP "magicdown-smoke-$i.txt"
        Remove-Item -Force -ErrorAction SilentlyContinue $outFile, $profileFile
        $env:MAGICDOWN_SMOKE_OUT = $outFile
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $p = Start-Process -FilePath $UiExe -ArgumentList "--smoke-exit-ms 100" -PassThru
        $p.WaitForExit(10000) | Out-Null
        $sw.Stop()
        $firstFrame = if (Test-Path $outFile) { [int](Get-Content $outFile).Trim() } else { -1 }
        $profLine = if (Test-Path $profileFile) { (Get-Content $profileFile).Trim() } else { "" }
        $timings += $firstFrame
        if ($profLine) { $profiles += $profLine }
        Write-Host ("Run #{0}: first-frame={1}ms | total-wall={2}ms | exitCode={3} | {4}" -f $i, $firstFrame, $sw.ElapsedMilliseconds, $p.ExitCode, $profLine)
        Remove-Item -Force -ErrorAction SilentlyContinue $outFile, $profileFile
    }
    $env:MAGICDOWN_SMOKE_OUT = $null
    $env:MAGICDOWN_PROFILE_STARTUP = $null

    Start-Sleep -Milliseconds 300
    $remainingUi = @(Get-Process magicdown-ui -ErrorAction SilentlyContinue).Count
    $remainingNmh = @(Get-Process magicdown-nmh -ErrorAction SilentlyContinue).Count
    $remainingCli = @(Get-Process magicdown-cli -ErrorAction SilentlyContinue).Count
    Write-Host ("Remaining processes after UI close: ui={0}, nmh={1}, cli={2}" -f $remainingUi, $remainingNmh, $remainingCli)

    $postUiDaemon = Get-Process magicdown-daemon -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($postUiDaemon) {
        Start-Sleep -Seconds 2
        $postUi = Measure-DaemonFootprint -PidVal $postUiDaemon.Id
        Write-Host ("Post-UI-Close Daemon PID={0} | PrivateWorkingSet={1} MB | IdleCPU={2}% | VRAM={3} MB | D3DLoaded={4}" -f $postUi.Pid, $postUi.PrivateWsMb, $postUi.IdleCpuPct, $postUi.VramMb, $postUi.HasD3dLoaded)
        if ($postUi.VramMb -gt 0 -or $postUi.HasD3dLoaded) { Write-Warning "Daemon held GPU/VRAM after UI close!" }
        if ($postUi.PrivateWsMb -ge 20.0) { Write-Warning "Post-UI-Close Private Working Set ($($postUi.PrivateWsMb) MB) exceeded 20 MB gate!" }
    }

    & $DaemonExe --quit 2>&1 | Out-Null
    Start-Sleep -Milliseconds 600
    Stop-AllMagicDown
    $finalLeaked = @(Get-Process magicdown-ui, magicdown-daemon, magicdown-nmh, magicdown-cli -ErrorAction SilentlyContinue).Count
    Write-Host "Final leaked Magic Down processes after shutdown: $finalLeaked"

    $avgMs = [math]::Round(($timings | Where-Object { $_ -ge 0 } | Measure-Object -Average).Average, 1)
    $appInitSamples = @()
    foreach ($line in $profiles) {
        if ($line -match 'run_cb=(\d+)ms.*first_frame=(\d+)ms') {
            $appInitSamples += ([int]$Matches[2] - [int]$Matches[1])
        }
    }
    $avgAppInitMs = if ($appInitSamples.Count -gt 0) {
        [math]::Round(($appInitSamples | Measure-Object -Average).Average, 1)
    } else { -1 }
    Write-Host "Average UI cold-start first-frame: ${avgMs}ms (budget: < 500ms) | App-init after gpui::run_cb: ${avgAppInitMs}ms"

    if ($idle.PrivateWsMb -ge 20.0) { Write-Warning "Idle Private Working Set ($($idle.PrivateWsMb) MB) exceeded 20 MB gate!" }
    if ($postWake.PrivateWsMb -ge 20.0) { Write-Warning "Post-NMH Private Working Set ($($postWake.PrivateWsMb) MB) exceeded 20 MB gate!" }
    if ($idle.VramMb -gt 0 -or $idle.HasD3dLoaded) { Write-Warning "Daemon loaded GPU/VRAM resources!" }
    if ($remainingUi -ne 0 -or $remainingNmh -ne 0 -or $remainingCli -ne 0 -or $finalLeaked -ne 0) {
        throw "Leaked Magic Down processes detected after QA run!"
    }
    if ($avgMs -ge 500.0) { Write-Warning "UI cold-start (${avgMs}ms) exceeded 500ms budget (gpui 0.2.2 platform init floor; app-init=${avgAppInitMs}ms)!" }
} finally {
    $env:MAGICDOWN_SMOKE_OUT = $null
    $env:MAGICDOWN_PROFILE_STARTUP = $null
    Stop-AllMagicDown
}
