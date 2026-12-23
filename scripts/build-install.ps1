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

# PID of the sync daemon $Bin would stop, or $null: `sync --status` reads it
# from <store>\LOCK.pid (or LOCK); the files are read directly when the status
# has no PID but names the store (through its log file).
function Get-DaemonPid([string]$Bin) {
    try {
        $status = (& $Bin sync --status 2>$null | Out-String) | ConvertFrom-Json
    } catch {
        return $null
    }
    $daemon = if ($status.data) { $status.data.daemon } else { $status.daemon }
    if ($daemon -and $daemon.pid) { return [int]$daemon.pid }
    $log = if ($status.data) { $status.data.log_file } else { $status.log_file }
    if ($log) {
        $store = Split-Path -Parent $log
        foreach ($name in @("LOCK.pid", "LOCK")) {
            try {
                $text = Get-Content -Raw -ErrorAction Stop (Join-Path $store $name)
                if ($text -match '^\s*(pid=)?(\d+)') { return [int]$Matches[2] }
            } catch {
                # LOCK is unreadable while held on Windows; try the next one.
            }
        }
    }
    return $null
}

# Full command line of process $Id, or $null (Win32_Process on Windows,
# `ps` elsewhere so the helpers can be tested on every CI runner).
function Get-ProcessCommandLine([int]$Id) {
    if ($IsWindows -or $env:OS -eq "Windows_NT") {
        return (Get-CimInstance Win32_Process -Filter "ProcessId = $Id" -ErrorAction SilentlyContinue).CommandLine
    }
    $line = (& ps -o args= -p $Id 2>$null | Out-String).Trim()
    if ($line) { return $line }
    return $null
}

# Arguments that start the daemon again the way it was running: --verbose,
# --config, --store, --connectors and --allow-broken from its command line
# (never --clear*). Falls back to `sync start --daemon`.
function Get-DaemonRestartArgs([string]$CommandLine) {
    $fallback = @("sync", "start", "--daemon")
    if (-not $CommandLine) { return $fallback }
    $tokens = [regex]::Matches($CommandLine, '"([^"]*)"|(\S+)') | ForEach-Object {
        if ($_.Groups[1].Success) { $_.Groups[1].Value } else { $_.Groups[2].Value }
    }
    if (-not ($tokens -contains "sync")) { return $fallback }
    $globals = @()
    $connectors = @()
    $allowBroken = $false
    for ($i = 1; $i -lt $tokens.Count; $i++) {
        $t = $tokens[$i]
        switch -regex ($t) {
            '^(--verbose|-v)$' { $globals += "--verbose" }
            '^--(config|store)$' {
                if ($i + 1 -lt $tokens.Count) { $globals += $t; $globals += $tokens[++$i] }
            }
            '^--(config|store)=' { $globals += ($t -split '=', 2) }
            '^--allow-broken$' { $allowBroken = $true }
            '^--connectors$' {
                if ($i + 1 -lt $tokens.Count) { $connectors += $tokens[++$i] }
            }
            '^--connectors=' { $connectors += ($t -split '=', 2)[1] }
        }
    }
    $out = $globals + $fallback
    if ($connectors.Count -gt 0) { $out += @("--connectors", ($connectors -join ",")) }
    if ($allowBroken) { $out += "--allow-broken" }
    return $out
}

# Stop a running sync daemon right before replacing the binary, and
# remember to start it again afterwards, with the arguments it was running
# with.
$DaemonWasRunning = $false
$RestartArgs = @("sync", "start", "--daemon")
if (Test-Path $Dest) {
    try {
        $commandLine = $null
        $daemonPid = Get-DaemonPid $Dest
        if ($daemonPid) {
            $commandLine = Get-ProcessCommandLine $daemonPid
        }
        $out = & $Dest sync --stop 2>&1 | Out-String
        if ($out -match "Sync daemon stopped") {
            $DaemonWasRunning = $true
            $RestartArgs = Get-DaemonRestartArgs $commandLine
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
    Write-Host "    $BinName $($RestartArgs -join ' ')"
    & $Dest @RestartArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "Could not restart the sync daemon; run ``void sync start --daemon``."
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
