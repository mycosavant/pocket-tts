//! Plays samples as the engine produces them.
//!
//! The engine runs on the calling thread and hands pieces to a bounded
//! channel; the output device's callback drains it. The bound is what keeps
//! synthesis from racing minutes ahead of what has been heard, and blocking
//! there is safe because the engine loop is ours, not a callback that cannot
//! suspend (the Android reader's reason for a semaphore does not apply).
//! A closed receiver tells the producer to stop.
//!
//! A device that stops taking audio ends the read. cpal keeps calling the
//! error callback while an ALSA device reports POLLERR, and the data callback
//! stops; the old player printed every error and waited forever, which wrote
//! 4 GB of identical lines to the caller's log in under a minute
//! (2026-12-12). Now repeated errors are printed once with a count, and
//! `push` and `finish` give up when the data callback has not run for
//! `STALL_MS`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

/// Pieces are ~1 s each (12 frames of 1920 samples), so this is a few seconds
/// of audio composed ahead of the listener.
const QUEUE_PIECES: usize = 4;

/// How long the device may go without asking for samples before the read is
/// abandoned. A playing stream's data callback runs every few milliseconds.
const STALL_MS: u64 = 2_000;

/// When the device last asked for samples, as milliseconds since the stream
/// opened. Written by the data callback, read by the producer.
pub struct Health {
    opened: Instant,
    last_ok_ms: AtomicU64,
}

impl Health {
    fn new() -> Self {
        Self {
            opened: Instant::now(),
            last_ok_ms: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        self.opened.elapsed().as_millis() as u64
    }

    fn mark_ok(&self) {
        self.last_ok_ms.store(self.now_ms(), Ordering::Release);
    }

    fn stalled(&self) -> bool {
        stalled_at(self.last_ok_ms.load(Ordering::Acquire), self.now_ms())
    }
}

fn stalled_at(last_ok_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_ok_ms) > STALL_MS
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
            eprintln!("{line}");
        }
    }
}

const STALLED: &str = "audio output stopped: the device took no audio for 2 s";

pub struct Player {
    sender: Option<SyncSender<Vec<f32>>>,
    resampler: Resampler,
    done: Arc<AtomicBool>,
    health: Arc<Health>,
    stream: cpal::Stream,
}

impl Player {
    pub fn open(source_rate: u32) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or("no default audio output device")?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("audio output config: {e}"))?;
        let device_rate = supported.sample_rate();
        let channels = supported.channels() as usize;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let (sender, receiver) = sync_channel(QUEUE_PIECES);
        let done = Arc::new(AtomicBool::new(false));
        let health = Arc::new(Health::new());
        let (d, h) = (done.clone(), health.clone());
        let stream = match format {
            cpal::SampleFormat::F32 => build::<f32>(&device, &config, channels, receiver, d, h),
            cpal::SampleFormat::I16 => build::<i16>(&device, &config, channels, receiver, d, h),
            cpal::SampleFormat::U16 => build::<u16>(&device, &config, channels, receiver, d, h),
            cpal::SampleFormat::I32 => build::<i32>(&device, &config, channels, receiver, d, h),
            other => return Err(format!("unsupported output sample format {other:?}")),
        }?;
        stream.play().map_err(|e| format!("starting audio: {e}"))?;
        Ok(Self {
            sender: Some(sender),
            resampler: Resampler::new(source_rate, device_rate),
            done,
            health,
            stream,
        })
    }

    /// Queues samples at the source rate. Waits while the queue is full;
    /// returns `false` if playback has gone away or the device has stalled.
    pub fn push(&mut self, samples: &[f32]) -> bool {
        let mut piece = self.resampler.process(samples);
        let Some(sender) = &self.sender else {
            return false;
        };
        loop {
            if self.health.stalled() {
                eprintln!("pocket-speak: {STALLED}");
                return false;
            }
            match sender.try_send(piece) {
                Ok(()) => return true,
                Err(TrySendError::Full(back)) => {
                    piece = back;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }

    pub fn push_silence(&mut self, seconds: f32, source_rate: u32) -> bool {
        let zeros = vec![0.0; (seconds * source_rate as f32) as usize];
        self.push(&zeros)
    }

    /// Waits until everything queued has been played, or the device stalls.
    pub fn finish(mut self) -> Result<(), String> {
        self.sender = None;
        while !self.done.load(Ordering::Acquire) {
            if self.health.stalled() {
                return Err(STALLED.to_string());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The callback has handed its last samples to the device; give the
        // device buffer time to reach the speaker before the stream drops.
        std::thread::sleep(Duration::from_millis(250));
        drop(self.stream);
        Ok(())
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    receiver: Receiver<Vec<f32>>,
    done: Arc<AtomicBool>,
    health: Arc<Health>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut current: Vec<f32> = Vec::new();
    let mut position = 0;
    let mut errors = ErrorLog::default();
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                health.mark_ok();
                for frame in data.chunks_mut(channels) {
                    if position >= current.len() {
                        match receiver.try_recv() {
                            Ok(next) => {
                                current = next;
                                position = 0;
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                done.store(true, Ordering::Release);
                                current.clear();
                                position = 0;
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                current.clear();
                                position = 0;
                            }
                        }
                    }
                    let sample = current.get(position).copied().unwrap_or(0.0);
                    position += usize::from(position < current.len());
                    for out in frame.iter_mut() {
                        *out = T::from_sample(sample);
                    }
                }
            },
            move |error| {
                for line in errors.record(error.to_string()) {
                    eprintln!("{line}");
                }
            },
            None,
        )
        .map_err(|e| format!("opening audio output: {e}"))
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
mod tests {
    use super::{ErrorLog, Resampler, STALL_MS, stalled_at};

    #[test]
    fn a_run_of_one_error_prints_once_then_a_count() {
        let mut log = ErrorLog::default();
        let mut printed = log.record("POLLERR".into());
        for _ in 0..10_000 {
            printed.extend(log.record("POLLERR".into()));
        }
        printed.extend(log.record("underrun".into()));
        assert_eq!(
            printed,
            [
                "pocket-speak: audio stream error: POLLERR",
                "pocket-speak: (the last error repeated 10000 more times)",
                "pocket-speak: audio stream error: underrun",
            ]
        );
    }

    #[test]
    fn alternating_errors_each_print() {
        let mut log = ErrorLog::default();
        let printed: Vec<_> = ["a", "b", "a"]
            .into_iter()
            .flat_map(|m| log.record(m.into()))
            .collect();
        assert_eq!(printed.len(), 3);
    }

    #[test]
    fn a_device_is_stalled_only_past_the_limit() {
        assert!(!stalled_at(0, STALL_MS));
        assert!(stalled_at(0, STALL_MS + 1));
        assert!(!stalled_at(5_000, 5_000 + STALL_MS));
        // A data callback racing ahead of the reader's clock is not a stall.
        assert!(!stalled_at(10, 5));
    }

    #[test]
    fn doubling_the_rate_doubles_the_length_across_calls() {
        let mut resampler = Resampler::new(24_000, 48_000);
        let first = resampler.process(&[0.0; 1000]);
        let second = resampler.process(&[0.0; 1000]);
        assert_eq!(first.len() + second.len(), 4000);
    }

    #[test]
    fn a_ramp_stays_a_ramp_over_a_piece_boundary() {
        let input: Vec<f32> = (0..200).map(|i| i as f32).collect();
        let mut resampler = Resampler::new(24_000, 48_000);
        let mut output = resampler.process(&input[..100]);
        output.extend(resampler.process(&input[100..]));
        for pair in output.windows(2).skip(2) {
            let step = pair[1] - pair[0];
            assert!((step - 0.5).abs() < 1e-3, "step {step} in {pair:?}");
        }
    }

    #[test]
    fn a_44_1_khz_device_gets_the_expected_sample_count() {
        let mut resampler = Resampler::new(24_000, 44_100);
        let total: usize = (0..24).map(|_| resampler.process(&[0.0; 1000]).len()).sum();
        assert!((total as i64 - 44_100).abs() <= 2, "{total}");
    }
}
