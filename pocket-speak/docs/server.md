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
  but no Windows or macOS build was run.
