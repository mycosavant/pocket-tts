//! What the resident reader does when asked, and the keys that ask.
//!
//! **The seam for what comes next.** Everything a key or a menu entry can
//! do is an [`Action`]; [`KEYS`] binds keys to actions, the tray's menu
//! builds the same actions, and [`perform`] carries one out against a
//! [`Desk`] (the platform: selection, clipboard, notes). Dictation would be
//! one more action (say `Dictate`, held on F9 as on the Linux desk), with
//! audio *input* as a sibling of `playback` (a `capture` module the reader
//! owns, as it owns the output), and its result handed to the Desk to type
//! or paste. Nothing here records audio.

use std::time::Duration;

use crate::kit::Kit;
use crate::serve::{self, ClientError};

/// Windows' `MOD_*` values, so the table reads the same on every platform.
pub const ALT: u32 = 0x1;
pub const SHIFT: u32 = 0x4;
pub const WIN: u32 = 0x8;
/// Windows' virtual-key code for F10.
pub const VK_F10: u32 = 0x79;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The focused window's selection.
    Selection,
    Clipboard,
    /// The last Claude reply the hook saved.
    Claude,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Selection => "selection",
            Source::Clipboard => "clipboard",
            Source::Claude => "claude",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Stop if reading, else read the source.
    Toggle(Source),
    Read(Source),
    Stop,
    Skip,
    /// Auto-speak of Claude replies on or off.
    AutoToggle,
    /// Auto-speak reads whole replies, or the first paragraph.
    AutoLengthToggle,
    /// Auto-speak on (true) or off.
    SetAuto(bool),
    /// Auto-speak reads whole replies (true) or the first paragraph.
    SetAutoLength(bool),
    /// Switch to this voice id (from voices.tsv) and play a sample.
    Voice(String),
    OpenLogs,
    Quit,
}

pub struct Key {
    pub name: &'static str,
    pub modifiers: u32,
    pub vk: u32,
    pub action: Action,
}

/// The keys, as on the Linux desk (Hyprland's bindings) and hotkeys.ps1.
/// A key's id with RegisterHotKey is its index plus one.
pub const KEYS: [Key; 5] = [
    Key {
        name: "F10",
        modifiers: 0,
        vk: VK_F10,
        action: Action::Toggle(Source::Selection),
    },
    Key {
        name: "Shift+F10",
        modifiers: SHIFT,
        vk: VK_F10,
        action: Action::Read(Source::Clipboard),
    },
    Key {
        name: "Win+F10",
        modifiers: WIN,
        vk: VK_F10,
        action: Action::Toggle(Source::Claude),
    },
    Key {
        name: "Win+Shift+F10",
        modifiers: WIN | SHIFT,
        vk: VK_F10,
        action: Action::AutoToggle,
    },
    Key {
        name: "Win+Alt+F10",
        modifiers: WIN | ALT,
        vk: VK_F10,
        action: Action::AutoLengthToggle,
    },
];

/// The key bound to `action`, for the menu's labels.
pub fn key_for(action: &Action) -> Option<&'static str> {
    // A key that toggles a source is the key that reads it.
    let toggled = match action {
        Action::Read(source) => Some(Action::Toggle(*source)),
        _ => None,
    };
    KEYS.iter()
        .find(|k| &k.action == action || Some(&k.action) == toggled.as_ref())
        .map(|k| k.name)
}

/// The platform under the actions.
pub trait Desk {
    /// The focused window's selected text and how it was got (`uia`,
    /// `clipboard`); empty when nothing is selected. `copy_key` None: never
    /// fall back to a copy.
    fn selection(&mut self, copy_key: Option<&str>) -> Result<(String, String), String>;
    fn clipboard(&mut self) -> Result<String, String>;
    /// A note for the person: a tray balloon, a toast.
    fn note(&mut self, title: &str, body: &str);
    fn open_folder(&mut self, path: &std::path::Path);
    /// Whether a read starts the reader when none answers (a command line
    /// client), or waits for one (the tray, whose reader is its own).
    fn starts_reader(&self) -> bool {
        false
    }
}

/// How recent a copy must be to stand in for a terminal's selection.
pub const RECENT_COPY: Duration = Duration::from_secs(15);

/// Whether a terminal's empty answer should be read from the clipboard
/// instead. A program in a terminal can draw a selection of its own that
/// the terminal knows nothing of (Claude Code's fullscreen view, tmux or vim
/// with the mouse on): Windows Terminal then truly has no selection and
/// says so through UI Automation, while the program copies the selection
/// itself when the mouse is let go (Claude Code's `copyOnSelect`). So a
/// terminal with nothing selected, and a copy made in the last
/// [`RECENT_COPY`], reads that copy. No key is sent: with no selection of
/// its own the terminal would pass a copy key on to the program.
pub fn terminal_copy_counts(how: &str, text: &str, copied_ago: Option<Duration>) -> bool {
    text.trim().is_empty() && is_terminal(how) && copied_ago.is_some_and(|ago| ago <= RECENT_COPY)
}

/// Whether a selection answer (`uia FRAMEWORK/CLASS`) came from a terminal.
pub fn is_terminal(how: &str) -> bool {
    how.ends_with("/TermControl")
}

/// How long a read waits for the reader to come up (it loads the model
/// before it listens).
const READER_WAIT: Duration = Duration::from_secs(20);

/// Carries out `action`; false when it failed or found nothing to read
/// (the person has had a note saying why). `Quit` is the caller's.
pub fn perform(kit: &Kit, desk: &mut dyn Desk, action: &Action) -> bool {
    let started = std::time::Instant::now();
    match action {
        Action::Toggle(source) => {
            if speaking(kit) {
                control(kit, desk, "stop")
            } else {
                read(kit, desk, *source, started)
            }
        }
        Action::Read(source) => read(kit, desk, *source, started),
        Action::Stop => control(kit, desk, "stop"),
        Action::Skip => control(kit, desk, "skip"),
        Action::AutoToggle => set_auto(kit, desk, !kit.auto()),
        Action::SetAuto(on) => set_auto(kit, desk, *on),
        Action::AutoLengthToggle => set_auto_length(kit, desk, !kit.config().auto_full()),
        Action::SetAutoLength(full) => set_auto_length(kit, desk, *full),
        Action::Voice(id) => {
            let Some((_, name)) = kit.voices().into_iter().find(|(v, _)| v == id) else {
                desk.note("Unknown voice", &format!("{id} is not in voices.tsv"));
                return false;
            };
            if let Err(e) = kit.set("voice", id) {
                desk.note("Voice not changed", &e);
                return false;
            }
            say(kit, desk, "voice", &format!("This is {name}."), started)
        }
        Action::OpenLogs => {
            desk.open_folder(&kit.run_dir());
            true
        }
        Action::Quit => true,
    }
}

fn set_auto(kit: &Kit, desk: &mut dyn Desk, on: bool) -> bool {
    if let Err(e) = kit.set_auto(on) {
        desk.note("Auto-speak not changed", &e);
        return false;
    }
    if !on && speaking(kit) {
        control(kit, desk, "stop");
    }
    desk.note(
        if on {
            "Auto-speak on"
        } else {
            "Auto-speak off"
        },
        "",
    );
    true
}

fn set_auto_length(kit: &Kit, desk: &mut dyn Desk, full: bool) -> bool {
    if let Err(e) = kit.set("auto_length", if full { "full" } else { "paragraph" }) {
        desk.note("Auto-speak length not changed", &e);
        return false;
    }
    desk.note(
        if full {
            "Auto-speak reads whole replies"
        } else {
            "Auto-speak reads the first paragraph"
        },
        "",
    );
    true
}

fn read(kit: &Kit, desk: &mut dyn Desk, source: Source, started: std::time::Instant) -> bool {
    let config = kit.config();
    let (text, how) = match source {
        Source::Selection => match desk.selection(config.copy_key()) {
            Ok(got) => got,
            Err(e) => {
                desk.note("Could not read the selection", &e);
                return false;
            }
        },
        Source::Clipboard => match desk.clipboard() {
            Ok(text) => (text, "clipboard".into()),
            Err(e) => {
                desk.note("Could not read the clipboard", &e);
                return false;
            }
        },
        Source::Claude => (
            std::fs::read_to_string(kit.last_reply()).unwrap_or_default(),
            "file".into(),
        ),
    };
    crate::log(&format!(
        "pocket-speak: {}: {} chars via {how} in {} ms",
        source.name(),
        text.chars().count(),
        started.elapsed().as_millis()
    ));
    if text.trim().is_empty() {
        let why = match source {
            Source::Claude => "No Claude reply saved yet.".to_string(),
            Source::Selection if is_terminal(&how) => {
                "The terminal has nothing selected, and nothing was copied in the last \
                 15 s. A program's own selection (Claude Code's fullscreen view) is read \
                 from its copy: turn on its copy on select."
                    .to_string()
            }
            other => format!("The {} is empty.", other.name()),
        };
        desk.note("Nothing to read", &why);
        return false;
    }
    say(kit, desk, source.name(), &text, started)
}

/// Reads `text` now, cutting off what is playing.
pub fn say(
    kit: &Kit,
    desk: &mut dyn Desk,
    source: &str,
    text: &str,
    started: std::time::Instant,
) -> bool {
    let config = kit.config();
    let mut header = format!(
        "say source={} model={}",
        serve::encode(source),
        serve::encode(&config.model())
    );
    if let Some(voice) = config.voice() {
        header.push_str(&format!(" voice={}", serve::encode(&voice)));
    }
    let reply = if desk.starts_reader() {
        crate::reader::send_starting(kit, &header, text).map_err(ClientError::Other)
    } else {
        serve::request(&kit.socket(), &header, text, READER_WAIT)
    };
    match answered(desk, reply) {
        Some(reply) => {
            crate::log(&format!(
                "pocket-speak: {source}: {reply} {} ms after the key",
                started.elapsed().as_millis()
            ));
            true
        }
        None => false,
    }
}

/// `stop` or `skip`. With no reader running there is nothing to stop.
fn control(kit: &Kit, desk: &mut dyn Desk, verb: &str) -> bool {
    match serve::request(&kit.socket(), verb, "", Duration::ZERO) {
        Err(ClientError::NoServer) => true,
        reply => answered(desk, reply).is_some(),
    }
}

/// A reply, or a note saying why there is none.
fn answered(desk: &mut dyn Desk, reply: Result<String, ClientError>) -> Option<String> {
    match reply {
        Ok(reply) if reply.starts_with("ok") => Some(reply),
        Ok(reply) => {
            desk.note(
                "Read aloud failed",
                reply.strip_prefix("err ").unwrap_or(&reply),
            );
            None
        }
        Err(ClientError::NoServer) => {
            desk.note("Read aloud failed", "the reader is not running");
            None
        }
        Err(ClientError::Other(e)) => {
            desk.note("Read aloud failed", &e);
            None
        }
    }
}

/// Whether the reader is reading or has something waiting.
pub fn speaking(kit: &Kit) -> bool {
    match serve::request(&kit.socket(), "status", "", Duration::ZERO) {
        Ok(reply) => reply
            .strip_prefix("ok ")
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|state| state.get("state")?.as_str().map(|s| s == "speaking"))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
