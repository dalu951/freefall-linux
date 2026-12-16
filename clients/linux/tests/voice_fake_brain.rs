//! Push-to-talk from the scripted microphone (`FakeAudio`) to the real Python
//! brain with the fake model and fake speech-to-text, over a loopback
//! WebSocket. No microphone, screen or input of this machine is used.
//!
//! Runs when FREEFALL_PYTHON (or the repo's `.venv/bin/python`) has the brain
//! installed; skipped with a message otherwise.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::fakes;
use freefall_client_core::protocol::BrainEvent;
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig};
use freefall_linux::audio::{AudioCapture, FakeAudio, SAMPLE_RATE};
use freefall_linux::voice_session::{VoiceEvent, VoiceSession};

struct FakeBrain {
    child: Child,
    url: String,
}

impl Drop for FakeBrain {
    fn drop(&mut self) {
        drop(self.child.stdin.take()); // the script exits when stdin closes
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn python() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FREEFALL_PYTHON") {
        return Some(p.into());
    }
    let venv = repo().join(".venv/bin/python");
    venv.exists().then_some(venv)
}

fn brain() -> Option<FakeBrain> {
    let Some(python) = python() else {
        eprintln!("skipped: set FREEFALL_PYTHON to a Python with the brain installed");
        return None;
    };
    let root = repo();
    let data = root.join(".scratch/fake-brain-voice");
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(python)
        .arg(root.join("clients/scripts/fake_brain.py"))
        .arg("--data-dir")
        .arg(&data)
        .current_dir(&root)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the fake brain");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("fake brain said {line:?}"));
    Some(FakeBrain {
        child,
        url: format!("ws://127.0.0.1:{port}/v1/session"),
    })
}

/// `ms` of a 440 Hz tone at about -12 dBFS, PCM16LE 24 kHz mono.
fn tone(ms: u32) -> Vec<u8> {
    let n = SAMPLE_RATE * ms / 1000;
    (0..n)
        .flat_map(|i| {
            let t = f64::from(i) / f64::from(SAMPLE_RATE);
            (((t * 440.0 * std::f64::consts::TAU).sin() * 8000.0) as i16).to_le_bytes()
        })
        .collect()
}

fn connect(b: &FakeBrain) -> Client<WsTransport> {
    let t = WsTransport::connect(&b.url, Duration::from_secs(5)).unwrap();
    let mut cfg = ClientConfig::new("freefall-linux/0.1");
    cfg.live = true;
    let mut c = Client::new(cfg, t, fakes::backends(None).0);
    c.start(Duration::from_secs(5)).unwrap();
    c
}

/// One push to talk of `pcm`; returns the bytes sent.
fn talk(c: &mut Client<WsTransport>, pcm: Vec<u8>) -> usize {
    let mut v: VoiceSession<FakeAudio, FakeAudio> = VoiceSession::new(FakeAudio::new(pcm), None);
    assert_eq!(v.ptt_down(c).unwrap(), Some(VoiceEvent::Listening));
    assert!(v.mic().is_open());
    assert_eq!(v.tick(c).unwrap(), None);
    let Some(VoiceEvent::Sent { bytes }) = v.ptt_up(c).unwrap() else {
        panic!("no audio end sent");
    };
    assert!(!v.mic().is_open(), "mic closed after the key");
    bytes
}

/// Pump until `want` matches an event, or panic after 15 s.
fn wait_for(c: &mut Client<WsTransport>, what: &str, want: impl Fn(&BrainEvent) -> bool) -> BrainEvent {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(e) = c.pump(Duration::from_millis(100)).unwrap()
            && want(&e)
        {
            return e;
        }
    }
    panic!("no {what} from the brain: log {:?}", c.log);
}

fn audio_error(e: &BrainEvent) -> Option<&str> {
    match e {
        BrainEvent::Error(err) if err.code.starts_with("audio") => Some(err.code.as_str()),
        _ => None,
    }
}

#[test]
fn voice_ptt_reaches_the_real_brain_and_starts_a_task() {
    let Some(b) = brain() else { return };
    let mut c = connect(&b);
    let pcm = tone(600);
    let len = pcm.len();
    assert_eq!(talk(&mut c, pcm), len);
    // Fake speech-to-text hears the tone as "search" and the brain starts a task.
    let e = wait_for(&mut c, "task or audio error", |e| {
        matches!(e, BrainEvent::TaskUpdated(_)) || audio_error(e).is_some()
    });
    assert!(matches!(e, BrainEvent::TaskUpdated(_)), "{e:?}: log {:?}", c.log);
}

#[test]
fn voice_the_brain_tells_silence_from_no_audio() {
    let Some(b) = brain() else { return };
    let mut c = connect(&b);
    // Silence: the brain got the audio and the end, and heard no speech.
    assert_eq!(talk(&mut c, vec![0; 9600]), 9600);
    let e = wait_for(&mut c, "audio error", |e| audio_error(e).is_some());
    assert_eq!(audio_error(&e), Some("audio"), "{e:?}");
    // A tap without audio: only the end arrives.
    assert_eq!(talk(&mut c, Vec::new()), 0);
    let e = wait_for(&mut c, "audio error", |e| audio_error(e).is_some());
    assert_eq!(audio_error(&e), Some("audio_empty"), "{e:?}");
}
