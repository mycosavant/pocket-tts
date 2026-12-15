# windows.ps1: build one exact commit of pocket-speak on this Windows machine
# and put it in place of the installed tray's binary, rolling back if it does
# not check out. deploy.sh copies it here and runs it over ssh; it can also
# be run by hand.
#
#   windows.ps1 -Commit SHA [-Binary EXE] [-DryRun] [-BuildOnly] [-Force] [-SkipTests]
#               [-Expect SHORT] [-Kit DIR] [-Root DIR] [-Startup LNK]
#   windows.ps1 -Status [-Kit DIR]
#
# -Commit    the full commit to deploy (deploy.sh resolves a branch to one)
# -Binary    an exe already built from that commit, instead of fetching and
#            building (its `version` must still name the commit)
# -Kit       the kit (default %LOCALAPPDATA%\pocket-speak); the binary is
#            DIR\bin\pocket-speak.exe, backups go to DIR\backup\deploy (the
#            last 2 kept)
# -Root      the deploy's own files: the clone (src\), deploy.log (rotated at
#            256 KiB), build.log (default C:\dev\pocket-tts-deploy)
# -Startup   the shortcut that starts the tray at logon; the deploy starts the
#            tray by opening it (default: the Startup folder's pocket-speak.lnk)
# -BuildOnly fetch, build, test and check the exe; change nothing installed
# -Expect    the commit `version` must name (default: -Commit);
#            only for proving that a failed check rolls back
# -Status    print `installed=<version> reader=<version|none>` and exit
#
# Steps, as linux.sh's: fetch the commit (public https), build and test it
# (CARGO_BUILD_JOBS=8, POCKET_SPEAK_OUTPUT=null; refused while another cargo
# runs), check the built exe names the commit, back the installed one up,
# wait for a read in progress, `tray --stop`, swap, start the tray through
# the Startup shortcut, then verify: `version` names the commit, the reader
# answers with that version, tray.log shows the new tray holding as many keys
# as the old one held, and `doctor` passes. A failure after the stop puts the
# backup back, makes sure a tray runs, and exits 1 saying "ROLLED BACK" (or
# "ROLLBACK FAILED", with the backup's path). Not covered: the ssh session
# dropping mid-deploy, which may end this script between the stop and the
# start (no tray until the next logon or a rerun).
#
# The tray lives in the interactive session (1), and `tray --stop` finds it by
# its window, which a program in ssh's session 0 cannot see: both run there
# through a one-shot scheduled task, unregistered after.
#
# Keep this file ASCII (Windows PowerShell 5.1 reads it in the ANSI code page).

param(
    [string]$Commit = '',
    [string]$Binary = '',
    [switch]$DryRun,
    [switch]$Force,
    [switch]$SkipTests,
    [switch]$BuildOnly,
    [string]$Expect = '',
    [switch]$Status,
    [string]$Kit = (Join-Path $env:LOCALAPPDATA 'pocket-speak'),
    [string]$Root = 'C:\dev\pocket-tts-deploy',
    [string]$Startup = (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Startup\pocket-speak.lnk')
)

$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
$Repo = 'https://github.com/mycosavant/pocket-tts'
$exe = Join-Path $Kit 'bin\pocket-speak.exe'

function Version-Of([string]$path) {
    if (-not (Test-Path $path)) { return 'none' }
    $v = & $path version 2>$null
    if ($LASTEXITCODE -eq 0 -and "$v" -like 'pocket-speak *') { return ("$v" -replace '^pocket-speak ', '').Trim() }
    return 'unknown'
}

# The running reader's version: 'none' if none answers, 'unknown' if it
# answers without one (a build from before `version`).
function Reader-Version {
    $reply = & $exe status --home $Kit 2>$null
    if ($LASTEXITCODE -ne 0) {
        # A build from before --home knows only --socket.
        $reply = & $exe status --socket (Join-Path $Kit 'run\server.sock') 2>$null
        if ($LASTEXITCODE -ne 0) { return 'none' }
    }
    if ("$reply" -match '"version":"([^"]*)"') { return $Matches[1] }
    return 'unknown'
}

if ($Status) {
    "installed=$(Version-Of $exe) reader=$(Reader-Version)"
    exit 0
}

if ($Commit -notmatch '^[0-9a-f]{40}$') { [Console]::Error.WriteLine('windows.ps1: -Commit needs a full 40-hex commit'); exit 2 }
$short = $Commit.Substring(0, 7)
if (-not $Expect) { $Expect = $Commit }
New-Item -ItemType Directory -Force $Root, "$Root\run", "$Kit\backup\deploy" | Out-Null
$log = "$Root\deploy.log"
if ((Test-Path $log) -and (Get-Item $log).Length -gt 262144) { Move-Item -Force $log "$log.old" }

function Say([string]$text) {
    $line = '{0} {1}' -f (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'), $text
    Add-Content -Path $log -Value $line -Encoding ASCII
    [Console]::Error.WriteLine($line)
}
function Die([string]$text) { Say "FAILED: $text"; exit 1 }
# Runs git, its output appended to the log as text (PowerShell 5.1's *>>
# would append UTF-16); returns whether it succeeded.
function Git-Logged {
    & git @args 2>&1 | ForEach-Object { "$_" } | Add-Content -Path $log -Encoding ASCII
    return ($LASTEXITCODE -eq 0)
}

# One deploy at a time.
try { $lock = [IO.File]::Open("$Root\deploy.lock", 'OpenOrCreate', 'ReadWrite', 'None') }
catch { [Console]::Error.WriteLine("windows.ps1: another deploy holds $Root\deploy.lock"); exit 1 }

# Runs $body (PowerShell) in the interactive session through a one-shot
# scheduled task, waits up to $wait seconds for it to finish (a line it
# prints last), unregisters the task and returns what it printed; $null if
# it did not finish in time.
function In-Desk([string]$body, [int]$wait = 90) {
    $name = "pocket-speak-deploy-$PID-$(Get-Random)"
    $script = "$Root\run\$name.ps1"
    $out = "$Root\run\$name.out"
    $done = '__in_desk_done__'
    Set-Content -Path $script -Encoding ASCII -Value "& {`r`n$body`r`n} *> '$out'`r`nAdd-Content -Path '$out' -Value '$done'"
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' `
        -Argument "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$script`"" -WorkingDirectory $Kit
    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit (New-TimeSpan -Minutes 5)
    Register-ScheduledTask -TaskName $name -Action $action -Principal $principal -Settings $settings -Force | Out-Null
    $text = $null
    try {
        Start-ScheduledTask -TaskName $name
        $t0 = Get-Date
        while (((Get-Date) - $t0).TotalSeconds -lt $wait) {
            Start-Sleep -Milliseconds 300
            $now = Get-Content -Raw $out -ErrorAction SilentlyContinue
            if ("$now" -match [regex]::Escape($done)) { $text = ("$now" -replace [regex]::Escape($done), '').Trim(); break }
        }
    } finally {
        Unregister-ScheduledTask -TaskName $name -Confirm:$false
    }
    Remove-Item -Force $script, $out -ErrorAction SilentlyContinue
    return $text
}

# The tray processes running the kit's binary (or a renamed copy of it).
function Tray-Pids {
    Get-CimInstance Win32_Process -Filter "Name='pocket-speak.exe'" |
        Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith((Join-Path $Kit 'bin'), 'OrdinalIgnoreCase') -and $_.CommandLine -match '\stray(\s|$)' } |
        ForEach-Object { $_.ProcessId }
}

# Asks the tray to quit and waits up to a minute for it; '' or what is wrong.
function Stop-Tray {
    $pids = @(Tray-Pids)
    $said = In-Desk "& '$exe' tray --home '$Kit' --stop; `"exit `$LASTEXITCODE`""
    if ($null -eq $said) { Say 'tray --stop: the task did not finish' }
    else { Say "tray --stop: $($said -replace '\s+', ' ')" }
    foreach ($p in $pids) { Wait-Process -Id $p -Timeout 60 -ErrorAction SilentlyContinue }
    $left = @(Tray-Pids)
    if ($left.Count -gt 0) { return "the tray was asked to quit and still runs after 60 s (pid $($left -join ', '))" }
    return ''
}

# Starts the tray as logon does, by opening the Startup shortcut; '' or what
# is wrong.
function Start-Tray {
    if (-not (Test-Path $Startup)) { return "no Startup shortcut at $Startup" }
    $said = In-Desk "Start-Process -FilePath '$Startup'"
    if ($null -eq $said) { return 'the task that opens the Startup shortcut did not finish' }
    if ($said) { Say "start: $said" }
    return ''
}

# Puts $from in place of $exe: one replace when nothing runs the exe, else
# two renames (a running exe can be renamed, not overwritten), with the old
# one put back if the second fails. In that case the path is empty for the
# moment between the renames.
function Swap-In([string]$from) {
    $new = "$exe.new"
    Copy-Item -Force $from $new -ErrorAction Stop
    if (-not (Test-Path $exe)) { Move-Item -Force $new $exe -ErrorAction Stop; return }
    $old = "$exe.old"
    Remove-Item -Force $old -ErrorAction SilentlyContinue
    if (Test-Path $old) { $old = "$exe.old-$(Get-Date -Format yyyyMMddHHmmss)" }
    try {
        [IO.File]::Replace($new, $exe, $old)
    } catch {
        Move-Item -Force $exe $old -ErrorAction Stop
        try { Move-Item -Force $new $exe -ErrorAction Stop }
        catch { Move-Item -Force $old $exe; throw }
    }
    Remove-Item -Force "$exe.old*" -ErrorAction SilentlyContinue
}

# Whether version $v names commit $c (git may print more than 7 digits).
function Names([string]$v, [string]$c) {
    if ($v -match '\(([0-9a-f]{7,})\)') { return $c.StartsWith($Matches[1]) }
    return $false
}

function Log-Lines { @(Get-Content (Join-Path $Kit 'run\tray.log') -ErrorAction SilentlyContinue).Count }

# The keys the last tray in tray.log (before line $upto) took.
function Keys-Held([int]$upto) {
    $lines = @(Get-Content (Join-Path $Kit 'run\tray.log') -ErrorAction SilentlyContinue)
    if ($upto -gt $lines.Count) { $upto = $lines.Count }
    for ($j = $upto - 1; $j -ge 0; $j--) {
        if ($lines[$j] -match 'tray .* starting for') {
            return @($lines[$j..($upto - 1)] | Where-Object { $_ -match 'tray: holding ' }).Count
        }
    }
    return 0
}

# Waits for the started tray: the reader answering with a version naming
# $want (any, if empty), then tray.log, past line $from (its length before
# the start), showing a tray starting and holding $keys keys. '' or what is
# wrong.
function Check-Tray([string]$want, [int]$from, [int]$keys) {
    $reader = 'none'
    for ($i = 0; $i -lt 120; $i++) {
        $reader = Reader-Version
        if ($reader -ne 'none') { break }
        Start-Sleep -Milliseconds 500
    }
    if ($reader -eq 'none') { return 'no reader answered within 60 s' }
    if ($want -and -not (Names $reader $want)) { return "the reader reports $reader, expected $want" }
    $trayLog = Join-Path $Kit 'run\tray.log'
    for ($i = 0; $i -lt 30; $i++) {
        $lines = @(Get-Content $trayLog -ErrorAction SilentlyContinue)
        $start = -1
        if ($lines.Count -lt $from) { $from = 0 }  # rotated meanwhile
        for ($j = $lines.Count - 1; $j -ge $from; $j--) { if ($lines[$j] -match 'tray .* starting for') { $start = $j; break } }
        if ($start -ge 0) {
            $held = @($lines[$start..($lines.Count - 1)] | Where-Object { $_ -match 'tray: holding ' })
            if ($held.Count -ge $keys) {
                Say "tray.log: $($lines[$start] -replace '^.*pocket-speak: ', '')"
                Say "tray.log: holding $($held.Count) keys: $(($held | ForEach-Object { $_ -replace '^.*holding ', '' }) -join ', ')"
                return ''
            }
        }
        Start-Sleep -Seconds 1
    }
    return "tray.log does not show the new tray holding the $keys keys the old one held"
}

$before = Version-Of $exe
$beforeHash = if (Test-Path $exe) { (Get-FileHash $exe).Hash } else { '' }
$mode = if ($DryRun) { ' [dry run]' } else { '' }
Say "deploy $short to $exe (installed: $before, sha256 $beforeHash)$mode"

if ($DryRun) {
    if ($Binary) { Say "would use $Binary ($(Version-Of $Binary))" }
    else { Say "would fetch $Commit from $Repo into $Root\src, build and test it" }
    if ((Names $before $Commit) -and -not $Force) { Say "installed exe is already ${short}: nothing would change" }
    else { Say "would back up $exe to $Kit\backup\deploy, tray --stop, swap, start the tray via $Startup, verify, roll back on failure" }
    Say "running trays: $(@(Tray-Pids) -join ', '); reader: $(Reader-Version)"
    exit 0
}

if ((Names $before $Commit) -and -not $Force -and -not $BuildOnly) { Say "installed exe is already $before; nothing to do"; exit 0 }

# Fetch and build, unless given a built exe.
if ($Binary) {
    $built = $Binary
} else {
    $busy = @(Get-Process cargo, rustc -ErrorAction SilentlyContinue)
    if ($busy.Count -gt 0) { Die "another cargo build is running (pid $($busy.Id -join ', ')); nothing was changed" }
    $src = "$Root\src"
    if (-not (Test-Path "$src\.git")) {
        if (-not (Git-Logged clone --quiet --no-checkout $Repo $src)) { Die "git clone $Repo" }
    }
    if (-not (Git-Logged -C $src fetch --quiet origin $Commit)) { Die "git fetch $Commit" }
    if (-not (Git-Logged -C $src -c advice.detachedHead=false checkout --quiet --force --detach $Commit)) { Die "git checkout $Commit" }
    if ((git -C $src rev-parse HEAD) -ne $Commit) { Die "the clone is not at $Commit" }
    Say "building (output in $Root\build.log)"
    $env:CARGO_BUILD_JOBS = '8'
    $env:POCKET_SPEAK_OUTPUT = 'null'
    Push-Location "$src\pocket-speak"
    cargo build --release --locked -p pocket-speak *> "$Root\build.log"
    $ok = $LASTEXITCODE -eq 0
    if ($ok -and -not $SkipTests) {
        cargo test --release --locked -p pocket-speak *>> "$Root\build.log"
        $ok = $LASTEXITCODE -eq 0
    }
    Pop-Location
    if (-not $ok) {
        Get-Content "$Root\build.log" -Tail 20 | ForEach-Object { [Console]::Error.WriteLine($_) }
        Die 'build or tests failed; nothing was changed'
    }
    $passed = 0; $failed = 0
    Select-String -Path "$Root\build.log" -Pattern '^test result: \w+\. (\d+) passed; (\d+) failed' |
        ForEach-Object { $passed += [int]$_.Matches[0].Groups[1].Value; $failed += [int]$_.Matches[0].Groups[2].Value }
    if (-not $SkipTests) { Say "tests: $passed passed, $failed failed" }
    $built = "$src\pocket-speak\target\release\pocket-speak.exe"
}

$got = Version-Of $built
if (-not (Names $got $Commit)) { Die "built exe says $got, not $short; nothing was changed" }
if ($BuildOnly) { Say "built $built ($got, sha256 $((Get-FileHash $built).Hash)); -BuildOnly: nothing installed"; exit 0 }
if ($got -eq $before -and -not $Force) { Say "installed exe is already $got; nothing to do"; exit 0 }
Say "candidate $built ($got, sha256 $((Get-FileHash $built).Hash))"

# Back up (pruned to the last 2 only once the deploy checks out).
$backup = ''
if (Test-Path $exe) {
    $tag = if ($before -match '\(([^)]*)\)') { $Matches[1] } else { $before }
    $backup = "$Kit\backup\deploy\pocket-speak.$((Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')).$tag.exe"
    Copy-Item $exe $backup
    if ((Get-FileHash $backup).Hash -ne $beforeHash) { Die "backup $backup does not match $exe; nothing was changed" }
    Say "backed up $before to $backup (sha256 $beforeHash)"
}

# Puts the backup back and makes sure a tray runs; always exits 1.
function Rollback([string]$why) {
    Say "verify failed: $why"
    try {
        if (-not $backup) {
            Say 'ROLLBACK: there is no backup (nothing was installed before); the new exe stays'
        } else {
            $stopped = Stop-Tray
            if ($stopped) { Say "ROLLBACK: $stopped" }
            if ((Get-FileHash $exe -ErrorAction SilentlyContinue).Hash -ne $beforeHash) { Swap-In $backup }
            if ((Get-FileHash $exe -ErrorAction SilentlyContinue).Hash -ne $beforeHash) { Say "ROLLBACK FAILED: $exe does not match the backup $backup" }
            else { Say "ROLLED BACK the exe to $before (sha256 $beforeHash)" }
        }
    } catch {
        Say "ROLLBACK FAILED: $_ (backup: $backup)"
    }
    if (@(Tray-Pids).Count -eq 0) {
        $mark = Log-Lines
        $started = Start-Tray
        $check = if ($started) { $started } else { Check-Tray '' $mark $keys }
        if ($check) { Say "after the rollback: $check" } else { Say 'after the rollback the tray is running' }
    }
    exit 1
}

# Let a read in progress finish.
for ($i = 0; $i -lt 120; $i++) {
    $reply = & $exe status --socket (Join-Path $Kit 'run\server.sock') 2>$null
    if ("$reply" -notmatch '"state":"speaking"') { break }
    Start-Sleep -Seconds 1
}

# The new tray must take as many keys as the running one took.
$keys = if (@(Tray-Pids).Count -gt 0) { Keys-Held (Log-Lines) } else { 0 }
$stopped = Stop-Tray
if ($stopped) {
    # Asked to quit is asked to quit: make sure a tray runs before leaving.
    if (@(Tray-Pids).Count -eq 0) { $null = Start-Tray }
    Die "$stopped; the exe was not changed"
}
try {
    Swap-In $built
    Say "swapped in $got"
    $mark = Log-Lines
    $started = Start-Tray
    if ($started) { Rollback $started }
    $now = Version-Of $exe
    if (-not (Names $now $Expect)) { Rollback "$exe says $now, expected $Expect" }
    $check = Check-Tray $Expect $mark $keys
    if ($check) { Rollback $check }
    $doctor = In-Desk "& '$exe' doctor --home '$Kit'; `"exit `$LASTEXITCODE`""
    Add-Content -Path $log -Value "$doctor" -Encoding ASCII
    if ("$doctor" -notmatch 'exit 0\s*$') { Rollback 'doctor failed (its output is in deploy.log)' }
} catch {
    Rollback "error: $_"
}
# Keep the last 2 backups, by the time in their names; never this run's.
Get-ChildItem "$Kit\backup\deploy\pocket-speak.*.exe" | Sort-Object Name -Descending |
    Select-Object -Skip 2 | Where-Object { $_.FullName -ne $backup } | Remove-Item -Force
Say "OK: $exe is $now (sha256 $((Get-FileHash $exe).Hash)); the tray runs it holding $keys keys or more; doctor passed"
