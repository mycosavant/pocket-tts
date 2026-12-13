//! Plays samples as the engine produces them, and survives losing the device.
//!
//! The engine runs on the calling thread and hands pieces to a bounded
//! channel; the output device's callback drains it. The bound is what keeps
//! synthesis from racing minutes ahead of what has been heard, and blocking
//! there is safe because the engine loop is ours, not a callback that cannot
//! suspend (the Android reader's reason for a semaphore does not apply).
//!
//! **A lost device is reopened, not waited on.** cpal keeps calling the error
//! callback while an ALSA device reports POLLERR, and the data callback stops;
//! the player once printed every error and waited forever, which wrote 4 GB of
//! identical lines to the caller's log in under a minute (2026-12-12). Repeated
//! errors are now printed once with a count. When the device reports itself
//! gone, or the data callback has not run for `stall_ms` (`suspect_ms` after
//! a backend error), the stream is dropped and the default output device is
//! opened again, retrying for up to `recover_ms`: a PipeWire restart, a
//! Bluetooth headset reconnecting, or a new default device. The player keeps
//! what it was given since the start of the chunk being heard (`mark`), and
//! the new stream replays from there, so a sentence cut off mid-word is heard
//! again whole. Only when no device takes audio within `recover_ms` does the
//! read end with an error.
//!
//! [`Output`] is the seam: [`CpalOutput`] opens the real device, and the tests
//! drive the same player through a fake device that can wedge.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use pocket_tts_engine::Cancel;

/// The engine hands over pieces of one to a few 80 ms frames, and a replay
/// sends pieces of up to `SEND_PIECE`, so this bounds what is composed ahead of
/// the listener to between a third of a second and two seconds.
const QUEUE_PIECES: usize = 4;

/// History is sent in pieces of at most this many source samples (0.5 s at
/// 24 kHz), so a replay never waits on one oversized piece.
const SEND_PIECE: usize = 12_000;

/// What the device may still hold unplayed when it is lost: a rewind starts
/// this far before the last sample the stream took.
const LATENCY_MS: u64 = 200;

/// However far back the last mark is, never keep more than this many seconds
/// of what has already been heard.
const MAX_REWIND_S: u64 = 30;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long a device may go without asking for samples before it is
    /// treated as lost. A playing stream's data callback runs every few ms.
    pub stall_ms: u64,
    /// The same, once the stream has reported an error other than an underrun.
    pub suspect_ms: u64,
    /// How long to keep trying to reopen a lost device before giving up.
    pub recover_ms: u64,
    /// Pause between attempts to reopen.
    pub retry_ms: u64,
    /// Time for the device buffer to reach the speaker after the last sample.
    pub tail_ms: u64,
    /// How long the first open keeps trying. Short: no device at all is an
    /// error to report, but PipeWire can refuse an open for a moment
    /// ("Host is down" while a sink comes up, seen 2026-12-12).
    pub first_open_ms: u64,
}

impl Timing {
    pub const DEFAULT: Timing = Timing {
        stall_ms: 2_000,
        suspect_ms: 300,
        recover_ms: 15_000,
        retry_ms: 500,
        tail_ms: 250,
        first_open_ms: 2_000,
    };
}

/// Why playback stopped early.
#[derive(Debug, PartialEq, Eq)]
pub enum PlayError {
    /// The caller's [`Cancel`] fired.
    Cancelled,
    /// No device took audio within `recover_ms`.
    Lost(String),
}

impl std::fmt::Display for PlayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlayError::Cancelled => f.write_str("cancelled"),
            PlayError::Lost(why) => write!(f, "audio output stopped: {why}"),
        }
    }
}

/// What a stream's callbacks report to the player.
pub struct Shared {
    opened: Instant,
    last_ok_ms: AtomicU64,
    /// When a backend error (not an underrun) was last reported; 0 for never.
    last_error_ms: AtomicU64,
    /// The device said it is gone, or the stream must be rebuilt.
    failed: AtomicBool,
    /// Every queued sample has been handed to the device and the sender is gone.
    done: AtomicBool,
    /// Device-rate samples taken from the queue (silence fill not counted).
    consumed: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            opened: Instant::now(),
            last_ok_ms: AtomicU64::new(0),
            last_error_ms: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            done: AtomicBool::new(false),
            consumed: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        // +1 so that an error in the first millisecond is not "never".
        self.opened.elapsed().as_millis() as u64 + 1
    }

    pub fn mark_ok(&self) {
        self.last_ok_ms.store(self.now_ms(), Ordering::Release);
    }

    pub fn report(&self, error: &cpal::StreamError) {
        match error {
            cpal::StreamError::DeviceNotAvailable | cpal::StreamError::StreamInvalidated => {
                self.failed.store(true, Ordering::Release)
            }
            cpal::StreamError::BufferUnderrun => {}
            cpal::StreamError::BackendSpecific { .. } => {
                self.last_error_ms.store(self.now_ms(), Ordering::Release)
            }
        }
    }

    fn healthy(&self, timing: &Timing) -> bool {
        let last_ok = self.last_ok_ms.load(Ordering::Acquire);
        let errored = self.last_error_ms.load(Ordering::Acquire) > last_ok;
        let limit = if errored {
            timing.suspect_ms
        } else {
            timing.stall_ms
        };
        !self.failed.load(Ordering::Acquire) && !stalled_at(last_ok, self.now_ms(), limit)
    }
}

fn stalled_at(last_ok_ms: u64, now_ms: u64, limit_ms: u64) -> bool {
    now_ms.saturating_sub(last_ok_ms) > limit_ms
}

/// The device side of one stream: a data callback calls [`Feed::next_sample`]
/// once per frame.
pub struct Feed {
    receiver: Receiver<Vec<f32>>,
    pub shared: Arc<Shared>,
    current: Vec<f32>,
    position: usize,
}

impl Feed {
    pub fn next_sample(&mut self) -> f32 {
        if self.position >= self.current.len() {
            self.position = 0;
            match self.receiver.try_recv() {
                Ok(next) => self.current = next,
                Err(TryRecvError::Disconnected) => {
                    self.shared.done.store(true, Ordering::Release);
                    self.current.clear();
                }
                Err(TryRecvError::Empty) => self.current.clear(),
            }
        }
        match self.current.get(self.position) {
            Some(&sample) => {
                self.position += 1;
                self.shared.consumed.fetch_add(1, Ordering::Relaxed);
                sample
            }
            None => 0.0,
        }
    }
}

/// Opens an output stream fed by `feed`. Returns what keeps the stream alive
/// (dropping it stops the stream) and the device's sample rate.
pub trait Output {
    fn open(&mut self, feed: Feed) -> Result<(Box<dyn Any>, u32), String>;
}

/// The default output device, through cpal.
pub struct CpalOutput;

impl Output for CpalOutput {
    fn open(&mut self, feed: Feed) -> Result<(Box<dyn Any>, u32), String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or("no default audio output device")?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("audio output config: {e}"))?;
        let rate = supported.sample_rate();
        let channels = supported.channels() as usize;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let stream = match format {
            cpal::SampleFormat::F32 => build::<f32>(&device, &config, channels, feed),
            cpal::SampleFormat::I16 => build::<i16>(&device, &config, channels, feed),
            cpal::SampleFormat::U16 => build::<u16>(&device, &config, channels, feed),
            cpal::SampleFormat::I32 => build::<i32>(&device, &config, channels, feed),
            other => return Err(format!("unsupported output sample format {other:?}")),
        }?;
        stream.play().map_err(|e| format!("starting audio: {e}"))?;
        Ok((Box::new(stream), rate))
    }
}

/// No device: a thread takes the samples at real time, 48 kHz, and drops
/// them. For testing everything around playback on a machine whose speakers
/// must stay quiet; a read takes as long as it would aloud.
pub struct NullOutput;

struct NullStream {
    stop: Arc<AtomicBool>,
}

impl Drop for NullStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Output for NullOutput {
    fn open(&mut self, mut feed: Feed) -> Result<(Box<dyn Any>, u32), String> {
        const RATE: u32 = 48_000;
        let stop = Arc::new(AtomicBool::new(false));
        let halt = stop.clone();
        std::thread::spawn(move || {
            while !halt.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
                feed.shared.mark_ok();
                for _ in 0..RATE / 100 {
                    feed.next_sample();
                }
            }
        });
        Ok((Box::new(NullStream { stop }), RATE))
    }
}

/// The device a read would play on, and its format, for `pocket-speak
/// device`. Opens no stream: nothing is heard, and nothing about the device
/// changes.
pub fn describe_default_output() -> Result<String, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no default audio output device")?;
    let name = device
        .description()
        .map(|d| d.to_string())
        .unwrap_or_else(|e| format!("(no name: {e})"));
    let config = device
        .default_output_config()
        .map(|c| {
            format!(
                "{} Hz, {} channels, {:?}",
                c.sample_rate(),
                c.channels(),
                c.sample_format()
            )
        })
        .unwrap_or_else(|e| format!("(no config: {e})"));
    Ok(format!("{:?}: {name}: {config}", host.id()))
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    mut feed: Feed,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let shared = feed.shared.clone();
    let mut errors = ErrorLog::default();
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                feed.shared.mark_ok();
                for frame in data.chunks_mut(channels) {
                    frame.fill(T::from_sample(feed.next_sample()));
                }
            },
            move |error| {
                shared.report(&error);
                for line in errors.record(error.to_string()) {
                    crate::log(&line);
                }
            },
            None,
        )
        .map_err(|e| format!("opening audio output: {e}"))
}

/// Collapses runs of the same stream error into one line and a count.
#[derive(Default)]
pub struct ErrorLog {
    last: Option<String>,
    repeats: u64,
}

impl ErrorLog {
    /// The lines to print for this error, if any.
    pub fn record(&mut self, message: String) -> Vec<String> {
        if self.last.as_deref() == Some(message.as_str()) {
            self.repeats += 1;
            return Vec::new();
        }
        let mut lines = self.flush();
        lines.push(format!("pocket-speak: audio stream error: {message}"));
        self.last = Some(message);
        lines
    }

    fn flush(&mut self) -> Vec<String> {
        let repeats = std::mem::take(&mut self.repeats);
        if repeats == 0 {
            return Vec::new();
        }
        vec![format!(
            "pocket-speak: (the last error repeated {repeats} more times)"
        )]
    }
}

impl Drop for ErrorLog {
    fn drop(&mut self) {
        for line in self.flush() {
            crate::log(&line);
        }
    }
}

/// One open stream.
struct Live {
    _handle: Box<dyn Any>,
    sender: Option<SyncSender<Vec<f32>>>,
    shared: Arc<Shared>,
    resampler: Resampler,
    device_rate: u32,
    /// The absolute source index this stream's first sample came from.
    base: u64,
}

pub struct Player {
    output: Box<dyn Output>,
    source_rate: u32,
    timing: Timing,
    live: Option<Live>,
    /// Source-rate samples from `history_base` to `pushed`.
    history: Vec<f32>,
    history_base: u64,
    /// Every sample ever pushed, as an absolute source index.
    pushed: u64,
    /// How far into the history the live stream has been sent.
    sent: u64,
    /// Where chunks start, as absolute source indices.
    marks: Vec<u64>,
    /// Since when no stream has played past `lost_at`; None while one has.
    lost_since: Option<Instant>,
    /// Where the last lost stream had got to. Only playing past it counts as
    /// recovered: a device that takes a little after each reopen and wedges
    /// again would otherwise replay one sentence forever.
    lost_at: u64,
    /// How many times a lost device was reopened.
    pub recoveries: u32,
    cancel: Option<Cancel>,
    /// When the first sample was pushed, for the reader's latency line.
    first_audio: Option<Instant>,
}

impl Player {
    /// The default output device.
    /// With `POCKET_SPEAK_OUTPUT=null`, a [`NullOutput`] instead: no device
    /// is opened and nothing is heard.
    pub fn open(source_rate: u32) -> Result<Self, String> {
        let output: Box<dyn Output> = match std::env::var("POCKET_SPEAK_OUTPUT").as_deref() {
            Ok("null") => Box::new(NullOutput),
            _ => Box::new(CpalOutput),
        };
        Self::with_output(output, source_rate, Timing::DEFAULT)
    }

    pub fn with_output(
        mut output: Box<dyn Output>,
        source_rate: u32,
        timing: Timing,
    ) -> Result<Self, String> {
        let started = Instant::now();
        let live = loop {
            match open_live(output.as_mut(), source_rate, 0) {
                Ok(live) => break live,
                Err(e) if started.elapsed() >= Duration::from_millis(timing.first_open_ms) => {
                    return Err(e);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(timing.retry_ms)),
            }
        };
        Ok(Self {
            output,
            source_rate,
            timing,
            live: Some(live),
            history: Vec::new(),
            history_base: 0,
            pushed: 0,
            sent: 0,
            marks: Vec::new(),
            lost_since: None,
            lost_at: 0,
            recoveries: 0,
            cancel: None,
            first_audio: None,
        })
    }

    /// Makes `push` and `finish` return [`PlayError::Cancelled`] once `cancel`
    /// fires, and cut the sound at once.
    pub fn set_cancel(&mut self, cancel: Cancel) {
        self.cancel = Some(cancel);
    }

    /// When the first samples were pushed (silence of zero length is none).
    pub fn first_audio(&self) -> Option<Instant> {
        self.first_audio
    }

    /// Marks the start of a chunk: a recovered device replays from here.
    pub fn mark(&mut self) {
        self.marks.push(self.pushed);
    }

    /// Queues samples at the source rate. Waits while the queue is full.
    pub fn push(&mut self, samples: &[f32]) -> Result<(), PlayError> {
        if self.first_audio.is_none() && !samples.is_empty() {
            self.first_audio = Some(Instant::now());
        }
        self.history.extend_from_slice(samples);
        self.pushed += samples.len() as u64;
        self.deliver()?;
        self.trim();
        Ok(())
    }

    pub fn push_silence(&mut self, seconds: f32) -> Result<(), PlayError> {
        let zeros = vec![0.0; (seconds * self.source_rate as f32) as usize];
        self.push(&zeros)
    }

    /// Waits until everything queued has been played.
    pub fn finish(mut self) -> Result<(), PlayError> {
        loop {
            self.deliver()?;
            let live = self.live.as_mut().expect("deliver leaves a live stream");
            live.sender = None;
            let shared = live.shared.clone();
            while !shared.done.load(Ordering::Acquire) {
                self.check_cancel()?;
                self.note_progress();
                if !shared.healthy(&self.timing) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if shared.done.load(Ordering::Acquire) {
                break;
            }
            self.lose();
        }
        // The callback has handed its last samples to the device; give the
        // device buffer time to reach the speaker before the stream drops.
        std::thread::sleep(Duration::from_millis(self.timing.tail_ms));
        Ok(())
    }

    fn check_cancel(&mut self) -> Result<(), PlayError> {
        if self.cancel.as_ref().is_some_and(Cancel::is_cancelled) {
            self.live = None;
            return Err(PlayError::Cancelled);
        }
        Ok(())
    }

    /// Where the live stream has got to, as an absolute source index.
    fn heard(&self) -> u64 {
        let Some(live) = &self.live else {
            return self.sent;
        };
        let consumed = live.shared.consumed.load(Ordering::Relaxed);
        let heard = live.base + consumed * self.source_rate as u64 / live.device_rate as u64;
        heard.min(self.sent)
    }

    /// Sends the history from `sent` to `pushed` to the live stream, reopening
    /// a lost device on the way.
    fn deliver(&mut self) -> Result<(), PlayError> {
        loop {
            self.check_cancel()?;
            if self.live.is_none() {
                self.reopen()?;
            }
            if self.send_pending()? {
                return Ok(());
            }
            self.lose();
        }
    }

    /// Ok(true) when everything pending was sent, Ok(false) when the stream
    /// was found lost.
    fn send_pending(&mut self) -> Result<bool, PlayError> {
        while self.sent < self.pushed {
            let start = (self.sent - self.history_base) as usize;
            let end = ((self.pushed - self.history_base) as usize).min(start + SEND_PIECE);
            let live = self.live.as_mut().expect("a live stream");
            let mut piece = live.resampler.process(&self.history[start..end]);
            loop {
                self.check_cancel()?;
                self.note_progress();
                let live = self.live.as_ref().expect("a live stream");
                if !live.shared.healthy(&self.timing) {
                    return Ok(false);
                }
                let Some(sender) = &live.sender else {
                    return Ok(false);
                };
                match sender.try_send(piece) {
                    Ok(()) => break,
                    Err(TrySendError::Full(back)) => {
                        piece = back;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(TrySendError::Disconnected(_)) => return Ok(false),
                }
            }
            self.sent = self.history_base + end as u64;
        }
        Ok(true)
    }

    fn note_progress(&mut self) {
        if self.lost_since.is_some() && self.live.is_some() && self.heard() > self.lost_at {
            self.lost_since = None;
        }
    }

    /// Drops a lost stream and rewinds to the start of the chunk being heard.
    fn lose(&mut self) {
        let heard = self.heard();
        self.live = None;
        self.sent = self.rewind_point(heard);
        self.lost_at = self.lost_at.max(heard);
        self.lost_since.get_or_insert_with(Instant::now);
        crate::log("pocket-speak: the audio device stopped taking audio; reopening it");
    }

    /// The start of the chunk being heard, allowing for what the device may
    /// still have held.
    fn rewind_point(&self, heard: u64) -> u64 {
        let heard = heard.saturating_sub(LATENCY_MS * self.source_rate as u64 / 1000);
        let mark = self.marks.iter().rev().find(|&&m| m <= heard).copied();
        let floor = heard.saturating_sub(MAX_REWIND_S * self.source_rate as u64);
        mark.unwrap_or(self.history_base)
            .max(floor)
            .max(self.history_base)
    }

    fn reopen(&mut self) -> Result<(), PlayError> {
        let lost_since = *self.lost_since.get_or_insert_with(Instant::now);
        let mut last_error = String::from("the device took no audio");
        loop {
            self.check_cancel()?;
            if lost_since.elapsed() > Duration::from_millis(self.timing.recover_ms) {
                let seconds = self.timing.recover_ms as f32 / 1000.0;
                return Err(PlayError::Lost(format!(
                    "no device took audio for {seconds} s ({last_error})"
                )));
            }
            match open_live(self.output.as_mut(), self.source_rate, self.sent) {
                Ok(live) => {
                    self.live = Some(live);
                    self.recoveries += 1;
                    crate::log(&format!(
                        "pocket-speak: audio reopened {} ms after it was lost; replaying from the start of the chunk",
                        lost_since.elapsed().as_millis()
                    ));
                    return Ok(());
                }
                Err(e) => last_error = e,
            }
            std::thread::sleep(Duration::from_millis(self.timing.retry_ms));
        }
    }

    /// Forgets what has been heard, back to the start of the chunk being heard.
    fn trim(&mut self) {
        let keep_from = self.rewind_point(self.heard());
        if keep_from > self.history_base {
            self.history
                .drain(..(keep_from - self.history_base) as usize);
            self.history_base = keep_from;
            self.marks.retain(|&m| m >= keep_from);
        }
    }
}

fn open_live(output: &mut dyn Output, source_rate: u32, base: u64) -> Result<Live, String> {
    let (sender, receiver) = sync_channel(QUEUE_PIECES);
    let shared = Arc::new(Shared::new());
    let feed = Feed {
        receiver,
        shared: shared.clone(),
        current: Vec::new(),
        position: 0,
    };
    let (handle, device_rate) = output.open(feed)?;
    Ok(Live {
        _handle: handle,
        sender: Some(sender),
        shared,
        resampler: Resampler::new(source_rate, device_rate),
        device_rate,
        base,
    })
}

/// Linear resampling, carried across calls so piece boundaries do not click.
/// Speech at 24 kHz to a 44.1 or 48 kHz device loses nothing linear
/// interpolation can hear.
pub struct Resampler {
    step: f64,
    position: f64,
    previous: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            step: from as f64 / to as f64,
            position: 0.0,
            previous: 0.0,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if (self.step - 1.0).abs() < f64::EPSILON {
            return input.to_vec();
        }
        let mut output = Vec::with_capacity((input.len() as f64 / self.step) as usize + 2);
        // `position` counts from `previous`, which sits at index -1.
        while self.position < input.len() as f64 {
            let index = self.position.floor();
            let fraction = (self.position - index) as f32;
            let left = if index < 1.0 {
                self.previous
            } else {
                input[index as usize - 1]
            };
            let right = input[index as usize];
            output.push(left + (right - left) * fraction);
            self.position += self.step;
        }
        self.position -= input.len() as f64;
        if let Some(last) = input.last() {
            self.previous = *last;
        }
        output
    }
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
