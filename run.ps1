#!/usr/bin/env pwsh
#Requires -Version 5.1
<#
.SYNOPSIS
    Build and run Clipster from the repository root (Windows).

.DESCRIPTION
    Clipster's Rust crate lives in src-tauri/ (standard Tauri layout), and the
    bundled SQLite build needs the Visual Studio C/C++ toolchain (cl.exe /
    link.exe) on PATH. This script loads the MSVC "native tools" environment for
    the host architecture, then runs the app via `cargo run` against src-tauri/
    (or `cargo build` when -Build is specified). Use -Fmt to format the crate
    with `cargo fmt` (no MSVC toolchain needed), or -Target to build a release
    installer bundle for a specific architecture instead.

    Any extra arguments are forwarded to cargo.

.PARAMETER Build
    Build only (runs `cargo build` instead of `cargo run`); the app is not launched.

.PARAMETER Fmt
    Format the Rust crate with `cargo fmt --all`, then exit without building or
    launching. Skips the MSVC toolchain setup (formatting doesn't need it). Pass
    `--check` to verify formatting without modifying files - the same check CI runs.

.PARAMETER Target
    Build a release installer bundle for the specified architecture via
    `cargo tauri build --target <triple>`. When specified, this takes
    precedence over -Build / the default run path.

.EXAMPLE
    .\run.ps1

.EXAMPLE
    .\run.ps1 --release

.EXAMPLE
    .\run.ps1 -Build --release

.EXAMPLE
    .\run.ps1 -Fmt

.EXAMPLE
    .\run.ps1 -Fmt --check

.EXAMPLE
    .\run.ps1 -Target x64

.EXAMPLE
    .\run.ps1 -Target arm64
#>
[CmdletBinding()]
param(
    [switch] $Build,

    [switch] $Fmt,

    [ValidateSet('x64', 'arm64')]
    [string] $Target,

    # Position = 0 makes CargoArgs the only positional parameter, so stray
    # tokens like `--release` (which can't bind to any named parameter) fall
    # through here instead of being mistaken for a positional -Target value.
    [Parameter(Position = 0, ValueFromRemainingArguments = $true)]
    [string[]] $CargoArgs
)

$ErrorActionPreference = 'Stop'
$manifest = Join-Path $PSScriptRoot 'src-tauri\Cargo.toml'

# Formatting is purely syntactic - it needs only rustfmt, not the MSVC C/C++
# toolchain - so handle -Fmt up front and skip the vcvarsall setup entirely.
# `cargo fmt --all` rewrites the crate in place; add `--check` (i.e.
# `.\run.ps1 -Fmt --check`) to verify formatting without modifying files, the
# same check CI runs.
if ($Fmt) {
    Write-Host 'Formatting Clipster ...' -ForegroundColor Cyan
    cargo fmt --manifest-path $manifest --all @CargoArgs
    exit $LASTEXITCODE
}

$hostArch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
$targetArch = if ($Target) { $Target } else { $hostArch }
$vcvarsArch = if ($targetArch -eq $hostArch) { $hostArch } else { "${hostArch}_${targetArch}" }
$targetTriple = switch ($targetArch) {
    'x64' { 'x86_64-pc-windows-msvc' }
    'arm64' { 'aarch64-pc-windows-msvc' }
}

# Load the MSVC build environment unless it is already available (e.g. when run
# from a "Developer PowerShell for VS" / Native Tools prompt).
$needsMsvcEnv = -not (Get-Command cl.exe -ErrorAction SilentlyContinue)
if ($Target -and -not $needsMsvcEnv) {
    $needsMsvcEnv = ($env:VSCMD_ARG_HOST_ARCH -ne $hostArch) -or ($env:VSCMD_ARG_TGT_ARCH -ne $targetArch)
}

if ($needsMsvcEnv) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) {
        throw "vswhere.exe not found. Install Visual Studio (Build) Tools with the 'Desktop development with C++' workload."
    }

    $vsPath = & $vswhere -latest -products * -property installationPath | Select-Object -First 1
    if (-not $vsPath) {
        throw "No Visual Studio installation found. Install the C++ build tools."
    }
    $vcvarsall = Join-Path $vsPath 'VC\Auxiliary\Build\vcvarsall.bat'
    if (-not (Test-Path $vcvarsall)) {
        throw "vcvarsall.bat not found under '$vsPath'. Install the 'Desktop development with C++' workload."
    }

    Write-Host "Loading MSVC environment ($vcvarsArch) ..." -ForegroundColor Cyan

    # Run vcvarsall in cmd, then import the resulting environment into this session.
    cmd /c "`"$vcvarsall`" $vcvarsArch >nul 2>&1 && set" | ForEach-Object {
        if ($_ -match '^([^=]+)=(.*)$') {
            Set-Item -Path "Env:\$($matches[1])" -Value $matches[2]
        }
    }
}

if ($Target) {
    $hasCargoTauri = $null -ne (Get-Command cargo-tauri.exe -ErrorAction SilentlyContinue)
    if (-not $hasCargoTauri) {
        cargo tauri --version *> $null
        if ($LASTEXITCODE -ne 0) {
            throw 'cargo-tauri is not installed. Run `cargo install tauri-cli --version "^2"` first.'
        }
    }

    $installedTargets = rustup target list --installed
    if ($LASTEXITCODE -ne 0) {
        throw 'Failed to query installed rustup targets.'
    }
    if ($installedTargets -notcontains $targetTriple) {
        throw "Rust target '$targetTriple' is not installed. Run `rustup target add $targetTriple` first."
    }

    $srcTauriDir = Join-Path $PSScriptRoot 'src-tauri'
    $exitCode = 1
    Push-Location $srcTauriDir
    try {
        Write-Host "Building Clipster installer bundle ($targetArch) ..." -ForegroundColor Cyan
        cargo tauri build --target $targetTriple @CargoArgs
        $exitCode = $LASTEXITCODE
    }
    finally {
        Pop-Location
    }

    exit $exitCode
}

$cargoCommand = if ($Build) { 'build' } else { 'run' }
Write-Host "$(if ($Build) { 'Building' } else { 'Running' }) Clipster ..." -ForegroundColor Cyan
cargo $cargoCommand --manifest-path $manifest @CargoArgs
exit $LASTEXITCODE
