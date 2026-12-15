//! The kit's reader, as clients find it: asked over its socket (a named
//! pipe on Windows), and started when none answers. On Windows the reader
//! is the tray; elsewhere it is `serve`, detached, with the kit's files.
//!
//! **Resident by default.** A reader started here keeps the model loaded
//! until told to quit (`pocket-speak quit`), as the Windows tray does: the
//! next key then plays in a few hundred milliseconds instead of waiting
//! out the model's load, and a Claude reply that lands mid-read queues
//! behind it. `idle_exit=SECS` in the config makes it exit after that long
//! with nothing to read. Memory and the reasons are in docs/server.md.

use std::time::Duration;

use crate::kit::Kit;
use crate::serve::{self, ClientError};

/// How long a client waits for a reader it started (it loads the model
/// before it listens).
pub const START_WAIT: Duration = Duration::from_secs(20);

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
    let mut started = start(kit)?;
    let mut restarts = 0;
    // A reader that is exiting answers `err exiting` until it has gone.
    let deadline = std::time::Instant::now() + START_WAIT;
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
                Err(ClientError::NoServer) => Err(format!(
                    "the reader did not start within {} s{}",
                    START_WAIT.as_secs(),
                    last_words(kit)
                )),
                Err(ClientError::Other(e)) => Err(e),
            };
        }
        // Ours ended. It may have lost the lock to a reader that was exiting
        // and has gone since (it waits up to 30 s for that, but an exit can
        // outlast it): start one more. Ended again with the lock free, it
        // could not start at all (no model, say): say so now.
        if let Some(child) = started.as_mut()
            && let Ok(Some(_)) = child.try_wait()
            && !locked(kit)
        {
            if restarts == 0 {
                restarts += 1;
                started = start(kit)?;
                continue;
            }
            return Err(format!("the reader did not start{}", last_words(kit)));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The last line of the reader's log, for a failure note.
fn last_words(kit: &Kit) -> String {
    std::fs::read_to_string(kit.run_dir().join("server.log"))
        .ok()
        .and_then(|log| log.lines().last().map(|l| format!(": {l}")))
        .unwrap_or_default()
}

/// Whether some reader holds the socket's lock (one still loading, say).
/// A lock that cannot be taken at all is not "held".
pub(crate) fn locked(kit: &Kit) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open(kit.socket().with_extension("lock"))
        .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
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
/// elsewhere. Returns the child where its early death is worth watching.
pub fn start(kit: &Kit) -> Result<Option<std::process::Child>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut command = std::process::Command::new(&exe);
    #[cfg(windows)]
    {
        command.arg("tray").arg("--home").arg(&kit.root);
    }
    #[cfg(not(windows))]
    {
        kit.ensure_run_dir()?;
        command.args(serve_args(kit, &exe));
        // A one-directory kit (--home) is named to the reader's own
        // `_note`s, so they follow that kit's `notes=`.
        if let Some(home) = &kit.home {
            command.env("POCKET_SPEAK_HOME", home);
        }
        if kit.config().null_output() {
            command.env("POCKET_SPEAK_OUTPUT", "null");
        }
        // A client started from a shell with no Wayland session in its
        // environment (an agent's, with only `DISPLAY`) would start a reader
        // whose `wl-paste` watchers never reach the compositor: name the
        // compositor's socket when there is only one to name.
        if std::env::var_os("WAYLAND_DISPLAY").is_none()
            && let Some(runtime) = crate::kit::runtime_dir()
            && let Some(display) = wayland_display(&runtime)
        {
            crate::log(&format!(
                "pocket-speak: no WAYLAND_DISPLAY; the reader gets {}",
                display.to_string_lossy()
            ));
            command.env("WAYLAND_DISPLAY", display);
            command.env("XDG_RUNTIME_DIR", runtime);
        }
    }
    command
        .current_dir(if cfg!(windows) {
            kit.root.clone()
        } else {
            std::path::PathBuf::from("/")
        })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::detach(&mut command);
    let child = command
        .spawn()
        .map_err(|e| format!("starting the reader: {e}"))?;
    if cfg!(windows) {
        // The tray outlives us; nothing to watch.
        drop(child);
        return Ok(None);
    }
    // Ours until we exit, then init's: a client that ends leaves no zombie.
    Ok(Some(child))
}

/// The one Wayland socket in `runtime` (`wayland-N`, not its `.lock`), or
/// None when there is none or more than one: a guess between compositors
/// could watch the wrong session's selections.
#[cfg(not(windows))]
pub(crate) fn wayland_display(runtime: &std::path::Path) -> Option<std::ffi::OsString> {
    use std::os::unix::fs::FileTypeExt;
    let mut found = std::fs::read_dir(runtime)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().starts_with("wayland-")
                && entry.file_type().is_ok_and(|t| t.is_socket())
        })
        .map(|entry| entry.file_name());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// `serve`'s arguments for the kit's reader: its socket, state and log,
/// the config's model, threads and queue, the idle exit (none unless
/// `idle_exit` says), and failures sent back through this binary as a note.
/// No voice: every client names its own, so a reader started from a shell
/// with `HYPHA_TTS_VOICE` set does not impose it on the rest.
#[cfg(not(windows))]
pub fn serve_args(kit: &Kit, exe: &std::path::Path) -> Vec<std::ffi::OsString> {
    let config = kit.config();
    let mut args: Vec<std::ffi::OsString> = vec!["serve".into()];
    let mut pair = |key: &str, value: std::ffi::OsString| {
        args.push(key.into());
        args.push(value);
    };
    pair("--socket", kit.socket().into());
    pair("--state", kit.state_file().into());
    pair("--log", kit.run_dir().join("server.log").into());
    pair("--idle-exit", config.idle_exit().to_string().into());
    pair("--model", config.model().into());
    pair("--threads", config.threads().to_string().into());
    pair("--max-queue", config.queue_max().to_string().into());
    pair("--watch-selections", kit.run_dir().into());
    pair(
        "--on-error",
        format!(
            "{} _note 'Read aloud failed'",
            sh_quote(&exe.to_string_lossy())
        )
        .into(),
    );
    args
}

/// `text` as one word for `sh`.
#[cfg(not(windows))]
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
