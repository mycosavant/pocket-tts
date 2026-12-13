# install.ps1: install the Windows read-aloud kit for this user.
#
#   install.ps1 -Binary PATH [-Dest DIR] [-ClaudeHook]
#
# Copies pocket-speak.exe (PATH, from `cargo build -p pocket-speak --release`)
# and speak.ps1, claude-save.ps1, hotkeys.ps1, voices.tsv into DIR (default
# %LOCALAPPDATA%\pocket-speak). Writes `config` (voice=alba) and
# state\autospeak (off) only if they are missing. Starts nothing, and adds
# nothing that starts at logon.
#
# -ClaudeHook adds claude-save.ps1 as a Stop hook to
# %USERPROFILE%\.claude\settings.json: it backs the file up first (beside it,
# .bak-<time>), prints both hashes, adds only that entry (with jq), checks the
# result parses, and does nothing if the entry is already there.
#
# The model is not downloaded here: copy a model directory into
# %LOCALAPPDATA%\pocket-tts-rs\<model>, or run `pocket-speak install`.
#
# Keep this file ASCII (Windows PowerShell 5.1 reads it in the ANSI code page).

param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [string]$Dest = (Join-Path $env:LOCALAPPDATA 'pocket-speak'),
    [switch]$ClaudeHook
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$utf8 = New-Object Text.UTF8Encoding($false)

New-Item -ItemType Directory -Force $Dest, "$Dest\bin", "$Dest\run", "$Dest\state" | Out-Null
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

if ($ClaudeHook) {
    $settings = Join-Path $env:USERPROFILE '.claude\settings.json'
    $script = (Join-Path $Dest 'claude-save.ps1') -replace '\\', '/'
    $command = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File $script"
    if (-not (Test-Path $settings)) { [IO.File]::WriteAllText($settings, "{}`n", $utf8) }
    if ((Get-Content -Raw $settings).Contains('claude-save.ps1')) {
        "Stop hook: already in $settings; left as it is"
        return
    }
    $backup = "$settings.bak-$(Get-Date -Format yyyyMMdd-HHmmss)"
    Copy-Item $settings $backup
    "backup: $backup $((Get-FileHash $backup).Hash.ToLower())"
    $filter = New-TemporaryFile
    $out = New-TemporaryFile
    try {
        # Program text through a file, the command as a jq string argument:
        # no quoting crosses PowerShell's native-argument handling.
        [IO.File]::WriteAllText($filter.FullName, '.hooks.Stop = ((.hooks.Stop // []) + [{hooks: [{type: "command", command: $cmd}]}])', $utf8)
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
