//! Push-to-talk microphone and opt-in voice out through PipeWire (Linux,
//! `pipewire` feature).
//!
//! No hot mic: [`PipeWireMic`] creates its capture stream only in `start()`
//! and destroys it (thread, loop, stream, connection) in `stop()` and `Drop`,
//! so the microphone indicator is on exactly while push-to-talk is held.
//! Both streams ask PipeWire for PCM16LE 24 kHz mono, so its own converter
//! resamples and downmixes from whatever the device does.
//!
//! The threading follows [`crate::pw`]: one PipeWire loop per stream on its own
//! thread, a `pw::channel` to quit it, and `start` waits until the stream runs.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use pw::spa::pod::Pod;
use pw::stream::{Stream, StreamState};

use crate::audio::{AudioCapture, AudioPlayback, CHANNELS, CaptureQueue, PlaybackQueue, SAMPLE_RATE};

/// How long `start` waits for the stream to run (device linked and streaming).
const START_TIMEOUT: Duration = Duration::from_secs(3);
/// 40 ms quanta, the same size as one `AudioIn` chunk.
const LATENCY: &str = "960/24000";
const QUANTUM_FRAMES: usize = 960;
/// Voice out closes its stream after this long with nothing to play, so an
/// idle client holds no output node open.
const SPEAKER_IDLE: Duration = Duration::from_secs(2);

/// The format both streams ask for: S16LE, 24 kHz, mono.
fn format_pod() -> Option<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(u32::from(CHANNELS));
    let mut position = [0; MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .ok()
        .map(|(v, _)| v.into_inner())
}

/// One running stream: its loop thread and the way to quit it.
struct Running {
    stop: pw::channel::Sender<()>,
    thread: JoinHandle<()>,
}

impl Running {
    /// Quit the loop and wait: the stream and connection are gone on return.
    fn close(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

enum Kind {
    Mic(CaptureQueue),
    Speaker(PlaybackQueue),
}

/// Start a stream on its own PipeWire loop and wait until it streams.
fn spawn(kind: Kind, remote: Option<String>) -> Result<Running, String> {
    let (stop, stop_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let thread = std::thread::Builder::new()
        .name("freefall-pw-audio".into())
        .spawn(move || run(kind, remote, stop_rx, ready_tx))
        .map_err(|e| format!("pipewire audio thread: {e}"))?;
    let running = Running { stop, thread };
    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => Ok(running),
        Ok(Err(e)) => {
            running.close();
            Err(e)
        }
        Err(_) => {
            running.close();
            Err(format!(
                "pipewire audio: the stream did not start within {} s (no device?)",
                START_TIMEOUT.as_secs()
            ))
        }
    }
}

fn run(
    kind: Kind,
    remote: Option<String>,
    stop_rx: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    let fail = |e: String| {
        let _ = ready.send(Err(format!("pipewire audio: {e}")));
    };
    pw::init();
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => return fail(e.to_string()),
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    let core = match context.connect_rc(remote.map(|r| properties! { *pw::keys::REMOTE_NAME => r })) {
        Ok(c) => c,
        Err(e) => return fail(format!("{e} (is PipeWire running?)")),
    };
    let (name, category, role, direction) = match kind {
        Kind::Mic(_) => ("freefall-mic", "Capture", "Communication", spa::utils::Direction::Input),
        Kind::Speaker(_) => (
            "freefall-voice",
            "Playback",
            "Communication",
            spa::utils::Direction::Output,
        ),
    };
    let stream = match pw::stream::StreamBox::new(
        &core,
        name,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => category,
            *pw::keys::MEDIA_ROLE => role,
            *pw::keys::APP_NAME => "Freefall",
            *pw::keys::NODE_LATENCY => LATENCY,
        },
    ) {
        Ok(s) => s,
        Err(e) => return fail(e.to_string()),
    };
    let state_tx = ready.clone();
    let failed = match &kind {
        Kind::Mic(q) => Some(q.clone()),
        Kind::Speaker(_) => None,
    };
    let quit_idle = mainloop.clone();
    let idle_limit = (SPEAKER_IDLE.as_millis() as u64 * u64::from(SAMPLE_RATE) / 1000) as usize;
    let mut idle_frames = 0usize;
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _, new| match new {
            StreamState::Streaming => {
                let _ = state_tx.send(Ok(()));
            }
            StreamState::Error(msg) => {
                let _ = state_tx.send(Err(format!("pipewire audio stream: {msg}")));
                if let Some(q) = &failed {
                    q.fail(format!("microphone stream failed: {msg}"));
                }
            }
            _ => {}
        })
        .process(move |stream, _| match &kind {
            Kind::Mic(q) => capture(stream, q),
            Kind::Speaker(q) => {
                let played = playback(stream, q);
                idle_frames = if played.0 > 0 { 0 } else { idle_frames + played.1 };
                if idle_frames >= idle_limit {
                    quit_idle.quit();
                }
            }
        })
        .register();
    let _listener = match listener {
        Ok(l) => l,
        Err(e) => return fail(e.to_string()),
    };
    let Some(bytes) = format_pod() else {
        return fail("format pod".into());
    };
    let Some(pod) = Pod::from_bytes(&bytes) else {
        return fail("format pod".into());
    };
    if let Err(e) = stream.connect(
        direction,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    ) {
        return fail(e.to_string());
    }
    let quit = mainloop.clone();
    let _stop = stop_rx.attach(mainloop.loop_(), move |_| quit.quit());
    mainloop.run();
    // Leaving drops the stream before the core, context and loop: the device closes here.
}

/// Microphone buffer -> queue (copied out; PipeWire reuses the buffer).
fn capture(stream: &Stream, q: &CaptureQueue) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(d) = buffer.datas_mut().first_mut() else {
        return;
    };
    let (offset, size) = {
        let c = d.chunk();
        (c.offset() as usize, c.size() as usize)
    };
    if let Some(bytes) = d.data() {
        let end = offset.saturating_add(size).min(bytes.len());
        if end > offset {
            q.push(&bytes[offset..end]);
        }
    }
}

/// Queue -> speaker buffer, silence for what is missing. Returns (real audio
/// bytes, frames written).
fn playback(stream: &Stream, q: &PlaybackQueue) -> (usize, usize) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return (0, 0);
    };
    let Some(d) = buffer.datas_mut().first_mut() else {
        return (0, 0);
    };
    let stride = 2 * usize::from(CHANNELS);
    let (played, frames) = match d.data() {
        Some(slice) => {
            // One 40 ms quantum per call (`requested` needs a newer libpipewire binding).
            let frames = (slice.len() / stride).min(QUANTUM_FRAMES);
            (q.fill(&mut slice[..frames * stride]), frames)
        }
        None => (0, 0),
    };
    let chunk = d.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = (frames * stride) as u32;
    (played, frames)
}

/// Push-to-talk microphone. Nothing touches PipeWire until `start`.
pub struct PipeWireMic {
    remote: Option<String>,
    running: Option<Running>,
    queue: CaptureQueue,
}

impl Default for PipeWireMic {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeWireMic {
    /// The default PipeWire daemon.
    pub fn new() -> Self {
        PipeWireMic {
            remote: None,
            running: None,
            queue: CaptureQueue::new(),
        }
    }

    /// A named PipeWire remote (socket) instead of the default.
    pub fn with_remote(remote: &str) -> Self {
        let mut mic = Self::new();
        mic.remote = Some(remote.into());
        mic
    }
}

impl AudioCapture for PipeWireMic {
    fn start(&mut self) -> Result<(), String> {
        if self.running.is_some() {
            return Ok(());
        }
        let queue = CaptureQueue::new();
        self.running = Some(spawn(Kind::Mic(queue.clone()), self.remote.clone())?);
        self.queue = queue;
        Ok(())
    }

    fn read_chunk(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        if self.running.is_none() {
            return Ok(None);
        }
        self.queue.pop(timeout)
    }

    fn stop(&mut self) -> Vec<Vec<u8>> {
        match self.running.take() {
            Some(running) => {
                running.close();
                self.queue.finish()
            }
            None => Vec::new(),
        }
    }

    fn is_open(&self) -> bool {
        self.running.is_some()
    }

    fn capped(&self) -> bool {
        self.queue.capped()
    }

    fn rearm(&mut self) -> Result<(), String> {
        if self.running.is_none() {
            return self.start();
        }
        self.queue.rearm();
        Ok(())
    }
}

impl Drop for PipeWireMic {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.close();
        }
    }
}

/// Opt-in agent voice out. The stream opens on the first `play` and closes
/// on `mute_and_drain`, on `Drop`, or after `SPEAKER_IDLE` of silence.
pub struct PipeWireSpeaker {
    remote: Option<String>,
    running: Option<Running>,
    queue: PlaybackQueue,
}

impl Default for PipeWireSpeaker {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeWireSpeaker {
    pub fn new() -> Self {
        PipeWireSpeaker {
            remote: None,
            running: None,
            queue: PlaybackQueue::new(),
        }
    }

    pub fn with_remote(remote: &str) -> Self {
        let mut speaker = Self::new();
        speaker.remote = Some(remote.into());
        speaker
    }

    /// True while the output stream exists.
    pub fn is_open(&self) -> bool {
        self.running.as_ref().is_some_and(|r| !r.thread.is_finished())
    }

    /// Bytes waiting to play.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

impl AudioPlayback for PipeWireSpeaker {
    fn play(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.queue.push(pcm);
        if !self.is_open() {
            if let Some(old) = self.running.take() {
                old.close();
            }
            match spawn(Kind::Speaker(self.queue.clone()), self.remote.clone()) {
                Ok(r) => self.running = Some(r),
                Err(e) => {
                    self.queue.clear();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn mute_and_drain(&mut self) {
        // Clear first: the loop plays silence from its next quantum even
        // before the stream is gone.
        self.queue.clear();
        if let Some(running) = self.running.take() {
            running.close();
        }
    }
}

impl Drop for PipeWireSpeaker {
    fn drop(&mut self) {
        self.mute_and_drain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{CHUNK_BYTES, rms_level};

    const NO_DAEMON: &str = "freefall-test-no-such-pipewire-socket";

    #[test]
    fn the_stream_format_is_s16le_24k_mono() {
        let bytes = format_pod().expect("format pod serializes");
        let pod = Pod::from_bytes(&bytes).expect("a valid pod");
        let mut info = AudioInfoRaw::new();
        info.parse(pod).expect("parses as raw audio");
        assert_eq!(info.format(), AudioFormat::S16LE);
        assert_eq!(info.rate(), SAMPLE_RATE);
        assert_eq!(info.channels(), u32::from(CHANNELS));
    }

    #[test]
    fn the_mic_is_closed_until_start_and_after_a_failed_start() {
        let mut mic = PipeWireMic::with_remote(NO_DAEMON);
        assert!(!mic.is_open(), "creating it opens nothing");
        assert_eq!(mic.read_chunk(Duration::from_millis(1)).unwrap(), None);
        assert!(mic.stop().is_empty(), "stop before start is a no-op");
        let err = mic.start().unwrap_err();
        assert!(err.contains("pipewire audio"), "{err}");
        assert!(!mic.is_open(), "no stream after a failed start");
        assert_eq!(mic.read_chunk(Duration::from_millis(1)).unwrap(), None);
        assert!(mic.stop().is_empty());
    }

    #[test]
    fn the_speaker_fails_closed_and_mutes() {
        let mut speaker = PipeWireSpeaker::with_remote(NO_DAEMON);
        assert!(!speaker.is_open());
        assert!(speaker.play(&[0; 960]).is_err());
        assert!(!speaker.is_open());
        assert_eq!(speaker.queued(), 0, "a failed open queues nothing");
        speaker.queue.push(&[1; 100]);
        speaker.mute_and_drain();
        assert_eq!(speaker.queued(), 0);
        assert!(!speaker.is_open());
    }

    /// The real microphone, once: `FREEFALL_AUDIO_LIVE=1 cargo test --features
    /// pipewire -p freefall-linux pw_audio -- --ignored --nocapture`. Records
    /// about 1 s and prints the RMS only; the audio is never stored.
    #[test]
    #[ignore = "opens the real microphone; set FREEFALL_AUDIO_LIVE=1"]
    fn live_mic_rms() {
        if std::env::var("FREEFALL_AUDIO_LIVE").as_deref() != Ok("1") {
            eprintln!("skipped: set FREEFALL_AUDIO_LIVE=1");
            return;
        }
        let mut mic = PipeWireMic::new();
        mic.start().expect("microphone opens");
        assert!(mic.is_open());
        let (mut sum_sq, mut bytes) = (0.0f64, 0usize);
        let deadline = std::time::Instant::now() + Duration::from_millis(1000);
        while std::time::Instant::now() < deadline {
            if let Some(chunk) = mic.read_chunk(Duration::from_millis(200)).unwrap() {
                assert_eq!(chunk.len(), CHUNK_BYTES);
                let r = f64::from(rms_level(&chunk));
                sum_sq += r * r * chunk.len() as f64;
                bytes += chunk.len();
            }
        }
        mic.stop();
        assert!(!mic.is_open());
        let rms = if bytes > 0 { (sum_sq / bytes as f64).sqrt() } else { 0.0 };
        println!("pipewire mic: {:.2} s, rms {rms:.5}", bytes as f64 / 48_000.0);
        assert!(bytes > 0, "no audio from the microphone");
    }
}
