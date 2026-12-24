# Tests the Windows client against a running server, without WinFsp and without
# administrator rights: pairing, the control pipe, and files that are uploaded and
# read back through the functions that WinFsp calls.
#
#   dyskova-server pair USER                         (on the server, shows a code)
#   scripts\test-windows.ps1 -Server HOST:PORT -Code CODE [-Transport tcp]
#
# The user needs exactly one disk with 100 MB of free space. A file "large-NUMBER.bin"
# is written there.
param(
    [Parameter(Mandatory)] [string] $Server,
    [Parameter(Mandatory)] [string] $Code,
    [string] $Transport = 'quic'
)
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
cargo build --locked -p dyskova-client
if ($LASTEXITCODE) { exit 1 }
$exe = (Resolve-Path (Join-Path $target 'debug\dyskova.exe')).Path
$data = Join-Path ([IO.Path]::GetTempPath()) "dyskova-test-$PID"
$failed = 0
function Check([string] $what, [bool] $good, $details) {
    if ($good) { "  ok: $what" } else { "  FAILED: $what"; "$details"; $script:failed = 1 }
}
function Invoke-Client { & $exe --data-dir $data @args }

Invoke-Client pair $Server $Code --name windows-test --transport $Transport
Check 'device is paired' ($LASTEXITCODE -eq 0)
$service = Start-Process $exe "--data-dir `"$data`" run" -PassThru -WindowStyle Hidden `
    -RedirectStandardError "$data.log"
try {
    foreach ($i in 1..50) {
        Start-Sleep -Milliseconds 200
        $null = Invoke-Client status --json
        if ($LASTEXITCODE -eq 0) { break }
    }
    Check 'service answers on its pipe' ($LASTEXITCODE -eq 0) (Get-Content "$data.log" -Raw)
    $disks = @(Invoke-Client disks)
    Check 'server lists the disk' ($disks.Count -eq 1) $disks
    if (-not (Test-Path 'HKLM:\SOFTWARE\WOW6432Node\WinFsp')) {
        $null = Invoke-Client mount add ($disks[0] -split "`t")[0] 'Y:' --cache 64M
        Start-Sleep 1
        $status = (Invoke-Client status) -join "`n"
        Check 'missing WinFsp is reported' ($status -match 'WinFsp is not installed') $status
    }
    $env:DYSKOVA_TEST_DATA = $data
    cargo test --locked -p dyskova-client -- --ignored a_server_keeps_the_files
    Check 'files are uploaded, evicted and read back' ($LASTEXITCODE -eq 0)
} finally {
    Remove-Item Env:DYSKOVA_TEST_DATA -ErrorAction SilentlyContinue
    if (-not $service.HasExited) { Stop-Process -Id $service.Id -Confirm:$false; $service.WaitForExit() }
    Remove-Item -Recurse -Force $data, "$data.log" -ErrorAction SilentlyContinue
}
if ($failed) { exit 1 }
'PASS windows client'
