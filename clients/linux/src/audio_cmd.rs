//! Push-to-talk audio without the `pipewire` feature: `parec`/`pacat`
//! (PulseAudio or pipewire-pulse) or `arecord`/`aplay` (ALSA) as child
//! processes, started with explicit arguments, never through a shell.
//!
//! The same no-hot-mic rule as [`crate::pw_audio`]: the recorder process
//! exists only between `start` and `stop`, and is killed on `stop` and `Drop`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::{AudioCapture, AudioPlayback, CaptureQueue, PlaybackQueue};

/// A program and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub bin: PathBuf,
    pub args: Vec<String>,
}

impl Program {
    fn new(bin: &str, args: &[&str]) -> Self {
        Program {
            bin: bin.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.bin);
        c.args(&self.args);
        c
    }
}

/// Which command-line tools record and play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// `parec` / `pacat` (PulseAudio protocol, also served by pipewire-pulse).
    Pulse,
    /// `arecord` / `aplay` (ALSA).
    Alsa,
}

impl Tool {
    /// Raw PCM16LE 24 kHz mono to stdout.
    pub fn recorder(self) -> Program {
        match self {
            Tool::Pulse => Program::new(
                "parec",
                &[
                    "--raw",
                    "--format=s16le",
                    "--rate=24000",
                    "--channels=1",
                    "--latency-msec=40",
                    "--client-name=Freefall",
                    "--stream-name=push-to-talk",
                ],
            ),
            Tool::Alsa => Program::new(
                "arecord",
                &["-q", "-t", "raw", "-f", "S16_LE", "-r", "24000", "-c", "1"],
            ),
        }
    }

    /// Raw PCM16LE 24 kHz mono from stdin.
    pub fn player(self) -> Program {
        match self {
            Tool::Pulse => Program::new(
                "pacat",
                &[
                    "--playback",
                    "--raw",
                    "--format=s16le",
                    "--rate=24000",
                    "--channels=1",
                    "--latency-msec=40",
                    "--client-name=Freefall",
                    "--stream-name=voice",
                ],
            ),
            Tool::Alsa => Program::new("aplay", &["-q", "-t", "raw", "-f", "S16_LE", "-r", "24000", "-c", "1"]),
        }
    }

    /// The first tool whose recorder is on `path` (a `PATH`-style list):
    /// Pulse first, it follows the desktop's default device.
    pub fn detect(path: &str) -> Option<Tool> {
        [Tool::Pulse, Tool::Alsa]
            .into_iter()
            .find(|t| find_in_path(path, &t.recorder().bin).is_some())
    }

    /// `detect` on this process's `PATH`.
    pub fn detect_env() -> Option<Tool> {
        Tool::detect(&std::env::var("PATH").unwrap_or_default())
    }
}

fn find_in_path(path: &str, bin: &Path) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

/// Kill and reap a child; it is gone when this returns.
fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

struct Recording {
    child: Child,
    reader: JoinHandle<()>,
}

/// Push-to-talk microphone through a recorder process.
pub struct CmdMic {
    program: Program,
    recording: Option<Recording>,
    queue: CaptureQueue,
}

impl CmdMic {
    pub fn new(tool: Tool) -> Self {
        Self::with_program(tool.recorder())
    }

    /// Any program that writes PCM16LE 24 kHz mono to stdout.
    pub fn with_program(program: Program) -> Self {
        CmdMic {
            program,
            recording: None,
            queue: CaptureQueue::new(),
        }
    }

    /// The recorder's process id while open.
    pub fn pid(&self) -> Option<u32> {
        self.recording.as_ref().map(|r| r.child.id())
    }
}

impl AudioCapture for CmdMic {
    fn start(&mut self) -> Result<(), String> {
        if self.recording.is_some() {
            return Ok(());
        }
        let mut child = self
            .program
            .command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.bin.display()))?;
        let Some(mut out) = child.stdout.take() else {
            kill(&mut child);
            return Err("recorder has no stdout".into());
        };
        let queue = CaptureQueue::new();
        let q = queue.clone();
        let name = self.program.bin.display().to_string();
        let reader = std::thread::Builder::new()
            .name("freefall-audio-cmd".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match out.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => q.push(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            q.fail(format!("{name}: {e}"));
                            return;
                        }
                    }
                }
                // Ended on its own (device gone, tool failed): say so unless capped.
                if !q.capped() {
                    q.fail(format!("{name} stopped recording"));
                }
            })
            .map_err(|e| {
                kill(&mut child);
                format!("audio reader thread: {e}")
            })?;
        self.queue = queue;
        self.recording = Some(Recording { child, reader });
        Ok(())
    }

    fn read_chunk(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        if self.recording.is_none() {
            return Ok(None);
        }
        self.queue.pop(timeout)
    }

    fn stop(&mut self) -> Vec<Vec<u8>> {
        let Some(mut rec) = self.recording.take() else {
            return Vec::new();
        };
        kill(&mut rec.child);
        let _ = rec.reader.join();
        self.queue.finish()
    }

    fn is_open(&self) -> bool {
        self.recording.is_some()
    }

    fn capped(&self) -> bool {
        self.queue.capped()
    }

    fn rearm(&mut self) -> Result<(), String> {
        if self.recording.is_none() {
            return self.start();
        }
        self.queue.rearm();
        Ok(())
    }
}

impl Drop for CmdMic {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Playing {
    child: Child,
    writer: JoinHandle<()>,
    quit: Arc<AtomicBool>,
}

/// Opt-in voice out through a player process. Muting kills the player (its
/// own buffer goes with it); the next `play` starts a new one.
pub struct CmdSpeaker {
    program: Program,
    playing: Option<Playing>,
    queue: PlaybackQueue,
}

impl CmdSpeaker {
    pub fn new(tool: Tool) -> Self {
        Self::with_program(tool.player())
    }

    /// Any program that plays PCM16LE 24 kHz mono from stdin.
    pub fn with_program(program: Program) -> Self {
        CmdSpeaker {
            program,
            playing: None,
            queue: PlaybackQueue::new(),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.playing.as_ref().map(|p| p.child.id())
    }

    fn spawn(&mut self) -> Result<(), String> {
        let mut child = self
            .program
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.bin.display()))?;
        let Some(stdin) = child.stdin.take() else {
            kill(&mut child);
            return Err("player has no stdin".into());
        };
        let q = self.queue.clone();
        let quit = Arc::new(AtomicBool::new(false));
        let quit_writer = quit.clone();
        let writer = std::thread::Builder::new()
            .name("freefall-audio-play".into())
            .spawn(move || write_loop(stdin, q, &quit_writer))
            .map_err(|e| {
                kill(&mut child);
                format!("audio writer thread: {e}")
            })?;
        self.playing = Some(Playing { child, writer, quit });
        Ok(())
    }
}

/// Feed the player from the queue until it goes away.
fn write_loop(mut stdin: ChildStdin, q: PlaybackQueue, quit: &AtomicBool) {
    while !quit.load(Ordering::Relaxed) {
        let data = q.take(1920);
        if data.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if stdin.write_all(&data).is_err() {
            return;
        }
    }
}

impl AudioPlayback for CmdSpeaker {
    fn play(&mut self, pcm: &[u8]) -> Result<(), String> {
        let alive = match self.playing.as_mut() {
            Some(p) => !p.writer.is_finished() && matches!(p.child.try_wait(), Ok(None)),
            None => false,
        };
        if !alive {
            self.mute_and_drain();
            self.spawn()?;
        }
        self.queue.push(pcm);
        Ok(())
    }

    fn mute_and_drain(&mut self) {
        self.queue.clear();
        if let Some(mut p) = self.playing.take() {
            p.quit.store(true, Ordering::Relaxed);
            kill(&mut p.child);
            // A write to the dead player fails, so this returns promptly.
            let _ = p.writer.join();
        }
    }
}

impl Drop for CmdSpeaker {
    fn drop(&mut self) {
        self.mute_and_drain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{CHUNK_BYTES, rms_level};

    fn alive(pid: u32) -> bool {
        // A zombie still has a /proc entry; kill() reaps, so absent means gone.
        Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn recorder_and_player_args_are_s16le_24k_mono() {
        let p = Tool::Pulse.recorder();
        assert_eq!(p.bin, PathBuf::from("parec"));
        for a in ["--raw", "--format=s16le", "--rate=24000", "--channels=1"] {
            assert!(p.args.contains(&a.to_string()), "{a}");
        }
        assert!(Tool::Pulse.player().args.contains(&"--playback".to_string()));
        let a = Tool::Alsa.recorder();
        assert_eq!(a.bin, PathBuf::from("arecord"));
        assert_eq!(a.args, ["-q", "-t", "raw", "-f", "S16_LE", "-r", "24000", "-c", "1"]);
        assert_eq!(Tool::Alsa.player().bin, PathBuf::from("aplay"));
        assert_eq!(Tool::Alsa.player().args, a.args);
    }

    #[test]
    fn detect_prefers_pulse_and_ignores_relative_dirs() {
        let dir = std::env::temp_dir().join(format!("freefall-audio-cmd-{}", std::process::id()));
        let (pulse, alsa) = (dir.join("pulse"), dir.join("alsa"));
        std::fs::create_dir_all(&pulse).unwrap();
        std::fs::create_dir_all(&alsa).unwrap();
        std::fs::write(alsa.join("arecord"), b"").unwrap();
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap().into_string().unwrap();
        assert_eq!(Tool::detect(&path(&[&pulse])), None);
        assert_eq!(Tool::detect(&path(&[&pulse, &alsa])), Some(Tool::Alsa));
        std::fs::write(pulse.join("parec"), b"").unwrap();
        assert_eq!(Tool::detect(&path(&[&alsa, &pulse])), Some(Tool::Pulse));
        assert_eq!(Tool::detect("relative/dir"), None);
        assert_eq!(Tool::detect(""), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_recorder_runs_only_between_start_and_stop() {
        let mut mic = CmdMic::with_program(Program::new("cat", &["/dev/zero"]));
        assert!(!mic.is_open() && mic.pid().is_none(), "nothing runs before start");
        assert_eq!(mic.read_chunk(Duration::from_millis(1)).unwrap(), None);
        mic.start().unwrap();
        let pid = mic.pid().unwrap();
        assert!(alive(pid));
        let chunk = mic.read_chunk(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(chunk.len(), CHUNK_BYTES);
        assert_eq!(rms_level(&chunk), 0.0);
        mic.stop();
        assert!(!mic.is_open());
        assert!(!alive(pid), "stop kills the recorder");

        mic.start().unwrap();
        let pid = mic.pid().unwrap();
        drop(mic);
        assert!(!alive(pid), "Drop kills the recorder");
    }

    #[test]
    fn a_recorder_that_ends_or_is_missing_is_an_error() {
        let mut short = CmdMic::with_program(Program::new("head", &["-c", "4000", "/dev/zero"]));
        short.start().unwrap();
        let mut got = 0;
        let err = loop {
            match short.read_chunk(Duration::from_secs(2)) {
                Ok(Some(c)) => got += c.len(),
                Ok(None) => panic!("timed out"),
                Err(e) => break e,
            }
        };
        assert_eq!(got, 2 * CHUNK_BYTES);
        assert!(err.contains("stopped recording"), "{err}");
        let rest = short.stop();
        assert_eq!(rest.iter().map(Vec::len).sum::<usize>(), 4000 - 2 * CHUNK_BYTES);

        let mut missing = CmdMic::with_program(Program::new("freefall-no-such-recorder", &[]));
        assert!(missing.start().is_err());
        assert!(!missing.is_open());
    }

    #[test]
    fn mute_kills_the_player_and_play_restarts_it() {
        let mut speaker = CmdSpeaker::with_program(Program::new("cat", &[]));
        assert!(speaker.pid().is_none());
        speaker.play(&[0; 960]).unwrap();
        let pid = speaker.pid().unwrap();
        assert!(alive(pid));
        speaker.mute_and_drain();
        assert!(speaker.pid().is_none());
        assert!(!alive(pid), "mute kills the player at once");
        speaker.play(&[0; 960]).unwrap();
        let pid = speaker.pid().unwrap();
        drop(speaker);
        assert!(!alive(pid), "Drop kills the player");

        let mut missing = CmdSpeaker::with_program(Program::new("freefall-no-such-player", &[]));
        assert!(missing.play(&[0; 2]).is_err());
    }

    /// The real microphone through parec/arecord, once:
    /// `FREEFALL_AUDIO_LIVE=1 cargo test -p freefall-linux audio_cmd -- --ignored --nocapture`.
    /// Prints the RMS of about 1 s only; the audio is never stored.
    #[test]
    #[ignore = "opens the real microphone; set FREEFALL_AUDIO_LIVE=1"]
    fn live_cmd_mic_rms() {
        if std::env::var("FREEFALL_AUDIO_LIVE").as_deref() != Ok("1") {
            eprintln!("skipped: set FREEFALL_AUDIO_LIVE=1");
            return;
        }
        let tool = Tool::detect_env().expect("parec or arecord on PATH");
        let mut mic = CmdMic::new(tool);
        mic.start().unwrap();
        let (mut sum_sq, mut bytes) = (0.0f64, 0usize);
        let deadline = std::time::Instant::now() + Duration::from_millis(1000);
        while std::time::Instant::now() < deadline {
            if let Some(chunk) = mic.read_chunk(Duration::from_millis(200)).unwrap() {
                let r = f64::from(rms_level(&chunk));
                sum_sq += r * r * chunk.len() as f64;
                bytes += chunk.len();
            }
        }
        mic.stop();
        let rms = if bytes > 0 { (sum_sq / bytes as f64).sqrt() } else { 0.0 };
        println!("{tool:?} mic: {:.2} s, rms {rms:.5}", bytes as f64 / 48_000.0);
        assert!(bytes > 0, "no audio from the microphone");
    }
}
