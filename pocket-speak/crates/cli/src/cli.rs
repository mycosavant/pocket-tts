//! The read-aloud commands, the same on every platform: what a key, a bar
//! or a script asks of the kit's reader. Each is an [`Action`] carried out
//! against the platform's [`Desk`], as the Windows tray's keys are, except
//! that a command line client starts the reader when none answers.
//!
//! - `read SOURCE` and `toggle SOURCE` (`selection`, `clipboard`, `claude`;
//!   `read -` reads stdin): `toggle` stops a read in progress instead.
//! - `auto [on|off|toggle]`, `auto-length [paragraph|full|toggle]`: with
//!   no argument, print the setting.
//! - `voice [list|ID]`: print the voice, list the catalogue, or switch
//!   (downloading the voice first if needed) and play a sample.
//! - `version`, `doctor`, and `phone [--dry-run] [FILE]` (Linux).
//!
//! On Linux the selection is Wayland's primary selection, or the clipboard
//! when it changed after the primary selection and in the last 15 s (a
//! program's own selection, see `watch`), and the clipboard is the regular
//! one, all through `wl-paste`; notes go to `omarchy-osd` for
//! a confirmation and `notify-send` for the rest (`notes=off`: stderr only).

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::actions::{self, Action, Desk, Source};
use crate::kit::Kit;

/// The commands this module answers.
pub const VERBS: [&str; 9] = [
    "read",
    "toggle",
    "auto",
    "auto-length",
    "voice",
    "version",
    "doctor",
    "phone",
    "_note",
];

/// `--home DIR`, taken out of `args` wherever it is.
fn take_home(args: &mut Vec<String>) -> Result<Option<PathBuf>, String> {
    let Some(at) = args.iter().position(|a| a == "--home") else {
        return Ok(None);
    };
    if at + 1 >= args.len() {
        return Err("--home needs a value".into());
    }
    let home = args.remove(at + 1);
    args.remove(at);
    Ok(Some(PathBuf::from(home)))
}

pub fn run(verb: &str, mut args: Vec<String>) -> ExitCode {
    match command(verb, &mut args) {
        Ok(code) => code,
        Err(message) => {
            let line = format!("pocket-speak: {message}");
            crate::log(&line);
            // The log may be cli.log by now: whoever typed it hears too.
            if crate::logging_to_file() {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "{line}");
            }
            ExitCode::from(2)
        }
    }
}

fn command(verb: &str, args: &mut Vec<String>) -> Result<ExitCode, String> {
    if verb == "version" {
        println!("pocket-speak {}", crate::version());
        return Ok(ExitCode::SUCCESS);
    }
    let home = take_home(args)?;
    let kit = Kit::locate(home)?;
    // What each key did, as the tray's log on Windows: run/cli.log, rotated
    // past 64 KiB. Notes still reach stderr.
    if !matches!(verb, "_note" | "doctor")
        && let Ok(dir) = kit.ensure_run_dir()
        && let Ok(log) = crate::caplog::Rotating::open(&dir.join("cli.log"), crate::caplog::LOG_MAX)
    {
        crate::set_log(Box::new(log));
    }
    let mut desk = CliDesk::new(&kit);
    let one = |args: &[String]| -> Result<Option<String>, String> {
        match args {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => Err(format!("{verb}: too many arguments")),
        }
    };
    let done = |ok: bool| {
        if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    };
    match verb {
        "read" | "toggle" => {
            let source = one(args)?.unwrap_or_else(|| "selection".into());
            if source == "-" {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| format!("reading stdin: {e}"))?;
                if verb == "toggle" && actions::speaking(&kit) {
                    return Ok(done(actions::perform(&kit, &mut desk, &Action::Stop)));
                }
                if text.trim().is_empty() {
                    desk.note("Nothing to read", "The input is empty.");
                    return Ok(ExitCode::FAILURE);
                }
                let started = std::time::Instant::now();
                return Ok(done(actions::say(&kit, &mut desk, "-", &text, started)));
            }
            let source = match source.as_str() {
                "selection" => Source::Selection,
                "clipboard" => Source::Clipboard,
                "claude" => Source::Claude,
                other => return Err(format!("unknown source {other:?}")),
            };
            let action = if verb == "toggle" {
                Action::Toggle(source)
            } else {
                Action::Read(source)
            };
            Ok(done(actions::perform(&kit, &mut desk, &action)))
        }
        "auto" => {
            let action = match one(args)?.as_deref() {
                None => {
                    // Made when missing, so a bar can watch it.
                    if !kit.auto_file().exists() {
                        kit.set_auto(false)?;
                    }
                    println!("{}", if kit.auto() { "on" } else { "off" });
                    return Ok(ExitCode::SUCCESS);
                }
                Some("on") => Action::SetAuto(true),
                Some("off") => Action::SetAuto(false),
                Some("toggle") => Action::AutoToggle,
                Some(other) => return Err(format!("auto takes on, off or toggle, not {other:?}")),
            };
            Ok(done(actions::perform(&kit, &mut desk, &action)))
        }
        "auto-length" => {
            let action = match one(args)?.as_deref() {
                None => {
                    let full = kit.config().auto_full();
                    println!("{}", if full { "full" } else { "paragraph" });
                    return Ok(ExitCode::SUCCESS);
                }
                Some("full") => Action::SetAutoLength(true),
                Some("paragraph") => Action::SetAutoLength(false),
                Some("toggle") => Action::AutoLengthToggle,
                Some(other) => {
                    return Err(format!(
                        "auto-length takes paragraph, full or toggle, not {other:?}"
                    ));
                }
            };
            Ok(done(actions::perform(&kit, &mut desk, &action)))
        }
        "voice" => voice(&kit, &mut desk, one(args)?),
        "doctor" => {
            one(args).and_then(|a| match a {
                None => Ok(()),
                Some(a) => Err(format!("doctor takes no argument {a:?}")),
            })?;
            Ok(done(crate::doctor::run(&kit)))
        }
        "phone" => phone(args),
        "_note" => {
            // The reader's --on-error: TITLE then the message.
            let title = args.first().cloned().unwrap_or_default();
            let body = args.get(1).cloned().unwrap_or_default();
            desk.note(&title, &body);
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command {other:?}")),
    }
}

/// The voice in force: the config's, else the model's own.
pub fn current_voice(kit: &Kit) -> String {
    let config = kit.config();
    config.voice().unwrap_or_else(|| {
        pocket_tts_engine::models::find(&config.model())
            .map(|m| m.default_voice.clone())
            .unwrap_or_else(|| "alba".into())
    })
}

fn voice(kit: &Kit, desk: &mut CliDesk, arg: Option<String>) -> Result<ExitCode, String> {
    let current = current_voice(kit);
    let model = kit.config().model();
    let dir = kit.model_dir(&model);
    let installed = |id: &str| crate::voice_path(&dir, id).exists();
    match arg.as_deref() {
        None => println!("{current}"),
        Some("list") => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for (id, name) in kit.voices() {
                let mark = if id == current {
                    "✓"
                } else if installed(&id) {
                    "↓"
                } else {
                    " "
                };
                // A closed pipe (`| head`) ends the list, not the program.
                if writeln!(out, "{mark} {id:<15} {name}").is_err() {
                    break;
                }
            }
        }
        Some(id) => {
            let Some((_, name)) = kit.voices().into_iter().find(|(v, _)| v == id) else {
                desk.note("Unknown voice", &format!("{id} is not in voices.tsv"));
                return Ok(ExitCode::from(2));
            };
            if !installed(id) {
                desk.note(
                    &format!("Downloading {name}"),
                    "First use of this voice; it is kept for next time.",
                );
                if let Err(e) = crate::install::install(&model, &dir, &[id.to_string()]) {
                    desk.note("Voice download failed", &e);
                    return Ok(ExitCode::FAILURE);
                }
            }
            if !actions::perform(kit, desk, &Action::Voice(id.to_string())) {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "linux")]
fn phone(args: &mut [String]) -> Result<ExitCode, String> {
    let dry_run = args.first().is_some_and(|a| a == "--dry-run");
    let rest = if dry_run { &args[1..] } else { &args[..] };
    let text = match rest {
        [] => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("reading stdin: {e}"))?;
            text
        }
        [file] => std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?,
        _ => return Err("phone takes [--dry-run] [FILE]".into()),
    };
    match crate::phone::send(&text, dry_run) {
        Some(how) if dry_run => println!("{how}"),
        _ => {}
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(target_os = "linux"))]
fn phone(_args: &mut [String]) -> Result<ExitCode, String> {
    Err("`phone` is Linux-only".into())
}

/// The platform under a command line client.
pub struct CliDesk {
    notes: bool,
    #[cfg(windows)]
    reader: crate::selection::Reader,
    /// The kit, for its reader's marks of which selection changed last.
    #[cfg(not(windows))]
    kit: Kit,
}

impl CliDesk {
    pub fn new(kit: &Kit) -> CliDesk {
        CliDesk {
            notes: kit.config().notes(),
            #[cfg(windows)]
            reader: crate::selection::Reader::new(),
            #[cfg(not(windows))]
            kit: kit.clone(),
        }
    }
}

impl Desk for CliDesk {
    #[cfg(windows)]
    fn selection(&mut self, copy_key: Option<&str>) -> Result<(String, String), String> {
        self.reader
            .selection(copy_key)
            .map(|found| (found.text, found.how))
    }
    /// The primary selection, unless the clipboard changed after it and in
    /// the last [`actions::RECENT_COPY`] and a terminal is focused: a
    /// program that draws its own selection copies it there (see `watch`). A clipboard that cannot be
    /// read falls back to the primary selection. With no reader, nothing
    /// watches, so the primary selection is read and, if empty, the reader
    /// is started (without waiting) so later copies are seen, for as long
    /// as it runs (`idle_exit` ends it). A reader that holds the lock but
    /// does not watch (an older binary, one started by hand) is logged.
    #[cfg(not(windows))]
    fn selection(&mut self, _copy_key: Option<&str>) -> Result<(String, String), String> {
        use crate::watch::{self, Which};
        let dir = self.kit.run_dir();
        let now = std::time::SystemTime::now();
        if watch::clipboard_counts(
            watch::changed_ago(&dir, Which::Primary, now),
            watch::changed_ago(&dir, Which::Clipboard, now),
        ) {
            let class = watch::focused_class("hyprctl", watch::CLASS_WAIT);
            if watch::terminal_focused(&class, &self.kit.config().terminal_classes()) {
                crate::log(&format!(
                    "pocket-speak: a recent copy, in a terminal ({})",
                    class.as_deref().unwrap_or_default()
                ));
                match wl_paste(&[]) {
                    Ok(text) if !text.trim().is_empty() => {
                        return Ok((text, "clipboard (recent copy)".into()));
                    }
                    Ok(_) => {}
                    Err(e) => crate::log(&format!("pocket-speak: the recent copy: {e}")),
                }
            } else {
                crate::log(&format!(
                    "pocket-speak: a recent copy, not read: {}",
                    match &class {
                        Ok(class) => format!("{class} is not in terminal_classes"),
                        Err(e) => e.clone(),
                    }
                ));
            }
        }
        let text = wl_paste(&["--primary"])?;
        if text.trim().is_empty() {
            if !crate::reader::locked(&self.kit) {
                match crate::reader::start(&self.kit) {
                    Ok(_) => crate::log("pocket-speak: started the reader to watch the selections"),
                    Err(e) => crate::log(&format!("pocket-speak: {e}")),
                }
            } else if !watch::watching(&dir) {
                crate::log(
                    "pocket-speak: the reader is not watching the selections \
                     (an older one, one started by hand, or one whose wl-paste cannot \
                     reach the compositor: see server.log): `pocket-speak quit` to replace it",
                );
            }
        }
        Ok((text, "primary selection".into()))
    }
    #[cfg(windows)]
    fn clipboard(&mut self) -> Result<String, String> {
        self.reader.clipboard()
    }
    #[cfg(not(windows))]
    fn clipboard(&mut self) -> Result<String, String> {
        wl_paste(&[])
    }
    fn note(&mut self, title: &str, body: &str) {
        use std::io::Write;
        let line = format!(
            "pocket-speak: {title}{}{body}",
            if body.is_empty() { "" } else { ": " }
        );
        crate::log(&line);
        let _ = writeln!(std::io::stderr(), "{line}");
        if self.notes {
            show_note(title, body);
        }
    }
    fn open_folder(&mut self, path: &std::path::Path) {
        println!("{}", path.display());
    }
    fn starts_reader(&self) -> bool {
        true
    }
}

/// A confirmation (no body) on the on-screen display, which shows even
/// under do not disturb; anything else, or with no OSD, as a notification.
#[cfg(not(windows))]
fn show_note(title: &str, body: &str) {
    let quiet = |command: &mut std::process::Command| {
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if body.is_empty()
        && quiet(std::process::Command::new("omarchy-osd").args(["-i", "󰔊", "-m", title]))
    {
        return;
    }
    let mut notify = std::process::Command::new("notify-send");
    notify.args(["-a", "Read aloud", "-i", "audio-speakers", title]);
    if !body.is_empty() {
        notify.arg(body);
    }
    quiet(&mut notify);
}

#[cfg(windows)]
fn show_note(_title: &str, _body: &str) {}

/// The most `wl-paste` output read: what the reader takes in one request.
#[cfg(not(windows))]
const MAX_PASTE: u64 = 4 << 20;

/// Text from `wl-paste ARGS`, waiting at most 2 s (an app that offers the
/// selection can hang). Nothing copied, or nothing as text, is empty.
#[cfg(not(windows))]
pub fn wl_paste(args: &[&str]) -> Result<String, String> {
    paste_with("wl-paste", args, std::time::Duration::from_secs(2))
}

#[cfg(not(windows))]
pub fn paste_with(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .args(["--no-newline", "--type", "text"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let reading = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = (&mut stdout).take(MAX_PASTE).read_to_end(&mut bytes);
        bytes
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not answer in {} s",
                    timeout.as_secs()
                ));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    };
    let bytes = reading.join().unwrap_or_default();
    // wl-paste exits 1 with nothing copied, or nothing offered as text; one
    // cut off at the cap may die of the closed pipe, and its text counts.
    if !status.success() && (bytes.len() as u64) < MAX_PASTE {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
