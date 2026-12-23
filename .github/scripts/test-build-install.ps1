# Tests the helper functions of scripts/build-install.ps1 without building or
# installing anything: the functions are loaded from the script's AST, so its
# top-level install steps never run. Exits non-zero on the first failure.
$ErrorActionPreference = "Stop"
$script = Join-Path $PSScriptRoot "../../scripts/build-install.ps1"
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path $script), [ref]$tokens, [ref]$errors)
if ($errors.Count) { $errors | ForEach-Object { Write-Error $_.Message }; exit 1 }
$ast.FindAll({ $args[0] -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $true) |
    ForEach-Object { Invoke-Expression $_.Extent.Text }

$failed = 0
function Check([string]$Name, $Got, $Want) {
    if (($Got -join "|") -eq ($Want -join "|")) { Write-Host "ok   $Name" }
    else { Write-Host "FAIL ${Name}: got [$($Got -join ' ')] want [$($Want -join ' ')]"; $script:failed++ }
}

# Restart arguments rebuilt from a daemon command line.
Check "no command line" (Get-DaemonRestartArgs "") @("sync", "start", "--daemon")
Check "not a void sync" (Get-DaemonRestartArgs "C:\bin\other.exe --foo") @("sync", "start", "--daemon")
Check "all kept options" (Get-DaemonRestartArgs '"C:\Program Files\void.exe" --verbose --config "C:\My Cfg\config.toml" sync --daemon-inner --connectors slack --connectors gmail --allow-broken --clear') @("--verbose", "--config", "C:\My Cfg\config.toml", "sync", "start", "--daemon", "--connectors", "slack,gmail", "--allow-broken")
Check "equals forms" (Get-DaemonRestartArgs 'void --store=D:\s sync --daemon-inner --connectors=wa') @("--store", "D:\s", "sync", "start", "--daemon", "--connectors", "wa")

# Daemon PID from `sync --status`, then from LOCK.pid next to the log file.
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("void-bi-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path (Join-Path $tmp "store") | Out-Null
Set-Content -NoNewline -Path (Join-Path $tmp "store/LOCK.pid") -Value "pid=4242"
$log = (Join-Path $tmp "store/void-sync.log") -replace '\\', '\\'
Set-Content -Path (Join-Path $tmp "with-pid.ps1") -Value 'Write-Output ''{"data":{"daemon":{"running":true,"pid":777}},"error":null}'''
Set-Content -Path (Join-Path $tmp "sidecar.ps1") -Value ("Write-Output '{""data"":{""daemon"":{""running"":true},""log_file"":""" + $log + """},""error"":null}'")
Check "pid from status" (Get-DaemonPid (Join-Path $tmp "with-pid.ps1")) @(777)
Check "pid from LOCK.pid" (Get-DaemonPid (Join-Path $tmp "sidecar.ps1")) @(4242)
Check "no binary" (Get-DaemonPid (Join-Path $tmp "missing.ps1")) @()

# Command line of a live process (Win32_Process on Windows, ps elsewhere).
$marker = "void-bi-marker-" + [guid]::NewGuid().ToString("N")
$exe = (Get-Process -Id $PID).Path
$child = Start-Process -FilePath $exe -ArgumentList @("-NoProfile", "-Command", "Start-Sleep -Seconds 60 # $marker") -PassThru
try {
    $line = $null
    for ($i = 0; $i -lt 50 -and -not $line; $i++) { Start-Sleep -Milliseconds 100; $line = Get-ProcessCommandLine $child.Id }
    Check "command line of a live process" ([bool]($line -and $line.Contains($marker))) @($true)
} finally {
    Stop-Process -Id $child.Id -Force -ErrorAction SilentlyContinue
}
Check "command line of a dead process" (Get-ProcessCommandLine 999999) @()

Remove-Item -Recurse -Force $tmp
if ($failed) { Write-Host "$failed check(s) failed"; exit 1 }
# `ps` on a dead PID left $LASTEXITCODE at 1, which the CI shell would report.
exit 0
