# claude-save.ps1: Claude Code Stop hook, on Windows. The twin of omamod's
#
# Superseded on 2026-12-12 by `pocket-speak tray` (keys, reader, notes) and
# `pocket-speak hook claude` (the Stop hook); kept in the kit for rollback.
# hypha-claude-save: saves the reply that just finished to
# run\claude-last.md (beside speak.ps1) for `speak.ps1 claude`, and reads it
# aloud right away when auto-speak is on (`speak.ps1 auto`).
#
# Reads the hook's JSON on stdin. Uses last_assistant_message when Claude
# Code sends it, else the assistant text after the last user line of the
# transcript. Not ported: hypha-claude-save's phone=on (OSC 7502 to the
# terminal), which needs warp-dev's speak-to-phone.
#
# Settings entry (install.ps1 -ClaudeHook adds it):
#   "hooks": {"Stop": [{"hooks": [{"type": "command", "command":
#     "powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:/.../claude-save.ps1"}]}]}
#
# Keep this file ASCII (Windows PowerShell 5.1 reads it in the ANSI code page).

$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$runDir = Join-Path $root 'run'
$utf8 = New-Object Text.UTF8Encoding($false)
New-Item -ItemType Directory -Force $runDir | Out-Null

[Console]::InputEncoding = $utf8
$raw = [Console]::In.ReadToEnd()
try { $hook = $raw | ConvertFrom-Json } catch { exit 0 }

$reply = ''
$last = $hook.PSObject.Properties['last_assistant_message']
if ($last -and $last.Value -is [string]) { $reply = $last.Value }

if (-not $reply) {
    $transcript = $hook.PSObject.Properties['transcript_path']
    if (-not $transcript -or -not $transcript.Value -or -not (Test-Path -LiteralPath $transcript.Value)) { exit 0 }
    $entries = foreach ($line in [IO.File]::ReadAllLines($transcript.Value, $utf8)) {
        if ($line.Trim()) { try { $line | ConvertFrom-Json } catch {} }
    }
    $entries = @($entries)
    $lastUser = -1
    for ($i = 0; $i -lt $entries.Count; $i++) {
        if ($entries[$i].PSObject.Properties['type'] -and $entries[$i].type -eq 'user') { $lastUser = $i }
    }
    $texts = New-Object Collections.Generic.List[string]
    for ($i = $lastUser + 1; $i -lt $entries.Count; $i++) {
        $entry = $entries[$i]
        if (-not $entry.PSObject.Properties['type'] -or $entry.type -ne 'assistant') { continue }
        if (-not $entry.PSObject.Properties['message']) { continue }
        foreach ($part in @($entry.message.content)) {
            if ($part -and $part.PSObject.Properties['type'] -and $part.type -eq 'text') { $texts.Add([string]$part.text) }
        }
    }
    $reply = $texts -join "`n`n"
}

if (-not $reply -or $reply.Trim() -eq '') { exit 0 }

# Two sessions can finish at once: each writes its own file, so neither
# overwrites the other's before it is renamed, or before it is spoken.
$mine = Join-Path $runDir "claude-reply.$PID.md"
try {
    [IO.File]::WriteAllText($mine, $reply + "`n", $utf8)
    $temp = Join-Path $runDir "claude-last.md.$PID"
    Copy-Item -LiteralPath $mine $temp -Force
    Move-Item -LiteralPath $temp (Join-Path $runDir 'claude-last.md') -Force

    $speak = Join-Path $root 'speak.ps1'
    $auto = & $speak auto
    if ($auto -eq 'on') {
        # The id names the whole reply, for the reader's duplicate check:
        # auto-speak may send only its first paragraph, which two replies share.
        $session = ''
        if ($hook.PSObject.Properties['session_id']) { $session = [string]$hook.session_id }
        $hash = (Get-FileHash -LiteralPath $mine -Algorithm SHA256).Hash.ToLower().Substring(0, 16)
        & $speak claude-auto $mine "${session}:$hash" | Out-Null
    }
} finally {
    Remove-Item -LiteralPath $mine -Force -ErrorAction SilentlyContinue
}
exit 0
