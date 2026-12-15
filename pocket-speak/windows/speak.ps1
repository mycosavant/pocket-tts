# speak.ps1: read text aloud with pocket-speak, on Windows. The twin of
#
# Superseded on 2026-12-12 by `pocket-speak tray` (keys, reader, notes) and
# `pocket-speak hook claude` (the Stop hook); kept in the kit for rollback.
# omamod's hypha-speak (Linux); same commands, same config keys.
#
#   speak.ps1 [selection|clipboard|claude|claude-auto [FILE [ID]]|stdin]
#                                         speak the selection (default), the
#                                         clipboard, Claude Code's last reply
#                                         (saved by claude-save.ps1), that
#                                         reply (or FILE) cut to auto_length,
#                                         or stdin (`-` too, but not through
#                                         powershell -File, which takes `-`
#                                         for a parameter)
#   speak.ps1 toggle [source]             stop if speaking, else speak source
#   speak.ps1 stop                        stop and drop the replies waiting
#   speak.ps1 skip                        on to the next waiting reply
#   speak.ps1 restart                     end the reader; the next read starts
#                                         a new one
#   speak.ps1 status                      print the state as one JSON line
#   speak.ps1 auto [on|off|toggle]        speak each Claude reply as it lands;
#                                         no argument prints on or off
#   speak.ps1 auto-length [paragraph|full|toggle]
#                                         how much of each reply auto-speak
#                                         reads; no argument prints it
#   speak.ps1 voice [list|ID]             print the voice, list voices.tsv, or
#                                         switch to ID (downloading it first if
#                                         needed) and play a sample
#
# Everything lives beside this script (install.ps1 puts it in
# %LOCALAPPDATA%\pocket-speak): bin\pocket-speak.exe, config, run\ (the
# reader's state.json, its log, the last Claude reply), state\autospeak.
#
# Reads go to one long-running reader (`pocket-speak serve`, over a named
# pipe) that keeps the model loaded; it exits after idle_exit seconds idle.
# A read you start yourself cuts off what is playing; an auto-spoken reply
# waits its turn (auto_policy=queue). Unlike hypha-speak there is no
# one-shot fallback: if the reader cannot start, the read fails with a note.
#
# "Selection": Windows has no primary selection, so `selection` copies the
# selection itself. It saves the clipboard, sends copy_key to the focused
# window, reads the text and puts the saved clipboard back. copy_key is
# ctrl+insert by default, not ctrl+c: in a terminal with nothing selected
# ctrl+c interrupts the program running there, ctrl+insert does not. Apps
# that do not take ctrl+insert need copy_key=ctrl+c. Clipboard history
# (Win+V) and clipboard managers see the copied selection.
#
# Optional settings, one key=value per line, in the file `config` here:
#   voice=alba            voice name or .safetensors path
#   model=english_2026-10 pocket-speak model
#   auto_length=paragraph auto-speak reads the first paragraph; full reads all
#   threads=2             model threads
#   auto_policy=queue     replace: an auto-spoken reply cuts off the one playing
#   queue_max=3           replies that may wait; past it the oldest is dropped
#   idle_exit=900         seconds idle before the reader exits (0: never)
#   copy_key=ctrl+insert  the key `selection` sends to copy (or ctrl+c)
#   output=null           the reader plays to no device (silent testing)
#   bin=C:\path\to\pocket-speak.exe
# HYPHA_TTS_VOICE and POCKET_SPEAK override the file.
#
# Keep this file ASCII: Windows PowerShell 5.1 reads a script without a BOM
# in the ANSI code page.

$ErrorActionPreference = 'Continue'
Set-StrictMode -Version 2

# `-` reads the script's pipeline input when PowerShell pipes to it, and
# stdin otherwise: a script run with `&` gets pipeline objects, not stdin.
$piped = $null
if ($MyInvocation.ExpectingInput) { $piped = @($input) -join "`n" }

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$runDir = Join-Path $root 'run'
$stateFile = Join-Path $runDir 'state.json'
$socket = Join-Path $runDir 'server.sock'
$serverLog = Join-Path $runDir 'server.log'
$toolLog = Join-Path $runDir 'speak.log'
$lastReply = Join-Path $runDir 'claude-last.md'
$autoFile = Join-Path $root 'state\autospeak'
$configFile = Join-Path $root 'config'
$catalog = Join-Path $root 'voices.tsv'
$self = $MyInvocation.MyCommand.Path
$utf8 = New-Object Text.UTF8Encoding($false)

New-Item -ItemType Directory -Force $runDir | Out-Null

$config = @{}
if (Test-Path $configFile) {
    foreach ($line in [IO.File]::ReadAllLines($configFile)) {
        if ($line -match '^([a-z_]+)=(.*)$') { $config[$Matches[1]] = $Matches[2] }
    }
}
function Get-Setting([string]$key, [string]$default = '') {
    if ($config.ContainsKey($key) -and $config[$key] -ne '') { return $config[$key] }
    return $default
}
$voice = Get-Setting 'voice'
if ($env:HYPHA_TTS_VOICE) { $voice = $env:HYPHA_TTS_VOICE }
$model = Get-Setting 'model' 'english_2026-10'
$threads = Get-Setting 'threads'
$autoLength = Get-Setting 'auto_length' 'paragraph'
$autoPolicy = Get-Setting 'auto_policy' 'queue'
$queueMax = Get-Setting 'queue_max' '3'
$idleExit = Get-Setting 'idle_exit' '900'
$copyKey = Get-Setting 'copy_key' 'ctrl+insert'
$bin = Get-Setting 'bin' (Join-Path $root 'bin\pocket-speak.exe')
if ($env:POCKET_SPEAK) { $bin = $env:POCKET_SPEAK }
$modelDir = if ($env:POCKET_TTS_MODEL_DIR) { $env:POCKET_TTS_MODEL_DIR } else { Join-Path $env:LOCALAPPDATA "pocket-tts-rs\$model" }

# This script's own log, kept under 128 KiB: past 64 KiB it becomes .old.
function Write-Log([string]$line) {
    try {
        if ((Test-Path $toolLog) -and (Get-Item $toolLog).Length -gt 65536) {
            Move-Item -Force $toolLog "$toolLog.old"
        }
        [IO.File]::AppendAllText($toolLog, "$(Get-Date -Format s) $line`r`n", $utf8)
    } catch {}
}

# A toast, as hypha-speak's notify-send and on-screen display. Under Focus
# Assist Windows holds it back silently, as it should.
function Show-Note([string]$title, [string]$body = '') {
    Write-Log "note: $title $body"
    try {
        $null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
        $null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
        $esc = { param($s) [Security.SecurityElement]::Escape($s) }
        $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
        $xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$(& $esc $title)</text><text>$(& $esc $body)</text></binding></visual></toast>")
        $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
        $app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show($toast)
    } catch {}
}

# One argument for a Windows command line (the C runtime's rules). Also
# quoted when it holds one of cmd's metacharacters (& | < > ^ ( )): the
# reader runs --on-error through cmd /C, where only quotes keep them
# literal. (A % in a path is still expanded by cmd, quoted or not.)
function ConvertTo-Arg([string]$arg) {
    if ($arg -ne '' -and $arg -notmatch '[\s"&|<>^()]') { return $arg }
    $out = '"'
    $slashes = 0
    foreach ($c in $arg.ToCharArray()) {
        if ($c -eq '\') { $slashes++; continue }
        if ($c -eq '"') { $out += ('\' * (2 * $slashes + 1)) + '"' }
        else { $out += ('\' * $slashes) + $c }
        $slashes = 0
    }
    return $out + ('\' * (2 * $slashes)) + '"'
}

# Runs pocket-speak with no window; stdin is written as UTF-8 (a pipe from
# Windows PowerShell would be re-encoded in the console's code page).
function Invoke-Pocket([string[]]$arguments, [string]$stdin = $null) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $bin
    $info.Arguments = ($arguments | ForEach-Object { ConvertTo-Arg $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $utf8
    $info.StandardErrorEncoding = $utf8
    $process = [Diagnostics.Process]::Start($info)
    $out = $process.StandardOutput.ReadToEndAsync()
    $err = $process.StandardError.ReadToEndAsync()
    if ($stdin) {
        $bytes = $utf8.GetBytes($stdin)
        $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    }
    $process.StandardInput.Close()
    $process.WaitForExit()
    return @{ Code = $process.ExitCode; Out = $out.Result.Trim(); Err = $err.Result.Trim() }
}

function Write-State([string]$state, [string]$text = '', [string]$source = '') {
    $json = '{"state":' + (ConvertTo-Json $state) + ',"text":' + (ConvertTo-Json $text) + ',"source":' + (ConvertTo-Json $source) + '}'
    [IO.File]::WriteAllText($stateFile, $json + "`n", $utf8)
}

function Invoke-Server([string[]]$arguments, [string]$stdin = $null) {
    return Invoke-Pocket ($arguments + @('--socket', $socket)) $stdin
}

function Test-Server {
    if (-not (Test-Path $bin)) { return $false }
    return (Invoke-Server @('status')).Code -eq 0
}

# Whether a reader holds the lock (one that is still loading, say).
function Test-ServerLocked {
    $lock = [IO.Path]::ChangeExtension($socket, 'lock')
    if (-not (Test-Path $lock)) { return $false }
    try {
        $stream = [IO.File]::Open($lock, 'OpenOrCreate', 'ReadWrite', 'ReadWrite')
        try { $stream.Lock(0, 1); $stream.Unlock(0, 1); return $false }
        catch { return $true }
        finally { $stream.Dispose() }
    } catch { return $true }
}

# The reader runs hidden and outlives this script. Its log is capped by the
# reader itself (--log, 64 KiB over its life); its failures come back to
# `speak.ps1 _failed` with the message in POCKET_SPEAK_ERROR.
function Start-Server {
    $onError = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ' + (ConvertTo-Arg $self) + ' _failed'
    $arguments = @('serve', '--socket', $socket, '--state', $stateFile, '--model', $model,
        '--idle-exit', $idleExit, '--max-queue', $queueMax, '--log', $serverLog, '--on-error', $onError)
    if ($voice) { $arguments += @('--voice', $voice) }
    if ($threads) { $arguments += @('--threads', $threads) }
    if ((Get-Setting 'output') -eq 'null') { $env:POCKET_SPEAK_OUTPUT = 'null' }
    $line = ($arguments | ForEach-Object { ConvertTo-Arg $_ }) -join ' '
    $process = Start-Process -FilePath $bin -ArgumentList $line -WindowStyle Hidden -WorkingDirectory $root -PassThru
    Write-Log "started reader pid $($process.Id)"
    return $process
}

function Stop-Reading {
    if (Test-Server) { Invoke-Server @('stop') | Out-Null } else { Write-State 'idle' }
}

function Test-Speaking {
    if (-not (Test-Server)) { return $false }
    $status = Invoke-Server @('status')
    try { return ($status.Out | ConvertFrom-Json).state -eq 'speaking' } catch { return $false }
}

# Sends text to the reader, starting one if none is running. The model loads
# before the reader listens, so the wait covers the load.
function Send-ToServer([string]$source, [string]$text, [string]$id) {
    $arguments = @('say', '--source', $source, '--model', $model)
    if ($voice) { $arguments += @('--voice', $voice) }
    if ($id) { $arguments += @('--id', $id) }
    if ($source -eq 'claude-auto' -and $autoPolicy -eq 'queue') { $arguments += '--queue' }
    $reply = Invoke-Server $arguments $text
    if ($reply.Code -eq 3) {
        $server = Start-Server
        $deadline = (Get-Date).AddSeconds(20)
        while ($true) {
            $reply = Invoke-Server ($arguments + @('--wait', '250')) $text
            if ($reply.Code -ne 3 -or (Get-Date) -gt $deadline) { break }
            # Ours died; unless another reader is loading, give up now.
            if ($server.HasExited -and -not (Test-ServerLocked)) {
                $why = ''
                if (Test-Path $serverLog) { $why = Get-Content $serverLog -Tail 1 }
                Show-Note 'Read aloud: the reader did not start' $why
                return 1
            }
        }
    }
    if ($reply.Code -eq 0 -and $reply.Out -match '^(playing|queued|duplicate)') { return 0 }
    $why = if ($reply.Err) { $reply.Err } elseif ($reply.Out) { $reply.Out } else { 'the reader did not answer' }
    Show-Note 'Read aloud failed' $why
    return 1
}

function Invoke-ClipboardRetry([scriptblock]$action) {
    for ($i = 0; $i -lt 10; $i++) {
        try { return & $action } catch { Start-Sleep -Milliseconds 30 }
    }
    return $null
}

# Copies the selection in the focused window and gives back the clipboard as
# it was: every format that can be read back is restored; a format whose
# owner renders it only on request may not be.
function Get-Selection {
    Add-Type -AssemblyName System.Windows.Forms
    $saved = New-Object Windows.Forms.DataObject
    $count = 0
    $data = Invoke-ClipboardRetry { [Windows.Forms.Clipboard]::GetDataObject() }
    if ($data) {
        foreach ($format in $data.GetFormats($false)) {
            try {
                $value = $data.GetData($format, $false)
                if ($null -ne $value) { $saved.SetData($format, $false, $value); $count++ }
            } catch {}
        }
    }
    Invoke-ClipboardRetry { [Windows.Forms.Clipboard]::Clear() } | Out-Null
    $keys = if ($copyKey -eq 'ctrl+c') { '^c' } else { '^{INSERT}' }
    [Windows.Forms.SendKeys]::SendWait($keys)
    $text = ''
    for ($i = 0; $i -lt 15 -and -not $text; $i++) {
        Start-Sleep -Milliseconds 40
        $text = Invoke-ClipboardRetry { if ([Windows.Forms.Clipboard]::ContainsText()) { [Windows.Forms.Clipboard]::GetText() } else { '' } }
    }
    if ($count -gt 0) {
        Invoke-ClipboardRetry { [Windows.Forms.Clipboard]::SetDataObject($saved, $true) } | Out-Null
    } else {
        Invoke-ClipboardRetry { [Windows.Forms.Clipboard]::Clear() } | Out-Null
    }
    return [string]$text
}

function Get-ClipboardText {
    Add-Type -AssemblyName System.Windows.Forms
    return [string](Invoke-ClipboardRetry { [Windows.Forms.Clipboard]::GetText() })
}

# The first paragraph of prose: skips leading headings, tables and fenced
# code, and stops at the first blank line or fence after the prose begins.
function Get-FirstParagraph([string]$text) {
    $out = New-Object Collections.Generic.List[string]
    $fence = $false
    $started = $false
    foreach ($line in ($text -split "`r?`n")) {
        if ($line -match '^\s*```') { if ($started) { break }; $fence = -not $fence; continue }
        if ($fence) { continue }
        if ($line -match '^\s*$') { if ($started) { break }; continue }
        if (-not $started -and $line -match '^\s*(#|\|)') { continue }
        $out.Add($line)
        $started = $true
    }
    return ($out -join "`n")
}

function Read-Utf8([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    return [IO.File]::ReadAllText($path, $utf8)
}

function Invoke-Speak([string]$source, [string]$file, [string]$id) {
    switch ($source) {
        'selection' { $text = Get-Selection }
        'clipboard' { $text = Get-ClipboardText }
        'claude' { $text = Read-Utf8 $lastReply }
        'claude-auto' {
            $path = if ($file) { $file } else { $lastReply }
            $text = Read-Utf8 $path
            if ($autoLength -ne 'full') { $text = Get-FirstParagraph $text }
        }
        { $_ -in '-', 'stdin' } {
            if ($null -ne $piped) { $text = $piped }
            else {
                [Console]::InputEncoding = $utf8
                $text = [Console]::In.ReadToEnd()
            }
        }
        default { [Console]::Error.WriteLine("speak.ps1: unknown source: $source"); exit 2 }
    }
    if (-not $text -or $text.Trim() -eq '') {
        $what = if ($source -like 'claude*') { 'No Claude reply saved yet.' } else { "The $source is empty." }
        Show-Note 'Nothing to read' $what
        exit 1
    }
    if (-not (Test-Path $bin)) {
        Show-Note 'pocket-speak not found' "Install it with install.ps1 or set bin= in $configFile"
        exit 1
    }
    exit (Send-ToServer $source $text $id)
}

function Set-Config([string]$key, [string]$value) {
    $lines = @()
    if (Test-Path $configFile) { $lines = @([IO.File]::ReadAllLines($configFile) | Where-Object { $_ -notmatch "^$key=" }) }
    $lines += "$key=$value"
    [IO.File]::WriteAllLines($configFile, [string[]]$lines, $utf8)
}

function Invoke-AutoLength([string]$arg) {
    $current = $autoLength
    switch ($arg) {
        '' { $current; return }
        { $_ -in 'paragraph', 'full' } { $current = $arg }
        'toggle' { $current = if ($current -eq 'full') { 'paragraph' } else { 'full' } }
        default { [Console]::Error.WriteLine('speak.ps1: auto-length takes paragraph, full or toggle'); exit 2 }
    }
    Set-Config 'auto_length' $current
    Show-Note $(if ($current -eq 'full') { 'Auto-speak reads whole replies' } else { 'Auto-speak reads the first paragraph' })
}

function Invoke-Auto([string]$arg) {
    $current = (Read-Utf8 $autoFile).Trim()
    if ($current -ne 'on') { $current = 'off' }
    New-Item -ItemType Directory -Force (Split-Path $autoFile) | Out-Null
    switch ($arg) {
        '' {
            if (-not (Test-Path $autoFile)) { [IO.File]::WriteAllText($autoFile, "off`n", $utf8) }
            $current
            return
        }
        { $_ -in 'on', 'off' } { $current = $arg }
        'toggle' { $current = if ($current -eq 'on') { 'off' } else { 'on' } }
        default { [Console]::Error.WriteLine('speak.ps1: auto takes on, off or toggle'); exit 2 }
    }
    [IO.File]::WriteAllText($autoFile, "$current`n", $utf8)
    if ($current -eq 'off') { Stop-Reading }
    Show-Note "Auto-speak $current"
}

function Invoke-Voice([string]$id) {
    $rows = @()
    if (Test-Path $catalog) { $rows = @([IO.File]::ReadAllLines($catalog, $utf8) | Where-Object { $_ -and $_ -notmatch '^#' } | ForEach-Object { , ($_ -split "`t") }) }
    $currentVoice = if ($voice) { $voice } else { 'alba' }
    if ($id -eq '') { $currentVoice; return }
    if ($id -eq 'list') {
        foreach ($row in $rows) {
            $mark = ' '
            if (Test-Path (Join-Path $modelDir "embeddings\$($row[0]).safetensors")) { $mark = 'v' }
            if ($row[0] -eq $currentVoice) { $mark = '*' }
            '{0} {1,-15} {2,-9} {3}' -f $mark, $row[0], $row[2], $row[3]
        }
        return
    }
    $row = $rows | Where-Object { $_[0] -eq $id } | Select-Object -First 1
    if (-not $row) { Show-Note 'Unknown voice' "$id is not in voices.tsv"; exit 2 }
    if (-not (Test-Path (Join-Path $modelDir "embeddings\$id.safetensors"))) {
        Show-Note "Downloading $($row[1])" 'First use of this voice; it is kept for next time.'
        $result = Invoke-Pocket @('install', '--model', $model, '--model-dir', $modelDir, '--voice', $id)
        if ($result.Code -ne 0) { Show-Note 'Voice download failed' $result.Err; exit 1 }
    }
    Set-Config 'voice' $id
    $script:voice = $id
    if (Test-Server) { Invoke-Server @('stop') | Out-Null }
    exit (Send-ToServer 'stdin' "This is $($row[1])." '')
}

$command = if ($args.Count -gt 0) { [string]$args[0] } else { 'selection' }
$arg1 = if ($args.Count -gt 1) { [string]$args[1] } else { '' }
$arg2 = if ($args.Count -gt 2) { [string]$args[2] } else { '' }
Write-Log "command: $command $arg1"

switch ($command) {
    'stop' { Stop-Reading }
    'skip' { if (Test-Server) { Invoke-Server @('skip') | Out-Null } else { Stop-Reading } }
    'restart' {
        if (Test-Server) {
            Invoke-Server @('quit') | Out-Null
            for ($i = 0; $i -lt 20 -and (Test-ServerLocked); $i++) { Start-Sleep -Milliseconds 100 }
        }
    }
    'toggle' {
        if (Test-Speaking) { Stop-Reading } else { Invoke-Speak $(if ($arg1) { $arg1 } else { 'selection' }) '' '' }
    }
    'status' {
        # A running reader keeps the state file; one that died left it as it was.
        if (-not (Test-Server)) { Write-State 'idle' }
        (Read-Utf8 $stateFile).Trim()
    }
    '_failed' { Show-Note 'Read aloud failed' $env:POCKET_SPEAK_ERROR }
    'auto' { Invoke-Auto $arg1 }
    'auto-length' { Invoke-AutoLength $arg1 }
    'voice' { Invoke-Voice $arg1 }
    { $_ -in 'selection', 'clipboard', 'claude', 'claude-auto', '-', 'stdin' } { Invoke-Speak $command $arg1 $arg2 }
    { $_ -in '-h', '--help' } {
        Get-Content $self -TotalCount 55 | Select-Object -Skip 1 | ForEach-Object { $_ -replace '^# ?', '' }
    }
    default { [Console]::Error.WriteLine("speak.ps1: unknown command: $command"); exit 2 }
}
