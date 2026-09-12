#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Version management for Fold backend

.EXAMPLE
    .\version.ps1 0.2.0                    # Update version only
    .\version.ps1 0.2.0 -Build             # Update + build Docker (optimized)
    .\version.ps1 0.2.0 -Build -Buildkit   # Update + build with BuildKit cache mounts (fastest)
    .\version.ps1 0.2.0 -All               # Update + build + tag + push
#>

param(
    [Parameter(Mandatory=$true, Position=0)]
    [string]$Version,
    [switch]$Build,
    [switch]$Tag,
    [switch]$Push,
    [switch]$All
)

$ErrorActionPreference = "Stop"
$ROOT = $PSScriptRoot

if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$') {
    Write-Error "Invalid version format. Use semver: X.Y.Z or X.Y.Z-prerelease"
    exit 1
}

Write-Host "`n=== Fold Backend Version: $Version ===" -ForegroundColor Cyan

# Update Cargo.toml
Write-Host "Updating Cargo.toml..." -ForegroundColor Green
$cargoPath = Join-Path $ROOT "Cargo.toml"
$cargoContent = Get-Content $cargoPath -Raw
$cargoContent = $cargoContent -replace '(?m)^(version\s*=\s*")[^"]+(")', "`${1}$Version`${2}"
Set-Content $cargoPath $cargoContent -NoNewline
Write-Host "  workspace.package.version = `"$Version`""

# Refresh Cargo.lock so the bump commit carries it. Without this every
# release left the lock drifted and someone synced it by hand later
# (happened at 0.5.55 and 0.5.57). --workspace touches only member
# versions, never external dependencies.
Write-Host "Refreshing Cargo.lock..." -ForegroundColor Green
Push-Location $ROOT
cargo update --workspace --quiet
$lockExit = $LASTEXITCODE
Pop-Location
if ($lockExit -ne 0) { Write-Error "cargo update --workspace failed"; exit 1 }

# Build
if ($Build -or $All) {
    Write-Host "`nBuilding Docker image (with cargo-chef caching)..." -ForegroundColor Yellow
    docker buildx build --platform linux/amd64 `
        -t "ghcr.io/1p-dev/fold-community:$Version" `
        -t "ghcr.io/1p-dev/fold-community:latest" `
        $ROOT
    if ($LASTEXITCODE -ne 0) { exit 1 }
    Write-Host "Build complete!" -ForegroundColor Green
}

# Push
if ($Push -or $All) {
    Write-Host "`nPushing to GHCR..." -ForegroundColor Yellow
    docker push "ghcr.io/1p-dev/fold-community:$Version"
    docker push "ghcr.io/1p-dev/fold-community:latest"
    if ($LASTEXITCODE -ne 0) { exit 1 }
}

# Tag
if ($Tag -or $All) {
    Write-Host "`nGit commit and tag..." -ForegroundColor Yellow
    git -C $ROOT add Cargo.toml Cargo.lock
    git -C $ROOT commit -m "chore: bump version to $Version"
    git -C $ROOT tag -a "v$Version" -m "Release v$Version"
    Write-Host "Created tag v$Version" -ForegroundColor Green
    Write-Host "Push with: git push origin v$Version" -ForegroundColor Yellow
}

Write-Host "`nDone!" -ForegroundColor Green
