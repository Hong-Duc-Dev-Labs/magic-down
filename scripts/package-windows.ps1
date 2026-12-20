# Package Magic Down Windows x64 release artifacts (portable ZIP, Inno Setup installer, extensions, SHA256SUMS.txt)
param(
    [switch]$SkipInstaller,
    [switch]$RequireInstaller
)

$ErrorActionPreference = "Stop"
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $true
}

function Assert-NativeSuccess([string]$Step) {
    if ($LASTEXITCODE -ne 0) {
        throw "$Step failed with exit code $LASTEXITCODE"
    }
}

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $Root

function Resolve-IsccPath {
    $cmd = Get-Command iscc -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $candidates = @(
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe",
        (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe")
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path $c)) {
            return $c
        }
    }
    return $null
}

try {
    # Ensure fxc shim is built when Windows SDK fxc.exe is not on PATH
    if (-not $env:GPUI_FXC_PATH -and -not (Get-Command fxc.exe -ErrorAction SilentlyContinue)) {
        Write-Host "Building fxc-shim.exe (d3dcompiler_47.dll)..."
        gcc -O2 scripts/fxc-shim.c -o scripts/fxc-shim.exe
        Assert-NativeSuccess "gcc fxc-shim.c"
        $env:GPUI_FXC_PATH = (Resolve-Path scripts/fxc-shim.exe).Path
    }

    Write-Host "Building release binaries (magicdown-daemon, magicdown-ui, magicdown-nmh, magicdown-cli)..."
    cargo build --release -p magicdown-daemon -p magicdown-ui -p magicdown-nmh -p magicdown-cli
    Assert-NativeSuccess "cargo build --release"

    Write-Host "Building browser extensions (Chrome + Firefox)..."
    Push-Location extension
    try {
        npm ci --no-audit --no-fund
        Assert-NativeSuccess "npm ci"
        node scripts/build.mjs chrome
        Assert-NativeSuccess "build Chrome extension"
        node scripts/build.mjs firefox
        Assert-NativeSuccess "build Firefox extension"
    } finally {
        Pop-Location
    }

    $MetaJson = cargo metadata --format-version 1 --no-deps
    Assert-NativeSuccess "cargo metadata"
    $Meta = $MetaJson | ConvertFrom-Json
    $TargetDir = $Meta.target_directory
    $AppVersion = ($Meta.packages | Where-Object { $_.name -eq "magicdown-daemon" } | Select-Object -First 1).version
    if (-not $AppVersion) { $AppVersion = "0.1.7" }

    $DistDir = Join-Path $Root "dist"
    $OutDir = Join-Path $DistDir "MagicDown-win-x64"
    $ZipPath = Join-Path $DistDir "MagicDown-win-x64.zip"
    $InstallerPath = Join-Path $DistDir "MagicDown-Setup-x64.exe"
    $ChecksumsPath = Join-Path $DistDir "SHA256SUMS.txt"

    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $OutDir, $ZipPath, $InstallerPath, $ChecksumsPath
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

    $Binaries = @(
        "magicdown-daemon.exe",
        "magicdown-ui.exe",
        "magicdown-nmh.exe",
        "magicdown-cli.exe"
    )
    foreach ($bin in $Binaries) {
        Copy-Item (Join-Path $TargetDir "release\$bin") $OutDir
    }

    Copy-Item -Recurse (Join-Path $Root "extension\dist\chrome") (Join-Path $OutDir "extension-chrome")
    Copy-Item -Recurse (Join-Path $Root "extension\dist\firefox") (Join-Path $OutDir "extension-firefox")
    Copy-Item (Join-Path $Root "extension\dist\magicdown-chrome.zip") (Join-Path $OutDir "magicdown-chrome.zip")
    Copy-Item (Join-Path $Root "extension\dist\magicdown-firefox.xpi") (Join-Path $OutDir "magicdown-firefox.xpi")

    # Also copy extension packages directly into dist/ for GitHub Release upload
    Copy-Item (Join-Path $Root "extension\dist\magicdown-chrome.zip") (Join-Path $DistDir "magicdown-chrome.zip")
    Copy-Item (Join-Path $Root "extension\dist\magicdown-firefox.xpi") (Join-Path $DistDir "magicdown-firefox.xpi")

    @"
Magic Down v$AppVersion — Windows Native Download Manager (x64)
===============================================================

Binaries included:
- magicdown-daemon.exe : Headless background download engine & system tray
- magicdown-ui.exe     : On-demand 120fps GPUI desktop interface
- magicdown-nmh.exe    : Browser Native Messaging Host bridge
- magicdown-cli.exe    : Command-line & opt-in MCP server (`magicdown-cli mcp`)

Quick Start:
1. Launch `magicdown-daemon.exe` (starts in System Tray, opens UI automatically).
   Pass `--minimized` for silent Windows startup mode.
   Pass `--register-nmh` to register Native Messaging for Chrome/Edge/Brave/Vivaldi/Opera/Firefox.
2. Load browser extension from `extension-chrome/` (Chrome/Edge/Brave) or
   `extension-firefox/` (Firefox about:debugging).
3. Optional Media Downloads (`yt-dlp` / `ffmpeg` / `deno`):
   Install via Settings -> Video & Streams or place verified binaries into:
   %LOCALAPPDATA%\MagicDown\tools\
"@ | Set-Content -Encoding UTF8 (Join-Path $OutDir "README.txt")

    Compress-Archive -Path "$OutDir\*" -DestinationPath $ZipPath -Force
    Write-Host "Packaged portable release: $ZipPath"

    if (-not $SkipInstaller) {
        $Iscc = Resolve-IsccPath
        if ($Iscc) {
            Write-Host "Compiling Windows installer via Inno Setup ($Iscc)..."
            & $Iscc "/DMyAppVersion=$AppVersion" (Join-Path $Root "installer\magicdown.iss")
            if ($LASTEXITCODE -ne 0) {
                throw "Inno Setup compiler failed with exit code $LASTEXITCODE"
            }
            Write-Host "Built installer: $InstallerPath"
        } elseif ($RequireInstaller) {
            throw "Inno Setup 6 (ISCC.exe) not found, but -RequireInstaller was specified."
        } else {
            Write-Warning "Inno Setup 6 (ISCC.exe) not found; skipped MagicDown-Setup-x64.exe compilation."
        }
    }

    # Generate SHA256SUMS.txt for all top-level release artifacts in dist/.
    # Get-FileHash is unavailable in some PowerShell 5 hosts, so hash with .NET directly.
    function Get-Sha256Hex([string]$Path) {
        $sha = [System.Security.Cryptography.SHA256]::Create()
        $stream = [System.IO.File]::OpenRead($Path)
        try {
            $bytes = $sha.ComputeHash($stream)
        } finally {
            $stream.Dispose()
            $sha.Dispose()
        }
        return (-join ($bytes | ForEach-Object { $_.ToString("x2") }))
    }

    $ReleaseArtifacts = @(
        "MagicDown-Setup-x64.exe",
        "MagicDown-win-x64.zip",
        "magicdown-chrome.zip",
        "magicdown-firefox.xpi"
    )
    $SumLines = New-Object System.Collections.Generic.List[string]
    foreach ($name in $ReleaseArtifacts) {
        $full = Join-Path $DistDir $name
        if (Test-Path $full) {
            $hash = Get-Sha256Hex $full
            $SumLines.Add("$hash  $name")
        }
    }
    $SumLines | Set-Content -Encoding ASCII $ChecksumsPath
    Write-Host "Generated checksums: $ChecksumsPath"
} finally {
    Pop-Location
}
