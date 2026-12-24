# Tests the Windows client on a real Windows against a running server: two clients of the
# same account, each with its own folder. Needs no administrator and leaves nothing behind.
#
#   dyskova-server pair USER                         (on the server, twice, shows a code)
#   scripts\test-windows.ps1 -Server HOST:PORT -Codes CODE1,CODE2 [-Transport tcp]
#       [-StopServer COMMAND -StartServer COMMAND]   (also tests a lost connection)
#
# The user needs exactly one empty disk with 1 GB of free space.
param(
    [Parameter(Mandatory)] [string] $Server,
    [Parameter(Mandatory)] [string[]] $Codes,
    [string] $Transport = 'quic',
    [string] $StopServer,
    [string] $StartServer,
    [string] $Exe,
    # Length of the part with random changes, and its random numbers.
    [int] $Seconds = 60,
    [int] $Seed = 1,
    [switch] $RandomOnly,
    [switch] $Keep
)
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')
if (-not $Exe) {
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    cargo build --locked -p dyskova-client
    if ($LASTEXITCODE) { exit 1 }
    $Exe = Join-Path $target 'debug\dyskova.exe'
}
$Exe = (Resolve-Path $Exe).Path
$base = Join-Path $env:LOCALAPPDATA "Temp\dyskova-test-$PID"
$null = New-Item -ItemType Directory $base
$A = "$base\a"; $B = "$base\b"
$script:failed = 0
$script:passed = 0
$running = @{}

function Check([string] $what, $good, $details) {
    if ($good) { "  ok: $what"; $script:passed++ } else { "  FAILED: $what"; "$details"; $script:failed++ }
}
function Step([string] $name) { "== $name" }
function Client([string] $folder) { & $Exe --data-dir "$folder-data" @args }
function Start-Client([string] $folder) {
    $running[$folder] = Start-Process $Exe "--data-dir `"$folder-data`" run" -PassThru -WindowStyle Hidden `
        -RedirectStandardError "$folder-$([DateTime]::Now.Ticks).log"
    foreach ($i in 1..100) {
        Start-Sleep -Milliseconds 100
        $null = cmd /c "`"$Exe`" --data-dir `"$folder-data`" status 2>&1"
        if ($LASTEXITCODE -eq 0) { return }
    }
    throw 'the client does not start'
}
function Stop-Client([string] $folder) {
    if ($running[$folder] -and -not $running[$folder].HasExited) {
        $running[$folder].Kill(); $running[$folder].WaitForExit()
    }
}
function Wait-For([scriptblock] $what, [int] $seconds = 30) {
    $end = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $end) {
        if (& $what) { return $true }
        Start-Sleep -Milliseconds 200
    }
    return $false
}
function Hash([string] $path, [int] $attempts = 10) {
    # A file can be locked for a moment while it changes, or by a virus scanner.
    foreach ($attempt in 1..$attempts) {
        try { return (Get-FileHash $path -ErrorAction Stop).Hash } catch { $why = "ERROR $_" }
        "  note: attempt $attempt, $why" | Out-Host
        Start-Sleep -Milliseconds 200
    }
    $why
}
$random = [Random]::new(7)
function New-Data([string] $path, [int] $size) {
    $bytes = [byte[]]::new($size); $random.NextBytes($bytes)
    [IO.File]::WriteAllBytes($path, $bytes)
}
# Attributes of the state that Explorer shows.
function Is-Online([string] $path) { ([int][IO.File]::GetAttributes($path) -band 0x400000) -ne 0 }
function Local-Size([string] $folder) { ((Client $folder status --json | ConvertFrom-Json) | Select-Object -First 1).stats.cache_used }
# What Explorer shows as "sync pending".
Add-Type -Namespace Dyskova -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindFirstFileW(string name, byte[] data);
[DllImport("kernel32.dll")] public static extern bool FindClose(IntPtr handle);
[DllImport("cldapi.dll")] public static extern uint CfGetPlaceholderStateFromAttributeTag(uint attributes, uint tag);
'@
function Is-Synced([string] $path) {
    $data = [byte[]]::new(592)
    $null = [Dyskova.Native]::FindClose([Dyskova.Native]::FindFirstFileW($path, $data))
    $state = [Dyskova.Native]::CfGetPlaceholderStateFromAttributeTag([BitConverter]::ToUInt32($data, 0), [BitConverter]::ToUInt32($data, 36))
    ($state -band 8) -ne 0
}
function Not-Synced {
    @(foreach ($folder in $A, $B) {
        @($folder) + @(Get-ChildItem $folder -Recurse -Force | ForEach-Object FullName) |
            Where-Object { -not (Is-Synced $_) }
    })
}
# Names, sizes and checksums of everything in a folder.
function List([string] $folder, [switch] $content) {
    Get-ChildItem $folder -Recurse -Force | Sort-Object FullName | ForEach-Object {
        $name = $_.FullName.Substring($folder.Length)
        if ($_.PSIsContainer) { "$name\" }
        elseif ($content) { "$name $($_.Length) $(Hash $_.FullName)" }
        else { "$name $($_.Length)" }
    }
}
function Sync {
    foreach ($folder in $A, $B) {
        $out = cmd /c "`"$Exe`" --data-dir `"$folder-data`" flush --timeout 60 2>&1"
        if ($LASTEXITCODE) { "  FAILED: flush $folder $out"; $script:failed++ }
    }
}
# Both folders must show the same, first as names and then as content.
function Check-Same([string] $what) {
    Sync
    $same = Wait-For { "$(List $A)" -eq "$(List $B)" }
    if ($same) { $same = Wait-For { "$(List $A -content)" -eq "$(List $B -content)" } 20 }
    $details = if (-not $same) {
        Compare-Object @(List $A -content) @(List $B -content) | Out-String
    }
    Check $what $same $details
    if (-not (Wait-For { -not (Not-Synced) } 15)) {
        Check "$what, nothing is shown as pending" $false ((Not-Synced | Select-Object -First 20) -join "`n")
    }
}

try {
    Step 'start'
    foreach ($i in 0, 1) {
        $folder = ($A, $B)[$i]
        $null = Client $folder pair $Server $Codes[$i] --name "windows-$i" --transport $Transport
        if ($LASTEXITCODE) { throw 'pairing failed' }
        $disk = @(Client $folder disks)
        if ($disk.Count -ne 1) { throw "one disk expected: $disk" }
        $disk = ($disk[0] -split "`t")[0]
        Start-Client $folder
        $null = Client $folder mount add $disk $folder --cache 256M
        if ($LASTEXITCODE) { throw 'the folder cannot be created' }
    }

    if (-not $RandomOnly) {
    Step 'listing and download on open'
    $null = New-Item -ItemType Directory "$A\docs\deep\Zażółć gęślą"
    New-Data "$A\big.bin" (10MB + 77)
    New-Data "$A\docs\deep\Zażółć gęślą\jaźń.bin" 5000
    [IO.File]::WriteAllText("$A\docs\note.txt", 'first')
    $null = New-Item "$A\empty.txt"
    [IO.File]::WriteAllBytes("$A\zeros.bin", [byte[]]::new(6MB))
    Sync
    $listed = Wait-For { "$(List $A)" -eq "$(List $B)" }
    Check 'all files are listed on the other device' $listed "$(List $A)`n$(List $B)"
    Check 'their content is only online' ((Is-Online "$B\big.bin") -and (Local-Size $B) -eq 0) (Local-Size $B)
    $sum = Hash "$A\big.bin"
    Check 'opening a file downloads it' ((Hash "$B\big.bin") -eq $sum) (Hash "$B\big.bin")
    Check 'it is available locally then' (-not (Is-Online "$B\big.bin"))
    Check-Same 'everything has the same content'

    Step 'changes'
    [IO.File]::AppendAllText("$B\docs\note.txt", ' and more')
    $f = [IO.File]::Open("$B\zeros.bin", 'Open', 'ReadWrite'); $f.Position = 5MB; $f.WriteByte(1); $f.Close()
    Check-Same 'an edit and an append reach the other device'
    Check 'the append is complete' ([IO.File]::ReadAllText("$A\docs\note.txt") -eq 'first and more')
    $null = Client $B drop-cache
    Check 'space can be freed' ((Is-Online "$B\big.bin") -and (Is-Online "$B\zeros.bin")) (Client $B status)
    [IO.File]::AppendAllText("$B\big.bin", 'tail')
    $f = [IO.File]::Open("$B\zeros.bin", 'Open', 'Write'); $f.Position = 1MB; $f.WriteByte(2); $f.Close()
    Check-Same 'files that were only online can be changed'
    $time = [IO.File]::GetLastWriteTimeUtc("$A\docs\note.txt")
    [IO.File]::WriteAllText("$A\docs\note.txt", 'FIRST and more')
    [IO.File]::SetLastWriteTimeUtc("$A\docs\note.txt", $time)
    Check-Same 'a change that hides behind size and time is found'
    Check 'it is the new content' ([IO.File]::ReadAllText("$B\docs\note.txt") -ceq 'FIRST and more')
    # Editors write a new file and then exchange the names.
    [IO.File]::WriteAllText("$A\docs\~WRD1.tmp", 'saved by an editor')
    [IO.File]::Replace("$A\docs\~WRD1.tmp", "$A\docs\note.txt", "$A\docs\~WRL1.tmp")
    Remove-Item "$A\docs\~WRL1.tmp"
    Check-Same 'saving through a temporary file works'
    Check 'only the saved file is left' ((Get-ChildItem "$B\docs" -File).Count -eq 1 -and `
        [IO.File]::ReadAllText("$B\docs\note.txt") -eq 'saved by an editor') (List "$B\docs")

    Step 'renames, moves and deletions'
    $id = (Hash "$A\big.bin")
    Rename-Item "$A\big.bin" 'large.bin'
    Move-Item "$A\docs\deep" "$A\moved"
    Move-Item "$A\zeros.bin" "$A\moved\zeros.bin"
    Check-Same 'renames and moves'
    Check 'the renamed file is the same' ((Hash "$B\large.bin") -eq $id)
    Check 'moved files are where they belong' ((Test-Path "$B\moved\Zażółć gęślą\jaźń.bin") -and `
        -not (Test-Path "$B\docs\deep") -and (Test-Path "$B\moved\zeros.bin"))
    Rename-Item "$B\large.bin" 'x.tmp'; Rename-Item "$B\empty.txt" 'large.bin'; Rename-Item "$B\x.tmp" 'empty.txt'
    Check-Same 'two files exchange their names'
    Check 'their content went along' ((Hash "$A\empty.txt") -eq $id -and (Get-Item "$A\large.bin").Length -eq 0)
    Rename-Item "$B\empty.txt" 'EMPTY.txt'
    $case = Wait-For { (Get-ChildItem $A).Name -ccontains 'EMPTY.txt' }
    Check 'a name changes only its case' $case (List $A)
    Remove-Item "$B\large.bin"
    Remove-Item -Recurse "$B\moved"
    Check-Same 'deletions'
    Check 'they are gone' (-not (Test-Path "$A\moved") -and -not (Test-Path "$A\large.bin")) (List $A)
    Check 'and in the trash' ("$(Client $A trash list $disk)" -match 'large.bin') (Client $A trash list $disk)
    $null = New-Item -ItemType Directory "$A\many"
    foreach ($i in 1..1500) { [IO.File]::WriteAllText("$A\many\$i.txt", "file $i") }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    Sync
    $all = Wait-For { (Test-Path "$B\many") -and [IO.Directory]::GetFiles("$B\many").Count -eq 1500 } 60
    Check "1500 small files, $([int]$clock.Elapsed.TotalSeconds) s" $all
    Check-Same 'their content'
    $clock.Restart()
    Remove-Item -Recurse "$A\many"
    Sync
    $gone = Wait-For { -not (Test-Path "$B\many") } 60
    Check "and their deletion, $([int]$clock.Elapsed.TotalSeconds) s" $gone
    # Longer than most programs can open; only a few commands accept such paths.
    $long = 'long\' + ((1..6 | ForEach-Object { "$_" * 60 }) -join '\')
    cmd /c "mkdir `"\\?\$A\$long`" && echo deep> `"\\?\$A\$long\file.txt`""
    Sync
    $deep = Wait-For { (cmd /c "type `"\\?\$B\$long\file.txt`" 2>nul") -eq 'deep' }
    Check 'a path of more than 260 characters' $deep (Client $B status)
    cmd /c "rmdir /s /q `"\\?\$A\long`""
    Sync
    $gone = Wait-For { -not (Test-Path "$B\long") }
    Check 'and its deletion' $gone

    $null = New-Item -ItemType Directory "$A\New folder"
    Rename-Item "$A\New folder" 'photos'
    [IO.File]::WriteAllText("$A\photos\1.txt", 'one')
    $null = New-Item -ItemType Directory "$A\photos\New folder"
    Rename-Item "$A\photos\New folder" 'summer'
    Check-Same 'new folders with another name'
    Move-Item "$B\photos\summer" "$B\summer"
    Check-Same 'a moved folder'
    Check 'folders are not shown as pending' (-not (Not-Synced)) ((Not-Synced) -join "`n")

    Step 'changes while the client does not run'
    New-Data "$A\offline-edit.bin" 5MB; New-Data "$A\offline-gone.bin" 1000; New-Data "$A\offline-name.bin" 9000
    $null = New-Item -ItemType Directory "$A\folder\sub"; New-Data "$A\folder\sub\inside.bin" 3000
    Check-Same 'before'
    Stop-Client $A
    [IO.File]::AppendAllText("$A\offline-edit.bin", 'changed')
    Remove-Item "$A\offline-gone.bin"
    Rename-Item "$A\offline-name.bin" 'offline-renamed.bin'
    Rename-Item "$A\folder" 'folder2'
    New-Data "$A\folder2\offline-new.bin" 20000
    [IO.File]::WriteAllText("$B\from-b.txt", 'written by the other device')
    Start-Client $A
    Check-Same 'they are found at the next start'
    Check 'the names are right' ((Test-Path "$B\offline-renamed.bin") -and -not (Test-Path "$B\offline-gone.bin") `
        -and (Test-Path "$B\folder2\sub\inside.bin") -and -not (Test-Path "$B\folder")) (List $B)

    Step 'the client is killed during an upload'
    Client $A set upload-limit 8M
    New-Data "$A\killed.bin" 60MB
    $sum = Hash "$A\killed.bin"
    Start-Sleep 4
    Stop-Client $A
    Check 'the other device does not see half a file' (-not (Test-Path "$B\killed.bin"))
    Client $A set upload-limit 0
    Start-Client $A
    Check-Same 'the upload is finished after a restart'
    Check 'the content is complete' ((Hash "$B\killed.bin") -eq $sum)
    Client $A set upload-limit 8M
    $f = [IO.File]::Open("$A\killed.bin", 'Open', 'ReadWrite')
    foreach ($i in 0..14) { $f.Position = $i * 4MB; $f.WriteByte($i) }; $f.Close()
    Start-Sleep 3
    Stop-Client $A
    Check 'an interrupted change leaves the old version' ((Hash "$B\killed.bin") -eq $sum)
    Client $A set upload-limit 0
    Start-Client $A
    Check-Same 'the change arrives after a restart'
    Check 'and is not the old version' ((Hash "$B\killed.bin") -ne $sum)

    Step 'conflicts'
    [IO.File]::WriteAllText("$A\both.txt", 'start'); [IO.File]::WriteAllText("$A\edited.txt", 'start')
    Check-Same 'before'
    Stop-Client $A
    [IO.File]::WriteAllText("$A\both.txt", 'version of device a')
    [IO.File]::WriteAllText("$B\both.txt", 'version of b')
    [IO.File]::WriteAllText("$A\edited.txt", 'edited on a')
    Remove-Item "$B\edited.txt"
    [IO.File]::WriteAllText("$A\new.txt", 'new on a')
    [IO.File]::WriteAllText("$B\new.txt", 'new on b')
    $null = New-Item -ItemType Directory "$A\twin", "$B\twin"
    [IO.File]::WriteAllText("$A\twin\a.txt", 'a'); [IO.File]::WriteAllText("$B\twin\b.txt", 'b')
    $null = Client $B flush
    Start-Client $A
    Check-Same 'both devices agree afterwards'
    $texts = Get-ChildItem $A -File -Filter *.txt | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }
    foreach ($t in 'version of device a', 'version of b', 'edited on a', 'new on a', 'new on b') {
        Check "`"$t`" is kept" ($texts -contains $t) $texts
    }
    Check 'a folder that both created is one folder' ((Get-ChildItem "$A\twin").Count -eq 2 -and `
        (Get-ChildItem $A -Directory -Filter twin*).Count -eq 1) (List $A)

    Step 'space on this computer'
    foreach ($i in 1..5) { New-Data "$A\space-$i.bin" 30MB }
    Check-Same 'five files of 30 MB'
    $null = [IO.File]::ReadAllBytes("$B\space-1.bin")
    & attrib.exe +P "$B\space-2.bin"
    $open = [IO.File]::OpenRead("$B\space-3.bin")
    Start-Sleep 2
    $null = Client $B mount cache $disk 70M
    $kept = Wait-For { (Local-Size $B) -le 70MB }
    Check 'the limit is kept' $kept (Client $B status)
    Check 'a pinned file stays' (-not (Is-Online "$B\space-2.bin"))
    Check 'an open file stays' (-not (Is-Online "$B\space-3.bin"))
    $open.Close()
    & attrib.exe +U -P "$B\space-2.bin"
    Check 'Free up space works' (Wait-For { Is-Online "$B\space-2.bin" })
    & attrib.exe -U +P "$B\space-4.bin"
    Check 'Always keep on this device downloads' (Wait-For { -not (Is-Online "$B\space-4.bin") })
    $null = Client $B unpin "$B\space-4.bin"
    Stop-Client $A
    Client $A set upload-limit 1M
    Start-Client $A
    New-Data "$A\waiting.bin" 12MB
    $sum = Hash "$A\waiting.bin"
    $null = Client $A mount cache $disk 32M
    & attrib.exe +U "$A\waiting.bin"
    Start-Sleep 4
    Check 'a file that is not uploaded yet is never removed' `
        (-not (Is-Online "$A\waiting.bin") -and (Hash "$A\waiting.bin") -eq $sum) (Client $A status)
    Client $A set upload-limit 0
    Check-Same 'every file is still complete'
    Check 'the limits hold after reading everything' `
        ((Wait-For { (Local-Size $A) -le 32MB }) -and (Wait-For { (Local-Size $B) -le 70MB })) (Client $A status)

    if ($StopServer) {
        Step 'the server is not reachable'
        $null = Client $B drop-cache
        [IO.File]::WriteAllText("$B\stays.txt", 'local'); Sync
        $null = Wait-For { Test-Path "$A\stays.txt" }
        cmd /c $StopServer
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $result = Hash "$B\space-5.bin" 1
        Check 'opening an online file fails instead of hanging' ($result -match 'ERROR' -and `
            $clock.Elapsed.TotalSeconds -lt 60) "$result after $($clock.Elapsed)"
        Check 'local files work' ([IO.File]::ReadAllText("$B\stays.txt") -eq 'local')
        [IO.File]::WriteAllText("$B\stays.txt", 'changed without a server')
        New-Data "$B\without-server.bin" 5MB
        Rename-Item "$B\space-5.bin" 'space-five.bin'
        Remove-Item "$B\space-1.bin"
        Start-Sleep 3
        Stop-Client $B
        Start-Client $B
        cmd /c $StartServer
        Check-Same 'everything is sent when the server is back'
        Check 'the changes are there' ((Test-Path "$A\space-five.bin") -and -not (Test-Path "$A\space-1.bin") -and `
            [IO.File]::ReadAllText("$A\stays.txt") -eq 'changed without a server') (List $A)
    }

    }
    Step "random changes for $Seconds seconds, seed $Seed"
    # Every content is unique. What nobody overwrote or deleted must still be there.
    $dice = [Random]::new($Seed)
    $alive = @{}; $number = 0; $kills = 0; $log = [Collections.Generic.List[string]]::new()
    function Read-Token([string] $path) { [IO.File]::ReadAllText($path).TrimEnd('.') }
    $null = New-Item -ItemType Directory "$A\random"; Sync
    $null = Wait-For { Test-Path "$B\random" }
    $end = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $end) {
        $root = ($A, $B)[$dice.Next(2)] + '\random'
        if (-not (Test-Path $root)) { break }
        # PowerShell gives up when the client removes a file while it lists the folder.
        try { $all = @(Get-ChildItem $root -Recurse -ErrorAction SilentlyContinue) } catch { continue }
        $dirs = @($root) + @($all | Where-Object PSIsContainer | ForEach-Object FullName)
        $files = @($all | Where-Object { -not $_.PSIsContainer } | ForEach-Object FullName)
        $dir = $dirs[$dice.Next($dirs.Count)]
        $file = if ($files) { $files[$dice.Next($files.Count)] }
        $action = $dice.Next(100)
        $number++
        try {
            if ($action -lt 35 -or -not $file) {
                $path = "$dir\f$($dice.Next(40)).txt"
                if (Test-Path $path) { $gone = Read-Token $path; $alive.Remove($gone) }
                $text = "token-$number"
                $alive[$text] = $path
                [IO.File]::WriteAllText($path, $text.PadRight($dice.Next(12, 3000), '.'))
                $log.Add("$number write $path (was $gone)"); $gone = ''
            } elseif ($action -lt 50) {
                $gone = Read-Token $file
                [IO.File]::Delete($file)
                $alive.Remove($gone); $log.Add("$number delete $file ($gone)"); $gone = ''
            } elseif ($action -lt 80) {
                $to = "$dir\m$number.txt"
                [IO.File]::Move($file, $to); $log.Add("$number move $file $to")
            } elseif ($action -lt 88) {
                $null = New-Item -ItemType Directory "$dir\d$($dice.Next(6))" -ErrorAction SilentlyContinue
                $log.Add("$number mkdir in $dir")
            } elseif ($action -lt 95 -and $dir -ne $root) {
                $to = "$root\r$number"
                [IO.Directory]::Move($dir, $to); $log.Add("$number movedir $dir $to")
            } elseif ($action -ge 98) {
                $folder = Split-Path $root
                Stop-Client $folder; Start-Client $folder; $kills++; $log.Add("$number restart $folder")
            }
        } catch { $log.Add("$number failed: $_") }
        Start-Sleep -Milliseconds $dice.Next(0, 250)
    }
    Check-Same "both devices agree after $number changes and $kills restarts"
    $found = @{}
    Get-ChildItem "$A\random" -Recurse -File | ForEach-Object { $found[(Read-Token $_.FullName)] = 1 }
    $lost = @($alive.Keys | Where-Object { -not $found[$_] })
    if ($lost -or $script:failed) { $log | Set-Content "$base\random.log" }
    Check "none of $($alive.Count) contents is lost" (-not $lost) ($lost | ForEach-Object { "$_ $($alive[$_])" })

    Step 'removing the folder'
    [IO.File]::WriteAllText("$B\stays.txt", 'local')
    Check-Same 'before'
    $before = List $A -content
    $null = Client $B mount remove $disk
    Check 'files with content stay as normal files' (Test-Path "$B\stays.txt") (List $B)
    $online = Get-ChildItem $B -Recurse -File | Where-Object { Is-Online $_.FullName }
    Check 'files without content are not left behind' (-not $online) $online
    [IO.File]::WriteAllText("$B\added-meanwhile.txt", 'x')
    $null = Client $B mount add $disk $B --cache 256M
    $null = Wait-For { (Get-ChildItem $B -Recurse).Count -ge (Get-ChildItem $A -Recurse).Count }
    Check-Same 'adding it again deletes nothing'
    Check 'all files are still there' (-not (Compare-Object @($before) @(List $A -content) | `
        Where-Object SideIndicator -eq '<=')) (Compare-Object @($before) @(List $A -content) | Out-String -Width 1000)

    Step 'removing the program and installing it again'
    Stop-Client $B
    [IO.File]::WriteAllText("$B\last-change.txt", 'made just before')
    $null = Client $B forget
    Check 'files with content stay' ([IO.File]::ReadAllText("$B\last-change.txt") -eq 'made just before')
    Check 'a second time does no harm' ("$(Client $B forget)" -notmatch 'Error')
    Start-Client $B
    $null = Wait-For { (Get-ChildItem $B -Recurse).Count -ge (Get-ChildItem $A -Recurse).Count }
    Check-Same 'it continues with the same folder'
    $after = Compare-Object @($before) @(List $A -content)
    Check 'nothing is missing and the change was sent' ((Test-Path "$A\last-change.txt") -and `
        -not ($after | Where-Object SideIndicator -eq '<=')) ($after | Out-String -Width 1000)
} catch {
    "  FAILED: $_ $($_.ScriptStackTrace)"
    $script:failed++
} finally {
    foreach ($folder in $A, $B) {
        try { if ($disk) { $null = cmd /c "`"$Exe`" --data-dir `"$folder-data`" mount remove `"$disk`" 2>&1" } } catch {}
        Stop-Client $folder
    }
    if ($failed -or $Keep) { "logs and files are in $base" } else { Remove-Item -Recurse -Force $base }
}
"$passed checks passed, $failed failed"
if ($failed) { exit 1 }
'PASS windows client'
