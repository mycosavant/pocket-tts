# The desk reader: `pocket-speak serve`

Written 2026-12-12 with the change that added it (branch `feat/speak-daemon`).
What was run is tagged RAN, what was read in the code READ.

## Why

Until now each read aloud was a new `pocket-speak` process, started by
`hypha-speak` (omamod's read-aloud plugin). That had three costs:

- **The model loaded on every read.** A two-sentence read took 0.72-0.99 s of
  wall time, of which generation was 0.36-0.49 s and first audio came 75-82 ms
  into generation (RAN 2026-12-12, `--out`, `english_2026-10`, 2 threads, with
  another lane's cargo build on the machine, load average 16).
- **A reply that landed mid-read cut the read off.** With `auto_length=full`,
  two Claude sessions finishing close together meant the first reply was lost.
- **A wedged device ended the read, or (before `ceca050`) never ended it.**

## The design

`pocket-speak serve` is one process that loads the model and listens on a Unix
socket. `pocket-speak say` sends it text; `stop`, `skip`, `status` and `quit`
control it. One request per connection: a header line (`say mode=queue
source=claude-auto voice=alba`, values `%XX`-escaped), then the text until the
client shuts its side; the reply is one line, `ok ...` or `err ...`. The
client exits 3 when no server is listening, or when the one listening is
exiting (it answers `err exiting`), so a script can start one and retry with
`say --wait MS`.

- **The model loads before the socket exists.** A client that can connect
  gets fast first audio; one that starts the server waits out the load with
  `--wait`. A lock file next to the socket keeps it to one server per socket;
  a second `serve` exits 0.
- **Queue or replace.** `say` cuts off what is playing and empties the queue
  (`replace`, the default): a key, a click or a menu entry means "read this
  now". `say --queue` waits its turn: a Claude reply that arrives on its own
  should not cut off the one being read. Two rules bound the queue: a text
  identical to one playing or waiting is dropped (a Stop hook that fires
  twice; with `say --id`, the ids are compared instead, since hypha-speak may
  send only a reply's first paragraph, which two replies can share), and at most `--max-queue` (default 3) wait, the oldest dropped past
  that, since a listener that far behind wants the newest. hypha-speak uses
  `--queue` only for auto-spoken replies, and only while `auto_policy=queue`
  (its default); `auto_policy=replace` restores the old cut-off.
- **`skip` ends the read and keeps the queue; `stop` empties it too.**
- **State for the bar.** With `--state PATH` the server rewrites one JSON
  object in place on every change: `state` (`speaking`/`idle`), `text` (the
  first 80 characters), `source`, `queued`, `server: true`, `pid`, and
  `error` after a failed read. The `pid` lets a watcher tell that the server
  died mid-read and reset a state that would otherwise say `speaking` for
  good. That is the shape hypha-speak's bar widget already reads,
  plus `queued`.
- **Failures.** `--on-error COMMAND` runs `COMMAND "message"` through `sh`. A
  read that fails on the audio device (none to open, or one not recovered)
  also drops the queue, which would only fail the same way.
- **Stderr may close under it.** The server outlives what started it, so
  every diagnostic goes through `log()`, which ignores a failed write;
  `eprintln!` panics on a closed stderr, and did, killing the reader thread
  and leaving the state at `speaking` (RAN, below). Nothing is printed while
  the queue's lock is held. If the reader thread panics anyway, the state is
  reset with an error.
- **Memory.** `--idle-exit SECS` ends the server after that long with nothing
  to read; hypha-speak passes 900 by default (`idle_exit=` in its config).
- **A voice or model per request.** `say --voice` and `say --model` apply to
  that read; the server caches loaded voices and reloads the engine when the
  model changes. A changed `--threads` needs a new server: `pocket-speak quit`
  (or `hypha-speak restart`).

## Losing the audio device (`playback.rs`)

The player now reopens a lost device instead of ending the read:

- **Detection.** The device is lost when cpal reports `DeviceNotAvailable` or
  `StreamInvalidated`, or when the data callback has not run for 2 s, or for
  300 ms after a backend error such as ALSA's POLLERR. Underruns are ignored.
- **Recovery.** The stream is dropped and the *default* output device opened
  again every 500 ms for up to 15 s, at whatever rate it now has. The player
  keeps the samples since the start of the chunk being heard (`mark()` is
  called at each chunk) and replays from there, so a sentence cut mid-word is
  heard again whole. "Being heard" allows 200 ms for what the device may
  still have held. Past 15 s the read ends with `audio output stopped`.
- **Only progress counts as recovered.** The 15 s run from the first loss
  until a stream plays past the point where the last one was lost. A device
  that takes a little after each reopen and wedges again (or a headset that
  drops more often than a chunk lasts) ends the read instead of replaying one
  sentence forever.
- **A paragraph's pause belongs to the chunk after it**: it is played after
  that chunk's mark, so a loss in the pause replays the next chunk, not the
  one before.
- **The first open retries for 2 s**, then fails: no device at all is an
  error to report, not to wait out, but PipeWire can refuse an open for a
  moment.
- The one-shot `pocket-speak` gets the same recovery.

## What was run, 2026-12-12

All playback went to a PipeWire null sink, never the speakers: the test
process alone was routed with `PIPEWIRE_NODE=<sink>` and
`PIPEWIRE_PROPS={ node.dont-fallback=true node.dont-reconnect=true }`, and the
sink's monitor was recorded with `pw-record`. Calibrated with silence first
(RAN): the routed stream sat on the null sink while an unrouted control went to
the default sink; after the sink was unloaded the routed stream errored
instead of moving to the speakers, and opening one with the sink absent
failed rather than falling back. Every check also asserted that no stream of
ours was on the default sink and that the default sink never changed.

- **Unit tests** (RAN): 21 pass in `crates/cli` (`cargo test -p pocket-speak`),
  clippy `-D warnings` and `cargo fmt --check` clean. The player is driven
  through a fake device that can wedge, report itself gone, refuse opens, or
  come back at another rate. Each recovery and queue test was made to fail by
  breaking its rule: no recovery, a rewind that ignores chunk marks, a gone
  device not reported (fails after 60 s), no give-up (fails at 30 s), cancel
  ignored, no duplicate check, replace keeping the queue, no queue limit, and
  a first open that does not retry.
- **Queue** (RAN): `say --queue` twice and the same text a third time answered
  `playing`, `queued 1`, `duplicate`; both texts were heard in order.
- **First audio** (RAN, three runs each, two sentences, load average 3.5):
  `say` to a warm server, 0.28-0.32 s from the request to sound on the sink;
  the one-shot `pocket-speak`, 0.56-0.60 s from launch. Both figures include
  the sink and the 20 ms window of the onset detector, so only the
  difference (about 0.27 s) means much.
- **Resources** (RAN): the idle server holds 257 MB resident (398 MB peak
  after a read), 4 threads, and used no CPU ticks over 5 s idle.
- **Device lost and back** (RAN): with a three-paragraph read playing, the
  null sink was unloaded, and loaded again 3 s later. The server logged one
  POLLERR-style line with a count, then `audio reopened 3066 ms after it was
  lost; replaying from the start of the chunk`, and the rest of the read (17 s
  of speech) arrived on the new sink; the state went back to idle with no
  error. **Calibration:** the installed binary (`ceca050`, the stall rule
  without recovery) given the same removal exited 1 with `audio output
  stopped` and nothing reached the returned sink.
- **Device never back** (RAN): the read ended 15.6 s after the sink went, the
  state carried the error, `--on-error` ran with the message, and the queued
  reply was dropped.
- **hypha-speak end to end** (RAN, scratch `XDG_*` dirs, stub `notify-send`):
  two `hypha-claude-save` hooks fired at once started one server (the other
  `serve` found the lock and left quietly), and both replies were read, one
  queued behind the other. `skip` moved on to the queued reply, `toggle`
  stopped, `restart` ended the server, and with an installed `pocket-speak`
  that has no `serve` hypha-speak fell back to one process per read.

**After review, the same day** (RAN, same null-sink setup):

- 24 unit tests pass in `crates/cli` (31 engine, 5 with-models skipped as
  before). New tests, each made to fail first: a device that takes 2,400
  samples after each reopen and wedges again ends the read (with the old
  "anything consumed counts" rule the test hung until its 10 s timeout); a
  loss in the pause before a chunk replays that chunk (fails when the pause
  is pushed before the mark); ids decide the duplicate check (fails when ids
  are ignored); a server that is exiting answers `err exiting` (fails on the
  old wording). The 200 ms latency allowance has no test of its own: the
  pause test passes without it.
- **A closed stderr.** A server whose stderr reader was gone, then made to
  log by unloading the sink: it carried on, recovered the read and took the
  next one. Calibration: the same binary built with `eprintln!` died, and the
  state stayed `speaking`.
- **A Stop hook's pipe.** hypha-claude-save run as Claude Code runs a hook,
  its output to a pipe: with this hypha-speak the pipe closed 0.46 s later;
  with the previous one it stayed open 220 s, until the drain was killed by
  hand (the drain held it for the server's life). The server now runs in `/`.
- **A server that cannot start** (a model not installed): hypha-speak gave up
  after 0.3 s with the server's last log line and read it the old way;
  the previous version waited 20 s and then failed. A first test of this
  found the one-shot path was getting an empty stdin (bash gives a
  background job `/dev/null`); fixed with an explicit `<&0`.
- **A server killed mid-read** (`kill -9`): the watcher set the state idle
  within 1.5 s and said so; with the previous version the state stayed
  `speaking` until something ran `hypha-speak status`.
- The device lost and back, never back, and the hypha-speak end-to-end run
  were repeated and behaved as above; a read with no device at all now drops
  the queue too.
- A loss line printed by the server reached `server.log` only later (`head`
  buffers), so `server.log` is not a live view.

Two things the first checks found and fixed: a `--help | grep -q` probe under
`pipefail` always failed (so hypha-speak never used the server), and PipeWire
can refuse an ALSA open for a moment, so the first open now retries for 2 s.

## Not established

- A real PipeWire restart, a real Bluetooth headset, or the real ALSA wedge
  of 2026-12-12. The null-sink removal is the stand-in; its error
  (`snd_pcm_poll_descriptors_revents` failing with -2) is not the POLLERR of
  that day.
- That the replay starts at the right *word*: the tests show it starts at the
  chunk's first sample; nobody listened.
- Following a *new default device* mid-read: the default sink was never
  changed in these checks. PipeWire normally moves a live stream to a new
  default itself, so the player only sees the device go when the stream dies.
- The bar widget with the new `queued` field was linted (no new warnings),
  not looked at on a bar.
- While cpal's ALSA thread reports a dead device it spins: 760-785 k identical
  errors in the ~0.3 s before the stream is dropped (5.1 M in 2 s for the old
  binary). The count is printed once, but it is CPU spent.
- `serve` is Unix-only (`#[cfg(unix)]`); the rest builds as before elsewhere,
  but no Windows or macOS build was run. *This said so until 2026-12-12
  (branch `feat/windows`): `serve` now runs on Windows over a named pipe; see
  below.*

## Windows (branch `feat/windows`, 2026-12-12)

- **Transport.** A named pipe, `\\.\pipe\pocket-speak-<16 hex>`, the hex
  from the SHA-256 of the `--socket` path, which keeps its other job: the lock
  file sits beside it. Default `%LOCALAPPDATA%\pocket-speak\run\server.sock`.
  The pipe's DACL is `D:P(A;;GA;;;OW)` (its owner only), it rejects remote
  clients, and the first instance is made with `FILE_FLAG_FIRST_PIPE_INSTANCE`.
  Each client gets its own thread, since a pipe read has no timeout.
- **Framing.** A pipe cannot be half-closed, so a Windows client puts the
  body's byte length in the header (`length=N`); the server reads that many
  bytes. Without `length` it still reads to the end of the stream, so the Unix
  client is unchanged.
- **`--on-error`** runs `cmd /C COMMAND` with the message in
  `%POCKET_SPEAK_ERROR%`, never on the command line, and no console window.
- **`--log PATH`** (every platform) sends diagnostics to PATH, capped at
  64 KiB over the server's life: Windows has no `head -c` to put in the way.
- **The lock file is opened without truncation**: on Windows, truncating a
  file another process has locked fails, which would turn the race loser's
  quiet exit into an error.
- **`POCKET_SPEAK_OUTPUT=null`** plays to no device: a thread takes the
  samples at real time and drops them. For testing everything around playback
  where the speakers must stay quiet. `pocket-speak device` names the device a
  read would use without opening it.
- The wrapper, Stop hook and keys are PowerShell, in `windows/` (each script's
  header says how it works); `windows/install.ps1` installs them.


### What was run on Windows, 2026-12-12 (effatha, Windows 11, PowerShell 5.1)

- **Build and tests** (RAN): `cargo build`, `cargo test` (30 pass, the pipe
  test among them: a request with `length=`, eight clients at once, exit 3's
  "no server" before the pipe exists) and `cargo clippy --all-targets`, clean.
  On Linux the same 30 pass, clippy and `fmt --check` clean. The null-output
  test was made to fail by draining 10 s per tick (it passed in 20 ms).
- **Synthesis** (RAN): a WAV of two sentences, 3.28 s at 24 kHz, peak 21798,
  in 0.76 s with the model copied from a Linux cache (SHA-256s matched).
- **The kit, silently** (RAN, scratch install with `output=null`, in the
  interactive session through a one-shot scheduled task): a read started the
  reader and the state said `speaking`; `toggle` stopped it; the Stop hook
  saved a reply with auto-speak off and queued its first paragraph with it
  on; the same reply again was a duplicate; the transcript fallback saved its
  text; the clipboard was read (and the user's clipboard put back); a read
  with an unknown voice put the error in the state, in the capped log and
  through `--on-error` to a note; the reader left after `idle_exit`, and a
  client then exited 3. A reader started by a `powershell -File` that then
  exited kept reading, and `restart` ended it. UTF-8 (`café`, an em dash)
  came through the hook and stdin byte for byte.
- **Keys** (RAN, `hotkeys.ps1 -SelfTest`): all five registered in the
  interactive session, and each, delivered as a `WM_HOTKEY` to the listener's
  own thread, mapped to the right `speak.ps1` command. No key was pressed.
- **The Stop hook through Claude Code** (RAN): `claude -p` in a scratch
  directory ran the hook and `claude-last.md` held the reply.

### Not established on Windows

- Anything heard: nothing was played to a device.
- `selection` live: sending a copy key to the focused window would have hit
  the maintainer's own window. Which apps take ctrl+insert is from memory.
- A physical key press reaching the listener, and toasts being seen.
- That the pipe refuses another local user: only the owner was tried.

## The tray: one resident process on Windows (branch `feat/tray`, 2026-12-12)

The PowerShell kit above was slow and did not reach WSL: each key press
started a hidden PowerShell (1-5 s before anything happened, RAN from its
speak.log), the selection key's synthetic ctrl+insert came back empty 3 of 5
presses, and Claude sessions in WSL had no hook. `pocket-speak tray` replaces
the keys, the wrapper and the reader with one process, and `pocket-speak hook
claude` replaces the Stop hook script. The scripts stay in the kit for
rollback; the binary reads the same files (`config`, `state\autospeak`,
`voices.tsv`, `run\claude-last.md`) in the same formats.

- **One process.** `tray` is the reader (`serve` on a thread, the model
  kept loaded: no `idle_exit`), the five keys (RegisterHotKey on its own
  window, handled in process), an icon in the notification area with a menu
  (read the clipboard or the last reply, stop, skip, auto-read on or off,
  first paragraph only, voice from the installed ones in voices.tsv, open
  the log folder, quit), and notes as tray balloons with no sound (`notes=off`
  in `config`: the log only). The icon is grey idle, blue with auto-read on,
  green while reading; the tooltip says which. Keys and menu go to a worker
  thread, which talks to the reader through its pipe like any client, so
  hooks, WSL and `pocket-speak say` share the one reader. A key another
  program holds (a running hotkeys.ps1) is retried every 10 s.
- **Started at logon** by a Startup shortcut to `conhost.exe --headless
  pocket-speak.exe tray`: the binary is a console program, and a shortcut
  straight to it would open a terminal window (Windows Terminal is the
  default console here). `--headless` gives it a console with no window
  (RAN: no new visible window, no new Windows Terminal).
  There is no "read the selection" in the menu: opening it moves the focus
  to the taskbar.
- **One tray per kit** (a named mutex); `tray --stop` closes it and waits
  for the process to exit. A reader a
  script started is asked to quit and the tray takes the pipe; if the
  reader ends (`pocket-speak quit`), the tray starts it again, reading
  `model` and `threads` afresh. The listener now stops with its server, so a
  server can start again in the same process (the pipe it held refused the
  new one's first instance: RAN, "Access is denied", before the fix).
- **The hook** (`hook.rs`) reads the hook JSON, takes `last_assistant_message`
  or else the transcript's assistant text after the last user line, saves
  it to `run\claude-last.md` (through a temporary file and a rename), and
  with auto-speak on queues it on the reader (first paragraph unless
  `auto_length=full`; id `SESSION:HASH` as claude-save.ps1, so a second
  firing is a duplicate). No reader: it starts the tray detached, with no
  console window, null stdio and our standard handles not inherited, so
  Claude's pipes close when the hook exits. If a tray is already up but its
  reader does not answer (no model, say), the hook tries for 1.5 s and gives
  up rather than make every turn wait 20 s. It always
  exits 0; problems go to `run\hook.log`.
- **From WSL**, the Stop hook runs the Windows binary through interop:
  `/mnt/c/Users/onemind/AppData/Local/pocket-speak/bin/pocket-speak.exe hook
  claude --wsl-root "$(wslpath -w /)"`. The reply normally comes from
  `last_assistant_message`; a Linux `transcript_path` is read through
  `\\wsl.localhost\<distro>\...` only when `--wsl-root` is given. No reader
  runs inside WSL.
- **The selection** (`selection.rs`) comes from UI Automation first: the
  focused element's TextPattern (or the nearest of three ancestors that has
  one) gives its selected text without the clipboard or a key, and an empty
  answer there means nothing is selected; a UI Automation call that fails
  (a hung app) is reported, and no key is sent. Only an app with no
  TextPattern gets the old copy: ctrl+insert (`copy_key`), waiting up to
  800 ms for the clipboard's sequence number to change, then putting back
  every format it saved (not bitmaps, metafiles or OLE's own formats), marked
  to stay out of clipboard history. A copy that lands after 800 ms is not
  undone. `copy_key=none` never copies. Each UI Automation call to a hung app
  times out in 2 s, but a read makes up to a dozen, and a Stop waits behind
  a read in progress.

**The seam for dictation** (not built): every key and menu entry is an
`actions::Action`, bound in `actions::KEYS` and carried out by
`actions::perform` against a `Desk` (the platform: selection, clipboard,
notes). Dictation would be an action (F9, as omarchy-dictation on Linux),
audio input a `capture` module beside `playback` owned by the reader, and
the text handed to the Desk to type or paste.

**Files the tray and hook write**, each bounded: `run\tray.log` (rotated to
`tray.log.old` past 64 KiB, so at most 128 KiB, lines time-stamped UTC),
`run\hook.log` (the same), `run\state.json` (one object), `run\claude-last.md`
(one reply, at most what the hook read: 16 MiB of stdin), `config` and
`state\autospeak` (rewritten whole). `serve --log` keeps its 64 KiB cap.

### What was run, 2026-12-12 (effatha, Windows 11)

All with `output=null` (no device opened), a scratch kit, `keys=off` and
`notes=off` unless said; keys were delivered as `WM_HOTKEY` posted to the
tray's window, not pressed.

- **Build** (RAN): `cargo build/test/clippy -D warnings` on Windows, 45 tests
  pass; on Linux the same 45, clippy and `fmt --check` clean.
- **Memory** (RAN): ready 0.7-0.8 s after start; 189-190 MB working set
  idle with the model loaded, 259-262 MB after reads, 381 MB peak (the
  load), 13 threads. The conhost holding its console is separate.
- **Latency** (RAN): `Win+F10` to `ok playing` 1-5 ms; the read's first
  audio 54-157 ms after it started (null output, so no device open time);
  the PowerShell kit took 1-5 s before anything happened.
- **Keys** (RAN): Win+F10 read the saved reply and, pressed again while
  reading, stopped it; Win+Shift+F10 and Win+Alt+F10 flipped
  `state\autospeak` and `auto_length` and kept the rest of `config`;
  Shift+F10 read the clipboard (only its length logged); F10 with the
  focused window answering no TextPattern and `copy_key=none` said "nothing
  to read" without a key sent. A tray that wanted the keys while hotkeys.ps1
  held them logged 1409 for each and kept trying.
- **Hook** (RAN): a reply queued in 44-52 ms, the same reply again was a
  duplicate, `café —` survived byte for byte; with no reader the hook
  started the tray and the reply played, the hook back in ~0.5 s.
- **WSL** (RAN): a real `claude -p` in a scratch WSL directory, with the
  hook in its project settings, saved the reply in the Windows kit and the
  tray read it; the transcript fallback read a Linux path through
  `--wsl-root`; a tray started from WSL ran on in the desktop session.
- **UI Automation** (RAN, `pocket-speak selection --window`): a WPF TextBox
  of my own (never focused, off screen) gave its selection; WinForms TextBox
  and RichTextBox test windows gave none (TextPattern or selection not
  exposed while unfocused; not dug into). Probing for a TextPattern only (no
  text read) in the desk's open windows: Notepad (Win32 RichEditD2DPT),
  Windows Terminal (XAML) and Zen (Gecko) have one; warp-oss, Obsidian
  (Electron, which may build its tree only once asked) and the console
  windows have none, so F10 there falls back to the copy.

### Not established

- Anything heard, and a real device's open time in the latency.
- A physical key press; the menu and the balloons seen (the menu was never
  opened, the balloons were off in the scratch kit).
- The copy fallback live: sending ctrl+insert would have gone to the
  maintainer's window. Its save and restore of the clipboard is unrun.
- Selection read through focus in Notepad, Windows Terminal or Zen:
  only that they expose a TextPattern was checked.
- Explorer restarting (the icon is re-added on `TaskbarCreated`, unrun),
  and the icon's retry when the taskbar is not ready at logon (unrun).
- A reviewer's findings fixed after the runs above and re-run only through
  the scratch tray test: see the commit body.

### Windows Terminal and a program's own selection (2026-12-12)

The tray said "the selection is empty" for text selected in Windows Terminal
(effatha's tray.log: `0 chars via uia XAML/TermControl`, five presses).
Windows Terminal's own selection reads fine through UI Automation (RAN: a WT
window of our own, a range selected through its TextPattern, read back whole).
The tab most likely ran Claude Code with `"tui": "fullscreen"` (READ:
effatha's settings), which captures the mouse and draws its own selection, so
the terminal truly has none; Claude Code copies such a selection when the
mouse is let go (`copyOnSelect`, from its docs; the default was not
established). Now a terminal whose answer is empty reads the clipboard if it
changed in the last 15 s (the tray's worker watches the sequence number every
200 ms; our own copy fallback does not count), and sends no key: with no
selection of its own, Windows Terminal passes a copy key on to the program as
input (its documented behaviour; not run, the maintainer was at the machine).
`selection --window HWND --key SECS` answers as F10 would for a window that is
not focused (RAN on effatha, a WT window of our own: a copy 2 s into the
watch was read; no copy gave 0 chars; a WT selection was read as the
selection even with a newer copy).

**Not established:** that the maintainer's failing tab was Claude Code's
fullscreen view; Claude Code's `copyOnSelect` default; a physical F10 in
Windows Terminal with the fix (it was not deployed by this lane: the deploy
was refused by the session's permission check, and is left to the lead).
The same gap exists on Linux: Claude Code's fullscreen selection is not the
primary selection, so F10 there reads whatever was last selected elsewhere;
Shift+F10 reads its copy.
