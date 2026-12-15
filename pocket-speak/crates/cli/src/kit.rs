//! The read-aloud kit's files, read by the binary itself: what `speak.ps1`
//! and `claude-save.ps1` (Windows) and omamod's `hypha-speak` and
//! `hypha-claude-save` (Linux) kept, in the same formats.
//!
//! On Windows the kit is one directory, `%LOCALAPPDATA%\pocket-speak`; on
//! any platform `--home DIR` or `$POCKET_SPEAK_HOME` makes it one directory
//! too. Inside it:
//!
//! - `config`: `key=value` lines. The keys are speak.ps1's and hypha-speak's:
//!   `voice`, `model`, `threads`, `auto_length` (`paragraph`, the default,
//!   or `full`), `auto_policy` (`queue`, or `replace`), `queue_max`,
//!   `idle_exit` (seconds a started reader may sit idle before it exits; 0,
//!   the default, keeps it), `copy_key` (Windows: `ctrl+insert`, `ctrl+c`,
//!   or `none`: never copy, UI Automation only), `output` (`null`: play to
//!   no device), `notes` (`off`: no notes, only the log), `keys` (Windows,
//!   `off`: the tray holds no keys; for a test kit beside the real one) and
//!   `phone` (Linux, `on`: the Stop hook also sends each reply to the
//!   terminal as OSC 7502, for the phone) and `terminal_classes` (Linux:
//!   the window classes in which F10 may read a recent copy, commas or
//!   whitespace, `none` for nowhere; default [`TERMINAL_CLASSES`]). `HYPHA_TTS_VOICE` overrides
//!   `voice`. Unknown keys are kept.
//! - `state\autospeak`: `on` or `off`.
//! - `voices.tsv`: the voice catalogue (id, name, accent, group); the one
//!   built in when absent.
//! - `run\`: `server.sock` (the socket, or the pipe's address, and the lock
//!   beside it), `state.json`, `claude-last.md` (the last Claude reply), and
//!   the logs.
//!
//! On Linux (and other Unixes) with no `--home`, the files follow the XDG
//! directories instead: `$XDG_CONFIG_HOME/pocket-speak/config` and
//! `voices.tsv`, `$XDG_STATE_HOME/pocket-speak/autospeak`, and the run files
//! in `$XDG_RUNTIME_DIR/pocket-speak/` (in `$XDG_STATE_HOME/pocket-speak/run/`
//! when there is no runtime directory: never in `/tmp`, which other users
//! can write).

use std::path::{Path, PathBuf};

pub const DEFAULT_MODEL: &str = crate::DEFAULT_MODEL;

/// The catalogue used when the kit has no `voices.tsv`.
const BUILT_IN_VOICES: &str = include_str!("../../../windows/voices.tsv");

#[derive(Clone, Debug)]
pub struct Kit {
    /// `--home` or `$POCKET_SPEAK_HOME`, when the kit is one directory.
    /// (Unix passes it to a started reader; the Windows tray is given
    /// `root` itself.)
    #[cfg_attr(windows, allow(dead_code))]
    pub home: Option<PathBuf>,
    /// Names the kit: on Windows the tray's mutex, window and pipe are named
    /// from a hash of it, and a started tray is given it as `--home`.
    pub root: PathBuf,
    config_file: PathBuf,
    auto_file: PathBuf,
    catalog: PathBuf,
    run_dir: PathBuf,
}

impl Kit {
    /// A kit that is one directory, as on Windows.
    pub fn at(root: PathBuf) -> Kit {
        Kit {
            home: Some(root.clone()),
            config_file: root.join("config"),
            auto_file: root.join("state").join("autospeak"),
            catalog: root.join("voices.tsv"),
            run_dir: root.join("run"),
            root,
        }
    }

    /// `--home DIR`, else `$POCKET_SPEAK_HOME`, else the platform's place:
    /// `%LOCALAPPDATA%\pocket-speak` on Windows, the XDG directories
    /// elsewhere (see the module's doc).
    pub fn locate(home: Option<PathBuf>) -> Result<Kit, String> {
        if let Some(root) =
            home.or_else(|| std::env::var_os("POCKET_SPEAK_HOME").map(PathBuf::from))
        {
            // Absolute: a reader runs in `/`, and its clients anywhere.
            let root = std::path::absolute(&root).unwrap_or(root);
            return Ok(Kit::at(normalise(root)));
        }
        if cfg!(windows) {
            return std::env::var_os("LOCALAPPDATA")
                .map(|base| Kit::at(PathBuf::from(base).join("pocket-speak")))
                .ok_or_else(|| "no LOCALAPPDATA; pass --home DIR".to_string());
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config_home =
            xdg("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
        let state_home =
            xdg("XDG_STATE_HOME").or_else(|| home.as_ref().map(|h| h.join(".local").join("state")));
        let (Some(config_home), Some(state_home)) = (config_home, state_home) else {
            return Err("no HOME; pass --home DIR".into());
        };
        let root = state_home.join("pocket-speak");
        let config_dir = config_home.join("pocket-speak");
        Ok(Kit {
            home: None,
            config_file: config_dir.join("config"),
            catalog: config_dir.join("voices.tsv"),
            auto_file: root.join("autospeak"),
            run_dir: runtime_dir()
                .map(|dir| dir.join("pocket-speak"))
                .unwrap_or_else(|| root.join("run")),
            root,
        })
    }

    pub fn run_dir(&self) -> PathBuf {
        self.run_dir.clone()
    }
    /// Makes the run directory, owner-only on Unix.
    pub fn ensure_run_dir(&self) -> Result<PathBuf, String> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&self.run_dir)
            .map_err(|e| format!("{}: {e}", self.run_dir.display()))?;
        Ok(self.run_dir.clone())
    }
    pub fn socket(&self) -> PathBuf {
        self.run_dir.join("server.sock")
    }
    pub fn state_file(&self) -> PathBuf {
        self.run_dir.join("state.json")
    }
    pub fn last_reply(&self) -> PathBuf {
        self.run_dir.join("claude-last.md")
    }
    pub fn config_file(&self) -> PathBuf {
        self.config_file.clone()
    }
    pub fn auto_file(&self) -> PathBuf {
        self.auto_file.clone()
    }

    pub fn config(&self) -> Config {
        Config::parse(&std::fs::read_to_string(&self.config_file).unwrap_or_default())
    }

    /// Sets one key, keeping the other lines as they were.
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let old = std::fs::read_to_string(&self.config_file).unwrap_or_default();
        let new = Config::set_in(&old, key, value);
        if let Some(dir) = self.config_file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_atomic(&self.config_file, new.as_bytes())
    }

    pub fn auto(&self) -> bool {
        std::fs::read_to_string(&self.auto_file).is_ok_and(|s| s.trim() == "on")
    }

    pub fn set_auto(&self, on: bool) -> Result<(), String> {
        if let Some(dir) = self.auto_file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_atomic(&self.auto_file, if on { b"on\n" } else { b"off\n" })
    }

    /// The voices in `voices.tsv` (the built-in list when there is none):
    /// (id, name).
    pub fn voices(&self) -> Vec<(String, String)> {
        let text = std::fs::read_to_string(&self.catalog);
        parse_voices(text.as_deref().unwrap_or(BUILT_IN_VOICES))
    }

    /// The directory of `model`'s files.
    pub fn model_dir(&self, model: &str) -> PathBuf {
        crate::default_model_dir(model)
    }
}

/// An XDG base directory from the environment; a relative one is ignored, as
/// the specification says.
fn xdg(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `$XDG_RUNTIME_DIR`, else the one logind makes, `/run/user/UID`, if it
/// is ours and owner-only: a Claude Code started over SSH or from a timer
/// may have no `XDG_RUNTIME_DIR`, and must still find the desk's reader,
/// not start a second one beside another socket.
#[cfg(unix)]
pub(crate) fn runtime_dir() -> Option<PathBuf> {
    xdg("XDG_RUNTIME_DIR").or_else(|| {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = PathBuf::from(format!("/run/user/{uid}"));
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0).then_some(dir)
    })
}

#[cfg(not(unix))]
pub(crate) fn runtime_dir() -> Option<PathBuf> {
    None
}

fn parse_voices(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some((fields.next()?.to_string(), fields.next()?.to_string()))
        })
        .collect()
}

/// One spelling per directory, as far as text goes: the pipe, the tray's
/// mutex and its window are named from a hash of it. Trailing separators go,
/// and on Windows `/` becomes `\`.
fn normalise(root: PathBuf) -> PathBuf {
    let mut text = root.to_string_lossy().into_owned();
    if cfg!(windows) {
        text = text.replace('/', "\\");
    }
    while text.len() > 1 && text.ends_with(['/', '\\']) && !text.ends_with(":\\") {
        text.pop();
    }
    PathBuf::from(text)
}

/// Writes through a temporary file and a rename, so a reader never sees half.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".{}", std::process::id()));
    let temp = PathBuf::from(temp);
    write_new(&temp, bytes).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("{}: {e}", temp.display())
    })?;
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("{}: {e}", path.display())
    })
}

/// Writes a new file, readable by its owner only on Unix (a reply or a
/// config is nobody else's business). A stale one of the same name (a
/// crashed writer's, or a link planted there) is removed first, and the
/// file is made new, never opened through a link.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

/// Terminals' window classes, by default: ghostty (its own class and the
/// one the maintainer's desk gives it), foot, kitty, Alacritty, WezTerm,
/// and the Warp fork.
#[cfg_attr(windows, allow(dead_code))]
pub const TERMINAL_CLASSES: &[&str] = &[
    "com.mitchellh.ghostty",
    "dev.hypha.term",
    "foot",
    "footclient",
    "kitty",
    "alacritty",
    "Alacritty",
    "org.wezfurlong.wezterm",
    "dev.warp.WarpOss",
];

#[derive(Debug, Default, Clone)]
pub struct Config {
    values: Vec<(String, String)>,
}

impl Config {
    pub fn parse(text: &str) -> Config {
        let mut values: Vec<(String, String)> = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                continue;
            }
            // The last line for a key wins, as in speak.ps1.
            values.retain(|(k, _)| k != key);
            values.push((key.to_string(), value.to_string()));
        }
        Config { values }
    }

    /// `key`'s value, if set and not empty.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }

    pub fn voice(&self) -> Option<String> {
        std::env::var("HYPHA_TTS_VOICE")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| self.get("voice").map(str::to_string))
    }

    pub fn model(&self) -> String {
        self.get("model").unwrap_or(DEFAULT_MODEL).to_string()
    }

    pub fn threads(&self) -> usize {
        self.get("threads")
            .and_then(|t| t.parse().ok())
            .unwrap_or(2)
    }

    /// Whether auto-speak reads whole replies (`auto_length=full`).
    pub fn auto_full(&self) -> bool {
        self.get("auto_length") == Some("full")
    }

    /// Whether an auto-spoken reply waits its turn (the default).
    pub fn auto_queues(&self) -> bool {
        self.get("auto_policy") != Some("replace")
    }

    pub fn queue_max(&self) -> usize {
        self.get("queue_max")
            .and_then(|t| t.parse().ok())
            .unwrap_or(3)
    }

    /// The window classes (Hyprland's `class`) that are terminals, for
    /// `read selection` on Linux: `terminal_classes=` (commas or
    /// whitespace; `none`: never read a recent copy), else
    /// [`TERMINAL_CLASSES`] (an empty value is unset, so the defaults).
    #[cfg_attr(windows, allow(dead_code))]
    pub fn terminal_classes(&self) -> Vec<String> {
        match self.get("terminal_classes") {
            Some("none") => Vec::new(),
            Some(list) => list
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect(),
            None => TERMINAL_CLASSES.iter().map(|c| c.to_string()).collect(),
        }
    }

    /// The key the clipboard fallback sends: `ctrl+insert`, `ctrl+c`, or
    /// None for `none` (UI Automation only).
    pub fn copy_key(&self) -> Option<&str> {
        match self.get("copy_key").unwrap_or("ctrl+insert") {
            "none" | "off" => None,
            "ctrl+c" => Some("ctrl+c"),
            _ => Some("ctrl+insert"),
        }
    }

    /// Seconds a started reader may sit idle before it exits; 0 keeps it.
    /// (The Windows tray's reader is always resident.)
    #[cfg_attr(windows, allow(dead_code))]
    pub fn idle_exit(&self) -> u64 {
        self.get("idle_exit")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0)
    }

    /// Whether the Stop hook sends replies to the phone (`phone=on`, Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn phone(&self) -> bool {
        self.get("phone") == Some("on")
    }

    pub fn null_output(&self) -> bool {
        self.get("output") == Some("null")
    }

    pub fn notes(&self) -> bool {
        self.get("notes") != Some("off")
    }

    /// `text` (a config file) with `key` set to `value`: other lines as they
    /// were, the key's old lines dropped, the new one last.
    pub fn set_in(text: &str, key: &str, value: &str) -> String {
        let prefix = format!("{key}=");
        let mut out: String = text
            .lines()
            .filter(|line| !line.starts_with(&prefix))
            .map(|line| format!("{}\n", line.trim_end_matches('\r')))
            .collect();
        out.push_str(&format!("{key}={value}\n"));
        out
    }
}

/// The first paragraph of prose, as speak.ps1's `Get-FirstParagraph`: skips
/// leading headings, tables and fenced code, and stops at the first blank
/// line or fence after the prose begins.
pub fn first_paragraph(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut fence = false;
    let mut started = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if started {
                break;
            }
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        if trimmed.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if !started && (trimmed.starts_with('#') || trimmed.starts_with('|')) {
            continue;
        }
        out.push(line);
        started = true;
    }
    out.join("\n")
}

#[cfg(test)]
#[path = "kit_tests.rs"]
mod tests;
