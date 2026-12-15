//! `pocket-speak serve`: one long-running reader, fed text over a Unix socket
//! (a named pipe on Windows, see `pipe`).
//!
//! A new `pocket-speak` per read loads the model every time (about 0.3 s of
//! the ~0.4 s before first audio, measured 2026-12-12) and can only cut off
//! the read before it. The server loads the model once, keeps a queue, and
//! takes `stop` and `skip`. Each request is one connection: a header line,
//! then for `say` the text until the client shuts its side. The reply is one
//! line, `ok ...` or `err ...`.
//!
//! **Queue or replace.** `say` comes in two modes. `replace` (the default)
//! cuts off what is playing and drops the queue: someone pressed a key and
//! wants this now. `queue` plays after what is playing, for replies that
//! arrive on their own: a second Claude reply landing mid-read waits its turn
//! instead of cutting the first off. A queued text identical to one playing
//! or waiting is dropped (a hook that fires twice), and at most `max_queue`
//! wait: past that the oldest waiting one goes, since a listener that far
//! behind wants the newest.
//!
//! The state goes to `--state` as one JSON object, rewritten in place, for a
//! bar widget to watch. A read that fails runs `--on-error` with the message.
//! A read the device drops is reopened by the player (see `playback`); one it
//! cannot recover drops what waited when it began too, which would only fail
//! the same way. With `--idle-exit`, the server exits after that long with
//! nothing to read (only `say` counts, not `status`), so an idle desk does
//! not hold the model's memory.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pocket_tts_engine::text::{self, Chunking};
use pocket_tts_engine::{Cancel, Engine, LoadOptions, Voice};

use crate::{Ended, ReadError, default_model_dir, log, playback, read_chunks, voice_path};

/// The most a request may carry; a reply is a few kB of Markdown.
const MAX_REQUEST: u64 = 4 << 20;

pub struct ServeOptions {
    pub socket: PathBuf,
    pub state: Option<PathBuf>,
    pub idle_exit: Option<Duration>,
    pub model: String,
    pub model_dir: Option<PathBuf>,
    pub voice: Option<String>,
    pub threads: usize,
    pub quantize: bool,
    pub max_queue: usize,
    pub on_error: Option<String>,
    /// Where diagnostics go, rotated past `caplog::LOG_MAX`; None: stderr.
    pub log: Option<PathBuf>,
    /// Told of each state change and failed read, in process: the tray's
    /// icon and notes. Called with the queue's lock held, so it must not
    /// block (the tray sends on a channel and posts a message).
    pub events: Option<Events>,
    /// Where to mark when each Wayland selection last changed, watched for
    /// the life of the server (see `watch`); ignored on Windows.
    pub watch_selections: Option<PathBuf>,
}

pub type Events = Arc<dyn Fn(Event<'_>) + Send + Sync>;

/// What [`ServeOptions::events`] hears. Only the tray (Windows) listens.
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Event<'a> {
    /// The model is loaded and the pipe or socket is listening.
    Ready,
    /// The state as `--state` would write it.
    State { speaking: bool, queued: usize },
    /// A read failed with this message.
    Failed(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Replace,
    Queue,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub text: String,
    pub source: String,
    pub voice: Option<String>,
    pub model: Option<String>,
    pub plain: bool,
    /// Names the text for the duplicate check, when the sender knows better
    /// than the text (a hook that sends a cut-down reply sends the id of the
    /// whole one).
    pub id: Option<String>,
}

impl Item {
    fn same_as(&self, other: &Item) -> bool {
        match (&self.id, &other.id) {
            (Some(a), Some(b)) => a == b,
            _ => self.text.trim() == other.text.trim(),
        }
    }
}

/// The queue and what is playing: the policy, apart from the engine.
#[derive(Default)]
pub struct Queue {
    pub waiting: VecDeque<Item>,
    pub playing: Option<(Item, Cancel)>,
    /// How many items have ever been put in `waiting`: what came after a
    /// point (a read starting) is the last this-minus-then of them.
    pub pushed: u64,
}

/// What `say` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Accepted {
    /// Will play next; anything playing was cut off.
    Now,
    /// Waits behind this many.
    Queued(usize),
    /// The same text is already playing or waiting.
    Duplicate,
}

impl Queue {
    pub fn say(&mut self, item: Item, mode: Mode, max_queue: usize) -> Accepted {
        match mode {
            Mode::Replace => {
                self.stop();
                self.waiting.push_back(item);
                self.pushed += 1;
                Accepted::Now
            }
            Mode::Queue => {
                let same = |other: &Item| other.same_as(&item);
                if self.playing.as_ref().is_some_and(|(p, _)| same(p))
                    || self.waiting.iter().any(same)
                {
                    return Accepted::Duplicate;
                }
                self.waiting.push_back(item);
                self.pushed += 1;
                while self.waiting.len() > max_queue.max(1) {
                    self.waiting.pop_front();
                }
                if self.playing.is_none() && self.waiting.len() == 1 {
                    Accepted::Now
                } else {
                    Accepted::Queued(self.waiting.len())
                }
            }
        }
    }

    pub fn skip(&mut self) {
        if let Some((_, cancel)) = &self.playing {
            cancel.cancel();
        }
    }

    pub fn stop(&mut self) {
        self.waiting.clear();
        self.skip();
    }

    /// Drops what was waiting when `pushed` was `since`, and keeps what came
    /// after: the newer ones arrive at the back, and only the oldest go past
    /// `max_queue`.
    pub fn drop_waiting_from_before(&mut self, since: u64) {
        let newer = usize::try_from(self.pushed - since).unwrap_or(usize::MAX);
        let older = self.waiting.len().saturating_sub(newer);
        self.waiting.drain(..older);
    }
}

struct Inner {
    queue: Queue,
    quitting: bool,
    last_active: Instant,
    last_error: Option<String>,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    options: ServeOptions,
    /// Set when the reader has ended: the listener stops, so the tray can
    /// start a new server in the same process (a pipe it still held would
    /// refuse the new one's first instance).
    stopped: std::sync::atomic::AtomicBool,
    /// Requests being answered: each holds a pipe instance on Windows.
    #[cfg_attr(unix, allow(dead_code))]
    open: std::sync::atomic::AtomicUsize,
}

pub fn serve(options: ServeOptions) -> Result<(), String> {
    let dir = options
        .socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("--socket needs a directory")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    // One server per socket: the lock is held for the life of the process.
    // Not truncated: on Windows truncating a file another process has locked
    // fails, and the loser of a race must see the lock, not an error.
    let lock_path = options.socket.with_extension("lock");
    let socket = options.socket.clone();
    let Some(lock) = take_lock(&lock_path, LOCK_WAIT, || serving(&socket))? else {
        // Not an error: two clients raced to start one, and the other won.
        log("pocket-speak: another server holds this socket's lock");
        return Ok(());
    };
    // Only the server holding the lock watches; dropped on every way out,
    // and before the lock is let go (below), so they never remove the
    // `watching` of the server that takes it next.
    #[cfg(not(windows))]
    let watchers = options.watch_selections.as_deref().map(crate::watch::start);

    let shared = Arc::new(Shared {
        inner: Mutex::new(Inner {
            queue: Queue::default(),
            quitting: false,
            last_active: Instant::now(),
            last_error: None,
        }),
        wake: Condvar::new(),
        options,
        stopped: std::sync::atomic::AtomicBool::new(false),
        open: std::sync::atomic::AtomicUsize::new(0),
    });

    // The model loads before the socket exists, so a client that can connect
    // gets the fast first audio the server is for.
    let (ready, loaded) = mpsc::channel();
    let reader = std::thread::spawn({
        let shared = shared.clone();
        move || reader(shared, ready)
    });
    match loaded.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("the reader thread died while loading".into()),
    }

    let listener = match listen(&shared) {
        Ok(listener) => listener,
        Err(e) => {
            // The loaded reader would otherwise wait for work forever: in the
            // tray, which retries, one leaked model per attempt.
            shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .quitting = true;
            shared.wake.notify_all();
            let _ = reader.join();
            return Err(e);
        }
    };
    if let Some(events) = &shared.options.events {
        events(Event::Ready);
    }
    write_state(&shared, &shared.inner.lock().unwrap());
    if reader.join().is_err() {
        // A panic mid-read would leave the state saying "speaking" for good.
        let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.queue.playing = None;
        inner.queue.waiting.clear();
        inner.last_error = Some("the reader thread panicked".into());
        write_state(&shared, &inner);
    }
    shared
        .stopped
        .store(true, std::sync::atomic::Ordering::Release);
    stop_listening(&shared, listener);
    let _ = std::fs::remove_file(&shared.options.socket);
    #[cfg(not(windows))]
    drop(watchers);
    drop(lock);
    Ok(())
}

/// How long a server that finds the lock held waits for it while the holder
/// is not serving: a reader that is exiting (`quit`, idle) holds it until it
/// has gone, which can take a few seconds (a device open that keeps
/// failing, a model being loaded for a read), and a client that came in
/// that window must get a new reader, not none. A holder that answers
/// requests is a server: the wait ends at once.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// How often a server waiting for the lock asks whether the holder serves.
const SERVING_CHECK: Duration = Duration::from_millis(500);

/// Whether a server answers on `socket`, and is not exiting.
fn serving(socket: &Path) -> bool {
    matches!(request(socket, "status", "", Duration::ZERO), Ok(reply) if reply.starts_with("ok"))
}

/// Takes the lock beside the socket, waiting up to `wait` for a holder to
/// let go, unless `serving` says first (asked every [`SERVING_CHECK`]) that
/// the holder is a server that stays. None: another server holds it. A
/// lock that cannot be taken at all (a file system without locks) is an
/// error, not "held". Not truncated: on Windows truncating a file another
/// process has locked fails, and the loser of a race must see the lock,
/// not an error.
pub(crate) fn take_lock(
    path: &Path,
    wait: Duration,
    serving: impl Fn() -> bool,
) -> Result<Option<std::fs::File>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let started = Instant::now();
    let mut checked: Option<Instant> = None;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                if checked.is_none_or(|at| at.elapsed() >= SERVING_CHECK) {
                    if serving() {
                        return Ok(None);
                    }
                    checked = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("{}: cannot lock: {e}", path.display()));
            }
        }
    }
}

/// The process is about to exit: the listener goes with it.
#[cfg(unix)]
fn stop_listening(_shared: &Shared, _listener: std::thread::JoinHandle<()>) {}

/// Wakes the listener with a connection of our own, so it sees `stopped`
/// and closes its pipe instance, and waits up to 2 s for it and for the
/// requests being answered (each holds an instance). A client stalled past
/// that keeps its instance, and a new server's bind fails until it goes.
#[cfg(windows)]
fn stop_listening(shared: &Shared, listener: std::thread::JoinHandle<()>) {
    use std::sync::atomic::Ordering;
    let _ = crate::pipe::connect(&shared.options.socket, Duration::ZERO);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !(listener.is_finished() && shared.open.load(Ordering::Acquire) == 0)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Binds the socket and answers it on a thread, one request at a time: each
/// read times out in 5 s, so a client that stalls cannot hold the rest up.
#[cfg(unix)]
fn listen(shared: &Arc<Shared>) -> Result<std::thread::JoinHandle<()>, String> {
    let socket = &shared.options.socket;
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
    Ok(std::thread::spawn({
        let shared = shared.clone();
        move || {
            for stream in listener.incoming().flatten() {
                if stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .is_ok()
                {
                    let _ = handle(&shared, stream);
                }
            }
        }
    }))
}

/// Binds the pipe and answers each client on its own thread: a pipe read has
/// no timeout, so a stalled client may only hold up its own thread.
#[cfg(windows)]
fn listen(shared: &Arc<Shared>) -> Result<std::thread::JoinHandle<()>, String> {
    let socket = &shared.options.socket;
    let mut listener = crate::pipe::Listener::bind(socket)
        .map_err(|e| format!("{}: {e}", crate::pipe::pipe_name(socket)))?;
    Ok(std::thread::spawn({
        let shared = shared.clone();
        move || {
            let stopped = || shared.stopped.load(std::sync::atomic::Ordering::Acquire);
            while !stopped() {
                match listener.accept() {
                    Ok(_) if stopped() => break,
                    Ok(connection) => {
                        let shared = shared.clone();
                        shared
                            .open
                            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        std::thread::spawn(move || {
                            let _ = handle(&shared, connection);
                            shared
                                .open
                                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        });
                    }
                    Err(e) => {
                        log(&format!("pocket-speak: pipe: {e}"));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }))
}

/// Reads one request: the header line, then the body. A header with
/// `length=N` is followed by N bytes of body (a Windows pipe cannot be
/// half-closed to mark the end); without one the body runs to the end of
/// the stream. At most `MAX_REQUEST` bytes in all.
pub(crate) fn read_request(stream: impl Read) -> std::io::Result<String> {
    let mut reader = BufReader::new(stream.take(MAX_REQUEST));
    let mut request = Vec::new();
    reader.read_until(b'\n', &mut request)?;
    let length = String::from_utf8_lossy(&request)
        .split_whitespace()
        .find_map(|word| word.strip_prefix("length=")?.parse::<u64>().ok());
    match length {
        Some(length) => {
            reader.take(length).read_to_end(&mut request)?;
        }
        None => {
            reader.read_to_end(&mut request)?;
        }
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

fn handle(shared: &Shared, mut stream: impl Read + Write) -> std::io::Result<()> {
    let request = read_request(&mut stream)?;
    let (header, body) = request.split_once('\n').unwrap_or((&request, ""));
    let reply = respond(shared, header, body);
    stream.write_all(reply.as_bytes())?;
    stream.write_all(b"\n")
}

fn respond(shared: &Shared, header: &str, body: &str) -> String {
    let mut words = header.split_whitespace();
    let verb = words.next().unwrap_or("");
    let mut fields = HashMap::new();
    for word in words {
        if let Some((key, value)) = word.split_once('=') {
            fields.insert(key, decode(value));
        }
    }
    let mut inner = shared.inner.lock().unwrap();
    if inner.quitting {
        // `exiting` makes the client exit 3, as if no server were running.
        return "err exiting: the server is exiting".into();
    }
    let reply = match verb {
        "say" => {
            let mode = match fields.get("mode").map(String::as_str) {
                None | Some("replace") => Mode::Replace,
                Some("queue") => Mode::Queue,
                Some(other) => return format!("err unknown mode {other:?}"),
            };
            if body.trim().is_empty() {
                return "err nothing to say".into();
            }
            let item = Item {
                text: body.to_string(),
                source: fields.remove("source").unwrap_or_default(),
                voice: fields.remove("voice").filter(|v| !v.is_empty()),
                model: fields.remove("model").filter(|m| !m.is_empty()),
                plain: fields.get("plain").is_some_and(|p| p == "1"),
                id: fields.remove("id").filter(|i| !i.is_empty()),
            };
            // Only something to read keeps an idle server: a bar asking for
            // `status` every few seconds must not.
            inner.last_active = Instant::now();
            match inner.queue.say(item, mode, shared.options.max_queue) {
                Accepted::Now => "ok playing".to_string(),
                Accepted::Queued(n) => format!("ok queued {n}"),
                Accepted::Duplicate => "ok duplicate".to_string(),
            }
        }
        "stop" => {
            inner.queue.stop();
            "ok".to_string()
        }
        "skip" => {
            inner.queue.skip();
            "ok".to_string()
        }
        "status" => format!("ok {}", state_json(&inner)),
        "quit" => {
            inner.queue.stop();
            inner.quitting = true;
            "ok".to_string()
        }
        other => format!("err unknown request {other:?}"),
    };
    write_state(shared, &inner);
    shared.wake.notify_all();
    reply
}

/// Owns the engine: loads it, then plays the queue until told to quit or idle
/// for `idle_exit`.
fn reader(shared: Arc<Shared>, ready: mpsc::Sender<Result<(), String>>) {
    let options = &shared.options;
    let mut model_name = options.model.clone();
    let mut engine = match load(options, &model_name) {
        Ok(engine) => engine,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut voices: HashMap<PathBuf, Voice> = HashMap::new();

    loop {
        let (item, cancel, pushed) = {
            let mut inner = shared.inner.lock().unwrap();
            loop {
                if inner.quitting {
                    write_state(&shared, &inner);
                    return;
                }
                if let Some(item) = inner.queue.waiting.pop_front() {
                    let cancel = Cancel::new();
                    inner.queue.playing = Some((item.clone(), cancel.clone()));
                    inner.last_error = None;
                    write_state(&shared, &inner);
                    break (item, cancel, inner.queue.pushed);
                }
                if let Some(idle) = options.idle_exit
                    && inner.last_active.elapsed() >= idle
                {
                    inner.quitting = true;
                    // Under the lock: a request that took it first is in the
                    // queue and the server stays. One after this is answered
                    // `exiting`, or finds no socket, and its client starts a
                    // new server.
                    let _ = std::fs::remove_file(&options.socket);
                    write_state(&shared, &inner);
                    return;
                }
                inner = shared
                    .wake
                    .wait_timeout(inner, Duration::from_secs(1))
                    .unwrap()
                    .0;
            }
        };

        let wanted = item.model.clone().unwrap_or_else(|| options.model.clone());
        let result: Result<(), ReadError> = if wanted != model_name {
            load(options, &wanted)
                .map_err(ReadError::Other)
                .map(|loaded| {
                    engine = loaded;
                    model_name = wanted;
                    voices.clear();
                })
        } else {
            Ok(())
        }
        .and_then(|()| {
            play(
                options,
                &mut engine,
                &model_name,
                &mut voices,
                &item,
                &cancel,
            )
        });

        // Printed before taking the lock: nothing that can block runs under it.
        if let Err(e) = &result {
            log(&format!("pocket-speak: {e}"));
        }
        let mut inner = shared.inner.lock().unwrap();
        inner.queue.playing = None;
        inner.last_active = Instant::now();
        if let Err(error) = result {
            // What waited when the read began would only fail the same way.
            // What came during it is kept: one accepted (`ok playing`) while
            // the device was failing gets a try of its own.
            if matches!(error, ReadError::Audio(_)) {
                inner.queue.drop_waiting_from_before(pushed);
            }
            let e = error.to_string();
            inner.last_error = Some(e.clone());
            if let Some(events) = &options.events {
                events(Event::Failed(&e));
            }
            if let Some(command) = &options.on_error {
                let _ = on_error_command(command, &e)
                    .stdin(std::process::Stdio::null())
                    .spawn()
                    .map(|mut child| std::thread::spawn(move || child.wait()));
            }
        }
        write_state(&shared, &inner);
    }
}

/// `COMMAND "message"` through `sh`.
#[cfg(unix)]
fn on_error_command(command: &str, message: &str) -> std::process::Command {
    let mut sh = std::process::Command::new("sh");
    sh.args(["-c", &format!("{command} \"$1\""), "sh", message]);
    sh
}

/// `COMMAND` through `cmd /C`, as written, with the message in
/// `POCKET_SPEAK_ERROR`: cmd has no quoting a message could not break out
/// of. No console window: the reader runs hidden.
#[cfg(windows)]
fn on_error_command(command: &str, message: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("cmd");
    cmd.arg("/C")
        .raw_arg(command)
        .env("POCKET_SPEAK_ERROR", message)
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn model_dir_for(options: &ServeOptions, model: &str) -> PathBuf {
    match &options.model_dir {
        Some(dir) if model == options.model => dir.clone(),
        _ => default_model_dir(model),
    }
}

fn load(options: &ServeOptions, model: &str) -> Result<Engine, String> {
    pocket_tts_engine::models::find(model).ok_or_else(|| crate::install::unknown_model(model))?;
    let load = LoadOptions {
        threads: options.threads,
        quantize: options.quantize,
    };
    Engine::load_with(&model_dir_for(options, model), model, load)
        .map_err(|e| format!("{e}\n(run `pocket-speak install --model {model}` first)"))
}

fn play(
    options: &ServeOptions,
    engine: &mut Engine,
    model_name: &str,
    voices: &mut HashMap<PathBuf, Voice>,
    item: &Item,
    cancel: &Cancel,
) -> Result<(), ReadError> {
    let model = pocket_tts_engine::models::find(model_name)
        .ok_or_else(|| crate::install::unknown_model(model_name))?;
    let voice_name = item
        .voice
        .as_deref()
        .or(options.voice.as_deref())
        .unwrap_or(&model.default_voice);
    let path = voice_path(&model_dir_for(options, model_name), voice_name);
    if !voices.contains_key(&path) {
        let voice = engine.load_voice(&path).map_err(|e| e.to_string())?;
        voices.insert(path.clone(), voice);
    }
    let voice = &voices[&path];

    let speakable = if item.plain {
        item.text.clone()
    } else {
        text::speakable_in(&item.text, &model.language)
    };
    let chunks = text::chunk(&speakable, Chunking::PACKED_CONTINUING);
    if chunks.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    let mut player = playback::Player::open(engine.sample_rate()).map_err(ReadError::Audio)?;
    player.set_cancel(cancel.clone());
    let ended = read_chunks(
        engine,
        voice,
        &chunks,
        false,
        cancel,
        Some(&mut player),
        None,
        false,
    );
    // Every reader logs it: logs rotate now (a Linux reader's was capped
    // for its life until 2026-12-12, and kept quiet to save it).
    if let Some(first) = player.first_audio() {
        log(&format!(
            "pocket-speak: read ({}, {} chars): first audio {} ms after it started",
            if item.source.is_empty() {
                "-"
            } else {
                &item.source
            },
            item.text.chars().count(),
            first.duration_since(started).as_millis()
        ));
    }
    match ended? {
        Ended::Cancelled => Ok(()),
        Ended::Done => match player.finish() {
            Ok(()) | Err(playback::PlayError::Cancelled) => Ok(()),
            Err(e) => Err(ReadError::Audio(e.to_string())),
        },
    }
}

fn snippet(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").chars().take(80).collect()
}

fn state_json(inner: &Inner) -> String {
    let (state, text, source) = match &inner.queue.playing {
        Some((item, _)) => ("speaking", snippet(&item.text), item.source.as_str()),
        None if !inner.queue.waiting.is_empty() => ("speaking", String::new(), ""),
        None => ("idle", String::new(), ""),
    };
    let mut json = format!(
        "{{\"state\":{},\"text\":{},\"source\":{},\"queued\":{},\"server\":true,\"pid\":{},\"version\":{}",
        quote(state),
        quote(&text),
        quote(source),
        inner.queue.waiting.len(),
        std::process::id(),
        quote(crate::version()),
    );
    if let Some(error) = &inner.last_error {
        json.push_str(&format!(",\"error\":{}", quote(error)));
    }
    json.push('}');
    json
}

/// Rewritten in place, not replaced: a watcher on the file keeps its watch.
fn write_state(shared: &Shared, inner: &Inner) {
    if let Some(events) = &shared.options.events {
        events(Event::State {
            speaking: inner.queue.playing.is_some() || !inner.queue.waiting.is_empty(),
            queued: inner.queue.waiting.len(),
        });
    }
    if let Some(path) = &shared.options.state {
        let _ = write_private(path, &(state_json(inner) + "\n"));
    }
}

/// Rewrites `path` in place (a watcher keeps its watch), made owner-only
/// on Unix when new: it holds the start of what is being read.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())
}

fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Header values: `%`, `=`, whitespace and control characters as `%XX`.
pub fn encode(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if c == '%' || c == '=' || c.is_whitespace() || c.is_control() {
            let mut buffer = [0; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = value.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Why a client request failed.
pub enum ClientError {
    /// Nothing is listening on the socket.
    NoServer,
    Other(String),
}

/// `body` cut (at a character) so the request fits the server's
/// [`MAX_REQUEST`]: past it the server stops reading, and on Windows a
/// client still writing into the full pipe would wait for good.
pub(crate) fn fit_body<'a>(header: &str, body: &'a str) -> &'a str {
    // The header, its newline, and the ` length=N` a Windows client adds.
    let room = (MAX_REQUEST as usize).saturating_sub(header.len() + 32);
    if body.len() <= room {
        return body;
    }
    let mut end = room;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// Sends one request and returns the reply line.
#[cfg(unix)]
pub fn request(
    socket: &Path,
    header: &str,
    body: &str,
    wait: Duration,
) -> Result<String, ClientError> {
    let body = fit_body(header, body);
    let started = Instant::now();
    let mut stream = loop {
        match UnixStream::connect(socket) {
            Ok(stream) => break stream,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                if started.elapsed() >= wait {
                    return Err(ClientError::NoServer);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(ClientError::Other(format!("{}: {e}", socket.display()))),
        }
    };
    let io = |e: std::io::Error| ClientError::Other(format!("{}: {e}", socket.display()));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(io)?;
    stream.write_all(header.as_bytes()).map_err(io)?;
    stream.write_all(b"\n").map_err(io)?;
    stream.write_all(body.as_bytes()).map_err(io)?;
    stream.shutdown(std::net::Shutdown::Write).map_err(io)?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).map_err(io)?;
    Ok(reply.trim_end().to_string())
}

/// Sends one request and returns the reply line. The header carries the
/// body's length, since the pipe cannot be half-closed.
#[cfg(windows)]
pub fn request(
    socket: &Path,
    header: &str,
    body: &str,
    wait: Duration,
) -> Result<String, ClientError> {
    let body = fit_body(header, body);
    let name = crate::pipe::pipe_name(socket);
    let mut pipe = crate::pipe::connect(socket, wait).map_err(|e| match e {
        crate::pipe::ConnectError::NoServer => ClientError::NoServer,
        crate::pipe::ConnectError::Other(e) => ClientError::Other(format!("{name}: {e}")),
    })?;
    let io = |e: std::io::Error| ClientError::Other(format!("{name}: {e}"));
    let message = format!("{header} length={}\n{body}", body.len());
    pipe.write_all(message.as_bytes()).map_err(io)?;
    let mut reply = String::new();
    BufReader::new(pipe).read_line(&mut reply).map_err(io)?;
    Ok(reply.trim_end().to_string())
}

/// The state file as it stands when no reader answers: one a reader left
/// saying `speaking` when it died (killed mid-read, or its process scope
/// stopped) is rewritten idle with the reason, so a bar does not show it
/// reading for good. Missing or unreadable, the idle state, written. Returns
/// the JSON, with `"server":false`.
pub fn settle_state(path: &Path) -> String {
    settle_state_with(path, reader_alive)
}

fn settle_state_with(path: &Path, reader_alive: fn(u64) -> bool) -> String {
    let idle = |error: Option<&str>| {
        let mut json = format!(
            "{{\"state\":\"idle\",\"text\":\"\",\"source\":\"\",\"queued\":0,\"server\":false,\"version\":{}",
            quote(crate::version())
        );
        if let Some(error) = error {
            json.push_str(&format!(",\"error\":{}", quote(error)));
        }
        json.push('}');
        json
    };
    let Some(state) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        // Written, so a bar can watch the file before any reader runs.
        let json = idle(None);
        let _ = write_private(path, &format!("{json}\n"));
        return json;
    };
    let busy = state.get("state").and_then(|s| s.as_str()) != Some("idle");
    let pid = state.get("pid").and_then(|p| p.as_u64());
    if busy && !pid.is_some_and(reader_alive) {
        let json = idle(Some("the reader exited mid-read"));
        let _ = write_private(path, &format!("{json}\n"));
        return json;
    }
    // Idle, or a reader that is alive but did not answer (busy): as it is,
    // marked as not answering.
    let mut state = state;
    if let Some(object) = state.as_object_mut() {
        object.insert("server".into(), serde_json::Value::Bool(false));
    }
    state.to_string()
}

/// Whether `pid` runs this program: its name as the kernel keeps it
/// (`comm`) is this executable's, whatever it was installed as.
#[cfg(target_os = "linux")]
fn reader_alive(pid: u64) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return true;
    };
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .is_ok_and(|comm| comm_names(comm.trim_end_matches('\n'), &exe))
}

/// Whether `comm` is what the kernel names a process started from `exe`:
/// the file name, cut to 15 bytes.
#[cfg(target_os = "linux")]
fn comm_names(comm: &str, exe: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let name = exe.file_name().map_or(&[][..], |n| n.as_bytes());
    !comm.is_empty() && comm.as_bytes() == &name[..name.len().min(15)]
}

/// Elsewhere a reader's life is not looked into (the Windows tray resets
/// its own state when it restarts its reader).
#[cfg(not(target_os = "linux"))]
fn reader_alive(_pid: u64) -> bool {
    true
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
