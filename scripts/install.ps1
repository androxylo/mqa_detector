# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo
#
# Per-user Windows installer (no admin). Usage:
#   irm https://github.com/androxylo/mqa_detector/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://github.com/androxylo/mqa_detector/releases/latest/download/install.ps1))) -Version 0.1.6
#   ...same with -Uninstall | -NoPathUpdate | -InstallDir <path>
# Downloads the release zip, verifies it against SHA256SUMS from the same release, installs to
# %LOCALAPPDATA%\Programs\<name>, adds that folder to the USER Path. Re-run to update.
# Exit codes (when run as a file): 0 ok, 10 unsupported OS, 40 download/verify failure, 50 post-check failure.

param(
    [string]$Version = '',
    [string]$InstallDir = '',
    [switch]$NoPathUpdate,
    [switch]$Uninstall
)

# ---- per-repo configuration: the ONLY block that differs between roomfir and mqa_detector ----
$Cfg = @{
    Name      = 'mqa-detector'
    Repo      = 'androxylo/mqa_detector'
    Exe       = 'mqa-detector.exe'
    AssetStem = 'mqa-detector'
    Arches    = @('x64', 'arm64') # native win-arm64 zip exists
    EnvPrefix = 'MQA_DETECTOR'    # MQA_DETECTOR_VERSION / MQA_DETECTOR_INSTALL_DIR env overrides (useful with iex)
    Hint      = "Run 'mqa-detector scan <folder>'. For GUI MCP clients use the absolute path: $env:LOCALAPPDATA\Programs\mqa-detector\mqa-detector.exe"
}
# ---- end of per-repo configuration ----

function Stop-Install([string]$Msg, [int]$Code) {
    $e = New-Object System.Exception $Msg
    $e.Data['ExitCode'] = $Code
    throw $e
}

function Get-NativeArch {
    # Registry value is the native arch even inside an x64-emulated PowerShell on ARM64.
    $a = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' -ErrorAction SilentlyContinue).PROCESSOR_ARCHITECTURE
    switch ($a) { 'AMD64' { 'x64' } 'ARM64' { 'arm64' } default { $a } }
}

function Update-UserPath([string]$Dir, [bool]$Remove) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $cur = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $parts = @($cur -split ';' | Where-Object { $_ })
        $norm = $Dir.TrimEnd('\')
        $has = @($parts | Where-Object { $_.TrimEnd('\') -ieq $norm }).Count -gt 0
        if ($Remove -and $has) {
            $parts = @($parts | Where-Object { $_.TrimEnd('\') -ine $norm })
        } elseif (-not $Remove -and -not $has) {
            $parts += $Dir
        } else { return $false }
        $key.SetValue('Path', ($parts -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
    } finally { $key.Close() }
    # Broadcast WM_SETTINGCHANGE so new terminals see the change (SetEnvironmentVariable broadcasts).
    [Environment]::SetEnvironmentVariable('ANDROXYLO_PATH_REFRESH', '1', 'User')
    [Environment]::SetEnvironmentVariable('ANDROXYLO_PATH_REFRESH', $null, 'User')
    return $true
}

function Invoke-AndroxyloInstall {
    param([hashtable]$Cfg, [string]$Version, [string]$InstallDir, [bool]$NoPathUpdate, [bool]$Uninstall)
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    if (-not $Version)    { $Version    = [Environment]::GetEnvironmentVariable("$($Cfg.EnvPrefix)_VERSION") }
    if (-not $InstallDir) { $InstallDir = [Environment]::GetEnvironmentVariable("$($Cfg.EnvPrefix)_INSTALL_DIR") }
    if (-not $InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\$($Cfg.Name)" }
    $exePath = Join-Path $InstallDir $Cfg.Exe

    if ($Uninstall) {
        Write-Host "==> Removing $($Cfg.Name) from $InstallDir"
        if (Update-UserPath $InstallDir $true) { Write-Host '  [ok] removed from user PATH' }
        if (Test-Path -LiteralPath $InstallDir) { Remove-Item -Recurse -Force -LiteralPath $InstallDir }
        Write-Host '  [ok] uninstalled (your data/config folders are untouched)'
        return 0
    }

    if (-not [Environment]::Is64BitOperatingSystem) { Stop-Install "$($Cfg.Name) requires 64-bit Windows 10/11." 10 }
    $arch = Get-NativeArch
    if ($Cfg.Arches -notcontains $arch) {
        if ($Cfg.Arches -contains 'x64') { $arch = 'x64'; Write-Host '  [warn] no native build for this CPU; installing x64 (runs emulated)' }
        else { Stop-Install "Unsupported architecture: $arch" 10 }
    }

    $ver = $Version.Trim().TrimStart('v')
    $base = if ($ver) { "https://github.com/$($Cfg.Repo)/releases/download/v$ver" }
            else      { "https://github.com/$($Cfg.Repo)/releases/latest/download" }
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("$($Cfg.Name)-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    try {
        Write-Host "==> Fetching $base/SHA256SUMS"
        $sumsFile = Join-Path $tmp 'SHA256SUMS'
        try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri "$base/SHA256SUMS" -OutFile $sumsFile }
        catch { Stop-Install "Could not download SHA256SUMS from $base ($($_.Exception.Message))" 40 }

        $pattern = '^([0-9a-fA-F]{64})\s+\*?(' + [regex]::Escape($Cfg.AssetStem) + '-v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)-win-' + $arch + '\.zip)\s*$'
        $hit = Get-Content -LiteralPath $sumsFile | ForEach-Object { if ($_ -match $pattern) { $Matches } } | Select-Object -First 1
        if (-not $hit) { Stop-Install "SHA256SUMS lists no $($Cfg.AssetStem)-v*-win-$arch.zip" 40 }
        $expected = $hit[1].ToLowerInvariant(); $zipName = $hit[2]; $ver = $hit[3]

        $zipFile = Join-Path $tmp $zipName
        $zipUrl = "https://github.com/$($Cfg.Repo)/releases/download/v$ver/$zipName"
        Write-Host "==> Downloading $zipUrl"
        try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 300 -Uri $zipUrl -OutFile $zipFile }
        catch { Stop-Install "Download failed: $($_.Exception.Message)" 40 }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipFile).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { Stop-Install "SHA-256 mismatch for $zipName (expected $expected, got $actual)" 40 }
        Write-Host "  [ok] SHA-256 verified: $actual"

        $extract = Join-Path $tmp 'x'
        Expand-Archive -LiteralPath $zipFile -DestinationPath $extract -Force
        $srcRoot = $extract
        if (-not (Test-Path -LiteralPath (Join-Path $srcRoot $Cfg.Exe))) {
            $inner = Get-ChildItem -LiteralPath $extract -Directory | Select-Object -First 1
            if ($inner -and (Test-Path -LiteralPath (Join-Path $inner.FullName $Cfg.Exe))) { $srcRoot = $inner.FullName }
            else { Stop-Install "$($Cfg.Exe) not found in $zipName" 40 }
        }

        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
        Get-ChildItem -LiteralPath $InstallDir -Filter '*.old' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $exePath) {
            # A running exe (e.g. an MCP server) can't be overwritten but can be renamed.
            Move-Item -Force -LiteralPath $exePath -Destination "$exePath.$([Guid]::NewGuid().ToString('N')).old"
        }
        Copy-Item -Recurse -Force -Path (Join-Path $srcRoot '*') -Destination $InstallDir
        Set-Content -LiteralPath (Join-Path $InstallDir 'install-receipt.txt') -Encoding ASCII -Value @(
            "name=$($Cfg.Name)", "version=$ver", "asset=$zipName", "sha256=$actual",
            "installed_at=$((Get-Date).ToUniversalTime().ToString('o'))", 'installer=install.ps1')
    } finally {
        Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
    }

    if (-not $NoPathUpdate) {
        if (Update-UserPath $InstallDir $false) { Write-Host "  [ok] added $InstallDir to your user PATH (open a new terminal)" }
        if (($env:Path -split ';') -notcontains $InstallDir) { $env:Path = "$InstallDir;$env:Path" }
    }

    $out = & $exePath --version 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0 -or $out -notmatch [regex]::Escape(($ver -split '-')[0])) {
        Stop-Install "Post-install check failed: '$exePath --version' -> $out" 50
    }
    Write-Host "  [ok] $($out.Trim()) installed at $exePath"
    Write-Host "  $($Cfg.Hint)"
    return 0
}

$code = 0
try {
    $code = [int](Invoke-AndroxyloInstall -Cfg $Cfg -Version $Version -InstallDir $InstallDir `
        -NoPathUpdate ([bool]$NoPathUpdate) -Uninstall ([bool]$Uninstall) | Select-Object -Last 1)
} catch {
    Write-Host "error: $($_.Exception.Message)" -ForegroundColor Red
    $code = if ($_.Exception.Data.Contains('ExitCode')) { [int]$_.Exception.Data['ExitCode'] } else { 1 }
}
if ($PSCommandPath) { exit $code }
$global:LASTEXITCODE = $code
