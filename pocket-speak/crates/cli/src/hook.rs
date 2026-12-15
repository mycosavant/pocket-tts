//! `pocket-speak hook claude`: Claude Code's Stop hook, in place of
//! `claude-save.ps1` (and omamod's hypha-claude-save).
//!
//! Reads the hook's JSON on stdin. The reply is `last_assistant_message`
//! when Claude Code sends it, else the assistant text after the last user
//! line of `transcript_path`. It is saved to `run\claude-last.md` (for the
//! "last reply" key) and, when auto-speak is on, sent to the reader: queued
//! (unless `auto_policy=replace`), cut to its first paragraph unless
//! `auto_length=full`, with the id `SESSION:HASH` (the first 16 hex digits
//! of the SHA-256 of the whole reply and a newline, as claude-save.ps1) so a
//! hook that fires twice is read once. With no reader running it starts the
//! tray (Windows) or `serve` (elsewhere), and waits up to 20 s for it.
//!
//! From WSL, `--wsl-root '\\wsl.localhost\Ubuntu\'` (what `wslpath -w /`
//! prints) turns a Linux `transcript_path` into a path Windows can open;
//! without it a Linux path is not read and only `last_assistant_message`
//! counts.
//!
//! The hook always exits 0: a failed read must not fail Claude's turn. What
//! went wrong goes to `run\hook.log` (rotated past 64 KiB, so under 128 KiB).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::kit::{Kit, write_atomic};
use crate::serve::{self, ClientError};

/// The most of stdin the hook reads.
const MAX_INPUT: u64 = 16 << 20;
/// The most of a transcript the fallback reads, from its end.
const MAX_TRANSCRIPT: u64 = 32 << 20;

pub struct HookArgs {
    pub home: Option<PathBuf>,
    pub wsl_root: Option<String>,
}

pub fn parse_args(args: Vec<String>) -> Result<HookArgs, String> {
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("claude") => {}
        Some(other) => return Err(format!("unknown hook {other:?}; only `claude`")),
        None => return Err("hook needs a kind: `hook claude`".into()),
    }
    let mut hook = HookArgs {
        home: None,
        wsl_root: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => hook.home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?)),
            "--wsl-root" => hook.wsl_root = Some(args.next().ok_or("--wsl-root needs a value")?),
            other => return Err(format!("unknown hook argument {other:?}")),
        }
    }
    Ok(hook)
}

/// Runs the hook; every failure is logged, none is returned.
pub fn run(args: HookArgs) {
    let kit = match Kit::locate(args.home) {
        Ok(kit) => kit,
        Err(e) => {
            crate::log(&format!("pocket-speak hook: {e}"));
            return;
        }
    };
    let _ = std::fs::create_dir_all(kit.run_dir());
    let log_path = kit.run_dir().join("hook.log");
    let note = |line: &str| crate::caplog::append(&log_path, line);
    let mut raw = Vec::new();
    if let Err(e) = std::io::stdin().take(MAX_INPUT).read_to_end(&mut raw) {
        note(&format!("reading stdin: {e}"));
        return;
    }
    let input: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(e) => {
            note(&format!("stdin is not JSON: {e}"));
            return;
        }
    };
    let Some(reply) = reply_of(&input, args.wsl_root.as_deref(), &note) else {
        return;
    };
    let whole = format!("{reply}\n");
    if let Err(e) = write_atomic(&kit.last_reply(), whole.as_bytes()) {
        note(&format!("saving the reply: {e}"));
        return;
    }
    if !kit.auto() {
        return;
    }
    let config = kit.config();
    let text = if config.auto_full() {
        reply.clone()
    } else {
        crate::kit::first_paragraph(&reply)
    };
    if text.trim().is_empty() {
        return;
    }
    let session = input
        .get("session_id")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let id = format!("{session}:{}", short_hash(whole.as_bytes()));
    let mut header = format!(
        "say source=claude-auto model={}",
        serve::encode(&config.model())
    );
    if config.auto_queues() {
        header.push_str(" mode=queue");
    }
    if let Some(voice) = config.voice() {
        header.push_str(&format!(" voice={}", serve::encode(&voice)));
    }
    header.push_str(&format!(" id={}", serve::encode(&id)));
    match send_starting(&kit, &header, &text) {
        Ok(reply) if reply.starts_with("ok") => note(&format!(
            "{} chars from session {session}: {reply}",
            text.chars().count()
        )),
        Ok(reply) => note(&format!("the reader said: {reply}")),
        Err(e) => note(&e),
    }
}

/// The first 16 hex digits of the SHA-256.
pub fn short_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The reply in the hook's input: `last_assistant_message`, else the
/// transcript's assistant text after its last user line.
pub fn reply_of(
    input: &serde_json::Value,
    wsl_root: Option<&str>,
    note: &dyn Fn(&str),
) -> Option<String> {
    if let Some(last) = input
        .get("last_assistant_message")
        .and_then(|m| m.as_str())
        .filter(|m| !m.trim().is_empty())
    {
        return Some(last.to_string());
    }
    let path = input.get("transcript_path").and_then(|p| p.as_str())?;
    let Some(path) = host_path(path, wsl_root) else {
        note(&format!("{path}: a Linux path; pass --wsl-root to read it"));
        return None;
    };
    let transcript = match read_tail(&path, MAX_TRANSCRIPT) {
        Ok(text) => text,
        Err(e) => {
            note(&format!("{}: {e}", path.display()));
            return None;
        }
    };
    let reply = transcript_reply(&transcript);
    (!reply.trim().is_empty()).then_some(reply)
}

/// A transcript path as this process can open it. A Linux path (from a
/// hook run in WSL) goes under `wsl_root`; without one it cannot be read.
pub fn host_path(path: &str, wsl_root: Option<&str>) -> Option<PathBuf> {
    if cfg!(windows) && path.starts_with('/') {
        let root = wsl_root?;
        let root = root.trim_end_matches(['\\', '/']);
        return Some(PathBuf::from(format!(
            "{root}\\{}",
            path.trim_start_matches('/').replace('/', "\\")
        )));
    }
    Some(PathBuf::from(path))
}

fn read_tail(path: &Path, max: u64) -> std::io::Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > max {
        file.seek(SeekFrom::Start(len - max))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The text parts of the assistant entries after the last `user` entry, one
/// paragraph each, as claude-save.ps1. Lines that do not parse are skipped
/// (the first, when the read started mid-file).
pub fn transcript_reply(transcript: &str) -> String {
    let entries: Vec<serde_json::Value> = transcript
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let kind = |entry: &serde_json::Value| {
        entry
            .get("type")
            .and_then(|t| t.as_str())
            .map(str::to_owned)
    };
    let start = entries
        .iter()
        .rposition(|entry| kind(entry).as_deref() == Some("user"))
        .map_or(0, |i| i + 1);
    let mut texts = Vec::new();
    for entry in &entries[start..] {
        if kind(entry).as_deref() != Some("assistant") {
            continue;
        }
        let Some(content) = entry.get("message").and_then(|m| m.get("content")) else {
            continue;
        };
        let parts: Vec<&serde_json::Value> = match content {
            serde_json::Value::Array(parts) => parts.iter().collect(),
            other => vec![other],
        };
        for part in parts {
            if part.get("type").and_then(|t| t.as_str()) == Some("text")
                && let Some(text) = part.get("text").and_then(|t| t.as_str())
            {
                texts.push(text.to_string());
            }
        }
    }
    texts.join("\n\n")
}

/// Sends one request to the kit's reader, starting it if none answers.
pub fn send_starting(kit: &Kit, header: &str, body: &str) -> Result<String, String> {
    let socket = kit.socket();
    match serve::request(&socket, header, body, Duration::ZERO) {
        Ok(reply) if !reply.starts_with("err exiting") => return Ok(reply),
        Ok(_) | Err(ClientError::NoServer) => {}
        Err(ClientError::Other(e)) => return Err(e),
    }
    // A tray whose reader is down (no model, or backing off) would make the
    // hook wait out 20 s on every turn: give it one short try instead.
    if tray_running(kit) {
        return match serve::request(&socket, header, body, Duration::from_millis(1500)) {
            Ok(reply) => Ok(reply),
            Err(ClientError::NoServer) => {
                Err("a tray is running but its reader is not answering".into())
            }
            Err(ClientError::Other(e)) => Err(e),
        };
    }
    start_reader(kit)?;
    // A reader that is exiting answers `err exiting` until it has gone.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let reply = serve::request(&socket, header, body, Duration::from_millis(500));
        let again = match &reply {
            Ok(reply) => reply.starts_with("err exiting"),
            Err(ClientError::NoServer) => true,
            Err(ClientError::Other(_)) => false,
        };
        if !again || std::time::Instant::now() >= deadline {
            return match reply {
                Ok(reply) => Ok(reply),
                Err(ClientError::NoServer) => Err("the reader did not start within 20 s".into()),
                Err(ClientError::Other(e)) => Err(e),
            };
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn tray_running(kit: &Kit) -> bool {
    crate::tray::running(kit)
}

#[cfg(not(windows))]
fn tray_running(_kit: &Kit) -> bool {
    false
}

/// Starts the resident reader, detached: the tray on Windows, `serve`
/// elsewhere (with the kit's state and a 900 s idle exit, as hypha-speak).
fn start_reader(kit: &Kit) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut command = std::process::Command::new(exe);
    #[cfg(windows)]
    {
        command.arg("tray").arg("--home").arg(&kit.root);
    }
    #[cfg(not(windows))]
    {
        let config = kit.config();
        command
            .arg("serve")
            .arg("--socket")
            .arg(kit.socket())
            .arg("--state")
            .arg(kit.state_file())
            .arg("--log")
            .arg(kit.run_dir().join("server.log"))
            .arg("--idle-exit")
            .arg("900")
            .arg("--model")
            .arg(config.model())
            .arg("--threads")
            .arg(config.threads().to_string())
            .arg("--max-queue")
            .arg(config.queue_max().to_string());
        if let Some(voice) = config.voice() {
            command.arg("--voice").arg(voice);
        }
    }
    command
        .current_dir(&kit.root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::detach(&mut command);
    command
        .spawn()
        .map(drop)
        .map_err(|e| format!("starting the reader: {e}"))
}

#[cfg(test)]
#[path = "hook_tests.rs"]
mod tests;
