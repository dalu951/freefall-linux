//! The session thread: owns the brain process, the client session and the
//! microphone, so nothing on the GTK main loop ever blocks on the network.
//!
//! The GTK side sends [`ToWorker`] commands (from `UiCommand`s); the worker
//! answers with [`FromWorker`] messages that the main loop polls every
//! ~30 ms and feeds into the reducer as `UiEvent`s. The real backends are
//! built on this thread (some hold `Rc`s) and never leave it.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crate::audio::AudioCapture;
use freefall_client_core::fakes;
use freefall_client_core::privacy::CaptureScope;
use freefall_client_core::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use freefall_client_core::runner::FAKE_TARGET;
use freefall_client_core::safety::ConfirmPolicy;
use freefall_client_core::session::{Client, ClientConfig};
use freefall_client_core::transport::WsTransport;

use crate::brain_proc::BrainProcess;
use crate::ui_state::UiEvent;

/// What a session is started with; a change ends the running session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    pub mode: Mode,
    /// Private mode: the app name to bind; None is full screen.
    pub private: Option<String>,
    pub drive_consent: bool,
    pub brain_url: String,
    pub auto_start_brain: bool,
    /// Keyring entries handed to a brain this app starts.
    pub key_envs: Vec<String>,
    /// Fake backends: nothing on this computer is captured or touched.
    pub demo: bool,
}

#[derive(Debug)]
pub enum ToWorker {
    Configure(SessionConfig),
    Connect,
    SendText(String),
    Confirm { id: String, approved: bool },
    Stop,
    ReleaseInput,
    StartMic,
    StopMic,
    StartLive,
    StopLive,
    RestartBrain,
    Shutdown,
}

#[derive(Debug)]
pub enum FromWorker {
    Ui(UiEvent),
    Activity(String),
    Level(f32),
}

const FRAME_EVERY: Duration = Duration::from_secs(1);
const PUMP: Duration = Duration::from_millis(30);
const IDLE_WAIT: Duration = Duration::from_millis(200);
const BRAIN_READY: Duration = Duration::from_secs(30);
const CONNECT: Duration = Duration::from_secs(5);

/// Start the worker thread.
pub fn spawn(cfg: SessionConfig, rx: Receiver<ToWorker>, tx: Sender<FromWorker>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("freefall-session".into())
        .spawn(move || Worker::new(cfg, tx).run(rx))
        .expect("spawn the session thread")
}

struct Session {
    client: Client<WsTransport>,
    working: bool,
    last_frame: Instant,
    asked: Option<String>,
    seen: [usize; 4],
}

struct Worker {
    cfg: SessionConfig,
    tx: Sender<FromWorker>,
    brain: Option<BrainProcess>,
    session: Option<Session>,
    mic: Option<Box<dyn AudioCapture>>,
    talking: bool,
}

impl Worker {
    fn new(cfg: SessionConfig, tx: Sender<FromWorker>) -> Worker {
        Worker {
            cfg,
            tx,
            brain: None,
            session: None,
            mic: None,
            talking: false,
        }
    }

    fn ui(&self, ev: UiEvent) {
        let _ = self.tx.send(FromWorker::Ui(ev));
    }

    fn note(&self, line: impl Into<String>) {
        let _ = self.tx.send(FromWorker::Activity(line.into()));
    }

    fn run(mut self, rx: Receiver<ToWorker>) {
        loop {
            let wait = if self.session.is_some() {
                Duration::ZERO
            } else {
                IDLE_WAIT
            };
            let cmd = match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if let Some(cmd) = cmd {
                if !self.handle(cmd) {
                    break;
                }
                // Drain the rest before the next brain read.
                loop {
                    match rx.try_recv() {
                        Ok(c) => {
                            if !self.handle(c) {
                                return self.shutdown();
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return self.shutdown(),
                    }
                }
            }
            self.step();
        }
        self.shutdown();
    }

    /// False to end the thread.
    fn handle(&mut self, cmd: ToWorker) -> bool {
        match cmd {
            ToWorker::Configure(cfg) => {
                if cfg != self.cfg {
                    let was = self.session.is_some();
                    self.cfg = cfg;
                    if was {
                        self.end_session();
                        self.note("Settings changed: starting a new session.");
                        self.connect();
                    }
                }
            }
            ToWorker::Connect => {
                if self.session.is_none() {
                    self.connect();
                }
            }
            ToWorker::SendText(text) => {
                if self.session.is_none() && !self.connect() {
                    return true;
                }
                let r = self.with_session(|s| {
                    s.client.capture_once()?;
                    s.last_frame = Instant::now();
                    s.client.send_text(&text)?;
                    s.working = true;
                    Ok(())
                });
                if r.is_ok() {
                    self.note(format!("You: {text}"));
                }
            }
            ToWorker::Confirm { id, approved } => {
                let _ = self.with_session(|s| {
                    if let Err(e) = s.client.reply_confirm(&id, approved) {
                        // Already denied by the session's own timer: not an error.
                        s.client.log.push(format!("confirm: {e}"));
                    }
                    Ok(())
                });
                self.note(if approved { "You approved." } else { "Denied." });
            }
            ToWorker::Stop => {
                self.close_mic(false);
                if let Some(mut s) = self.session.take() {
                    match s.client.stop() {
                        Ok(released) if !released.is_empty() => {
                            self.note(format!("Stopped; released {}", released.join(", ")));
                        }
                        Ok(_) => self.note("Stopped."),
                        Err(e) => self.note(format!("Stopped (the brain did not hear it: {e})")),
                    }
                }
            }
            ToWorker::ReleaseInput => {
                let _ = self.with_session(|s| {
                    let released = s.client.release_input();
                    if !released.is_empty() {
                        s.client.log.push(format!("released {}", released.join(", ")));
                    }
                    Ok(())
                });
            }
            ToWorker::StartMic => self.open_mic(),
            ToWorker::StopMic => self.close_mic(true),
            ToWorker::StartLive => {
                if self.session.is_none() && !self.connect() {
                    return true;
                }
                if self.with_session(|s| s.client.start_live(false)).is_ok() {
                    self.open_mic();
                }
            }
            ToWorker::StopLive => {
                self.close_mic(false);
                let _ = self.with_session(|s| s.client.stop_live());
            }
            ToWorker::RestartBrain => {
                self.end_session();
                let secrets = self.secrets();
                match self.brain.as_mut() {
                    Some(b) => match b.restart(Some(secrets)) {
                        Ok(()) => self.note("Brain restarted with the new settings."),
                        Err(e) => self.ui(UiEvent::BrainLost(e)),
                    },
                    None => self.note("The brain starts with your next task."),
                }
            }
            ToWorker::Shutdown => return false,
        }
        true
    }

    /// Run `f` on the session; an error ends the session as a lost brain.
    fn with_session(&mut self, f: impl FnOnce(&mut Session) -> Result<(), String>) -> Result<(), String> {
        let Some(s) = self.session.as_mut() else {
            return Err("no session".into());
        };
        let r = f(s);
        if let Err(e) = &r {
            self.lost(e.clone());
        }
        r
    }

    fn lost(&mut self, why: String) {
        self.close_mic(false);
        self.end_session();
        self.ui(UiEvent::BrainLost(why));
    }

    fn end_session(&mut self) {
        if let Some(mut s) = self.session.take() {
            // Drop releases too; this reports what was held.
            let released = s.client.release_input();
            if !released.is_empty() {
                self.note(format!("Released {}", released.join(", ")));
            }
        }
    }

    fn secrets(&self) -> Vec<(String, String)> {
        match crate::secrets::brain_env(&self.cfg.key_envs) {
            Ok(v) => v.into_iter().map(|(k, v)| (k, v.as_str().to_string())).collect(),
            Err(e) => {
                self.note(format!(
                    "Keyring not available ({e}); the brain starts without stored keys."
                ));
                Vec::new()
            }
        }
    }

    /// The brain URL, starting the managed brain first when that is ours to do.
    fn brain_url(&mut self) -> Result<String, String> {
        if !self.cfg.auto_start_brain || self.cfg.brain_url != DEFAULT_BRAIN_URL {
            return Ok(self.cfg.brain_url.clone());
        }
        if self.brain.is_none() {
            self.note("Starting the brain…");
            let b = BrainProcess::start(self.secrets())?;
            self.brain = Some(b);
        }
        let b = self.brain.as_mut().ok_or("no brain")?;
        b.wait_ready(BRAIN_READY)?;
        Ok(b.url())
    }

    fn connect(&mut self) -> bool {
        match self.try_connect() {
            Ok(s) => {
                let voice_local = s.client.voice_local;
                self.session = Some(s);
                self.ui(UiEvent::BrainConnected { voice_local });
                true
            }
            Err(e) => {
                self.ui(UiEvent::BrainLost(e));
                false
            }
        }
    }

    fn try_connect(&mut self) -> Result<Session, String> {
        let url = if self.cfg.demo {
            self.cfg.brain_url.clone()
        } else {
            self.brain_url()?
        };
        let mut cc = ClientConfig::new(crate::CLIENT_NAME);
        cc.mode = self.cfg.mode;
        cc.drive_consent = self.cfg.mode == Mode::Drive && self.cfg.drive_consent;
        // The window asks; the session denies on its own timer too.
        cc.confirm = ConfirmPolicy::Ask;
        cc.live = mic().is_some();
        let (backends, target, monitor) = if self.cfg.demo {
            let target = self.cfg.private.as_ref().map(|_| FAKE_TARGET);
            (
                fakes::backends(target).0,
                target,
                crate::monitor::ChannelMonitor::idle(),
            )
        } else {
            let real = crate::real_backends(self.cfg.mode, self.cfg.private.as_deref())?;
            let monitor = crate::require_monitor(self.cfg.mode, real.monitor)?;
            (real.backends, real.target, monitor)
        };
        if let Some(name) = &self.cfg.private {
            cc.scope = CaptureScope::Private {
                display: 1,
                binding: target.ok_or_else(|| format!("{name} is not running"))?,
                name: name.clone(),
            };
        }
        let t = WsTransport::connect(&url, CONNECT)?;
        let mut client = Client::new(cc, t, backends);
        client.set_user_monitor(crate::user_monitor(monitor));
        let created = client.start(CONNECT)?;
        self.note(format!("Connected to {} ({})", created.brain, self.cfg.mode.as_str()));
        Ok(Session {
            client,
            working: false,
            last_frame: Instant::now(),
            asked: None,
            seen: [0; 4],
        })
    }

    fn open_mic(&mut self) {
        if self.session.is_none() && !self.connect() {
            // No session, no stream: let the window drop the held state.
            self.ui(UiEvent::PttUp);
            return;
        }
        let Some(mut m) = mic() else {
            self.note("No microphone recorder found (PipeWire, pw-record, parecord or arecord).");
            self.ui(UiEvent::PttUp);
            return;
        };
        match m.start() {
            Ok(()) => {
                self.mic = Some(m);
                self.talking = true;
            }
            Err(e) => {
                self.note(format!("Microphone: {e}"));
                self.ui(UiEvent::PttUp);
            }
        }
    }

    /// Close the mic; `send_end` sends the tail and `input.audio.end`.
    fn close_mic(&mut self, send_end: bool) {
        let Some(mut m) = self.mic.take() else { return };
        let tail = m.stop();
        self.talking = false;
        let _ = self.tx.send(FromWorker::Level(0.0));
        if send_end {
            let _ = self.with_session(|s| {
                for chunk in &tail {
                    s.client.send_audio_chunk(chunk)?;
                }
                s.client.capture_once()?;
                s.last_frame = Instant::now();
                s.client.send_audio_end()?;
                s.working = true;
                Ok(())
            });
        }
    }

    fn step(&mut self) {
        if self.talking {
            self.pump_mic();
        }
        let Some(s) = self.session.as_mut() else { return };
        let r = (|| -> Result<Option<BrainEvent>, String> {
            s.client.poll_user()?;
            let ev = s.client.pump(PUMP)?;
            if s.working && s.last_frame.elapsed() >= FRAME_EVERY && !s.client.stopped() {
                s.client.capture_once()?;
                s.last_frame = Instant::now();
            }
            Ok(ev)
        })();
        let ev = match r {
            Ok(ev) => ev,
            Err(e) => return self.lost(e),
        };
        let mut out: Vec<FromWorker> = Vec::new();
        if let Some(ev) = ev {
            event_messages(&ev, &mut s.working, &mut out);
        }
        collect_activity(s, &mut out);
        if let Some(req) = s.client.pending_confirm() {
            if s.asked.as_deref() != Some(req.confirm_id.as_str()) {
                s.asked = Some(req.confirm_id.clone());
                out.push(FromWorker::Ui(UiEvent::ConfirmRequested {
                    confirm_id: req.confirm_id.clone(),
                    summary: req.summary.clone(),
                    countdown_s: req.countdown_s,
                }));
            }
        }
        let stopped = s.client.stopped();
        for m in out {
            let _ = self.tx.send(m);
        }
        if stopped {
            // Esc twice or the stop shortcut: this session is over.
            self.close_mic(false);
            self.end_session();
            self.note("Stopped by you (Esc twice or the stop shortcut).");
            self.ui(UiEvent::SessionStopped);
        }
    }

    fn pump_mic(&mut self) {
        let mut chunks = Vec::new();
        let mut capped = false;
        if let Some(m) = self.mic.as_mut() {
            while let Ok(Some(c)) = m.read_chunk(Duration::ZERO) {
                chunks.push(c);
            }
            capped = m.capped();
        }
        if let Some(last) = chunks.last() {
            let _ = self.tx.send(FromWorker::Level(crate::audio::meter_level(last)));
        }
        let _ = self.with_session(|s| {
            for c in &chunks {
                s.client.send_audio_chunk(c)?;
            }
            Ok(())
        });
        if capped {
            self.note("Push-to-talk reached its time limit.");
            self.ui(UiEvent::PttUp);
        }
    }

    fn shutdown(&mut self) {
        self.close_mic(false);
        self.end_session();
        // Dropping the brain process stops a brain this app started.
        self.brain = None;
    }
}

/// The push-to-talk microphone: PipeWire when built in, else a recorder process.
fn mic() -> Option<Box<dyn AudioCapture>> {
    #[cfg(feature = "pipewire")]
    {
        Some(Box::new(crate::pw_audio::PipeWireMic::new()))
    }
    #[cfg(not(feature = "pipewire"))]
    {
        crate::audio_cmd::Tool::detect_env()
            .map(|t| Box::new(crate::audio_cmd::CmdMic::new(t)) as Box<dyn AudioCapture>)
    }
}

/// What one brain event means for the window.
fn event_messages(ev: &BrainEvent, working: &mut bool, out: &mut Vec<FromWorker>) {
    match ev {
        BrainEvent::TaskUpdated(t) => {
            let done = matches!(t.state.as_str(), "done" | "stopped" | "failed" | "error" | "cancelled");
            *working = !done;
            out.push(FromWorker::Ui(if done {
                UiEvent::TaskDone
            } else {
                UiEvent::TaskStarted
            }));
            if !t.title.is_empty() {
                out.push(FromWorker::Activity(format!("Task {}: {}", t.state, t.title)));
            }
        }
        BrainEvent::Error(e) => {
            out.push(FromWorker::Ui(UiEvent::BrainError(format!(
                "{}: {}",
                e.code, e.message
            ))));
        }
        _ => {}
    }
}

/// New replies, labels, command results and log notes since the last step.
fn collect_activity(s: &mut Session, out: &mut Vec<FromWorker>) {
    let c = &s.client;
    for said in &c.said[s.seen[0].min(c.said.len())..] {
        out.push(FromWorker::Activity(format!("Freefall: {said}")));
    }
    for label in &c.labels[s.seen[1].min(c.labels.len())..] {
        out.push(FromWorker::Activity(format!("· {label}")));
    }
    for r in &c.results[s.seen[2].min(c.results.len())..] {
        out.push(FromWorker::Activity(match &r.error {
            None => format!("✓ {}", r.cmd_id),
            Some(e) => format!("✗ {}: {e}", r.cmd_id),
        }));
    }
    for line in &c.log[s.seen[3].min(c.log.len())..] {
        out.push(FromWorker::Activity(line.clone()));
    }
    s.seen = [c.said.len(), c.labels.len(), c.results.len(), c.log.len()];
}
