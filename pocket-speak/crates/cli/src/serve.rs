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
//! cannot recover drops the queue too, which would only fail the same way.
//! With `--idle-exit`, the server exits after that long with nothing to read,
//! so an idle desk does not hold the model's memory.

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
    /// Where diagnostics go, capped at `caplog::LOG_MAX`; None: stderr.
    pub log: Option<PathBuf>,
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
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    if lock.try_lock().is_err() {
        // Not an error: two clients raced to start one, and the other won.
        return Ok(());
    }

    let shared = Arc::new(Shared {
        inner: Mutex::new(Inner {
            queue: Queue::default(),
            quitting: false,
            last_active: Instant::now(),
            last_error: None,
        }),
        wake: Condvar::new(),
        options,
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

    listen(&shared)?;
    write_state(&shared, &shared.inner.lock().unwrap());
    if reader.join().is_err() {
        // A panic mid-read would leave the state saying "speaking" for good.
        let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.queue.playing = None;
        inner.queue.waiting.clear();
        inner.last_error = Some("the reader thread panicked".into());
        write_state(&shared, &inner);
    }
    let _ = std::fs::remove_file(&shared.options.socket);
    drop(lock);
    Ok(())
}

/// Binds the socket and answers it on a thread, one request at a time: each
/// read times out in 5 s, so a client that stalls cannot hold the rest up.
#[cfg(unix)]
fn listen(shared: &Arc<Shared>) -> Result<(), String> {
    let socket = &shared.options.socket;
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
    std::thread::spawn({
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
    });
    Ok(())
}

/// Binds the pipe and answers each client on its own thread: a pipe read has
/// no timeout, so a stalled client may only hold up its own thread.
#[cfg(windows)]
fn listen(shared: &Arc<Shared>) -> Result<(), String> {
    let socket = &shared.options.socket;
    let mut listener = crate::pipe::Listener::bind(socket)
        .map_err(|e| format!("{}: {e}", crate::pipe::pipe_name(socket)))?;
    std::thread::spawn({
        let shared = shared.clone();
        move || {
            loop {
                match listener.accept() {
                    Ok(connection) => {
                        let shared = shared.clone();
                        std::thread::spawn(move || handle(&shared, connection));
                    }
                    Err(e) => {
                        log(&format!("pocket-speak: pipe: {e}"));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    });
    Ok(())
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
    inner.last_active = Instant::now();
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
        let (item, cancel) = {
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
                    break (item, cancel);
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
            // The rest of the queue would only fail the same way.
            if matches!(error, ReadError::Audio(_)) {
                inner.queue.waiting.clear();
            }
            let e = error.to_string();
            inner.last_error = Some(e.clone());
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
    let mut player = playback::Player::open(engine.sample_rate()).map_err(ReadError::Audio)?;
    player.set_cancel(cancel.clone());
    match read_chunks(
        engine,
        voice,
        &chunks,
        false,
        cancel,
        Some(&mut player),
        None,
        false,
    )? {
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
        "{{\"state\":{},\"text\":{},\"source\":{},\"queued\":{},\"server\":true,\"pid\":{}",
        quote(state),
        quote(&text),
        quote(source),
        inner.queue.waiting.len(),
        std::process::id(),
    );
    if let Some(error) = &inner.last_error {
        json.push_str(&format!(",\"error\":{}", quote(error)));
    }
    json.push('}');
    json
}

/// Rewritten in place, not replaced: a watcher on the file keeps its watch.
fn write_state(shared: &Shared, inner: &Inner) {
    if let Some(path) = &shared.options.state {
        let _ = std::fs::write(path, state_json(inner) + "\n");
    }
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

/// Sends one request and returns the reply line.
#[cfg(unix)]
pub fn request(
    socket: &Path,
    header: &str,
    body: &str,
    wait: Duration,
) -> Result<String, ClientError> {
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

/// `$XDG_RUNTIME_DIR/pocket-speak/socket`.
#[cfg(unix)]
pub fn default_socket() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("pocket-speak").join("socket"))
}

/// `%LOCALAPPDATA%\pocket-speak\run\server.sock`: not a file, but the
/// address the pipe's name is made from and where the lock file goes.
#[cfg(windows)]
pub fn default_socket() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|dir| {
        PathBuf::from(dir)
            .join("pocket-speak")
            .join("run")
            .join("server.sock")
    })
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
