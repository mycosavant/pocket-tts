//! The phone's read-aloud: `OSC 7502 ; <base64 UTF-8> BEL` written to the
//! terminal the Claude session runs in, which the Android app's SSH
//! terminal reads aloud (with "Read replies hosts send" on). Every other
//! terminal ignores the private OSC number. A port of warp-dev's
//! `.fork/tools/speak-to-phone.sh`, which documents the app's side.
//!
//! A Stop hook may have no controlling terminal (Claude Code starts hooks
//! in a session of their own), so after `/dev/tty` this walks up the
//! ancestors and writes to the first terminal on fd 0, 1 or 2, passing over
//! the terminal of a Claude Code `bg-pty-host` daemon for the one above it.
//! A terminal that is a tmux pane gets the sequence in tmux's passthrough
//! (every ESC doubled, inside `DCS tmux; ... ST`), which needs `set -g
//! allow-passthrough all`. tmux is judged by the `TMUX` of the process that
//! holds the terminal, asked of that tmux server, since the hook's own
//! environment may have none. Text past 32 KiB is cut to it (the app
//! refuses more), at a character boundary. Finding no terminal is not an
//! error. Nothing here can hold the hook up for long: each terminal device
//! is written at most once however many ancestors hold it (`/dev/tty`
//! included), and one nobody drains (a phone's SSH gone quiet) gets
//! [`WRITE_LIMIT`] and no more, and tmux is asked with the same limit. A
//! terminal that took part of the sequence is not tried again, and is sent
//! the sequence's end (best effort, [`END_LIMIT`]): an OSC left open would
//! swallow what the terminal is sent next.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The most text the app takes.
pub const MAX_BYTES: usize = 32 << 10;

/// How long a write to a terminal, or a question to tmux, may take.
pub const WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long ending a sequence a terminal took part of may take.
const END_LIMIT: std::time::Duration = std::time::Duration::from_millis(200);

/// The OSC for `text`, or None when there is nothing to say.
pub fn osc(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    Some(format!("\x1b]7502;{}\x07", base64(cut(text).as_bytes())))
}

/// `text`'s first [`MAX_BYTES`] at most, ending on a character boundary.
fn cut(text: &str) -> &str {
    let mut end = text.len().min(MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `sequence` wrapped for tmux's passthrough.
pub fn tmux_wrap(sequence: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
}

/// What ends a sequence cut off part way: BEL ends the OSC (the text is
/// base64, so the cut cannot fall inside an escape there), and in tmux ST
/// then ends the passthrough.
fn end_of(tmux: bool) -> &'static str {
    if tmux { "\x07\x1b\\" } else { "\x07" }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Sends `text` to the phone's terminal. Returns where it went (`DEVICE
/// plain` or `DEVICE tmux`), None when no terminal was found. With
/// `dry_run`, finds the terminal and writes nothing.
pub fn send(text: &str, dry_run: bool) -> Option<String> {
    let sequence = osc(text)?;
    // Devices already tried: an ancestor's terminal is often /dev/tty, or
    // the one the ancestor below it held.
    let mut tried = std::collections::HashSet::new();
    // The controlling terminal first.
    if let Ok(tty) = open_tty(Path::new("/dev/tty")) {
        // /dev/tty is a device of its own to fstat: the terminal behind it
        // is the one `controlling_pts` names.
        let pts = controlling_pts();
        if let Some(pts) = &pts
            && let Ok(meta) = std::fs::metadata(pts)
        {
            tried.insert(Some(std::os::unix::fs::MetadataExt::rdev(&meta)));
        }
        let tmux = pts.is_some_and(|name| in_tmux(std::process::id(), &name));
        if let Some(done) = write_to(tty, &sequence, tmux, dry_run, Path::new("/dev/tty")) {
            return Some(done);
        }
    }
    for (holder, tty) in ancestor_terminals(std::os::unix::process::parent_id()) {
        let Ok(file) = open_tty(&tty) else {
            continue;
        };
        if !tried.insert(device(&file)) {
            continue;
        }
        let tmux = in_tmux(holder, &tty);
        if let Some(done) = write_to(file, &sequence, tmux, dry_run, &tty) {
            return Some(done);
        }
    }
    None
}

/// The terminal device `file` is open on, whatever path opened it.
fn device(file: &std::fs::File) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().ok().map(|m| m.rdev())
}

/// Our controlling terminal's `/dev/pts/N`, from `/proc/self/stat`'s
/// `tty_nr` (Unix 98 ptys: majors 136-143, 256 minors each).
fn controlling_pts() -> Option<PathBuf> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let (_, rest) = stat.rsplit_once(") ")?;
    let tty_nr: u64 = rest.split_whitespace().nth(4)?.parse().ok()?;
    let major = (tty_nr >> 8) & 0xfff;
    let minor = (tty_nr & 0xff) | ((tty_nr >> 12) & 0xfff00);
    (136..=143)
        .contains(&major)
        .then(|| PathBuf::from(format!("/dev/pts/{}", (major - 136) * 256 + minor)))
}

fn fd_of(file: &std::fs::File) -> i32 {
    std::os::fd::AsRawFd::as_raw_fd(file)
}

/// Opens a terminal device for writing, never as our controlling terminal.
fn open_tty(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    if path != Path::new("/dev/tty") && !std::fs::metadata(path)?.file_type().is_char_device() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)?;
    // SAFETY: isatty on an open descriptor.
    if unsafe { libc::isatty(fd_of(&file)) } != 1 {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn write_to(
    mut file: std::fs::File,
    sequence: &str,
    tmux: bool,
    dry_run: bool,
    path: &Path,
) -> Option<String> {
    let how = format!("{} {}", path.display(), if tmux { "tmux" } else { "plain" });
    if dry_run {
        return Some(how);
    }
    let bytes = if tmux {
        tmux_wrap(sequence)
    } else {
        sequence.to_string()
    };
    match write_within(&mut file, bytes.as_bytes(), WRITE_LIMIT) {
        Ok(()) => Some(how),
        Err((0, _)) => None,
        Err((_, _)) => {
            // Part went: end it, or the terminal swallows what comes next.
            let _ = write_within(&mut file, end_of(tmux).as_bytes(), END_LIMIT);
            None
        }
    }
}

/// Writes all of `bytes` to a non-blocking `file`, waiting for room at most
/// `limit` in all. Failing, says how many bytes went.
fn write_within(
    file: &mut std::fs::File,
    bytes: &[u8],
    limit: std::time::Duration,
) -> Result<(), (usize, std::io::Error)> {
    let deadline = std::time::Instant::now() + limit;
    let mut written = 0;
    while written < bytes.len() {
        match file.write(&bytes[written..]) {
            Ok(0) => return Err((written, std::io::ErrorKind::WriteZero.into())),
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err((written, std::io::ErrorKind::TimedOut.into()));
                }
                let mut poll = libc::pollfd {
                    fd: fd_of(file),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: one valid pollfd for the call's duration.
                unsafe { libc::poll(&mut poll, 1, left.as_millis().clamp(1, 1000) as i32) };
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err((written, e)),
        }
    }
    Ok(())
}

/// The terminals on fd 0, 1 or 2 of `pid` and its ancestors, nearest
/// first, as (holder, device). A `bg-pty-host` above drops those found
/// below it.
fn ancestor_terminals(mut pid: u32) -> Vec<(u32, PathBuf)> {
    let mut found = Vec::new();
    for _ in 0..64 {
        if pid <= 1 {
            break;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            break;
        };
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains("bg-pty-host") {
            found.clear();
        }
        for fd in 0..3 {
            if let Ok(target) = std::fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                && is_terminal_path(&target)
            {
                found.push((pid, target));
                break;
            }
        }
        // The parent is the second field after the command's closing paren.
        let Some(parent) = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse().ok())
        else {
            break;
        };
        pid = parent;
    }
    found
}

fn is_terminal_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("/dev/pts/") || text.starts_with("/dev/tty")
}

/// Whether `tty`, held by `pid`, is a pane of the tmux server named in
/// that process's `TMUX`.
fn in_tmux(pid: u32, tty: &Path) -> bool {
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let Some(tmux) = environ
        .split(|&b| b == 0)
        .find_map(|var| var.strip_prefix(b"TMUX="))
    else {
        return false;
    };
    let tmux = String::from_utf8_lossy(tmux);
    let socket = tmux.split(',').next().unwrap_or("");
    if socket.is_empty() || !Path::new(socket).exists() {
        return false;
    }
    let Ok(mut child) = std::process::Command::new("tmux")
        .args(["-S", socket, "list-panes", "-a", "-F", "#{pane_tty}"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // A wedged tmux server must not hold the hook: one second, then no.
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < WRITE_LIMIT => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let mut out = String::new();
    let _ = std::io::Read::read_to_string(&mut child.stdout.take().expect("piped"), &mut out);
    out.lines().any(|line| Path::new(line) == tty)
}

#[cfg(test)]
mod tests {
    use super::{MAX_BYTES, base64, cut, osc, tmux_wrap};

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("café —".as_bytes()), "Y2Fmw6kg4oCU");
    }

    #[test]
    fn the_sequence_is_osc_7502_and_blank_text_sends_none() {
        assert_eq!(osc("hi").unwrap(), "\x1b]7502;aGk=\x07");
        assert_eq!(osc(" \n"), None);
    }

    #[test]
    fn long_text_is_cut_at_a_character_boundary() {
        assert_eq!(cut("short"), "short");
        // 'é' is two bytes, so an even cap falls between two of them.
        assert_eq!(cut(&"é".repeat(MAX_BYTES)).len(), MAX_BYTES);
        // "aé" is three: 32768 = 3 * 10922 + 2 falls inside an 'é'.
        let cut_text = cut(&"aé".repeat(MAX_BYTES / 3 + 1)).to_string();
        assert_eq!(cut_text.len(), MAX_BYTES - 1);
        assert!(cut_text.ends_with('a'));
    }

    #[test]
    fn a_terminal_nobody_reads_holds_the_write_a_second_at_most() {
        use std::os::fd::FromRawFd;
        // A pty pair whose master is never read: the slave fills and blocks.
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills two descriptors we then own.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: both are ours; the master is kept open, unread, until the end.
        let master = unsafe { std::fs::File::from_raw_fd(master) };
        let mut slave = unsafe { std::fs::File::from_raw_fd(slave) };
        // SAFETY: fcntl on our own descriptor.
        unsafe {
            let fd = std::os::fd::AsRawFd::as_raw_fd(&slave);
            libc::fcntl(
                fd,
                libc::F_SETFL,
                libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
            );
        }
        let started = std::time::Instant::now();
        let result = super::write_within(
            &mut slave,
            &vec![b'x'; 1 << 20],
            std::time::Duration::from_millis(300),
        );
        // Some went before it filled: the caller knows to end the sequence.
        assert!(matches!(result, Err((n, _)) if n > 0 && n < 1 << 20));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        drop(master);
    }

    #[test]
    fn a_device_is_known_whatever_path_opened_it() {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills two descriptors we then own.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: both are ours, closed at the end.
        let (master, slave) = unsafe {
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        };
        let path = std::fs::read_link(format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&slave)
        ))
        .unwrap();
        let again = super::open_tty(&path).unwrap();
        assert!(super::device(&again).is_some());
        assert_eq!(super::device(&again), super::device(&slave));
        // The master is another device.
        assert_ne!(super::device(&master), super::device(&slave));
    }

    #[test]
    fn a_cut_off_sequence_is_ended_for_its_terminal() {
        use super::end_of;
        let plain = osc("hi").unwrap();
        assert!(plain.ends_with(end_of(false)));
        assert!(tmux_wrap(&plain).ends_with(end_of(true)));
    }

    #[test]
    fn tmux_passthrough_doubles_each_escape() {
        assert_eq!(tmux_wrap("\x1b]x\x07"), "\x1bPtmux;\x1b\x1b]x\x07\x1b\\");
    }
}
