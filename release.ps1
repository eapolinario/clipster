#!/usr/bin/env pwsh
#Requires -Version 5.1
<#
.SYNOPSIS
    Bump Clipster's version and tag a release (Windows).

.DESCRIPTION
    Single entry point for cutting a Clipster release: updates the version in
    src-tauri/Cargo.toml (and the matching Cargo.lock entry), commits the bump
    if anything changed, and creates an annotated git tag `v<version>` on HEAD.

    tauri.conf.json has no "version" field of its own - it falls back to
    Cargo.toml at build time, so Cargo.toml is the only manifest this script
    needs to touch. .github/workflows/release.yml independently verifies the
    pushed tag matches Cargo.toml's version before building anything, so the
    two can never drift silently.

    This script does not push. Pushing a `v*` tag is what triggers
    .github/workflows/release.yml, so review the commit/tag first and push
    when ready:

        git push origin main
        git push origin v<version>

.PARAMETER Version
    The new semver version, e.g. "0.0.2" (no leading "v").

.EXAMPLE
    .\release.ps1 -Version 0.0.2
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string] $Version
)

$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $cargoToml = 'src-tauri\Cargo.toml'
    $cargoLock = 'src-tauri\Cargo.lock'
    $tag = "v$Version"

    if (git rev-parse -q --verify "refs/tags/$tag" 2>$null) {
        throw "Tag $tag already exists."
    }
    if (git status --porcelain -- $cargoToml $cargoLock) {
        throw "$cargoToml / $cargoLock already have uncommitted changes. Commit or stash them first."
    }

    # --- Cargo.toml: update the [package] version (first `version = "..."`) ---
    # [package] is the first table, so only the first match may be rewritten -
    # a later `[dependencies.<crate>]` table can carry its own `version` line at
    # column 0. PowerShell's -replace operator has no count argument, so use the
    # .NET Regex instance method, which does.
    $versionRegex = [regex]'(?m)^version\s*=\s*"([^"]+)"'
    $tomlContent = Get-Content $cargoToml -Raw
    $versionMatch = $versionRegex.Match($tomlContent)
    if (-not $versionMatch.Success) {
        throw "Could not find a version = `"...`" line in $cargoToml."
    }
    $currentVersion = $versionMatch.Groups[1].Value
    if ($currentVersion -eq $Version) {
        Write-Host "$cargoToml is already at $Version" -ForegroundColor Yellow
    }
    else {
        $versionRegex.Replace($tomlContent, "version = `"$Version`"", 1) |
            Set-Content -Path $cargoToml -NoNewline
        Write-Host "Bumped $cargoToml`: $currentVersion -> $Version" -ForegroundColor Cyan
    }

    # --- Cargo.lock: keep the root "clipster" package entry's version in sync
    # without invoking cargo (which would need the MSVC env loaded, since
    # rusqlite's bundled build compiles SQLite via cl.exe). ---
    $lockContent = Get-Content $cargoLock -Raw
    if ($lockContent -notmatch '(?ms)name = "clipster"\r?\nversion = "([^"]+)"') {
        throw "Could not find the clipster package entry in $cargoLock."
    }
    $currentLockVersion = $Matches[1]
    if ($currentLockVersion -eq $Version) {
        Write-Host "$cargoLock is already at $Version" -ForegroundColor Yellow
    }
    else {
        ($lockContent -replace '(?ms)(name = "clipster"\r?\nversion = )"[^"]+"', "`${1}`"$Version`"") |
            Set-Content -Path $cargoLock -NoNewline
        Write-Host "Bumped $cargoLock`: $currentLockVersion -> $Version" -ForegroundColor Cyan
    }

    git add $cargoToml $cargoLock
    $hasStagedChanges = [bool](git diff --cached --name-only -- $cargoToml $cargoLock)
    if ($hasStagedChanges) {
        git commit -m "chore: bump version to $Version"
    }
    else {
        Write-Host "No version changes to commit (already at $Version)." -ForegroundColor Yellow
    }

    git tag -a $tag -m "Clipster $tag"

    Write-Host ""
    Write-Host "Created tag $tag on $(git rev-parse --short HEAD)." -ForegroundColor Green
    Write-Host "Push to trigger the release workflow:" -ForegroundColor Cyan
    Write-Host "  git push origin main"
    Write-Host "  git push origin $tag"
}
finally {
    Pop-Location
}
