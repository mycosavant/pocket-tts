//! `pocket-speak doctor`: what a read aloud depends on, checked and
//! printed one line each (`ok`, `warn`, `FAIL`). Fails (exit 1) only for
//! what stops a read: no model, or a voice that is not installed. Reads
//! only; changes nothing.

use std::path::Path;

use crate::kit::Kit;

struct Report {
    failed: bool,
}

impl Report {
    fn ok(&mut self, line: &str) {
        println!("ok    {line}");
    }
    fn warn(&mut self, line: &str) {
        println!("warn  {line}");
    }
    fn fail(&mut self, line: &str) {
        self.failed = true;
        println!("FAIL  {line}");
    }
}

/// Runs the checks; false when one failed.
pub fn run(kit: &Kit) -> bool {
    let mut report = Report { failed: false };
    let r = &mut report;
    r.ok(&format!(
        "pocket-speak {} at {}",
        crate::version(),
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    ));

    let config = kit.config();
    let config_file = kit.config_file();
    if config_file.exists() {
        r.ok(&format!("config {}", config_file.display()));
    } else {
        r.warn(&format!(
            "no config at {} (the defaults apply)",
            config_file.display()
        ));
    }
    r.ok(&format!("run files in {}", kit.run_dir().display()));
    // Unset, the run files go to logind's /run/user/UID when it is ours:
    // the desk's reader is still found. Only without that is it in doubt.
    #[cfg(unix)]
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() && crate::kit::runtime_dir().is_none() {
        r.warn("XDG_RUNTIME_DIR is unset: a reader started here may not be the desk's");
    }
    r.ok(&format!(
        "auto-speak {} ({}), {}",
        if kit.auto() { "on" } else { "off" },
        kit.auto_file().display(),
        if config.auto_full() {
            "whole replies"
        } else {
            "first paragraph"
        }
    ));

    let model_name = config.model();
    match pocket_tts_engine::models::find(&model_name) {
        None => r.fail(&format!("unknown model {model_name:?}")),
        Some(model) => {
            let dir = kit.model_dir(&model_name);
            let missing: Vec<&str> = model
                .files
                .iter()
                .filter(|f| !dir.join(&f.name).exists())
                .map(|f| f.name.as_str())
                .collect();
            if missing.is_empty() {
                r.ok(&format!("model {model_name} in {}", dir.display()));
            } else {
                r.fail(&format!(
                    "model {model_name}: missing {} in {} (pocket-speak install --model {model_name})",
                    missing.join(", "),
                    dir.display()
                ));
            }
            let voice = crate::cli::current_voice(kit);
            if crate::voice_path(&dir, &voice).exists() {
                r.ok(&format!("voice {voice}"));
            } else {
                r.fail(&format!(
                    "voice {voice} is not installed (pocket-speak voice {voice})"
                ));
            }
        }
    }

    match crate::serve::request(&kit.socket(), "status", "", std::time::Duration::ZERO) {
        Ok(reply) => {
            let state = reply
                .strip_prefix("ok ")
                .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
            let field = |key: &str| {
                state
                    .as_ref()
                    .and_then(|s| s.get(key))
                    .map(|v| v.to_string().trim_matches('"').to_string())
                    .unwrap_or_else(|| "?".into())
            };
            let version = field("version");
            let line = format!(
                "reader running (pid {}, {}, version {version}) on {}",
                field("pid"),
                field("state"),
                kit.socket().display()
            );
            if version == crate::version() {
                r.ok(&line);
            } else {
                r.warn(&format!(
                    "{line}: not this binary's version; `pocket-speak quit` and the next read starts this one"
                ));
            }
        }
        Err(_) => r.ok(&format!(
            "no reader running on {}; the next read starts one",
            kit.socket().display()
        )),
    }
    platform(kit, r);
    !report.failed
}

#[cfg(windows)]
fn platform(kit: &Kit, r: &mut Report) {
    if crate::tray::running(kit) {
        r.ok("the tray is running (it holds the keys)");
    } else {
        r.warn("no tray running: no keys; `pocket-speak tray` starts it");
    }
    claude_hook(r);
}

#[cfg(not(windows))]
fn platform(kit: &Kit, r: &mut Report) {
    for (program, why) in [
        ("wl-paste", "the selection and the clipboard"),
        ("notify-send", "notes"),
    ] {
        match crate::path_lookup(program) {
            Some(path) => r.ok(&format!("{program} ({why}): {}", path.display())),
            None => r.warn(&format!("{program} not found: no {why}")),
        }
    }
    if kit.config().phone() {
        r.ok("phone=on: the Stop hook sends replies to the phone's terminal (OSC 7502)");
    }
    // Hyprland's keys, from its config files: `hyprctl binds` shows a Lua
    // config's commands only as handles.
    let hypr = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .map(|config| config.join("hypr"));
    if let Some(dir) = hypr.filter(|d| d.is_dir()) {
        let lines: usize = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "lua" || e == "conf"))
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|text| {
                text.lines()
                    .filter(|line| {
                        let line = line.trim_start();
                        !line.starts_with("--") && !line.starts_with('#')
                    })
                    .filter(|line| line.contains("pocket-speak"))
                    .count()
            })
            .sum();
        if lines > 0 {
            r.ok(&format!(
                "Hyprland: {lines} lines in {} run pocket-speak",
                dir.display()
            ));
        } else {
            r.warn(&format!(
                "Hyprland: nothing in {} runs pocket-speak",
                dir.display()
            ));
        }
    }
    // hypha-speak's files, before the move to the kit's.
    if let Some(home) = std::env::var_os("HOME") {
        let old = Path::new(&home).join(".config/hypha-tts/config");
        if old.exists() && !old.is_symlink() {
            r.warn(&format!(
                "{} is hypha-speak's; this binary reads {}",
                old.display(),
                kit.config_file().display()
            ));
        }
    }
    claude_hook(r);
}

/// Whether Claude Code's user settings run the Stop hook.
fn claude_hook(r: &mut Report) {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|h| Path::new(&h).join(".claude"))
        });
    let Some(path) = dir.map(|d| d.join("settings.json")) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        r.warn(&format!("no {}: no Stop hook", path.display()));
        return;
    };
    let settings: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let commands: Vec<String> = settings
        .pointer("/hooks/Stop")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|group| group.get("hooks")?.as_array())
        .flatten()
        .filter_map(|hook| hook.get("command")?.as_str().map(str::to_string))
        .collect();
    match commands
        .iter()
        .find(|c| c.contains("pocket-speak") || c.contains("claude-save"))
    {
        Some(command) => r.ok(&format!("Claude Stop hook: {command}")),
        None => r.warn(&format!(
            "no Stop hook in {} runs `pocket-speak hook claude`",
            path.display()
        )),
    }
}
