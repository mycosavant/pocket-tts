//! A log with a ceiling: `serve --log PATH` writes its diagnostics here and
//! stops at [`LOG_MAX`] bytes for the life of the process.
//!
//! On Linux hypha-speak caps the reader's stderr with `head -c` (a wedged
//! device once made a one-shot read write 4 GB of one error line, 2026-12-12).
//! Windows has no such pipe to put in the way, so the reader caps itself.

use std::io::{self, Write};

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

#[cfg(test)]
mod tests {
    use super::Capped;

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
}
