//! The session thread: owns the brain process, the client session and the
//! microphone, so nothing on the GTK main loop ever blocks on the network.
//!
//! The GTK side sends [`ToWorker`] commands (from `UiCommand`s); the worker
//! answers with [`FromWorker`] messages that the main loop polls every
//! ~30 ms and feeds into the reducer as `UiEvent`s. The real backends are
//! built on this thread (some hold `Rc`s) and never leave it.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use std::cell::Cell;
use std::rc::Rc;

use crate::audio::{AudioCapture, AudioPlayback};
use crate::voice_session::{VoiceEvent, VoiceSession};
use freefall_client_core::fakes;
use freefall_client_core::privacy::CaptureScope;
use freefall_client_core::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use freefall_client_core::runner::FAKE_TARGET;
use freefall_client_core::safety::{ConfirmPolicy, Decision};
use freefall_client_core::session::{Client, ClientConfig};
use freefall_client_core::transport::WsTransport;

use crate::brain_proc::{self, BrainOptions, BrainProcess, SecretEnv};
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
    /// Play the agent's voice (opt-in).
    pub speak: bool,
    /// Model choices for a brain this app starts.
    pub brain: BrainOptions,
    /// The custom endpoint's key variable, handed on as the brain's
    /// `openai-compatible` key.
    pub custom_key_env: Option<String>,
    /// Push-to-talk keys on X11.
    pub ptt_chord: String,
}

#[derive(Debug)]
pub enum ToWorker {
    Configure(Box<SessionConfig>),
    Connect,
    SendText(String),
    /// The user began to type a task (see `Worker::typing`).
    Typing,
    Confirm {
        id: String,
        approved: bool,
    },
    Stop,
    ReleaseInput,
    StartMic,
    /// Hands-free talk: open the mic until StopMic (one click, not held).
    StartHandsFree,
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
    /// Push-to-talk and voice out; None without a recorder.
    voice: Option<VoiceSession<Mic, Speaker>>,
    /// Push-to-talk keys from the stop monitor (X11 chord, portal shortcut).
    ptt: crate::PttQueue,
    /// The Wayland shortcut session and the like: dropped with the session.
    _keep_alive: crate::KeepAlive,
    working: bool,
    last_frame: Instant,
    asked: Option<String>,
    seen: [usize; 4],
}

/// The microphone, reporting the level of each chunk for the meter.
struct Mic {
    inner: Box<dyn AudioCapture>,
    level: Rc<Cell<f32>>,
}

impl AudioCapture for Mic {
    fn start(&mut self) -> Result<(), String> {
        self.inner.start()
    }
    fn read_chunk(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let c = self.inner.read_chunk(timeout)?;
        if let Some(c) = &c {
            self.level.set(crate::audio::meter_level(c));
        }
        Ok(c)
    }
    fn stop(&mut self) -> Vec<Vec<u8>> {
        self.level.set(0.0);
        self.inner.stop()
    }
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }
    fn capped(&self) -> bool {
        self.inner.capped()
    }
    fn rearm(&mut self) -> Result<(), String> {
        self.inner.rearm()
    }
}

struct Speaker(Box<dyn AudioPlayback>);

impl AudioPlayback for Speaker {
    fn play(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.0.play(pcm)
    }
    fn mute_and_drain(&mut self) {
        self.0.mute_and_drain()
    }
}

struct Worker {
    cfg: SessionConfig,
    tx: Sender<FromWorker>,
    brain: Option<BrainProcess>,
    session: Option<Session>,
    level: Rc<Cell<f32>>,
    last_level: f32,
}

impl Worker {
    fn new(cfg: SessionConfig, tx: Sender<FromWorker>) -> Worker {
        Worker {
            cfg,
            tx,
            brain: None,
            session: None,
            level: Rc::new(Cell::new(0.0)),
            last_level: 0.0,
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
                let cfg = *cfg;
                if cfg != self.cfg {
                    let was = self.session.is_some();
                    let brain_changed = cfg.brain != self.cfg.brain || cfg.custom_key_env != self.cfg.custom_key_env;
                    self.cfg = cfg;
                    if brain_changed && self.brain.is_some() {
                        // New models: our brain restarts with them (the session too).
                        self.end_session();
                        let (secrets, options) = (self.secrets(), self.cfg.brain.clone());
                        if let Some(b) = self.brain.as_mut() {
                            match b.restart(Some(secrets), Some(options)) {
                                Ok(()) => self.note("Brain restarted with the new models."),
                                Err(e) => self.ui(UiEvent::BrainLost(e)),
                            }
                        }
                    }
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
            ToWorker::Typing => self.typing(),
            ToWorker::SendText(text) => {
                if self.session.is_none() && !self.connect() {
                    return true;
                }
                let r = self.with_session(|s| {
                    s.client.capture_awaited()?;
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
                if let Some(mut s) = self.session.take() {
                    let stopped = match s.voice.as_mut() {
                        Some(v) => v.stop(&mut s.client),
                        None => s.client.stop(),
                    };
                    match stopped {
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
            ToWorker::StartMic => self.ptt_down(),
            ToWorker::StartHandsFree => self.hands_free_on(),
            ToWorker::StopMic => self.ptt_up(),
            ToWorker::StartLive | ToWorker::StopLive => {
                let on = matches!(cmd, ToWorker::StartLive);
                if on && self.session.is_none() && !self.connect() {
                    return true;
                }
                let speak = self.cfg.speak;
                let r = self.session.as_mut().map(|s| match s.voice.as_mut() {
                    Some(v) => v.set_live(&mut s.client, on, speak),
                    None if on => Err("live voice needs a microphone".to_string()),
                    None => s.client.stop_live(),
                });
                if let Some(Err(e)) = r {
                    // A refusal (voice stays local, no mic) is a note, not a lost brain.
                    self.note(e);
                    if on {
                        self.ui(UiEvent::StopLive);
                    }
                }
            }
            ToWorker::RestartBrain => {
                self.end_session();
                let (secrets, options) = (self.secrets(), self.cfg.brain.clone());
                match self.brain.as_mut() {
                    Some(b) => match b.restart(Some(secrets), Some(options)) {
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

    /// Stored keys for a brain this app starts; the custom endpoint's key
    /// also goes in as the brain's `openai-compatible` key.
    fn secrets(&self) -> SecretEnv {
        match crate::secrets::brain_env(&self.cfg.key_envs) {
            Ok(mut v) => {
                if let Some(from) = &self.cfg.custom_key_env {
                    if let Err(e) = brain_proc::alias_key(&mut v, from, brain_proc::COMPAT_KEY_ENV) {
                        self.note(format!("Custom endpoint key: {e}"));
                    }
                }
                v
            }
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
            let b = BrainProcess::start(self.secrets(), self.cfg.brain.clone())?;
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
        let mic = mic().map(|inner| Mic {
            inner,
            level: self.level.clone(),
        });
        let speaker = if self.cfg.speak { speaker() } else { None };
        cc.live = mic.is_some();
        cc.voice_out = mic.is_some() && speaker.is_some();
        let (backends, target, monitor, keep_alive) = if self.cfg.demo {
            let target = self.cfg.private.as_ref().map(|_| FAKE_TARGET);
            (
                fakes::backends(target).0,
                target,
                crate::monitor::ChannelMonitor::idle(),
                crate::KeepAlive::new(),
            )
        } else {
            let real = crate::real_backends_with(self.cfg.mode, self.cfg.private.as_deref(), &self.cfg.ptt_chord)?;
            let monitor = crate::require_monitor(self.cfg.mode, real.monitor)?;
            cc.ax_full_screen = real.ax_full_screen;
            (real.backends, real.target, monitor, real.keep_alive)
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
        let (poll, ptt) = crate::split_monitor(monitor);
        client.set_user_monitor(poll);
        if !self.cfg.demo {
            match crate::AppLauncher::desktop() {
                Ok(l) => client.set_launcher(Box::new(l)),
                Err(e) => self.note(format!("Opening apps is off: {e}")),
            }
        }
        let created = client.start(CONNECT)?;
        self.note(format!("Connected to {} ({})", created.brain, self.cfg.mode.as_str()));
        Ok(Session {
            client,
            voice: mic.map(|m| VoiceSession::new(m, speaker.map(Speaker))),
            ptt,
            _keep_alive: keep_alive,
            working: false,
            last_frame: Instant::now(),
            asked: None,
            seen: [0; 4],
        })
    }

    fn ptt_down(&mut self) {
        if self.session.is_none() && !self.connect() {
            // No session, no stream: let the window drop the held state.
            self.ui(UiEvent::PttUp);
            return;
        }
        let r = self.session.as_mut().map(|s| match s.voice.as_mut() {
            Some(v) => v.ptt_down(&mut s.client),
            None => Err("no microphone recorder found (PipeWire, pw-record, parecord or arecord)".into()),
        });
        if let Some(Err(e)) = r {
            self.note(format!("Push-to-talk: {e}"));
            self.ui(UiEvent::PttUp);
        }
    }

    fn hands_free_on(&mut self) {
        if self.session.is_none() && !self.connect() {
            self.ui(UiEvent::PttUp);
            return;
        }
        let r = self.session.as_mut().map(|s| match s.voice.as_mut() {
            Some(v) => v.latch(&mut s.client),
            None => Err("no microphone recorder found (PipeWire, pw-record, parecord or arecord)".into()),
        });
        match r {
            Some(Err(e)) => {
                self.note(format!("Hands-free talk: {e}"));
                self.ui(UiEvent::PttUp);
            }
            Some(Ok(Some(VoiceEvent::Listening))) => {
                self.note("Listening hands-free: speak, pause to send. Click the mic again to stop.")
            }
            _ => {}
        }
    }

    fn ptt_up(&mut self) {
        let mut sent = None;
        let r = self.with_session(|s| {
            let Some(v) = s.voice.as_mut() else { return Ok(()) };
            if v.is_talking() {
                // The brain plans from the screen as it is when you stop talking.
                s.client.capture_awaited()?;
                s.last_frame = Instant::now();
            }
            sent = v.ptt_up(&mut s.client)?;
            if sent.is_some() {
                s.working = true;
            }
            Ok(())
        });
        if r.is_ok() {
            self.voice_event(sent);
        }
    }

    fn voice_event(&mut self, ev: Option<VoiceEvent>) {
        match ev {
            Some(VoiceEvent::Sent { bytes }) => self.note(format!("You spoke ({:.1} s).", seconds(bytes))),
            Some(VoiceEvent::Capped { bytes }) => {
                self.note(format!(
                    "Push-to-talk reached its limit ({:.0} s) and was sent.",
                    seconds(bytes)
                ));
                self.ui(UiEvent::PttUp);
            }
            Some(VoiceEvent::Dropped { .. }) => {
                self.note("Recording dropped (stop or takeover).");
                self.ui(UiEvent::PttUp);
            }
            Some(VoiceEvent::IdleClosed) => {
                self.note("Hands-free talk off: nobody spoke for 5 minutes.");
                self.ui(UiEvent::PttUp);
            }
            Some(VoiceEvent::Listening) | Some(VoiceEvent::PauseHeard) | None => {}
        }
    }

    /// The user began to type a task: show the brain the target app now, so
    /// it can send the prompt's start ahead (`Brain.prewarm`) and the first
    /// command does not wait for it. Background mode only (the one mode the
    /// brain prewarms), with a session open and no task running.
    fn typing(&mut self) {
        let _ = self.with_session(|s| {
            let due = s.last_frame.elapsed() >= FRAME_EVERY;
            if s.client.cfg.mode == Mode::Background && !s.working && !s.client.stopped() && due {
                // Only a head start: a failed capture is no reason to end the
                // session, and sending the task captures again.
                let _ = s.client.capture_once();
                s.last_frame = Instant::now();
            }
            Ok(())
        });
    }

    fn step(&mut self) {
        let Some(s) = self.session.as_mut() else { return };
        let mut voice_events = Vec::new();
        let mut voice_error = None;
        let r = (|| -> Result<Option<BrainEvent>, String> {
            let d = s.client.poll_user()?;
            if d != Decision::Ignore {
                if let Some(v) = s.voice.as_mut() {
                    voice_events.push(v.on_decision(d));
                }
            }
            let ev = s.client.pump(PUMP)?;
            if let Some(v) = s.voice.as_mut() {
                match v.tick(&mut s.client) {
                    Ok(Some(VoiceEvent::PauseHeard)) => {
                        // Hands-free: the brain plans from the screen as it is
                        // when you pause, as at a key-up.
                        s.client.capture_awaited()?;
                        s.last_frame = Instant::now();
                        match v.end_utterance(&mut s.client) {
                            Ok(e) => {
                                if e.is_some() {
                                    s.working = true;
                                }
                                voice_events.push(e);
                            }
                            Err(e) => voice_error = Some(e),
                        }
                    }
                    Ok(e) => voice_events.push(e),
                    Err(e) => voice_error = Some(e),
                }
            }
            if s.working && s.last_frame.elapsed() >= s.client.frame_every() && !s.client.stopped() {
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
        // The talk keys go through the reducer, which opens and closes the
        // mic (StartMic/StopMic), so the window and the tray stay in step.
        for sig in s.ptt.borrow_mut().drain(..) {
            match sig {
                crate::monitor::Signal::PttDown => out.push(FromWorker::Ui(UiEvent::PttDown)),
                crate::monitor::Signal::PttUp => out.push(FromWorker::Ui(UiEvent::PttUp)),
                _ => {}
            }
        }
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
        let level = self.level.get();
        if level != self.last_level {
            self.last_level = level;
            out.push(FromWorker::Level(level));
        }
        for m in out {
            let _ = self.tx.send(m);
        }
        for e in voice_events {
            self.voice_event(e);
        }
        if let Some(e) = voice_error {
            self.note(format!("Microphone: {e}"));
            self.ui(UiEvent::PttUp);
        }
        if stopped {
            // Esc twice or the stop shortcut: this session is over.
            self.end_session();
            self.note("Stopped by you (Esc twice or the stop shortcut).");
            self.ui(UiEvent::SessionStopped);
        }
    }

    fn shutdown(&mut self) {
        self.end_session();
        // Dropping the brain process stops a brain this app started.
        self.brain = None;
    }
}

fn seconds(bytes: usize) -> f64 {
    bytes as f64 / (f64::from(crate::audio::SAMPLE_RATE) * 2.0)
}

/// The agent's voice out: PipeWire when built in, else a player process.
fn speaker() -> Option<Box<dyn AudioPlayback>> {
    #[cfg(feature = "pipewire")]
    {
        Some(Box::new(crate::pw_audio::PipeWireSpeaker::new()))
    }
    #[cfg(not(feature = "pipewire"))]
    {
        crate::audio_cmd::Tool::detect_env()
            .map(|t| Box::new(crate::audio_cmd::CmdSpeaker::new(t)) as Box<dyn AudioPlayback>)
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
