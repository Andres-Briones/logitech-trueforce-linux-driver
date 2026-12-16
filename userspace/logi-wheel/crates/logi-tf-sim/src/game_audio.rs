// SPDX-License-Identifier: GPL-2.0-only
//! The game's own sound as a haptic input.
//!
//! Telemetry says what the car is doing; the game's audio says what that
//! sounds like, with an engine character no synthesizer here will match.
//! This module records what the default audio output is playing and hands
//! it to [`crate::effects::GameAudio`], which keeps the low band and plays
//! it through the wheel.
//!
//! The recording is done by PipeWire's own `pw-record`, run as a child
//! process and read through a pipe. That costs a process and buys three
//! things: no audio library to link, PipeWire's resampler and anti-alias
//! filter for the step down to the stream's rate, and a daemon that still
//! starts on a machine without PipeWire, where the layer is merely silent.
//!
//! Two details of the command matter:
//!
//! - `stream.capture.sink` asks for the output's monitor. Without it a
//!   recording stream goes to the default *source*, which is the monitor
//!   only on a machine with no microphone.
//! - `stdbuf -o0` turns off `pw-record`'s output buffering. Through a pipe
//!   it otherwise writes 4096 bytes at a time, which at this rate is a
//!   quarter of a second of sound per write (measured on PipeWire 1.4.5:
//!   256 ms between writes without it, under 4 ms with it).

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::synth::SAMPLES_PER_MS;

/// The most the queue holds: half a second. The reader keeps it far
/// shorter than this; the bound is for a reader that has stopped.
const QUEUE_CAPACITY: usize = 500 * SAMPLES_PER_MS;

/// How much sound the reader keeps in hand, so that a block asked for a
/// few milliseconds before the recorder delivers does not come up short.
/// It is also delay between the sound and the rim, so no larger than the
/// jitter it has to cover.
const CUSHION: usize = 20 * SAMPLES_PER_MS;

/// Past this much in hand the reader has fallen behind (a stalled loop, a
/// drifting clock) and skips forward rather than play the past.
const MAX_BACKLOG: usize = 3 * CUSHION;

/// A recorder that exits sooner than this did not really start.
const MIN_HEALTHY_RUN: Duration = Duration::from_secs(5);
/// How many such exits in a row before giving up for this session.
const MAX_QUICK_EXITS: u32 = 3;
const RESTART_DELAY: Duration = Duration::from_secs(1);

/// Recorded samples on their way from the recorder thread to the mixer.
#[derive(Debug, Clone, Default)]
pub struct SampleQueue {
    inner: Arc<Mutex<VecDeque<f32>>>,
}

impl SampleQueue {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<f32>> {
        // Samples are plain data: a thread that panicked while holding the
        // lock cannot have left them in a state worth refusing to read.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Append `samples`, dropping the oldest when full.
    pub fn push(&self, samples: &[f32]) {
        let mut q = self.lock();
        q.extend(samples.iter().copied());
        let excess = q.len().saturating_sub(QUEUE_CAPACITY);
        q.drain(..excess);
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The mixer's end of a [`SampleQueue`].
///
/// The recorder and the mixer run on separate clocks, so the queue between
/// them is a jitter buffer: playback waits until a small cushion has built
/// up, and starts over if the queue ever runs dry.
#[derive(Debug)]
pub struct SampleReader {
    queue: SampleQueue,
    primed: bool,
}

impl SampleReader {
    pub fn new(queue: SampleQueue) -> Self {
        SampleReader { queue, primed: false }
    }

    /// Fill the front of `out` with recorded samples and return how many
    /// were written. The rest of `out` is zeroed: a block that cannot be
    /// filled is short, never padded with sound that was already played.
    pub fn read(&mut self, out: &mut [f32]) -> usize {
        let mut q = self.queue.lock();
        let want = out.len();
        let fresh = !self.primed;
        if fresh {
            if q.len() < want + CUSHION {
                out.fill(0.0);
                return 0;
            }
            self.primed = true;
        }
        // A fresh start plays the newest block that leaves the cushion, not
        // whatever piled up while it was waiting.
        if fresh || q.len() > want + MAX_BACKLOG {
            let excess = q.len().saturating_sub(want + CUSHION);
            q.drain(..excess);
        }
        let got = want.min(q.len());
        for (slot, s) in out.iter_mut().zip(q.drain(..got)) {
            *slot = s;
        }
        out[got..].fill(0.0);
        if got < want {
            self.primed = false;
        }
        got
    }
}

/// Turns the recorder's byte stream into samples.
///
/// A pipe hands over whatever has arrived, which need not end on a sample
/// boundary, so the bytes of a split sample are kept for the next read.
#[derive(Debug, Default)]
pub struct SampleParser {
    partial: [u8; 4],
    have: usize,
}

impl SampleParser {
    /// Append the samples completed by `bytes` to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<f32>) {
        for &b in bytes {
            self.partial[self.have] = b;
            self.have += 1;
            if self.have == 4 {
                self.have = 0;
                // `pw-record --format f32` writes the machine's byte order.
                let s = f32::from_ne_bytes(self.partial);
                // The stream expects -1..1 and a float pipe promises
                // nothing: a NaN here would poison every filter after it.
                out.push(if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
            }
        }
    }
}

/// The command that records the default output at the stream's rate.
fn recorder() -> Command {
    let mut cmd = Command::new("stdbuf");
    cmd.args(["-o0", "pw-record", "-P", "{ stream.capture.sink = true }"])
        .args(["--rate", &(SAMPLES_PER_MS * 1000).to_string()])
        .args(["--channels", "1", "--format", "f32", "--raw", "-"]);
    cmd
}

struct Shared {
    stop: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Shared {
    fn child(&self) -> MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A running recording. Dropping it stops the recorder.
pub struct Capture {
    shared: Arc<Shared>,
    queue: SampleQueue,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Start recording what the default audio output plays.
    ///
    /// Never fails: a machine without the tools gets one line in the log
    /// and a layer that stays silent, which is what it had before.
    pub fn start() -> Self {
        Self::start_with(recorder)
    }

    /// As [`start`](Self::start), with the recorder's command supplied, so
    /// the plumbing can be tested without a sound server.
    pub fn start_with(command: impl Fn() -> Command + Send + 'static) -> Self {
        let shared = Arc::new(Shared { stop: AtomicBool::new(false), child: Mutex::new(None) });
        let queue = SampleQueue::new();
        let thread = {
            let shared = Arc::clone(&shared);
            let queue = queue.clone();
            std::thread::Builder::new()
                .name("game-audio".into())
                .spawn(move || record(&shared, &queue, &command))
                .ok()
        };
        if thread.is_none() {
            eprintln!("logi-tf-sim: game audio: cannot start a thread; the layer stays silent");
        }
        Capture { shared, queue, thread }
    }

    /// The queue the recording is written to.
    pub fn queue(&self) -> SampleQueue {
        self.queue.clone()
    }

    /// Whether the recorder thread has ended, by giving up or otherwise.
    pub fn finished(&self) -> bool {
        match &self.thread {
            Some(thread) => thread.is_finished(),
            None => true,
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(child) = self.shared.child().as_mut() {
            // The thread is blocked reading the child's output; killing
            // the child is what ends that read. It reaps the child itself.
            let _ = child.kill();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The recorder thread: run the command, queue what it writes, and start
/// it again if it stops, until told to stop or it plainly cannot run.
fn record(shared: &Shared, queue: &SampleQueue, command: &dyn Fn() -> Command) {
    let mut quick_exits = 0;
    let mut bytes = [0u8; 4096];
    let mut samples = Vec::new();
    while !shared.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let mut stdout = {
            // Spawned under the lock, with the stop flag checked inside
            // it, so `Drop` either finds the child or prevents it.
            let mut slot = shared.child();
            if shared.stop.load(Ordering::SeqCst) {
                return;
            }
            let spawned = command()
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match spawned {
                Ok(child) => child,
                Err(e) => {
                    eprintln!(
                        "logi-tf-sim: game audio: cannot run the recorder ({e}); \
                         the layer stays silent"
                    );
                    return;
                }
            };
            let stdout = child.stdout.take();
            *slot = Some(child);
            stdout
        };
        let mut parser = SampleParser::default();
        while let Some(Ok(n)) = stdout.as_mut().map(|s| s.read(&mut bytes)) {
            if n == 0 {
                break;
            }
            samples.clear();
            parser.feed(&bytes[..n], &mut samples);
            queue.push(&samples);
        }
        if let Some(mut child) = shared.child().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        quick_exits = if started.elapsed() < MIN_HEALTHY_RUN { quick_exits + 1 } else { 0 };
        if quick_exits >= MAX_QUICK_EXITS {
            eprintln!(
                "logi-tf-sim: game audio: the recorder keeps exiting; \
                 the layer stays silent until the next session"
            );
            return;
        }
        let wake = Instant::now() + RESTART_DELAY;
        while Instant::now() < wake {
            if shared.stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(from: usize, n: usize) -> Vec<f32> {
        (from..from + n).map(|i| i as f32 / 10_000.0).collect()
    }

    #[test]
    fn samples_split_across_reads_are_put_back_together() {
        let want = [0.25f32, -0.5, 0.75];
        let bytes: Vec<u8> = want.iter().flat_map(|s| s.to_ne_bytes()).collect();
        for cut in 0..=bytes.len() {
            let mut parser = SampleParser::default();
            let mut out = Vec::new();
            parser.feed(&bytes[..cut], &mut out);
            parser.feed(&bytes[cut..], &mut out);
            assert_eq!(out, want, "cut at byte {cut}");
        }
    }

    #[test]
    fn samples_no_stream_can_carry_are_made_safe() {
        let raw = [f32::NAN, f32::INFINITY, 3.0, -3.0, 0.5];
        let bytes: Vec<u8> = raw.iter().flat_map(|s| s.to_ne_bytes()).collect();
        let mut out = Vec::new();
        SampleParser::default().feed(&bytes, &mut out);
        assert_eq!(out, [0.0, 0.0, 1.0, -1.0, 0.5]);
    }

    #[test]
    fn playback_waits_for_a_cushion_and_then_runs_in_order() {
        let queue = SampleQueue::new();
        let mut reader = SampleReader::new(queue.clone());
        let mut block = vec![1.0f32; 40];

        queue.push(&ramp(0, 40 + CUSHION - 1));
        assert_eq!(reader.read(&mut block), 0, "one sample short of the cushion");
        assert!(block.iter().all(|s| *s == 0.0));

        queue.push(&ramp(40 + CUSHION - 1, 1));
        assert_eq!(reader.read(&mut block), 40);
        assert_eq!(block, ramp(0, 40));
        assert_eq!(queue.len(), CUSHION);

        queue.push(&ramp(40 + CUSHION, 40));
        assert_eq!(reader.read(&mut block), 40);
        assert_eq!(block, ramp(40, 40), "nothing skipped, nothing repeated");
    }

    #[test]
    fn running_dry_gives_a_short_block_and_never_old_samples() {
        let queue = SampleQueue::new();
        let mut reader = SampleReader::new(queue.clone());
        let mut block = vec![0.0f32; 40];
        queue.push(&ramp(1, 40 + CUSHION));
        assert_eq!(reader.read(&mut block), 40);

        // The recorder stalls: only the cushion is left.
        let mut long = vec![9.0f32; CUSHION + 40];
        assert_eq!(reader.read(&mut long), CUSHION);
        assert!(long[..CUSHION].iter().all(|s| *s != 0.0));
        assert!(long[CUSHION..].iter().all(|s| *s == 0.0), "the gap is silence");

        // And playback does not resume on the first few samples back.
        queue.push(&ramp(1, 40));
        assert_eq!(reader.read(&mut block), 0);
        assert!(block.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_reader_that_fell_behind_skips_to_the_present() {
        let queue = SampleQueue::new();
        let mut reader = SampleReader::new(queue.clone());
        let mut block = vec![0.0f32; 40];
        queue.push(&ramp(0, 40 + CUSHION));
        reader.read(&mut block);

        let late = 40 + MAX_BACKLOG + 100;
        queue.push(&ramp(1000, late - CUSHION));
        assert_eq!(queue.len(), late);
        assert_eq!(reader.read(&mut block), 40);
        assert_eq!(queue.len(), CUSHION, "back to the cushion");
        let newest = 1000 + late - CUSHION - 1;
        assert_eq!(block[39], (newest - CUSHION) as f32 / 10_000.0);
    }

    #[test]
    fn a_stopped_reader_cannot_grow_the_queue_without_bound() {
        let queue = SampleQueue::new();
        queue.push(&vec![0.0; QUEUE_CAPACITY]);
        queue.push(&[0.5; 10]);
        assert_eq!(queue.len(), QUEUE_CAPACITY);
        assert_eq!(queue.lock().back().copied(), Some(0.5), "the newest are the ones kept");
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn what_the_recorder_writes_arrives_in_the_queue() {
        // Four equal bytes are the same sample in either byte order.
        let capture = Capture::start_with(|| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", r"printf '\076\076\076\076\076\076\076\076'; exec sleep 30"]);
            cmd
        });
        let queue = capture.queue();
        wait_for("two samples", || queue.len() == 2);
        let want = f32::from_ne_bytes([0o76; 4]);
        assert_eq!(*queue.lock(), [want, want]);
        // Dropping it must not wait for the `sleep`, which stands in for a
        // recorder that would otherwise run for the whole session.
        let before = Instant::now();
        drop(capture);
        assert!(before.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_missing_recorder_is_given_up_on_quietly() {
        let capture =
            Capture::start_with(|| Command::new("/nonexistent/logi-tf-sim-test-recorder"));
        wait_for("the thread to end", || capture.finished());
        assert!(capture.queue().is_empty());
    }
}
