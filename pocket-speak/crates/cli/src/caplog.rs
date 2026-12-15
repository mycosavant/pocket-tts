//! A log with a ceiling: `serve --log PATH` writes its diagnostics here and
//! stops at [`LOG_MAX`] bytes for the life of the process.
//!
//! On Linux hypha-speak caps the reader's stderr with `head -c` (a wedged
//! device once made a one-shot read write 4 GB of one error line, 2026-12-12).
//! Windows has no such pipe to put in the way, so the reader caps itself.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where `log()` lines go: a [`Capped`] file for `serve`, a [`Rotating`] one
/// for the tray and the hook, which may run for weeks.
pub trait Sink: Send {
    fn line(&mut self, line: &str) -> io::Result<()>;
}

impl Sink for Capped<File> {
    fn line(&mut self, line: &str) -> io::Result<()> {
        Capped::line(self, line)
    }
}

/// What a reader's log may hold, as hypha-speak's `head -c 65536`.
pub const LOG_MAX: u64 = 64 << 10;

pub struct Capped<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Capped<W> {
    pub fn new(inner: W, max: u64) -> Self {
        Capped { inner, left: max }
    }

    /// Writes `line` and a newline, or as much of them as the cap leaves.
    pub fn line(&mut self, line: &str) -> io::Result<()> {
        if self.left == 0 {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        let n = bytes
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        self.left -= n as u64;
        self.inner.write_all(&bytes[..n])?;
        self.inner.flush()
    }
}

/// A log kept under twice [`LOG_MAX`]: past `max` bytes the file becomes
/// `NAME.old` (replacing the last one) and a new one starts.
pub struct Rotating {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    max: u64,
}

impl Rotating {
    /// Appends to `path`, counting what is already there.
    pub fn open(path: &Path, max: u64) -> io::Result<Rotating> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Rotating {
            path: path.to_path_buf(),
            file: Some(file),
            written,
            max,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let mut old = self.path.clone().into_os_string();
        old.push(".old");
        match std::fs::rename(&self.path, &old) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        self.file = Some(File::create(&self.path)?);
        self.written = 0;
        Ok(())
    }
}

impl Sink for Rotating {
    /// One line after a UTC time stamp, cut to `max` if longer.
    fn line(&mut self, line: &str) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(line.len() + 22);
        bytes.extend_from_slice(timestamp(std::time::SystemTime::now()).as_bytes());
        bytes.push(b' ');
        bytes.extend_from_slice(line.as_bytes());
        bytes.truncate(usize::try_from(self.max.saturating_sub(1)).unwrap_or(usize::MAX));
        bytes.push(b'\n');
        if self.written + bytes.len() as u64 > self.max || self.file.is_none() {
            self.rotate()?;
        }
        let file = self.file.as_mut().expect("rotate leaves a file");
        self.written += bytes.len() as u64;
        file.write_all(&bytes)?;
        file.flush()
    }
}

/// `2026-12-12T18:04:05Z`.
pub fn timestamp(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Appends one line to a rotating log at `path` (the hook's, which lives
/// only as long as one reply).
pub fn append(path: &Path, line: &str) {
    if let Ok(mut log) = Rotating::open(path, LOG_MAX) {
        let _ = log.line(line);
    }
}

#[cfg(test)]
mod tests {
    use super::{Capped, Rotating, Sink};

    #[test]
    fn lines_stop_at_the_cap() {
        let mut log = Capped::new(Vec::new(), 10);
        log.line("abcd").unwrap();
        log.line("efghij").unwrap();
        log.line("never").unwrap();
        assert_eq!(log.inner, b"abcd\nefghi");
    }

    #[test]
    fn a_line_that_fits_is_written_whole() {
        let mut log = Capped::new(Vec::new(), 100);
        log.line("one").unwrap();
        log.line("two").unwrap();
        assert_eq!(log.inner, b"one\ntwo\n");
    }

    #[test]
    fn timestamps_are_utc_iso() {
        let at =
            |secs| super::timestamp(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(1_797_081_845), "2026-12-12T13:24:05Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn a_rotating_log_stays_under_twice_its_cap() {
        let dir = std::env::temp_dir().join(format!("caplog-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tray.log");
        let mut log = Rotating::open(&path, 100).unwrap();
        for i in 0..100 {
            log.line(&format!("line {i:03} {}", "x".repeat(20)))
                .unwrap();
        }
        // A line longer than the cap is cut, not written whole.
        log.line(&"y".repeat(500)).unwrap();
        let now = std::fs::metadata(&path).unwrap().len();
        let old = std::fs::metadata(dir.join("tray.log.old")).unwrap().len();
        assert!(now <= 100 && old <= 100, "{now} {old}");
        // Reopening counts what is there.
        drop(log);
        let mut log = Rotating::open(&path, 100).unwrap();
        log.line("z").unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= 100);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
