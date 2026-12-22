param(
    [string]$InstallDir = "$HOME\bin",
    [switch]$SkipChecks
)

$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
# Build from the workspace root whatever the caller's working directory.
Set-Location (Join-Path $ScriptDir "..")
$BinName = "void.exe"
$Dest = Join-Path $InstallDir $BinName

if (-not $SkipChecks) {
    Write-Host "==> Running pre-flight checks (fmt/clippy/test)..."
    & (Join-Path $ScriptDir "check.ps1")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
    Write-Host "==> Skipping pre-flight checks (-SkipChecks)"
}

Write-Host "==> Building release binary..."
cargo build --release --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# Honour CARGO_TARGET_DIR / build.target-dir instead of assuming .\target.
$TargetDir = (cargo metadata --no-deps --format-version 1 --locked | ConvertFrom-Json).target_directory
$Src = Join-Path (Join-Path $TargetDir "release") $BinName

# Check the build output before touching anything that is running.
if (-not (Test-Path $Src)) {
    throw "Error: release binary not found at $Src"
}

New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

# Stage the new binary next to the destination first.
$TmpDest = Join-Path $InstallDir ".$($BinName).tmp.$PID"
Copy-Item $Src $TmpDest -Force

# Stop a running sync daemon right before replacing the binary, and
# remember to start it again afterwards.
$DaemonWasRunning = $false
if (Test-Path $Dest) {
    try {
        $out = & $Dest sync --stop 2>&1 | Out-String
        if ($out -match "Sync daemon stopped") {
            $DaemonWasRunning = $true
            Write-Host "==> Stopped running sync daemon"
        }
    } catch {
        # Best effort only.
    }
}

Move-Item $TmpDest $Dest -Force

Write-Host "==> Installed $BinName -> $Dest"

if ($DaemonWasRunning) {
    Write-Host "==> Restarting sync daemon..."
    & $Dest sync --daemon
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "Could not restart the sync daemon; run ``void sync --daemon``."
    }
}

Write-Host "==> Running post-install health check..."
# The install succeeded; an unhealthy connection is reported, not fatal.
& $Dest doctor --non-interactive
if ($LASTEXITCODE -ne 0) {
    Write-Warning "``void doctor`` reported issues (see above). The binary is installed."
}

# Check PATH.
$pathEntries = ($env:PATH -split ';') | ForEach-Object { $_.TrimEnd('\') }
$normalizedInstall = $InstallDir.TrimEnd('\')
if (-not ($pathEntries -contains $normalizedInstall)) {
    Write-Host ""
    Write-Host "Warning: $InstallDir is not on your PATH."
    Write-Host "Add it in System Properties -> Environment Variables -> Path"
}
