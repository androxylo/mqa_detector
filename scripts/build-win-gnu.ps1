# SPDX-License-Identifier: GPL-3.0-or-later
# Build/test helper for Windows x86_64-pc-windows-gnu environments without gcc.exe.
# Generates an x64 import library for Windows' built-in System32\winsqlite3.dll and
# invokes Cargo with `--no-default-features --features system-sqlite`.

param(
    [switch]$Release,
    [switch]$Test
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    $impDir = Join-Path $repoRoot "target\winsqlite3-import"
    $libPath = Join-Path $impDir "sqlite3.lib"

    if (-not (Test-Path $libPath)) {
        $libExe = $null
        $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
        if (Test-Path $vswhere) {
            $vsInstall = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1
            if ($vsInstall) {
                $libExe = Get-ChildItem (Join-Path $vsInstall "VC\Tools\MSVC") -Filter "lib.exe" -Recurse -ErrorAction SilentlyContinue |
                    Where-Object { $_.FullName -match 'Hostx64\\x64\\lib\.exe$' } |
                    Sort-Object FullName -Descending |
                    Select-Object -First 1
            }
        }
        if (-not $libExe) {
            $libExe = Get-ChildItem "C:\Program Files*\Microsoft Visual Studio" -Recurse -Filter "lib.exe" -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -match 'Hostx64\\x64\\lib\.exe$' } |
                Select-Object -First 1
        }
        if (-not $libExe) {
            throw "Could not find MSVC Hostx64\x64\lib.exe to build winsqlite3 import library."
        }
        $dumpbinExe = Join-Path $libExe.DirectoryName "dumpbin.exe"
        New-Item -ItemType Directory -Force $impDir | Out-Null
        $exports = & $dumpbinExe /EXPORTS "C:\Windows\System32\winsqlite3.dll" | ForEach-Object {
            if ($_ -match '^\s+\d+\s+[0-9A-F]+\s+[0-9A-F]+\s+(sqlite3\w+)') { $Matches[1] }
        }
        @("LIBRARY winsqlite3.dll", "EXPORTS") + $exports | Set-Content (Join-Path $impDir "sqlite3.def") -Encoding Ascii
        & $libExe.FullName /NOLOGO /DEF:(Join-Path $impDir "sqlite3.def") /OUT:$libPath /MACHINE:X64
        if ($LASTEXITCODE -ne 0) {
            throw "lib.exe failed generating winsqlite3 import library."
        }
    }

    $prevSqlite3LibDir = $env:SQLITE3_LIB_DIR
    $env:SQLITE3_LIB_DIR = $impDir

    try {
        if ($Test) {
            cargo test --workspace --no-default-features --features system-sqlite
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        }
        if ($Release) {
            cargo build --release --no-default-features --features system-sqlite
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        } elseif (-not $Test) {
            cargo build --no-default-features --features system-sqlite
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        }
    } finally {
        if ($null -eq $prevSqlite3LibDir) {
            Remove-Item Env:SQLITE3_LIB_DIR -ErrorAction SilentlyContinue
        } else {
            $env:SQLITE3_LIB_DIR = $prevSqlite3LibDir
        }
    }
} finally {
    Pop-Location
}
