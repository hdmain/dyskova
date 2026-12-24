# Lets Windows Installer read an .msi without installing anything, and without administrator
# rights: are all conditions valid, and do the steps that start programs work?
#   scripts/check-msi.ps1 FILE.msi [-Programs FOLDER]
# FOLDER holds dyskova.exe and dyskova-tray.exe; then the steps Quit and Forget really run,
# with an empty data folder.
param([Parameter(Mandatory)][string] $Msi, [string] $Programs)
$ErrorActionPreference = 'Stop'
$installer = New-Object -ComObject WindowsInstaller.Installer
function Call($object, $name, $kind, $values) {
    $object.GetType().InvokeMember($name, $kind, $null, $object, [object[]] $values)
}
function Read-Rows($database, $sql, [int] $columns) {
    $view = Call $database OpenView InvokeMethod @($sql)
    $null = Call $view Execute InvokeMethod $null
    while ($row = Call $view Fetch InvokeMethod $null) {
        , @(foreach ($i in 1..$columns) { Call $row StringData GetProperty @([int] $i) })
    }
}
$null = Call $installer UILevel SetProperty @(2)
$local = $env:LOCALAPPDATA
$failed = 0
# 1: ignore the state of this computer, so an installed version does not matter.
$session = Call $installer OpenPackage InvokeMethod @((Resolve-Path $Msi).Path, 1)
try {
    $database = Call $session Database GetProperty $null
    foreach ($table in 'InstallUISequence', 'InstallExecuteSequence') {
        foreach ($row in Read-Rows $database "SELECT ``Action``, ``Condition`` FROM ``$table``" 2) {
            if (-not $row[1]) { continue }
            # 0 is false, 1 is true, 2 is empty, 3 is an error.
            $result = Call $session EvaluateCondition InvokeMethod @($row[1])
            if ($result -gt 1) { $failed++; "  FAILED: $table, $($row[0]): $($row[1])" }
            else { "  ok: $table, $($row[0]): $($row[1]) is $([bool] $result)" }
        }
    }
    foreach ($step in 'CostInitialize', 'FileCost', 'CostFinalize') {
        if ((Call $session DoAction InvokeMethod @($step)) -ne 1) { $failed++; "  FAILED: $step" }
    }
    "  ok: it goes to $(Call $session Property GetProperty @('INSTALLDIR'))"
    if ($Programs) {
        $env:LOCALAPPDATA = Join-Path $env:TEMP "dyskova-msi-$PID"
        $null = New-Item -ItemType Directory $env:LOCALAPPDATA
        # A session of the first kind never starts programs.
        $session = $database = $null; [GC]::Collect(); [GC]::WaitForPendingFinalizers()
        $session = Call $installer OpenPackage InvokeMethod @((Resolve-Path $Msi).Path, 0)
        foreach ($step in 'CostInitialize', 'FileCost', 'CostFinalize') {
            $null = Call $session DoAction InvokeMethod @($step)
        }
        $null = Call $session Property SetProperty @('INSTALLDIR', "$((Resolve-Path $Programs).Path)\")
        foreach ($step in 'Quit', 'Forget') {
            $result = Call $session DoAction InvokeMethod @($step)
            if ($result -ne 1) { $failed++; "  FAILED: $step returned $result" } else { "  ok: $step runs" }
        }
        Remove-Item -Recurse -Force $env:LOCALAPPDATA
    }
} finally {
    $env:LOCALAPPDATA = $local
    $session = $database = $null
    [GC]::Collect(); [GC]::WaitForPendingFinalizers()
}
if ($failed) { "$failed failed"; exit 1 }
'PASS installer read by Windows'
