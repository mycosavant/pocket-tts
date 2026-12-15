//! `pocket-speak`: read text on stdin aloud in a Pocket TTS voice.

/// `eprintln!` through [`log`], which never panics.
macro_rules! log_fmt {
    ($($arg:tt)*) => { $crate::log(&format!($($arg)*)) };
}

// The key table is the tray's; on Linux the desk binds its keys itself.
#[cfg_attr(not(windows), allow(dead_code))]
mod actions;
mod caplog;
mod cli;
mod doctor;
mod hook;
mod install;
mod kit;
#[cfg(target_os = "linux")]
mod phone;
#[cfg(windows)]
mod pipe;
mod playback;
mod reader;
#[cfg(windows)]
mod selection;
mod serve;
#[cfg(windows)]
mod tray;
#[cfg(not(windows))]
mod watch;

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use pocket_tts_engine::text::{self, Chunking};
use pocket_tts_engine::{Cancel, ChunkStats, Continuation, EndReason, Engine, LoadOptions};

/// The desk's default: the largest model, which a desktop runs well faster
/// than real time.
pub const DEFAULT_MODEL: &str = "english_2026-10";

const USAGE: &str = "\
usage: pocket-speak [options] < text
       pocket-speak install [--model NAME] [--model-dir DIR] [--voice NAME ...]
       pocket-speak models
       pocket-speak serve [--socket PATH] [--state PATH] [--idle-exit SECS]
                          [--max-queue N] [--on-error COMMAND] [--log PATH]
                          [--model NAME] [--model-dir DIR] [--voice NAME]
                          [--threads N] [--float] [--watch-selections DIR]
       pocket-speak say [--socket PATH] [--queue] [--source NAME] [--voice NAME]
                        [--model NAME] [--plain] [--id ID] [--wait MS] < text
       pocket-speak stop|skip|status|quit [--socket PATH | --home DIR]
       pocket-speak read|toggle selection|clipboard|claude|- [--home DIR]
       pocket-speak auto [on|off|toggle] | auto-length [paragraph|full|toggle]
       pocket-speak voice [list|ID]
       pocket-speak version | doctor
       pocket-speak hook claude [--home DIR] [--wsl-root ROOT] < hook-json
       pocket-speak phone [--dry-run] [FILE]                (Linux)
       pocket-speak tray [--home DIR] [--no-keys | --stop]   (Windows)
       pocket-speak selection [--window HWND [--probe | --key SECS]]  (Windows)
       pocket-speak device

Reads text on stdin and plays it. With --out, writes a WAV instead.
`install` fetches a model and its voices (all of them unless --voice is
given); `models` lists the models on offer and their languages.

  --out PATH          write a 16-bit 24 kHz WAV instead of playing
  --play              play as well, when --out is given
  --model NAME        model, which sets the language (default: english_2026-10;
                      french, german, spanish, italian, portuguese, dutch)
  --model-dir DIR     its directory (default: $POCKET_TTS_MODEL_DIR, else the cache)
  --voice NAME|PATH   voice (default: the model's, alba for English)
  --chunking MODE     sentence | packed | packed-raw (default: packed, in
                      chunks half as long unless --fresh-chunks)
  --fresh-chunks      start each chunk afresh from the voice, not as a
                      continuation of the previous one
  --plain             do not strip Markdown
  --seed N            reproducible sampling
  --threads N         threads for the model (default: 2)
  --float             float weights, not int8
  --stats             JSON on stderr: a line naming the model, then one per chunk
  --dry-run           print the chunks that would be read, one per line, and
                      exit without loading the model

`serve` keeps the model loaded and reads what `say` sends it, over a Unix
socket (the kit's run/server.sock unless --socket; on Windows a named pipe
named after that path). `--log` sends its diagnostics to PATH, rotated to
PATH.old past 64 KiB, so at most 128 KiB; with
`--on-error` on Windows, the message is in %POCKET_SPEAK_ERROR%. `say` cuts off
what is playing unless --queue, which waits its turn (at most --max-queue,
default 3, wait). `stop` ends the read and empties the queue; `skip` ends the
read. `status` prints the server's state as JSON. These exit 3 when no server
is running or it is exiting; `say --wait MS` waits that long for one to
come up. `say --id` names the text for the duplicate check.

`device` prints the default output device and its format, without opening it.

`read` and `toggle` read the selection (on Linux Wayland's primary
selection, or the clipboard if a copy came after it and in the last 15 s),
the clipboard, Claude's last reply, or stdin through the kit's
reader, starting it if none runs; `toggle` stops a read in progress
instead. The reader stays loaded until `quit` (`idle_exit=SECS` in the
config to let it go). `auto` and `auto-length` set or print auto-speak of
Claude replies; `voice` prints, lists or switches the voice. `status`
prints the reader's state as JSON (exit 3, and `server` false, with none
running). `doctor` checks the model, voice, reader, keys and hook. The kit's
files are listed under `hook claude` below.

`hook claude` is Claude Code's Stop hook: it saves the reply to the kit's
run/claude-last.md, sends it to the phone's terminal with `phone=on` (Linux),
and, with auto-speak on, queues it on the reader, starting one if none runs.
The kit is --home, else $POCKET_SPEAK_HOME, else %LOCALAPPDATA%\\pocket-speak
(Windows); on Linux the config in $XDG_CONFIG_HOME/pocket-speak, auto-speak
in $XDG_STATE_HOME/pocket-speak, the rest in $XDG_RUNTIME_DIR/pocket-speak.
From WSL, --wsl-root \"$(wslpath -w /)\" lets it read a Linux transcript path.

`tray` (Windows) is the resident reader: the model kept loaded, the keys
(F10 selection, Shift+F10 clipboard, Win+F10 last Claude reply, Win+Shift+F10
auto-speak, Win+Alt+F10 its length), an icon with a menu, and notes. Its log
is run/tray.log. `tray --stop` closes the kit's running tray. `selection`
prints what UI Automation finds selected (in the focused window, or in
--window HWND's tree); it never copies. `--key SECS` answers as F10 would,
for --window's first text element, after watching the clipboard SECS seconds.
";

struct Options {
    out: Option<PathBuf>,
    play: bool,
    model: String,
    model_dir: Option<PathBuf>,
    /// None: the model's default voice.
    voice: Option<String>,
    /// None: packed, sized for continuing or fresh chunks.
    chunking: Option<Chunking>,
    /// Each chunk from the voice alone, not continuing the previous one.
    fresh_chunks: bool,
    plain: bool,
    seed: Option<u64>,
    threads: usize,
    quantize: bool,
    stats: bool,
    dry_run: bool,
}

pub fn default_model_dir(model: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("POCKET_TTS_MODEL_DIR") {
        return PathBuf::from(dir);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
    };
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("pocket-tts-rs")
        .join(model)
}

/// A voice name is a file in the model's `embeddings`; a path is itself.
pub fn voice_path(model_dir: &std::path::Path, voice: &str) -> PathBuf {
    if voice.contains(['/', '\\']) || voice.ends_with(".safetensors") {
        PathBuf::from(voice)
    } else {
        model_dir
            .join("embeddings")
            .join(format!("{voice}.safetensors"))
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        out: None,
        play: false,
        model: DEFAULT_MODEL.to_string(),
        model_dir: None,
        voice: None,
        chunking: None,
        fresh_chunks: false,
        plain: false,
        seed: None,
        threads: 2,
        quantize: true,
        stats: false,
        dry_run: false,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--out" => options.out = Some(PathBuf::from(value("--out")?)),
            "--play" => options.play = true,
            "--model" => options.model = value("--model")?,
            "--model-dir" => options.model_dir = Some(PathBuf::from(value("--model-dir")?)),
            "--voice" => options.voice = Some(value("--voice")?),
            "--chunking" => {
                options.chunking = Some(match value("--chunking")?.as_str() {
                    "sentence" => Chunking::Sentence,
                    "packed" => Chunking::PACKED_DEFAULT,
                    "packed-raw" => Chunking::Packed {
                        target: 200,
                        max: 400,
                        join_tail: false,
                    },
                    other => return Err(format!("unknown chunking {other:?}")),
                })
            }
            "--fresh-chunks" => options.fresh_chunks = true,
            "--plain" => options.plain = true,
            "--seed" => {
                options.seed = Some(
                    value("--seed")?
                        .parse()
                        .map_err(|e| format!("--seed: {e}"))?,
                )
            }
            "--threads" => {
                options.threads = value("--threads")?
                    .parse()
                    .map_err(|e| format!("--threads: {e}"))?
            }
            "--float" => options.quantize = false,
            "--stats" => options.stats = true,
            "--dry-run" => options.dry_run = true,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(options)
}

struct InstallArgs {
    model: String,
    dir: PathBuf,
    voices: Vec<String>,
}

fn install_args(args: Vec<String>) -> Result<InstallArgs, String> {
    let mut model = DEFAULT_MODEL.to_string();
    let mut dir = None;
    let mut voices = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" => model = args.next().ok_or("--model needs a value")?,
            "--model-dir" => {
                dir = Some(PathBuf::from(
                    args.next().ok_or("--model-dir needs a value")?,
                ));
            }
            "--voice" => voices.push(args.next().ok_or("--voice needs a value")?),
            // All voices is the default now; accepted so old scripts still run.
            "--all-voices" => {}
            other => return Err(format!("unknown install argument {other:?}")),
        }
    }
    let dir = dir.unwrap_or_else(|| default_model_dir(&model));
    Ok(InstallArgs { model, dir, voices })
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.first().map(String::as_str) == Some("install") {
        args.remove(0);
        match install_args(args) {
            Ok(install) => install::install(&install.model, &install.dir, &install.voices),
            Err(message) => return usage_error(&message),
        }
    } else if args.first().map(String::as_str) == Some("models") {
        println!("{}", install::list());
        Ok(())
    } else if args.first().map(String::as_str) == Some("hook") {
        args.remove(0);
        match hook::parse_args(args) {
            Ok(hook) => {
                // Never fail Claude's turn, not even on a panic.
                if std::panic::catch_unwind(|| hook::run(hook)).is_err() {
                    log_fmt!("pocket-speak: hook: panicked");
                }
            }
            Err(message) => {
                // Never fail Claude's turn: say why, exit 0.
                log_fmt!("pocket-speak: {message}");
            }
        }
        return ExitCode::SUCCESS;
    } else if args.first().map(String::as_str) == Some("tray") {
        args.remove(0);
        windows_only::tray(args)
    } else if args.first().map(String::as_str) == Some("selection") {
        args.remove(0);
        windows_only::selection(args)
    } else if let Some(verb) = args
        .first()
        .filter(|v| cli::VERBS.contains(&v.as_str()))
        .cloned()
    {
        args.remove(0);
        return cli::run(&verb, args);
    } else if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("pocket-speak {}", version());
        Ok(())
    } else if args.first().map(String::as_str) == Some("device") {
        playback::describe_default_output().map(|line| println!("{line}"))
    } else if let Some(verb @ ("serve" | "say" | "stop" | "skip" | "status" | "quit")) =
        args.first().map(String::as_str)
    {
        let verb = verb.to_string();
        args.remove(0);
        return server_command(&verb, args);
    } else {
        match parse(args.into_iter()) {
            Ok(options) => run(options),
            Err(message) => return usage_error(&message),
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            log_fmt!("pocket-speak: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod windows_only {
    pub fn tray(args: Vec<String>) -> Result<(), String> {
        crate::tray::run(crate::tray::parse_args(args)?)
    }
    pub fn selection(args: Vec<String>) -> Result<(), String> {
        crate::selection::command(args)
    }
}

#[cfg(not(windows))]
mod windows_only {
    pub fn tray(_args: Vec<String>) -> Result<(), String> {
        Err("`tray` is Windows-only; on Linux the desk's bar and keys do its job".into())
    }
    pub fn selection(_args: Vec<String>) -> Result<(), String> {
        Err("`selection` is Windows-only".into())
    }
}

fn server_command(verb: &str, args: Vec<String>) -> ExitCode {
    if verb != "serve" {
        return client(verb, args);
    }
    let options = match serve_args(args) {
        Ok(options) => options,
        Err(message) => return usage_error(&message),
    };
    if let Some(path) = &options.log {
        match caplog::Rotating::open(path, caplog::LOG_MAX) {
            Ok(log) => set_log(Box::new(log)),
            Err(e) => {
                log_fmt!("pocket-speak: {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
        }
    }
    match serve::serve(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            log_fmt!("pocket-speak: {message}");
            ExitCode::FAILURE
        }
    }
}

fn serve_args(args: Vec<String>) -> Result<serve::ServeOptions, String> {
    let mut options = serve::ServeOptions {
        socket: default_socket().unwrap_or_default(),
        state: None,
        idle_exit: None,
        model: DEFAULT_MODEL.to_string(),
        model_dir: None,
        voice: None,
        threads: 2,
        quantize: true,
        max_queue: 3,
        on_error: None,
        log: None,
        events: None,
        watch_selections: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--socket" => options.socket = PathBuf::from(value("--socket")?),
            "--state" => options.state = Some(PathBuf::from(value("--state")?)),
            "--idle-exit" => {
                let seconds: u64 = value("--idle-exit")?
                    .parse()
                    .map_err(|e| format!("--idle-exit: {e}"))?;
                options.idle_exit = (seconds > 0).then(|| std::time::Duration::from_secs(seconds));
            }
            "--max-queue" => {
                options.max_queue = value("--max-queue")?
                    .parse()
                    .map_err(|e| format!("--max-queue: {e}"))?
            }
            "--on-error" => options.on_error = Some(value("--on-error")?),
            "--log" => options.log = Some(PathBuf::from(value("--log")?)),
            "--model" => options.model = value("--model")?,
            "--model-dir" => options.model_dir = Some(PathBuf::from(value("--model-dir")?)),
            "--voice" => options.voice = Some(value("--voice")?),
            "--threads" => {
                options.threads = value("--threads")?
                    .parse()
                    .map_err(|e| format!("--threads: {e}"))?
            }
            "--float" => options.quantize = false,
            "--watch-selections" => {
                options.watch_selections = Some(PathBuf::from(value("--watch-selections")?))
            }
            other => return Err(format!("unknown serve argument {other:?}")),
        }
    }
    if options.socket.as_os_str().is_empty() {
        return Err(NO_SOCKET.into());
    }
    Ok(options)
}

/// `say`, `stop`, `skip`, `status`, `quit`: one request to a running server.
/// Exits 3 when there is none.
fn client(verb: &str, args: Vec<String>) -> ExitCode {
    let mut socket = None;
    let mut home = None;
    let mut header = verb.to_string();
    let mut wait = std::time::Duration::ZERO;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        let field = match (verb, arg.as_str()) {
            (_, "--socket") => value("--socket").map(|v| {
                socket = Some(PathBuf::from(v));
                None
            }),
            (_, "--home") => value("--home").map(|v| {
                home = Some(PathBuf::from(v));
                None
            }),
            ("say", "--queue") => Ok(Some(("mode", "queue".to_string()))),
            ("say", "--plain") => Ok(Some(("plain", "1".to_string()))),
            ("say", "--source") => value("--source").map(|v| Some(("source", v))),
            ("say", "--voice") => value("--voice").map(|v| Some(("voice", v))),
            ("say", "--model") => value("--model").map(|v| Some(("model", v))),
            ("say", "--id") => value("--id").map(|v| Some(("id", v))),
            ("say", "--wait") => value("--wait").and_then(|v| {
                let ms: u64 = v.parse().map_err(|e| format!("--wait: {e}"))?;
                wait = std::time::Duration::from_millis(ms);
                Ok(None)
            }),
            _ => Err(format!("unknown {verb} argument {arg:?}")),
        };
        match field {
            Ok(Some((key, value))) => header.push_str(&format!(" {key}={}", serve::encode(&value))),
            Ok(None) => {}
            Err(message) => return usage_error(&message),
        }
    }
    // Without --socket, the kit's reader.
    let kit = match socket {
        Some(_) => None,
        None => match kit::Kit::locate(home) {
            Ok(kit) => Some(kit),
            Err(e) => return usage_error(&e),
        },
    };
    let Some(socket) = socket.or_else(|| kit.as_ref().map(kit::Kit::socket)) else {
        return usage_error(NO_SOCKET);
    };
    let mut body = String::new();
    if verb == "say"
        && let Err(e) = std::io::stdin().read_to_string(&mut body)
    {
        log_fmt!("pocket-speak: reading stdin: {e}");
        return ExitCode::FAILURE;
    }
    match serve::request(&socket, &header, &body, wait) {
        Ok(reply) => match reply.strip_prefix("ok") {
            Some(rest) => {
                let rest = rest.trim_start();
                if !rest.is_empty() {
                    println!("{rest}");
                }
                ExitCode::SUCCESS
            }
            None if reply.starts_with("err exiting") => {
                log_fmt!(
                    "pocket-speak: the server on {} is exiting",
                    socket.display()
                );
                ExitCode::from(3)
            }
            None => {
                log_fmt!(
                    "pocket-speak: {}",
                    reply.strip_prefix("err ").unwrap_or(&reply)
                );
                ExitCode::FAILURE
            }
        },
        Err(serve::ClientError::NoServer) => {
            if verb == "status"
                && let Some(kit) = &kit
            {
                // For a bar: the state as it stands, a dead reader's reset.
                let _ = kit.ensure_run_dir();
                println!("{}", serve::settle_state(&kit.state_file()));
            } else {
                log_fmt!("pocket-speak: no server on {}", socket.display());
            }
            ExitCode::from(3)
        }
        Err(serve::ClientError::Other(message)) => {
            log_fmt!("pocket-speak: {message}");
            ExitCode::FAILURE
        }
    }
}

const NO_SOCKET: &str = if cfg!(windows) {
    "--socket is needed when LOCALAPPDATA is unset"
} else {
    "--socket is needed when HOME is unset"
};

/// The kit's socket: `--home`'s, `$POCKET_SPEAK_HOME`'s, or the platform's.
fn default_socket() -> Option<PathBuf> {
    kit::Kit::locate(None).ok().map(|kit| kit.socket())
}

/// `0.1.0 (60b43ff)`: the package version and the commit built, with
/// `-dirty` when the tree had changes (as of the build script's last run).
pub fn version() -> &'static str {
    concat!(
        env!("CARGO_PKG_VERSION"),
        " (",
        env!("POCKET_SPEAK_COMMIT"),
        ")"
    )
}

/// `program`'s path on `$PATH`, if it is there.
#[cfg(not(windows))]
pub fn path_lookup(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn usage_error(message: &str) -> ExitCode {
    if !message.is_empty() {
        log_fmt!("pocket-speak: {message}");
    }
    eprint!("{USAGE}");
    ExitCode::from(2)
}

fn run(options: Options) -> Result<(), String> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| format!("reading stdin: {e}"))?;
    let model = pocket_tts_engine::models::find(&options.model)
        .ok_or_else(|| install::unknown_model(&options.model))?;
    let speakable = if options.plain {
        input
    } else {
        text::speakable_in(&input, &model.language)
    };
    let chunking = options.chunking.unwrap_or(if options.fresh_chunks {
        Chunking::PACKED_DEFAULT
    } else {
        Chunking::PACKED_CONTINUING
    });
    let chunks = text::chunk(&speakable, chunking);
    if chunks.is_empty() {
        return Err("nothing to say".to_string());
    }
    if options.dry_run {
        for chunk in &chunks {
            println!("{}", chunk.speech);
        }
        return Ok(());
    }

    let model_dir = options
        .model_dir
        .clone()
        .unwrap_or_else(|| default_model_dir(&options.model));
    let load = LoadOptions {
        threads: options.threads,
        quantize: options.quantize,
    };
    let mut engine = Engine::load_with(&model_dir, &options.model, load).map_err(|e| {
        format!(
            "{e}\n(run `pocket-speak install --model {}` first)",
            options.model
        )
    })?;
    if let Some(seed) = options.seed {
        engine.set_seed(seed);
    }
    if options.stats {
        let weights = if engine.is_quantized() {
            "int8"
        } else {
            "float"
        };
        log_fmt!(
            "{{\"model\":\"{}\",\"weights\":\"{weights}\",\"threads\":{}}}",
            options.model,
            options.threads
        );
    }
    let voice = options.voice.as_deref().unwrap_or(&model.default_voice);
    let voice = engine
        .load_voice(&voice_path(&model_dir, voice))
        .map_err(|e| e.to_string())?;
    let sample_rate = engine.sample_rate();
    let out_name = options
        .out
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let mut writer = match &options.out {
        Some(out) => Some(
            hound::WavWriter::create(
                out,
                hound::WavSpec {
                    channels: 1,
                    sample_rate,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .map_err(|e| format!("{out_name}: {e}"))?,
        ),
        None => None,
    };
    let mut player = if options.out.is_none() || options.play {
        Some(playback::Player::open(sample_rate)?)
    } else {
        None
    };

    read_chunks(
        &mut engine,
        &voice,
        &chunks,
        options.fresh_chunks,
        &Cancel::new(),
        player.as_mut(),
        writer.as_mut().map(|w| (w, out_name.as_str())),
        options.stats,
    )
    .map_err(|e| e.to_string())?;
    if let Some(writer) = writer {
        writer.finalize().map_err(|e| format!("{out_name}: {e}"))?;
    }
    if let Some(player) = player {
        player.finish().map_err(|e| e.to_string())?;
    }
    Ok(())
}

type Wav = hound::WavWriter<std::io::BufWriter<std::fs::File>>;

/// How a read ended, when it did not fail.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    Done,
    Cancelled,
}

/// Why a read failed: the audio device, or anything else.
#[derive(Debug)]
pub enum ReadError {
    Audio(String),
    Other(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Audio(message) | ReadError::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for ReadError {
    fn from(message: String) -> Self {
        ReadError::Other(message)
    }
}

/// Lets `command` outlive this process and anything waiting on it: no
/// console window, its own process group (on Unix its own session), and (on Windows) our standard
/// handles not inherited, so a Claude Code hook's pipes close when the hook
/// exits, not when the reader does. The caller gives the child null stdio.
/// Other inheritable handles, if any, would still pass.
pub fn detach(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain FFI on our own standard handles; failure is harmless.
            unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
        }
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; nothing else runs between
        // fork and exec. A session of its own: no controlling terminal, and
        // no signal sent to the caller's group (a hook killed on its
        // timeout, a closed terminal) reaches it.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// `serve --log`: where [`log`] writes instead of stderr.
static LOG_FILE: std::sync::OnceLock<std::sync::Mutex<Box<dyn caplog::Sink>>> =
    std::sync::OnceLock::new();

/// Sends [`log`] to `sink` for the rest of the process (the first call wins).
pub fn set_log(sink: Box<dyn caplog::Sink>) {
    let _ = LOG_FILE.set(std::sync::Mutex::new(sink));
}

/// Whether [`log`] goes to a file set with [`set_log`], not stderr.
pub fn logging_to_file() -> bool {
    LOG_FILE.get().is_some()
}

/// Prints a line on stderr, or to `serve --log`'s capped file, and never
/// panics: the server outlives whatever started it, and a closed stderr must
/// not take a read down with it.
pub fn log(line: &str) {
    use std::io::Write;
    if let Some(file) = LOG_FILE.get() {
        let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.line(line);
        return;
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Reads `chunks` aloud into `player` and/or a WAV, each chunk continuing the
/// last unless `fresh_chunks`. The caller finishes the player and the writer.
#[allow(clippy::too_many_arguments)]
pub fn read_chunks(
    engine: &mut Engine,
    voice: &pocket_tts_engine::Voice,
    chunks: &[text::Chunk],
    fresh_chunks: bool,
    cancel: &Cancel,
    mut player: Option<&mut playback::Player>,
    mut writer: Option<(&mut Wav, &str)>,
    stats: bool,
) -> Result<Ended, ReadError> {
    let sample_rate = engine.sample_rate();
    let mut continuation = Continuation::new();
    // A paragraph's pause is played after the next chunk's mark, so a device
    // lost during the pause replays the chunk to come, not the one before.
    let mut pause = 0.0;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut failure: Option<playback::PlayError> = None;
        let mut write_failure: Option<String> = None;
        if fresh_chunks {
            continuation.reset();
        }
        if let Some(player) = player.as_deref_mut() {
            player.mark();
            match player.push_silence(std::mem::take(&mut pause)) {
                Ok(()) => {}
                Err(playback::PlayError::Cancelled) => return Ok(Ended::Cancelled),
                Err(e) => return Err(ReadError::Audio(e.to_string())),
            }
        }
        let chunk_stats = engine
            .synthesize_continuing(&chunk.speech, voice, &mut continuation, cancel, |pcm| {
                if let Some((writer, out_name)) = writer.as_mut() {
                    for sample in pcm {
                        let quantized = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
                        if let Err(e) = writer.write_sample(quantized) {
                            write_failure = Some(format!("{out_name}: {e}"));
                            return false;
                        }
                    }
                }
                if let Some(player) = player.as_deref_mut()
                    && let Err(e) = player.push(pcm)
                {
                    failure = Some(e);
                    return false;
                }
                true
            })
            .map_err(|e| ReadError::Other(e.to_string()))?;
        if let Some(e) = write_failure {
            return Err(ReadError::Other(e));
        }
        match failure {
            Some(playback::PlayError::Cancelled) => return Ok(Ended::Cancelled),
            Some(e) => return Err(ReadError::Audio(e.to_string())),
            None => {}
        }
        if cancel.is_cancelled() {
            return Ok(Ended::Cancelled);
        }
        if chunk.pause_after_seconds > 0.0 {
            if let Some((writer, out_name)) = writer.as_mut() {
                let silence = (chunk.pause_after_seconds * sample_rate as f32) as usize;
                for _ in 0..silence {
                    writer
                        .write_sample(0_i16)
                        .map_err(|e| ReadError::Other(format!("{out_name}: {e}")))?;
                }
            }
            pause = chunk.pause_after_seconds;
        }
        if stats {
            log_fmt!(
                "{}",
                stats_line(index, &chunk.speech, &chunk_stats, sample_rate)
            );
        }
    }
    Ok(Ended::Done)
}

fn stats_line(index: usize, speech: &str, stats: &ChunkStats, sample_rate: u32) -> String {
    let audio_seconds = stats.samples as f32 / sample_rate as f32;
    let speed = audio_seconds / (stats.generation_ms.max(1) as f32 / 1000.0);
    let or_null = |value: Option<String>| value.unwrap_or_else(|| "null".to_string());
    let end = match stats.end {
        EndReason::EndOfSpeech => "eos",
        EndReason::Budget => "budget",
        EndReason::Cancelled => "cancelled",
    };
    format!(
        "{{\"chunk\":{index},\"chars\":{},\"tokens\":{},\"frames\":{},\"max_frames\":{},\"eos_frame\":{},\"end\":\"{end}\",\"audio_s\":{audio_seconds:.2},\"gen_ms\":{},\"first_audio_ms\":{},\"forced_frames\":{},\"x_realtime\":{speed:.2}}}",
        speech.chars().count(),
        stats.tokens,
        stats.frames,
        stats.max_frames,
        or_null(stats.eos_frame.map(|frame| frame.to_string())),
        stats.generation_ms,
        or_null(stats.first_audio_ms.map(|ms| ms.to_string())),
        stats.forced_frames,
    )
}
