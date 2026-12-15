//! Which Wayland selection changed last, so `read selection` can read a
//! program's own copy on Linux as the tray does on Windows.
//!
//! A program in a terminal that takes the mouse draws its own selection
//! (Claude Code's fullscreen view): the terminal selects nothing, so the
//! primary selection is untouched, and the program copies what was selected
//! to the clipboard itself (Claude Code with OSC 52, `]52;c;`; tmux and vim
//! keep their own buffers unless configured to copy out). Reading the
//! primary selection alone then finds nothing, or something older. So the resident reader watches both
//! selections with `wl-paste --watch`, one child each, and records when each
//! last changed in a file beside its socket (`primary.changed`,
//! `clipboard.changed`: milliseconds since the epoch). A read of the
//! selection takes the clipboard when it changed more recently than the
//! primary selection and within [`RECENT_COPY`], the Windows tray's window,
//! and only in a terminal (Windows also asks that the terminal have nothing
//! selected, which Linux cannot learn; the recency stands in for it): the focused window's class
//! (`hyprctl activewindow -j`, 300 ms at most) must be in the config's
//! `terminal_classes`. Any failure to learn the class reads the primary
//! selection: a copy is never read on a guess.
//!
//! `wl-paste --watch` runs its command once on start for what is already
//! there, then once per change; the first is not a change and is skipped. A
//! change to nothing, or to something a password manager marks sensitive
//! (wl-paste's `CLIPBOARD_STATE`, set only for a copy that offers
//! `x-kde-passwordManagerHint`), removes the mark: it never makes the
//! clipboard count. A manager that sends no hint is not caught: a password
//! copied in the 15 s before F10 in a terminal is read like any other copy. While
//! both watchers run, `watching` in the same directory holds the reader's
//! pid: written once each `wl-paste` has reported what its selection holds
//! (one that cannot reach the compositor, started with no `WAYLAND_DISPLAY`,
//! never does), removed when either ends, and counted only while that pid
//! lives (a reader killed outright leaves it behind).
//! Children die with the reader (killed when the watchers
//! drop, and sent SIGTERM by the kernel if the reader dies first); one that
//! ends is restarted after a pause that doubles to [`MAX_PAUSE`], and only
//! the first few failures in a row are logged.
//!
//! `wl-paste` rather than the data-control protocol in process: it is
//! already what reads the selections, so the watch sees what a read will,
//! and it adds no Wayland client to this binary.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::actions::RECENT_COPY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Primary,
    Clipboard,
}

impl Which {
    const BOTH: [Which; 2] = [Which::Primary, Which::Clipboard];

    fn name(self) -> &'static str {
        match self {
            Which::Primary => "primary selection",
            Which::Clipboard => "clipboard",
        }
    }
    fn file(self) -> &'static str {
        match self {
            Which::Primary => "primary.changed",
            Which::Clipboard => "clipboard.changed",
        }
    }
    fn flags(self) -> &'static [&'static str] {
        match self {
            Which::Primary => &["--primary"],
            Which::Clipboard => &[],
        }
    }
}

/// Where the watcher of `which` marks its last change.
pub fn mark_path(dir: &Path, which: Which) -> PathBuf {
    dir.join(which.file())
}

/// How long before `now` `which` last changed, as its watcher marked it;
/// None when there is no mark (no watcher, no change since it started).
pub fn changed_ago(dir: &Path, which: Which, now: SystemTime) -> Option<Duration> {
    let millis: u64 = std::fs::read_to_string(mark_path(dir, which))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    // A mark ahead of the clock (it was set back) is no evidence of a copy.
    now.duration_since(UNIX_EPOCH + Duration::from_millis(millis))
        .ok()
}

/// Whether a read of the selection takes the clipboard: it changed within
/// [`RECENT_COPY`], and after the primary selection did.
pub fn clipboard_counts(primary_ago: Option<Duration>, clipboard_ago: Option<Duration>) -> bool {
    clipboard_ago.is_some_and(|clip| clip <= RECENT_COPY && primary_ago.is_none_or(|p| clip < p))
}

/// How long `hyprctl` may take to name the focused window.
pub const CLASS_WAIT: Duration = Duration::from_millis(300);

/// The focused window's class, from `program activewindow -j` (Hyprland).
/// An error when it fails, hangs past `wait`, or names no window.
pub fn focused_class(program: &str, wait: Duration) -> Result<String, String> {
    let out = run_with(program, &["activewindow", "-j"], wait)?;
    let json: serde_json::Value = serde_json::from_slice(&out)
        .map_err(|e| format!("{program} activewindow: not JSON ({e})"))?;
    json.get("class")
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{program} activewindow: no focused window"))
}

/// Whether the recent copy may stand in for the selection: the focused
/// window is known and is a terminal.
pub fn terminal_focused(class: &Result<String, String>, terminals: &[String]) -> bool {
    class
        .as_ref()
        .is_ok_and(|class| terminals.iter().any(|t| t == class))
}

/// `program args`' output, if it exits 0 within `wait` (killed past it).
fn run_with(program: &str, args: &[&str], wait: Duration) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let reading = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = (&mut stdout).take(1 << 20).read_to_end(&mut bytes);
        bytes
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < wait => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not answer in {} ms",
                    wait.as_millis()
                ));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    };
    let bytes = reading.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("{program}: {status}"));
    }
    Ok(bytes)
}

/// The pause after a watcher's first failure, and the most it doubles to.
const MIN_PAUSE: Duration = Duration::from_secs(2);
const MAX_PAUSE: Duration = Duration::from_secs(300);
/// A watcher that ran this long had worked: its pause starts over.
const RAN_WELL: Duration = Duration::from_secs(60);
/// Failures in a row logged before going quiet.
const LOGGED_FAILURES: u32 = 3;

/// What each change runs: one line saying what the selection now holds.
const ON_CHANGE: &str = r#"echo "${CLIPBOARD_STATE:-data}""#;

/// The watchers of both selections, stopped when dropped.
pub struct Watchers {
    stop: Arc<(Mutex<bool>, Condvar)>,
    children: Vec<Arc<Mutex<Option<Child>>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
    dir: PathBuf,
}

/// Present, holding the reader's pid, while a reader watches the selections.
pub const WATCHING: &str = "watching";

/// Whether a reader is watching the selections into `dir`: `watching`
/// names a process that is alive.
pub fn watching(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(WATCHING))
        .ok()
        .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        .is_some_and(|pid| {
            // SAFETY: signal 0 only asks whether the process exists.
            pid > 0
                && (unsafe { libc::kill(pid, 0) } == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        })
}

/// Which watchers have reported in, and so whether `watching` is written.
struct Live {
    count: Mutex<usize>,
    dir: PathBuf,
}

impl Live {
    /// A watcher reported what its selection holds: it reaches the compositor.
    fn up(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        if *count == Which::BOTH.len() {
            let path = self.dir.join(WATCHING);
            if let Err(e) = std::fs::write(&path, std::process::id().to_string()) {
                log_fmt!("pocket-speak: {}: {e}", path.display());
            }
        }
    }
    /// A watcher that had reported in ended.
    fn down(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        if *count == Which::BOTH.len() {
            remove_own_watching(&self.dir);
        }
        *count = count.saturating_sub(1);
    }
}

/// Removes `watching` if it is this process's: a reader that has just
/// taken over may have written its own.
fn remove_own_watching(dir: &Path) {
    let path = dir.join(WATCHING);
    if std::fs::read_to_string(&path).is_ok_and(|pid| pid.trim() == std::process::id().to_string())
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Starts watching both selections with `wl-paste`, marking into `dir`.
pub fn start(dir: &Path) -> Watchers {
    start_with(dir, "wl-paste")
}

pub fn start_with(dir: &Path, program: &str) -> Watchers {
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let live = Arc::new(Live {
        count: Mutex::new(0),
        dir: dir.to_path_buf(),
    });
    let mut children = Vec::new();
    let mut threads = Vec::new();
    for which in Which::BOTH {
        // Old marks are not this reader's: a copy it did not see.
        let _ = std::fs::remove_file(mark_path(dir, which));
        let child = Arc::new(Mutex::new(None));
        children.push(child.clone());
        let (stop, live, dir, program) = (
            stop.clone(),
            live.clone(),
            dir.to_path_buf(),
            program.to_string(),
        );
        let spawned = std::thread::Builder::new()
            .name(format!("watch {}", which.name()))
            .spawn(move || watch(which, &dir, &program, &child, &stop, &live));
        match spawned {
            Ok(thread) => threads.push(thread),
            Err(e) => log_fmt!("pocket-speak: not watching the {}: {e}", which.name()),
        }
    }
    Watchers {
        stop,
        children,
        threads,
        dir: dir.to_path_buf(),
    }
}

impl Drop for Watchers {
    fn drop(&mut self) {
        *self.stop.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.stop.1.notify_all();
        for child in &self.children {
            // Not yet waited for, so the pid is still this child's.
            if let Some(child) = child.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                let _ = child.kill();
            }
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        remove_own_watching(&self.dir);
    }
}

fn stopping(stop: &(Mutex<bool>, Condvar)) -> bool {
    *stop.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs one selection's watcher until told to stop, restarting it when it
/// ends. The child is spawned from this thread, which lives as long as it:
/// the kernel's parent-death signal follows the spawning thread.
fn watch(
    which: Which,
    dir: &Path,
    program: &str,
    slot: &Mutex<Option<Child>>,
    stop: &(Mutex<bool>, Condvar),
    live: &Live,
) {
    let mut pause = MIN_PAUSE;
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        let ended = {
            // Spawned under the lock, so a drop between the check and the
            // spawn cannot miss the child.
            let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
            if stopping(stop) {
                return;
            }
            spawn(which, program).map(|mut child| {
                let out = child.stdout.take();
                *held = Some(child);
                out
            })
        };
        let outcome = match ended {
            Ok(Some(out)) => {
                let mut lines = BufReader::new(out).lines();
                // What was there when the watch began: not a change, but
                // word that this watcher reaches the compositor.
                if let Some(Ok(_)) = lines.next() {
                    live.up();
                    for line in lines {
                        let Ok(state) = line else { break };
                        mark(dir, which, state.trim() == "data");
                    }
                    live.down();
                }
                let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                match child.map(|mut c| c.wait()) {
                    Some(Ok(status)) => format!("ended ({status})"),
                    Some(Err(e)) => format!("ended ({e})"),
                    None => "ended".into(),
                }
            }
            Ok(None) => "had no output".into(),
            Err(e) => format!("did not start: {e}"),
        };
        if stopping(stop) {
            return;
        }
        if started.elapsed() >= RAN_WELL {
            failures = 0;
            pause = MIN_PAUSE;
        }
        failures += 1;
        if failures <= LOGGED_FAILURES {
            log_fmt!(
                "pocket-speak: watching the {}: {program} {outcome}; again in {} s{}",
                which.name(),
                pause.as_secs(),
                if failures == LOGGED_FAILURES {
                    " (failures past this one are not logged)"
                } else {
                    ""
                }
            );
        }
        // A change made while no watcher ran was not seen; its mark may lie.
        let _ = std::fs::remove_file(mark_path(dir, which));
        let guard = stop.0.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = stop
            .1
            .wait_timeout_while(guard, pause, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            return;
        }
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

fn spawn(which: Which, program: &str) -> std::io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(which.flags())
        .args(["--watch", "sh", "-c", ON_CHANGE])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let reader = std::process::id();
        // SAFETY: only prctl and getppid run between fork and exec, both
        // async-signal-safe, and nothing allocates (the error is a raw OS
        // error, the only kind std passes back from the child anyway).
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // The reader died before the signal was asked for.
                if libc::getppid() as u32 != reader {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    command.spawn()
}

/// Marks a change to `which` now, or removes the mark when what it holds
/// now must not be read as a copy (nothing, or something sensitive).
fn mark(dir: &Path, which: Which, counts: bool) {
    let path = mark_path(dir, which);
    if !counts {
        let _ = std::fs::remove_file(path);
        return;
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    // Written aside and renamed in: a read never finds the mark empty.
    let fresh = path.with_extension("new");
    if let Err(e) =
        std::fs::write(&fresh, millis.to_string()).and_then(|()| std::fs::rename(&fresh, &path))
    {
        log_fmt!("pocket-speak: {}: {e}", path.display());
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
