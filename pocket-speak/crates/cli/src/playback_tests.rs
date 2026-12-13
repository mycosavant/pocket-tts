use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pocket_tts_engine::Cancel;

use super::{ErrorLog, Feed, Output, PlayError, Player, Resampler, Timing, stalled_at};

const RATE: u32 = 24_000;
const CHUNK: usize = 24_000;

const FAST: Timing = Timing {
    stall_ms: 100,
    suspect_ms: 50,
    recover_ms: 2_000,
    retry_ms: 20,
    tail_ms: 0,
    first_open_ms: 200,
};

/// What every stream of a fake device shares.
#[derive(Default)]
struct Device {
    /// Every queued sample any stream took, in order.
    heard: Vec<f32>,
    /// Opens to refuse before the next success.
    refuse: u32,
    /// The first stream stops taking audio once `heard` reaches this length;
    /// later streams work, unless `wedge_all`.
    wedge_at: Option<usize>,
    wedge_all: bool,
    /// Every reopened stream takes this many samples, then wedges.
    reopen_takes: Option<usize>,
    /// Instead of going quiet, the stream reports the device gone.
    wedge_reports_gone: bool,
    /// Device rate for each open, in turn; the last one repeats.
    rates: Vec<u32>,
    opens: u32,
}

struct Fake(Arc<Mutex<Device>>);

struct Stream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Output for Fake {
    fn open(&mut self, mut feed: Feed) -> Result<(Box<dyn Any>, u32), String> {
        let (rate, index) = {
            let mut device = self.0.lock().unwrap();
            if device.refuse > 0 {
                device.refuse -= 1;
                return Err("no such device".into());
            }
            let index = (device.opens as usize).min(device.rates.len().saturating_sub(1));
            device.opens += 1;
            (
                device.rates.get(index).copied().unwrap_or(RATE),
                device.opens - 1,
            )
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (device, halt) = (self.0.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut taken = 0;
            // Ten times real time: 2,400 samples every 10 ms.
            while !halt.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
                let mut device = device.lock().unwrap();
                let wedges = index == 0 || device.wedge_all;
                let spent = index > 0 && device.reopen_takes.is_some_and(|n| taken >= n);
                if spent || wedges && device.wedge_at.is_some_and(|at| device.heard.len() >= at) {
                    if device.wedge_reports_gone {
                        feed.shared.report(&cpal::StreamError::DeviceNotAvailable);
                    }
                    continue;
                }
                feed.shared.mark_ok();
                for _ in 0..2_400 {
                    let before = feed.shared.consumed.load(Ordering::Relaxed);
                    let sample = feed.next_sample();
                    if feed.shared.consumed.load(Ordering::Relaxed) > before {
                        device.heard.push(sample);
                        taken += 1;
                    }
                }
            }
        });
        Ok((
            Box::new(Stream {
                stop,
                thread: Some(thread),
            }),
            rate,
        ))
    }
}

/// Three chunks, each a run of distinct values: chunk k holds k*CHUNK+1 ...
fn chunks() -> Vec<Vec<f32>> {
    (0..3)
        .map(|k| (1..=CHUNK).map(|i| (k * CHUNK + i) as f32).collect())
        .collect()
}

fn read(device: &Arc<Mutex<Device>>, timing: Timing) -> Result<Player, PlayError> {
    let player = Player::with_output(Box::new(Fake(device.clone())), RATE, timing).expect("opens");
    read_into(player)
}

fn read_into(mut player: Player) -> Result<Player, PlayError> {
    for chunk in chunks() {
        player.mark();
        for piece in chunk.chunks(1_920) {
            player.push(piece)?;
        }
    }
    Ok(player)
}

fn device(configure: impl FnOnce(&mut Device)) -> Arc<Mutex<Device>> {
    let mut device = Device {
        rates: vec![RATE],
        ..Device::default()
    };
    configure(&mut device);
    Arc::new(Mutex::new(device))
}

/// Where the heard samples stop counting up: the replay after a recovery.
fn first_rewind(heard: &[f32]) -> Option<usize> {
    heard.windows(2).position(|w| w[1] < w[0]).map(|i| i + 1)
}

#[test]
fn a_device_that_wedges_mid_chunk_is_reopened_and_the_chunk_replayed() {
    // 30,000 samples in: a quarter of the way into the second chunk. The
    // first three reopens fail, as while a headset reconnects.
    let device = device(|d| d.wedge_at = Some(30_000));
    // Opened before the refusals are set, so they fall on the reopens.
    let player = Player::with_output(Box::new(Fake(device.clone())), RATE, FAST).expect("opens");
    device.lock().unwrap().refuse = 3;
    let player = read_into(player).expect("the read survives");
    let recoveries = player.recoveries;
    player.finish().expect("finishes");
    assert!(recoveries >= 1, "recoveries {recoveries}");

    let heard = device.lock().unwrap().heard.clone();
    let all: Vec<f32> = chunks().concat();
    let rewind = first_rewind(&heard).expect("a replay");
    // Up to the wedge, in order from the start; then the second chunk again
    // from its first sample, and everything after it, once.
    assert_eq!(heard[..rewind], all[..rewind]);
    assert_eq!(heard[rewind..], all[CHUNK..]);
}

#[test]
fn a_device_reported_gone_is_reopened_without_waiting_out_the_stall() {
    let device = device(|d| {
        d.wedge_at = Some(30_000);
        d.wedge_reports_gone = true;
    });
    let slow_stall = Timing {
        stall_ms: 60_000,
        ..FAST
    };
    let started = Instant::now();
    let player = read(&device, slow_stall).expect("survives");
    assert!(player.recoveries >= 1);
    player.finish().expect("finishes");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_device_that_never_comes_back_ends_the_read_after_the_recovery_window() {
    let device = device(|d| {
        d.wedge_at = Some(30_000);
        d.wedge_all = true;
    });
    let timing = Timing {
        recover_ms: 300,
        ..FAST
    };
    let started = Instant::now();
    let error = read(&device, timing)
        .and_then(Player::finish)
        .expect_err("the read fails");
    assert!(matches!(error, PlayError::Lost(_)), "{error:?}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[test]
fn a_reopen_at_another_rate_resamples_the_replay() {
    let device = device(|d| {
        d.wedge_at = Some(30_000);
        d.rates = vec![RATE, 2 * RATE];
    });
    let player = read(&device, FAST).expect("survives");
    player.finish().expect("finishes");
    let heard = device.lock().unwrap().heard.clone();
    let rewind = first_rewind(&heard).expect("a replay");
    // Chunks two and three, at twice the rate.
    let replayed = heard.len() - rewind;
    assert!(
        (replayed as i64 - 4 * CHUNK as i64).abs() <= 2,
        "{replayed}"
    );
    // Linear interpolation ends half a source sample short of the last one.
    let last = heard.last().copied().unwrap();
    assert!((last - (3 * CHUNK) as f32).abs() <= 0.5, "{last}");
}

#[test]
fn cancel_ends_a_blocked_push_at_once() {
    // A device that never takes audio: push blocks on the full queue.
    let device = device(|d| d.wedge_at = Some(0));
    let timing = Timing {
        stall_ms: 60_000,
        ..FAST
    };
    let mut player =
        Player::with_output(Box::new(Fake(device.clone())), RATE, timing).expect("opens");
    let cancel = Cancel::new();
    player.set_cancel(cancel.clone());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        cancel.cancel();
    });
    let started = Instant::now();
    let result = (0..100).try_for_each(|_| player.push(&[0.5; 24_000]));
    assert_eq!(result, Err(PlayError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(2));
}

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
    assert!(!stalled_at(0, 2_000, 2_000));
    assert!(stalled_at(0, 2_001, 2_000));
    assert!(!stalled_at(5_000, 7_000, 2_000));
    // A data callback racing ahead of the reader's clock is not a stall.
    assert!(!stalled_at(10, 5, 2_000));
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

#[test]
fn the_first_open_retries_briefly_then_fails() {
    let device = device(|d| d.refuse = 3);
    let player = Player::with_output(Box::new(Fake(device.clone())), RATE, FAST);
    assert!(player.is_ok());
    let device = device_refusing_for_good();
    let started = Instant::now();
    assert!(Player::with_output(Box::new(Fake(device)), RATE, FAST).is_err());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(FAST.first_open_ms),
        "{elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

fn device_refusing_for_good() -> Arc<Mutex<Device>> {
    device(|d| d.refuse = u32::MAX)
}

#[test]
fn a_device_that_takes_a_little_after_each_reopen_still_ends_the_read() {
    // Each reopen plays 2,400 samples, never enough to get back past the
    // 30,000 where the first stream was lost (the replay starts at 24,000).
    let device = device(|d| {
        d.wedge_at = Some(30_000);
        d.reopen_takes = Some(2_400);
    });
    let timing = Timing {
        recover_ms: 500,
        ..FAST
    };
    let started = Instant::now();
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(read(&device, timing).and_then(Player::finish));
    });
    let result = result
        .recv_timeout(Duration::from_secs(10))
        .expect("the read ends instead of replaying one sentence forever");
    assert!(matches!(result, Err(PlayError::Lost(_))), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_device_lost_in_the_pause_before_a_chunk_replays_that_chunk() {
    // The order read_chunks uses: mark, the pause (0.45 s, as between
    // paragraphs), then the chunk. Lost 0.3 s into the pause, past the 0.2 s
    // allowed for device latency, the replay starts at the pause, not at the
    // chunk before.
    let device = device(|d| d.wedge_at = Some(CHUNK + 7_200));
    let mut player =
        Player::with_output(Box::new(Fake(device.clone())), RATE, FAST).expect("opens");
    let [first, second, _] = <[Vec<f32>; 3]>::try_from(chunks()).unwrap();
    player.mark();
    player.push(&first).unwrap();
    player.mark();
    player.push(&[0.0; 10_800]).unwrap();
    player.push(&second).unwrap();
    player.finish().expect("finishes");
    let heard = device.lock().unwrap().heard.clone();
    // Everything after the first chunk is the pause and the second chunk,
    // played once from the start of the pause after the reopen: no sample
    // of the first chunk is heard twice.
    let ones = heard.iter().filter(|&&x| x == 1.0).count();
    assert_eq!(ones, 1, "the first chunk was replayed");
    assert_eq!(heard.last().copied(), Some((2 * CHUNK) as f32));
}

#[test]
fn the_null_output_takes_a_read_at_real_time_and_plays_nothing() {
    let mut player = Player::with_output(Box::new(super::NullOutput), RATE, FAST).expect("opens");
    let started = Instant::now();
    // 0.3 s of audio at 24 kHz.
    player.push(&vec![0.25; 7_200]).unwrap();
    player.finish().unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
}
