//! The read-aloud kit's files, read by the binary itself: what `speak.ps1`
//! and `claude-save.ps1` kept, in the same places and formats, so the
//! scripts and the binary can be swapped either way.
//!
//! The kit is a directory (`%LOCALAPPDATA%\pocket-speak` on Windows; on any
//! platform `--home DIR` or `$POCKET_SPEAK_HOME`):
//!
//! - `config`: `key=value` lines. The keys are speak.ps1's: `voice`,
//!   `model`, `threads`, `auto_length` (`paragraph`, the default, or
//!   `full`), `auto_policy` (`queue`, or `replace`), `queue_max`,
//!   `copy_key` (`ctrl+insert`, `ctrl+c`, or `none`: never copy, UI
//!   Automation only), `output` (`null`: play to no device), plus the
//!   tray's `notes` (`off`: no notes, only the log) and `keys` (`off`:
//!   hold no keys; for a test kit beside the real one). `HYPHA_TTS_VOICE`
//!   overrides `voice`. Unknown keys are kept.
//! - `state\autospeak`: `on` or `off`.
//! - `voices.tsv`: the voice catalogue (id, name, accent, group).
//! - `run\`: `server.sock` (the pipe's address and lock), `state.json`,
//!   `claude-last.md` (the last Claude reply), and the logs.

use std::path::{Path, PathBuf};

pub const DEFAULT_MODEL: &str = crate::DEFAULT_MODEL;

pub struct Kit {
    pub root: PathBuf,
}

impl Kit {
    /// `--home DIR`, else `$POCKET_SPEAK_HOME`, else the platform's place:
    /// `%LOCALAPPDATA%\pocket-speak` on Windows, `$XDG_STATE_HOME/pocket-speak`
    /// (or `~/.local/state/pocket-speak`) elsewhere.
    pub fn locate(home: Option<PathBuf>) -> Result<Kit, String> {
        if let Some(root) =
            home.or_else(|| std::env::var_os("POCKET_SPEAK_HOME").map(PathBuf::from))
        {
            return Ok(Kit {
                root: normalise(root),
            });
        }
        let base = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else {
            std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(|home| PathBuf::from(home).join(".local").join("state"))
                })
        };
        base.map(|base| Kit {
            root: base.join("pocket-speak"),
        })
        .ok_or_else(|| "no LOCALAPPDATA or HOME; pass --home DIR".to_string())
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
    pub fn socket(&self) -> PathBuf {
        self.run_dir().join("server.sock")
    }
    pub fn state_file(&self) -> PathBuf {
        self.run_dir().join("state.json")
    }
    pub fn last_reply(&self) -> PathBuf {
        self.run_dir().join("claude-last.md")
    }
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config")
    }
    pub fn auto_file(&self) -> PathBuf {
        self.root.join("state").join("autospeak")
    }
    pub fn catalog(&self) -> PathBuf {
        self.root.join("voices.tsv")
    }

    pub fn config(&self) -> Config {
        Config::parse(&std::fs::read_to_string(self.config_file()).unwrap_or_default())
    }

    /// Sets one key, keeping the other lines as they were.
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let path = self.config_file();
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let new = Config::set_in(&old, key, value);
        write_atomic(&path, new.as_bytes())
    }

    pub fn auto(&self) -> bool {
        std::fs::read_to_string(self.auto_file()).is_ok_and(|s| s.trim() == "on")
    }

    pub fn set_auto(&self, on: bool) -> Result<(), String> {
        let path = self.auto_file();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_atomic(&path, if on { b"on\n" } else { b"off\n" })
    }

    /// The voices in `voices.tsv`: (id, name).
    pub fn voices(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(self.catalog())
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some((fields.next()?.to_string(), fields.next()?.to_string()))
            })
            .collect()
    }

    /// The directory of `model`'s files.
    pub fn model_dir(&self, model: &str) -> PathBuf {
        crate::default_model_dir(model)
    }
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
    std::fs::write(&temp, bytes).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("{}: {e}", temp.display())
    })?;
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("{}: {e}", path.display())
    })
}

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

    /// The key the clipboard fallback sends: `ctrl+insert`, `ctrl+c`, or
    /// None for `none` (UI Automation only).
    pub fn copy_key(&self) -> Option<&str> {
        match self.get("copy_key").unwrap_or("ctrl+insert") {
            "none" | "off" => None,
            "ctrl+c" => Some("ctrl+c"),
            _ => Some("ctrl+insert"),
        }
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
