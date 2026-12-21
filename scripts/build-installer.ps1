<#
.SYNOPSIS
    Build VeilLock Windows release binary, NSIS installer, portable zip, and SHA256SUMS.txt.
.EXAMPLE
    .\scripts\build-installer.ps1
    .\scripts\build-installer.ps1 -SkipBuild
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [switch]$SkipBuild,
    [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $RepoRoot

try {
    # 1. Resolve version from parameter or Cargo.toml
    if ([string]::IsNullOrWhiteSpace($Version)) {
        $cargoToml = Get-Content -Path (Join-Path $RepoRoot "Cargo.toml") -Raw -Encoding UTF8
        if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
            $Version = $Matches[1].Trim()
        } else {
            throw "Failed to parse version from Cargo.toml"
        }
    }
    $cleanVersion = $Version.TrimStart('v', 'V')
    $coreVersion = ($cleanVersion -split '[-+]')[0]
    if ($coreVersion -notmatch '^\d+\.\d+\.\d+$') {
        throw "Invalid version format: $Version (expected SemVer, e.g. 0.2.0)"
    }
    $versionQuad = "$coreVersion.0"
    Write-Host "==> Target version: $cleanVersion (VIProductVersion=$versionQuad)" -ForegroundColor Cyan

    # 2. Build release binary
    if (-not $SkipBuild) {
        Write-Host "==> Running cargo build --release ..." -ForegroundColor Cyan
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed (exit code $LASTEXITCODE)"
        }
    }

    $exePath = Join-Path $RepoRoot "target\release\veillock.exe"
    if (-not (Test-Path -LiteralPath $exePath)) {
        throw "Release binary not found: $exePath"
    }

    # 3. Locate NSIS makensis.exe
    $makensis = $null
    $cmd = Get-Command makensis -ErrorAction SilentlyContinue
    if ($cmd) {
        $makensis = $cmd.Source
    } else {
        $candidates = @(
            "C:\Program Files (x86)\NSIS\makensis.exe",
            "C:\Program Files\NSIS\makensis.exe"
        )
        foreach ($c in $candidates) {
            if (Test-Path -LiteralPath $c) {
                $makensis = $c
                break
            }
        }
    }
    if (-not $makensis) {
        throw "NSIS (makensis.exe) not found. Install NSIS 3.x or add it to PATH."
    }
    Write-Host "==> Using NSIS: $makensis" -ForegroundColor Cyan

    # 4. Prepare output directory and build installer
    $distPath = Join-Path $RepoRoot $OutDir
    if (-not (Test-Path -LiteralPath $distPath)) {
        New-Item -ItemType Directory -Path $distPath -Force | Out-Null
    }

    $setupName = "VeilLock-Setup-$cleanVersion-x64.exe"
    $setupOut = Join-Path $distPath $setupName
    $nsiScript = Join-Path $RepoRoot "installer\veillock.nsi"

    Write-Host "==> Building installer: $setupName ..." -ForegroundColor Cyan
    & $makensis `
        "/V3" `
        "/INPUTCHARSET" "UTF8" `
        "/DAPP_VERSION=$cleanVersion" `
        "/DAPP_VERSION_QUAD=$versionQuad" `
        "/DEXE_PATH=$exePath" `
        "/DOUT_FILE=$setupOut" `
        $nsiScript
    if ($LASTEXITCODE -ne 0) {
        throw "makensis failed (exit code $LASTEXITCODE)"
    }
    if (-not (Test-Path -LiteralPath $setupOut)) {
        throw "Installer output missing: $setupOut"
    }

    # 5. Package portable zip
    $portableName = "VeilLock-$cleanVersion-windows-x64-portable.zip"
    $portableOut = Join-Path $distPath $portableName
    $stagingDir = Join-Path $distPath "_portable_staging"
    if (Test-Path -LiteralPath $stagingDir) {
        Remove-Item -LiteralPath $stagingDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $stagingDir -Force | Out-Null
    Copy-Item -LiteralPath $exePath -Destination (Join-Path $stagingDir "veillock.exe")
    $readmePath = Join-Path $RepoRoot "README.md"
    if (Test-Path -LiteralPath $readmePath) {
        Copy-Item -LiteralPath $readmePath -Destination (Join-Path $stagingDir "README.md")
    }
    if (Test-Path -LiteralPath $portableOut) {
        Remove-Item -LiteralPath $portableOut -Force
    }
    Write-Host "==> Packaging portable archive: $portableName ..." -ForegroundColor Cyan
    Compress-Archive -Path (Join-Path $stagingDir "*") -DestinationPath $portableOut -CompressionLevel Optimal
    Remove-Item -LiteralPath $stagingDir -Recurse -Force

    # 6. Generate SHA256SUMS.txt (matches src/updater.rs::find_expected_sha256)
    $checksumsPath = Join-Path $distPath "SHA256SUMS.txt"
    $artifacts = @($setupOut, $portableOut)
    $lines = foreach ($file in $artifacts) {
        $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        $leaf = Split-Path -Leaf $file
        "$hash  $leaf"
    }
    [System.IO.File]::WriteAllLines(
        $checksumsPath,
        $lines,
        (New-Object System.Text.UTF8Encoding($false))
    )

    Write-Host ""
    Write-Host "==> Packaging completed. Artifacts:" -ForegroundColor Green
    Get-ChildItem -LiteralPath $distPath | Select-Object Name, Length | Format-Table -AutoSize
    Write-Host "==> SHA256SUMS.txt:" -ForegroundColor Green
    Get-Content -LiteralPath $checksumsPath
} finally {
    Pop-Location
}
