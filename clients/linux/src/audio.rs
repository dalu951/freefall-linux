//! Push-to-talk audio, OS-neutral: the format the brain takes, level and
//! resampling helpers, the chunker that enforces the talk cap, and the
//! capture/playback traits the Linux backends ([`crate::pw_audio`],
//! [`crate::audio_cmd`]) implement.
//!
//! The brain takes `AudioIn` media as PCM16LE, 24 kHz, mono and sends
//! `VoiceOut` in the same format (core `media.rs`, brain `server/session.py`).
//! It drops a whole recording that passes 120 s, so the client stops sending at
//! exactly the cap instead of losing everything.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Samples per second of `AudioIn` and `VoiceOut`.
pub const SAMPLE_RATE: u32 = 24_000;
/// Mono.
pub const CHANNELS: u16 = 1;
/// Longest push-to-talk recording the brain keeps (its `MAX_TALK_S`).
pub const MAX_TALK_S: u32 = 120;
/// One `AudioIn` chunk: 40 ms of PCM16 mono at 24 kHz (as the macOS client).
pub const CHUNK_BYTES: usize = 1920;
/// Bytes of one full-length recording: 3000 chunks, never more.
pub const MAX_TALK_BYTES: usize = SAMPLE_RATE as usize * 2 * CHANNELS as usize * MAX_TALK_S as usize;

/// RMS of PCM16LE samples over full scale, 0.0..=1.0 (0 for no samples).
pub fn rms_level(pcm: &[u8]) -> f32 {
    let n = pcm.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = samples(pcm)
        .map(|s| {
            let f = f64::from(s) / 32768.0;
            f * f
        })
        .sum();
    (sum / n as f64).sqrt().min(1.0) as f32
}

/// Level for a meter, 0.0..=1.0: -50..0 dBFS mapped linearly (as the macOS
/// client's listening rings).
pub fn meter_level(pcm: &[u8]) -> f32 {
    let r = rms_level(pcm);
    if r <= 0.0 {
        return 0.0;
    }
    ((20.0 * r.log10() + 50.0) / 50.0).clamp(0.0, 1.0)
}

fn samples(pcm: &[u8]) -> impl Iterator<Item = i16> + '_ {
    pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]))
}

/// Linear resampling of mono PCM16LE, the same rule as the brain's
/// `resample_pcm16` (good enough for speech). A trailing odd byte is dropped.
pub fn resample_pcm16_mono(pcm: &[u8], from_rate: u32, to_rate: u32) -> Vec<u8> {
    let input: Vec<i16> = samples(pcm).collect();
    if from_rate == to_rate || from_rate == 0 || to_rate == 0 || input.is_empty() {
        return pcm[..input.len() * 2].to_vec();
    }
    let n = input.len();
    let m = ((n as u64 * u64::from(to_rate)) / u64::from(from_rate)).max(1) as usize;
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let mut out = Vec::with_capacity(m * 2);
    for i in 0..m {
        let x = i as f64 * ratio;
        let j = x as usize;
        let f = x - j as f64;
        let s0 = f64::from(*input.get(j).unwrap_or(&input[n - 1]));
        let s1 = input.get(j + 1).map_or(s0, |&s| f64::from(s));
        out.extend_from_slice(&((s0 + (s1 - s0) * f) as i16).to_le_bytes());
    }
    out
}

/// Turns buffers of any size into `CHUNK_BYTES` chunks and stops at
/// `MAX_TALK_BYTES`: nothing past the cap is ever returned.
#[derive(Debug, Default)]
pub struct Chunker {
    pending: Vec<u8>,
    emitted: usize,
    capped: bool,
}

impl Chunker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The complete chunks `pcm` finishes, in order.
    pub fn push(&mut self, pcm: &[u8]) -> Vec<Vec<u8>> {
        if self.capped {
            return Vec::new();
        }
        self.pending.extend_from_slice(pcm);
        let mut out = Vec::new();
        while self.pending.len() >= CHUNK_BYTES {
            if self.emitted + CHUNK_BYTES > MAX_TALK_BYTES {
                self.cap();
                break;
            }
            out.push(self.pending.drain(..CHUNK_BYTES).collect());
            self.emitted += CHUNK_BYTES;
        }
        if self.emitted >= MAX_TALK_BYTES {
            self.cap();
        }
        out
    }

    /// The short last chunk (whole samples only) when talking ends; None when
    /// nothing is left or the cap was reached.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        let mut tail = std::mem::take(&mut self.pending);
        tail.truncate(tail.len() / 2 * 2);
        let room = MAX_TALK_BYTES.saturating_sub(self.emitted);
        tail.truncate(room);
        if self.capped || tail.is_empty() {
            return None;
        }
        self.emitted += tail.len();
        Some(tail)
    }

    /// True once the cap was reached: the recording is complete.
    pub fn capped(&self) -> bool {
        self.capped
    }

    /// Bytes handed out so far.
    pub fn emitted(&self) -> usize {
        self.emitted
    }

    fn cap(&mut self) {
        self.capped = true;
        self.pending.clear();
    }
}

/// The microphone for one push-to-talk: open only between `start` and `stop`.
pub trait AudioCapture {
    /// Open the microphone and start a new recording (a new cap).
    fn start(&mut self) -> Result<(), String>;
    /// The next `CHUNK_BYTES` chunk, waiting up to `timeout`. `Ok(None)` on
    /// timeout, when not started, or once the cap is reached (see `capped`).
    fn read_chunk(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String>;
    /// Close the microphone now and return what was recorded but not read
    /// yet (full chunks, then a shorter tail), still within the cap.
    fn stop(&mut self) -> Vec<Vec<u8>>;
    /// True while the microphone is open.
    fn is_open(&self) -> bool;
    /// True once this recording reached `MAX_TALK_S`.
    fn capped(&self) -> bool;
    /// Hands-free talk: start a new cap while the microphone stays open, so
    /// a latched mic never runs into the cap of one recording. What was
    /// recorded but not read yet is kept. Closed: opens it.
    fn rearm(&mut self) -> Result<(), String> {
        if !self.is_open() {
            return self.start();
        }
        drop(self.stop());
        self.start()
    }
}

/// Agent voice out (`VoiceOut`, PCM16 24 kHz mono), opt-in.
pub trait AudioPlayback {
    /// Queue audio to play after what is already queued.
    fn play(&mut self, pcm: &[u8]) -> Result<(), String>;
    /// Silence now: drop everything queued (Esc, push-to-talk, stop).
    fn mute_and_drain(&mut self);
}

struct QueueState {
    chunker: Chunker,
    ready: VecDeque<Vec<u8>>,
    error: Option<String>,
}

/// Recorded audio between a capture thread (`push`) and the reader
/// (`pop`/`finish`), chunked and capped on the way in.
#[derive(Clone)]
pub struct CaptureQueue(Arc<(Mutex<QueueState>, Condvar)>);

impl Default for CaptureQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureQueue {
    pub fn new() -> Self {
        CaptureQueue(Arc::new((
            Mutex::new(QueueState {
                chunker: Chunker::new(),
                ready: VecDeque::new(),
                error: None,
            }),
            Condvar::new(),
        )))
    }

    /// Producer side: raw PCM16LE mono 24 kHz of any length.
    pub fn push(&self, pcm: &[u8]) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut st) = lock.lock() {
            let chunks = st.chunker.push(pcm);
            if !chunks.is_empty() || st.chunker.capped() {
                st.ready.extend(chunks);
                cvar.notify_all();
            }
        }
    }

    /// Producer side: the source failed; the reader gets the error.
    pub fn fail(&self, error: String) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut st) = lock.lock() {
            st.error.get_or_insert(error);
            cvar.notify_all();
        }
    }

    /// Next chunk, waiting up to `timeout`; `Ok(None)` on timeout or once
    /// capped and drained.
    pub fn pop(&self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let (lock, cvar) = &*self.0;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().map_err(|_| "audio queue poisoned".to_string())?;
        loop {
            if let Some(chunk) = st.ready.pop_front() {
                return Ok(Some(chunk));
            }
            if let Some(err) = &st.error {
                return Err(err.clone());
            }
            if st.chunker.capped() {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            st = cvar
                .wait_timeout(st, remaining)
                .map_err(|_| "audio queue poisoned".to_string())?
                .0;
        }
    }

    /// Everything not read yet, plus the short tail. Call after the producer stopped.
    pub fn finish(&self) -> Vec<Vec<u8>> {
        let Ok(mut st) = self.0.0.lock() else {
            return Vec::new();
        };
        let mut out: Vec<Vec<u8>> = st.ready.drain(..).collect();
        out.extend(st.chunker.flush());
        out
    }

    pub fn capped(&self) -> bool {
        self.0.0.lock().map(|st| st.chunker.capped()).unwrap_or(true)
    }

    /// A new cap for what comes next (hands-free talk); chunks not read yet stay.
    pub fn rearm(&self) {
        if let Ok(mut st) = self.0.0.lock() {
            st.chunker = Chunker::new();
        }
    }
}

/// Voice out waiting for the speaker. Muting clears it in one step; the
/// output side pulls with `fill` and plays silence for what is missing.
#[derive(Clone, Default)]
pub struct PlaybackQueue(Arc<Mutex<VecDeque<u8>>>);

impl PlaybackQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, pcm: &[u8]) {
        if let Ok(mut q) = self.0.lock() {
            q.extend(&pcm[..pcm.len() / 2 * 2]);
        }
    }

    /// Fill `out` from the queue, zeros after it runs out. Returns the bytes of real audio.
    pub fn fill(&self, out: &mut [u8]) -> usize {
        let Ok(mut q) = self.0.lock() else {
            out.fill(0);
            return 0;
        };
        let n = q.len().min(out.len());
        for (dst, src) in out.iter_mut().zip(q.drain(..n)) {
            *dst = src;
        }
        out[n..].fill(0);
        n
    }

    /// Take up to `max` queued bytes (whole samples).
    pub fn take(&self, max: usize) -> Vec<u8> {
        let Ok(mut q) = self.0.lock() else {
            return Vec::new();
        };
        let n = q.len().min(max / 2 * 2);
        q.drain(..n).collect()
    }

    pub fn clear(&self) {
        if let Ok(mut q) = self.0.lock() {
            q.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.0.lock().map(|q| q.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Scripted microphone and recording speaker for tests: `input` is what the
/// "microphone" hears, delivered in `buffer` sized pieces while open; `stop`
/// returns whatever of it was not read yet (capped).
#[derive(Debug, Default)]
pub struct FakeAudio {
    pub input: Vec<u8>,
    pub buffer: usize,
    pub open: bool,
    pub starts: usize,
    pub stops: usize,
    pub played: Vec<u8>,
    pub drains: usize,
    pub fail_start: Option<String>,
    pos: usize,
    chunker: Chunker,
    ready: VecDeque<Vec<u8>>,
}

impl FakeAudio {
    /// A microphone that hears `input` (once, from the start of each recording).
    pub fn new(input: Vec<u8>) -> Self {
        FakeAudio {
            input,
            buffer: 1000,
            ..Default::default()
        }
    }
}

impl AudioCapture for FakeAudio {
    fn start(&mut self) -> Result<(), String> {
        if let Some(err) = &self.fail_start {
            return Err(err.clone());
        }
        self.open = true;
        self.starts += 1;
        self.pos = 0;
        self.chunker = Chunker::new();
        self.ready.clear();
        Ok(())
    }

    fn read_chunk(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        if !self.open {
            return Ok(None);
        }
        while self.ready.is_empty() && self.pos < self.input.len() && !self.chunker.capped() {
            let end = (self.pos + self.buffer.max(1)).min(self.input.len());
            let chunks = self.chunker.push(&self.input[self.pos..end]);
            self.ready.extend(chunks);
            self.pos = end;
        }
        Ok(self.ready.pop_front())
    }

    fn stop(&mut self) -> Vec<Vec<u8>> {
        if !self.open {
            return Vec::new();
        }
        self.open = false;
        self.stops += 1;
        // The whole input was heard before the key went up.
        let rest = self.chunker.push(&self.input[self.pos..]);
        self.pos = self.input.len();
        let mut out: Vec<Vec<u8>> = self.ready.drain(..).chain(rest).collect();
        out.extend(self.chunker.flush());
        out
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn capped(&self) -> bool {
        self.chunker.capped()
    }

    fn rearm(&mut self) -> Result<(), String> {
        if !self.open {
            return self.start();
        }
        self.chunker = Chunker::new();
        Ok(())
    }
}

impl AudioPlayback for FakeAudio {
    fn play(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.played.extend_from_slice(pcm);
        Ok(())
    }

    fn mute_and_drain(&mut self) {
        self.played.clear();
        self.drains += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn the_format_matches_the_brain() {
        assert_eq!(CHUNK_BYTES, SAMPLE_RATE as usize * 2 * CHANNELS as usize * 40 / 1000);
        assert_eq!(MAX_TALK_BYTES, 24_000 * 2 * 120);
        assert_eq!(MAX_TALK_BYTES % CHUNK_BYTES, 0, "the cap is a whole number of chunks");
    }

    #[test]
    fn rms_and_meter_levels() {
        assert_eq!(rms_level(&[]), 0.0);
        assert_eq!(rms_level(&[7]), 0.0, "a lone byte is no sample");
        assert_eq!(rms_level(&pcm(&[0; 100])), 0.0);
        assert!((rms_level(&pcm(&[i16::MIN; 10])) - 1.0).abs() < 1e-6);
        let half = rms_level(&pcm(&[16384, -16384, 16384, -16384]));
        assert!((half - 0.5).abs() < 1e-6);
        assert_eq!(meter_level(&pcm(&[0; 4])), 0.0);
        assert!((meter_level(&pcm(&[i16::MIN; 4])) - 1.0).abs() < 1e-6);
        // -20 dBFS: 0.6 on the -50..0 scale.
        assert!((meter_level(&pcm(&[3277, -3277])) - 0.6).abs() < 0.01);
        assert_eq!(meter_level(&pcm(&[1, -1])), 0.0, "below -50 dBFS clamps");
    }

    #[test]
    fn resampling_keeps_length_ratio_and_shape() {
        let src = pcm(&[0, 100, 200, 300]);
        assert_eq!(resample_pcm16_mono(&src, 24_000, 24_000), src);
        let mut odd = src.clone();
        odd.push(9);
        assert_eq!(resample_pcm16_mono(&odd, 24_000, 24_000), src, "odd byte dropped");
        assert!(resample_pcm16_mono(&[], 48_000, 24_000).is_empty());
        // Down by two takes every other sample.
        assert_eq!(resample_pcm16_mono(&src, 48_000, 24_000), pcm(&[0, 200]));
        // Up by two interpolates and holds the last sample.
        assert_eq!(
            resample_pcm16_mono(&src, 12_000, 24_000),
            pcm(&[0, 50, 100, 150, 200, 250, 300, 300])
        );
        // 1 s at 44.1 kHz becomes 1 s at 24 kHz.
        let second = pcm(&vec![1000; 44_100]);
        let out = resample_pcm16_mono(&second, 44_100, SAMPLE_RATE);
        assert_eq!(out.len(), 24_000 * 2);
        assert!((rms_level(&out) - rms_level(&second)).abs() < 1e-4);
        // Never empty for a non-empty input.
        assert_eq!(resample_pcm16_mono(&pcm(&[5]), 48_000, 8_000), pcm(&[5]));
    }

    #[test]
    fn chunker_emits_exact_chunks_and_a_tail() {
        let mut c = Chunker::new();
        assert!(c.push(&[1; 1000]).is_empty());
        let out = c.push(&[2; 3000]);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|ch| ch.len() == CHUNK_BYTES));
        assert_eq!(&out[0][..1000], &[1; 1000][..]);
        assert_eq!(out[0][1000], 2);
        // 4000 - 3840 = 160 left, plus an odd byte that is no whole sample.
        assert!(c.push(&[3]).is_empty());
        assert_eq!(c.flush().map(|t| t.len()), Some(160));
        assert_eq!(c.flush(), None);
        assert_eq!(c.emitted(), 3840 + 160);
        assert!(!c.capped());
    }

    #[test]
    fn chunker_stops_exactly_at_the_cap() {
        let mut c = Chunker::new();
        let second = vec![0u8; SAMPLE_RATE as usize * 2];
        let mut chunks = 0;
        for _ in 0..MAX_TALK_S + 5 {
            chunks += c.push(&second).len();
        }
        assert_eq!(chunks, MAX_TALK_BYTES / CHUNK_BYTES);
        assert_eq!(c.emitted(), MAX_TALK_BYTES);
        assert!(c.capped());
        assert!(c.push(&second).is_empty());
        assert_eq!(c.flush(), None, "nothing past the cap");

        // A tail never pushes the total past the cap either.
        let mut c = Chunker::new();
        assert_eq!(c.push(&vec![0; MAX_TALK_BYTES - CHUNK_BYTES]).len(), 2999);
        assert!(c.push(&[0; 100]).is_empty());
        assert_eq!(c.flush().unwrap().len(), 100);
        assert!(c.emitted() <= MAX_TALK_BYTES);
    }

    #[test]
    fn capture_queue_hands_chunks_across_threads() {
        let q = CaptureQueue::new();
        assert_eq!(q.pop(Duration::from_millis(5)).unwrap(), None, "timeout");
        let producer = q.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(2));
                producer.push(&[1; 1000]);
            }
        });
        let mut got = Vec::new();
        while got.len() < 2 {
            if let Some(chunk) = q.pop(Duration::from_secs(2)).unwrap() {
                got.push(chunk);
            }
        }
        t.join().unwrap();
        assert!(got.iter().all(|c| c.len() == CHUNK_BYTES));
        let rest = q.finish();
        assert_eq!(rest.iter().map(Vec::len).sum::<usize>(), 5000 - 2 * CHUNK_BYTES);

        let failed = CaptureQueue::new();
        failed.push(&[0; CHUNK_BYTES]);
        failed.fail("device gone".into());
        assert!(
            failed.pop(Duration::ZERO).unwrap().is_some(),
            "audio before the error is kept"
        );
        assert_eq!(failed.pop(Duration::from_secs(5)).unwrap_err(), "device gone");

        let full = CaptureQueue::new();
        full.push(&vec![0; MAX_TALK_BYTES + 10]);
        assert!(full.capped());
        let mut n = 0;
        while full.pop(Duration::from_secs(5)).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(
            n,
            MAX_TALK_BYTES / CHUNK_BYTES,
            "capped returns at once, not after the timeout"
        );
        assert!(full.finish().is_empty());
    }

    #[test]
    fn playback_queue_fills_with_silence_and_clears() {
        let q = PlaybackQueue::new();
        q.push(&[1, 2, 3, 4, 5]);
        assert_eq!(q.len(), 4, "whole samples only");
        let mut out = [9u8; 6];
        assert_eq!(q.fill(&mut out), 4);
        assert_eq!(out, [1, 2, 3, 4, 0, 0]);
        q.push(&[7; 10]);
        assert_eq!(q.take(5), vec![7; 4]);
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.fill(&mut out), 0);
        assert_eq!(out, [0; 6]);
    }

    #[test]
    fn fake_audio_records_only_while_open() {
        let mut a = FakeAudio::new(vec![5; CHUNK_BYTES * 2 + 100]);
        assert_eq!(a.read_chunk(Duration::ZERO).unwrap(), None, "closed: nothing");
        assert!(a.stop().is_empty());
        a.start().unwrap();
        assert!(a.is_open());
        assert_eq!(a.read_chunk(Duration::ZERO).unwrap().unwrap().len(), CHUNK_BYTES);
        let rest = a.stop();
        assert!(!a.is_open());
        assert_eq!(rest.iter().map(Vec::len).collect::<Vec<_>>(), vec![CHUNK_BYTES, 100]);
        assert_eq!((a.starts, a.stops), (1, 1));

        a.play(&[1, 2]).unwrap();
        assert_eq!(a.played, vec![1, 2]);
        a.mute_and_drain();
        assert!(a.played.is_empty());
        assert_eq!(a.drains, 1);

        a.fail_start = Some("no mic".into());
        assert_eq!(a.start().unwrap_err(), "no mic");
        assert!(!a.is_open());

        let mut long = FakeAudio::new(vec![0; MAX_TALK_BYTES + 5000]);
        long.buffer = 48_000;
        long.start().unwrap();
        let mut n = 0;
        while long.read_chunk(Duration::ZERO).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, MAX_TALK_BYTES / CHUNK_BYTES);
        assert!(long.capped());
        assert!(long.stop().is_empty());
    }
}
