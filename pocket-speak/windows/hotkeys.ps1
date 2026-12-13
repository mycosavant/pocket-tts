# hotkeys.ps1: the read-aloud keys, as on the Linux desk (Hyprland):
#
# Superseded on 2026-12-12 by `pocket-speak tray` (keys, reader, notes) and
# `pocket-speak hook claude` (the Stop hook); kept in the kit for rollback.
#
#   F10                read the selection aloud (or stop)
#   Shift+F10          read the clipboard aloud
#   Win+F10            read the last Claude reply aloud (or stop)
#   Win+Shift+F10      toggle auto-speak of Claude replies
#   Win+Alt+F10        auto-speak: whole replies / first paragraph
#
# One hidden PowerShell process holds them with RegisterHotKey and runs
# speak.ps1, hidden, for each press. While it runs, these keys reach no other
# app: F10 no longer opens a menu bar, Shift+F10 no longer opens a context
# menu. A key another program already holds is skipped, and the log says so.
#
# PowerToys Keyboard Manager was the first choice and does not fit: its
# shortcuts must start with a modifier, so it cannot take F10 alone.
#
#   hotkeys.ps1              hold the keys until stopped (one instance)
#   hotkeys.ps1 -Stop        stop the running instance
#   hotkeys.ps1 -SelfTest    register, deliver each key to itself, log what
#                            it would run, unregister, exit; runs nothing
#
# Start it hidden:
#   powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File hotkeys.ps1
#
# The log is run\hotkeys.log beside speak.ps1, under 128 KiB.
# Keep this file ASCII (Windows PowerShell 5.1 reads it in the ANSI code page).

param([switch]$Stop, [switch]$SelfTest)

$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$runDir = Join-Path $root 'run'
$pidFile = Join-Path $runDir 'hotkeys.pid'
$log = Join-Path $runDir 'hotkeys.log'
$speak = Join-Path $root 'speak.ps1'
New-Item -ItemType Directory -Force $runDir | Out-Null

function Write-Log([string]$line) {
    try {
        if ((Test-Path $log) -and (Get-Item $log).Length -gt 65536) { Move-Item -Force $log "$log.old" }
        Add-Content -Path $log -Value "$(Get-Date -Format s) [$PID] $line" -Encoding ascii
    } catch {}
}

if ($Stop) {
    $old = (Get-Content $pidFile -ErrorAction SilentlyContinue | Select-Object -First 1)
    if ($old -match '^\d+$') {
        $process = Get-CimInstance Win32_Process -Filter "ProcessId = $old" -ErrorAction SilentlyContinue
        if ($process -and $process.CommandLine -like '*hotkeys.ps1*') {
            Stop-Process -Id ([int]$old) -Force
            Write-Log "stopped $old"
            "stopped $old"
        } else { 'not running' }
    } else { 'not running' }
    Remove-Item $pidFile -ErrorAction SilentlyContinue
    exit 0
}

$mutex = New-Object Threading.Mutex($false, 'Local\pocket-speak-hotkeys')
if (-not $mutex.WaitOne(0)) {
    Write-Log 'another instance holds the keys; exiting'
    exit 0
}

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class PocketSpeakHotkeys {
    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool RegisterHotKey(IntPtr hWnd, int id, uint modifiers, uint vk);
    [DllImport("user32.dll")]
    public static extern bool UnregisterHotKey(IntPtr hWnd, int id);
    [DllImport("user32.dll")]
    static extern int GetMessage(out MSG msg, IntPtr hWnd, uint min, uint max);
    [DllImport("user32.dll")]
    public static extern bool PostThreadMessage(uint thread, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("kernel32.dll")]
    public static extern uint GetCurrentThreadId();
    [StructLayout(LayoutKind.Sequential)]
    struct MSG { public IntPtr hwnd; public uint message; public IntPtr wParam; public IntPtr lParam; public uint time; public int x; public int y; }
    // The next hotkey's id, or -1 on WM_QUIT.
    public static int Next() {
        MSG msg;
        while (GetMessage(out msg, IntPtr.Zero, 0, 0) > 0) {
            if (msg.message == 0x0312) return (int)msg.wParam;
        }
        return -1;
    }
}
'@

$ALT = 0x1; $SHIFT = 0x4; $WIN = 0x8; $NOREPEAT = 0x4000; $F10 = 0x79
$keys = @(
    @{ Id = 1; Name = 'F10'; Mods = 0; Args = @('toggle', 'selection') },
    @{ Id = 2; Name = 'Shift+F10'; Mods = $SHIFT; Args = @('clipboard') },
    @{ Id = 3; Name = 'Win+F10'; Mods = $WIN; Args = @('toggle', 'claude') },
    @{ Id = 4; Name = 'Win+Shift+F10'; Mods = ($WIN -bor $SHIFT); Args = @('auto', 'toggle') },
    @{ Id = 5; Name = 'Win+Alt+F10'; Mods = ($WIN -bor $ALT); Args = @('auto-length', 'toggle') }
)
$held = @{}
foreach ($key in $keys) {
    if ([PocketSpeakHotkeys]::RegisterHotKey([IntPtr]::Zero, $key.Id, $key.Mods -bor $NOREPEAT, $F10)) {
        $held[$key.Id] = $key
        Write-Log "holding $($key.Name)"
    } else {
        Write-Log "could not take $($key.Name): error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()) (1409: another program holds it)"
    }
}
if (-not $SelfTest) { Set-Content -Path $pidFile -Value $PID -Encoding ascii }

$thread = [PocketSpeakHotkeys]::GetCurrentThreadId()
if ($SelfTest) {
    foreach ($id in $held.Keys) { [void][PocketSpeakHotkeys]::PostThreadMessage($thread, 0x0312, [IntPtr]$id, [IntPtr]::Zero) }
    [void][PocketSpeakHotkeys]::PostThreadMessage($thread, 0x0012, [IntPtr]::Zero, [IntPtr]::Zero)
}

try {
    while (($id = [PocketSpeakHotkeys]::Next()) -ge 0) {
        $key = $held[$id]
        if (-not $key) { continue }
        $argumentList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-WindowStyle', 'Hidden', '-File', "`"$speak`"") + $key.Args
        if ($SelfTest) {
            Write-Log "self-test: $($key.Name) would run powershell.exe $($argumentList -join ' ')"
            continue
        }
        Write-Log "$($key.Name): speak.ps1 $($key.Args -join ' ')"
        Start-Process -FilePath 'powershell.exe' -ArgumentList $argumentList -WindowStyle Hidden -WorkingDirectory $root
    }
} finally {
    foreach ($id in $held.Keys) { [void][PocketSpeakHotkeys]::UnregisterHotKey([IntPtr]::Zero, $id) }
    if (-not $SelfTest) { Remove-Item $pidFile -ErrorAction SilentlyContinue }
    Write-Log 'released the keys'
    $mutex.ReleaseMutex()
}
