# install.ps1: install the Windows read-aloud kit for this user.
#
#   install.ps1 -Binary PATH [-Dest DIR] [-ClaudeHook] [-Startup] [-Start]
#
# Copies pocket-speak.exe (PATH, from `cargo build -p pocket-speak --release`)
# and speak.ps1, claude-save.ps1, hotkeys.ps1, voices.tsv into DIR (default
# %LOCALAPPDATA%\pocket-speak). Writes `config` (voice=alba) and
# state\autospeak (off) only if they are missing. The scripts are the kit
# before `pocket-speak tray` (2026-12-12), kept for rollback; the binary
# reads the same files.
#
# -ClaudeHook makes `pocket-speak.exe hook claude` the Stop hook in
# %USERPROFILE%\.claude\settings.json: it backs the file up first (beside it,
# .bak-<time>), prints both hashes, replaces a claude-save.ps1 entry if there
# is one or else adds the entry (with jq), keeps every other hook, checks the
# result parses, and does nothing if the entry is already there.
#
# -Startup starts the tray at logon: a shortcut `pocket-speak.lnk` in the
# Startup folder runs `conhost.exe --headless pocket-speak.exe tray` (a
# console program with no window: a shortcut straight to the exe would open
# a terminal). An old `pocket-speak hotkeys.lnk` there is moved to
# DIR\backup\ (not left in Startup, where Windows would open it).
#
# -Start starts the tray now, the same way. A reader speak.ps1 started is
# asked to quit and the tray takes the pipe over; keys another program still
# holds (a running hotkeys.ps1) are retried every 10 s.
#
# The model is not downloaded here: copy a model directory into
# %LOCALAPPDATA%\pocket-tts-rs\<model>, or run `pocket-speak install`.
#
# Keep this file ASCII (Windows PowerShell 5.1 reads it in the ANSI code page).

param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [string]$Dest = (Join-Path $env:LOCALAPPDATA 'pocket-speak'),
    [switch]$ClaudeHook,
    [switch]$Startup,
    [switch]$Start
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$utf8 = New-Object Text.UTF8Encoding($false)

New-Item -ItemType Directory -Force $Dest, "$Dest\bin", "$Dest\run", "$Dest\state" | Out-Null
# A running tray or reader holds the binary open: stop them first (an older
# binary has no `tray`, and says so; that is fine).
if (Test-Path "$Dest\bin\pocket-speak.exe") {
    $ErrorActionPreference = 'Continue'
    & "$Dest\bin\pocket-speak.exe" tray --stop 2>$null
    & "$Dest\bin\pocket-speak.exe" quit --socket "$Dest\run\server.sock" 2>$null
    Start-Sleep -Milliseconds 500
    $ErrorActionPreference = 'Stop'
}
Copy-Item -Force $Binary "$Dest\bin\pocket-speak.exe"
foreach ($file in 'speak.ps1', 'claude-save.ps1', 'hotkeys.ps1', 'voices.tsv') {
    Copy-Item -Force (Join-Path $here $file) (Join-Path $Dest $file)
}
if (-not (Test-Path "$Dest\config")) {
    [IO.File]::WriteAllText("$Dest\config", "voice=alba`nmodel=english_2026-10`n", $utf8)
}
if (-not (Test-Path "$Dest\state\autospeak")) {
    [IO.File]::WriteAllText("$Dest\state\autospeak", "off`n", $utf8)
}
Get-ChildItem -Recurse -File $Dest -Exclude *.log, *.old, *.json, *.md, *.lock |
    ForEach-Object { '{0}  {1}' -f (Get-FileHash $_.FullName).Hash.ToLower(), $_.FullName }

$exe = "$Dest\bin\pocket-speak.exe"
$conhost = "$env:WINDIR\System32\conhost.exe"
$trayArgs = "--headless `"$exe`" tray"

if ($ClaudeHook) {
    $settings = Join-Path $env:USERPROFILE '.claude\settings.json'
    $command = ($exe -replace '\\', '/') + ' hook claude'
    if (-not (Test-Path $settings)) { [IO.File]::WriteAllText($settings, "{}`n", $utf8) }
    if ((Get-Content -Raw $settings).Contains($command)) {
        "Stop hook: already in $settings; left as it is"
    } else {
        $backup = "$settings.bak-$(Get-Date -Format yyyyMMdd-HHmmss)"
        Copy-Item $settings $backup
        "backup: $backup $((Get-FileHash $backup).Hash.ToLower())"
        $filter = New-TemporaryFile
        $out = New-TemporaryFile
        try {
            # Program text through a file, the command as a jq string argument:
            # no quoting crosses PowerShell's native-argument handling.
            $program = '.hooks.Stop = ((.hooks.Stop // []) | map(.hooks |= map(if ((.command // "") | contains("claude-save.ps1")) then (.command = $cmd | del(.timeout)) else . end)))' +
                ' | if ([.hooks.Stop[].hooks[]?.command] | index($cmd)) then . else .hooks.Stop += [{hooks: [{type: "command", command: $cmd}]}] end'
            [IO.File]::WriteAllText($filter.FullName, $program, $utf8)
            # jq writes UTF-8; read it as such, not in the console's code page.
            $previous = [Console]::OutputEncoding
            [Console]::OutputEncoding = $utf8
            try { $json = & jq --arg cmd $command --from-file $filter.FullName $settings }
            finally { [Console]::OutputEncoding = $previous }
            if ($LASTEXITCODE -ne 0) { throw 'jq failed; settings.json left as it was' }
            $text = ($json -join "`n") + "`n"
            [IO.File]::WriteAllText($out.FullName, $text, $utf8)
            & jq -e '.hooks.Stop' $out.FullName | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'the result does not parse; settings.json left as it was' }
            Copy-Item $out.FullName $settings -Force
            "settings: $settings $((Get-FileHash $settings).Hash.ToLower())"
        } finally {
            Remove-Item $filter, $out -ErrorAction SilentlyContinue
        }
    }
}

if ($Startup) {
    $folder = [Environment]::GetFolderPath('Startup')
    $old = Join-Path $folder 'pocket-speak hotkeys.lnk'
    if (Test-Path $old) {
        New-Item -ItemType Directory -Force "$Dest\backup" | Out-Null
        Move-Item -Force $old "$Dest\backup\pocket-speak hotkeys.lnk"
        "moved $old to $Dest\backup"
    }
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut((Join-Path $folder 'pocket-speak.lnk'))
    $link.TargetPath = $conhost
    $link.Arguments = $trayArgs
    $link.WorkingDirectory = $Dest
    $link.Description = 'pocket-speak: read aloud (tray, keys, reader)'
    $link.Save()
    "startup: $(Join-Path $folder 'pocket-speak.lnk') -> $conhost $trayArgs"
}

if ($Start) {
    $process = Start-Process -FilePath $conhost -ArgumentList $trayArgs -WorkingDirectory $Dest -PassThru
    "started the tray (conhost pid $($process.Id)); its log is $Dest\run\tray.log"
}
