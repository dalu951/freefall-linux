//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, Launcher};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::owner;
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::settle::{self, Outcome, Timing};
use crate::transport::{Incoming, Transport};

/// How long `open` waits for the opened app's window to become active
/// (full screen with element tables only).
const OPEN_ACTIVATE_WAIT: Duration = Duration::from_millis(3000);
/// How long a wait after an action goes without looking for the brain's next
/// commands and the user's input.
const LISTEN_SLICE: Duration = Duration::from_millis(10);
/// How long before a late press does its work the client starts to look for it.
const LATE_PRESS_AHEAD: Duration = Duration::from_millis(30);

/// Private mode sends a window only once its app has repainted it, which the
/// first look at the window asks for. An app does that within a frame or two,
/// so a frame somebody waits for is tried again for this long.
const REPAINT_WAIT: Duration = Duration::from_millis(400);
const REPAINT_POLL: Duration = Duration::from_millis(15);
/// An app may react only after the settled frame went out (a page that loads,
/// a slow calculation). For this long after an action a redraw is looked for
/// and shown to the brain at once, instead of at the next regular frame.
const LATE_LOOK: Duration = Duration::from_millis(1500);
/// How often it is looked for.
const LATE_LOOK_POLL: Duration = Duration::from_millis(30);
/// No more such frames than this per action: a video is not a reaction.
const LATE_LOOKS: u32 = 3;
/// How often a working session sends a frame nobody asked for.
const FRAME_EVERY: Duration = Duration::from_secs(1);
/// The same just after an `open`: an app fills its window bit by bit, and the
/// brain waits for it.
const FRAME_EVERY_OPENING: Duration = Duration::from_millis(200);
/// How long after an `open` its app counts as starting.
const OPENING: Duration = Duration::from_secs(3);

/// See [`LATE_LOOK`].
struct LateLook {
    /// `Capture::redraws` when the last frame was taken.
    seen: u64,
    until: Instant,
    left: u32,
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// Declare `live`: the client streams push-to-talk audio. Off by default.
    pub live: bool,
    /// Declare `voice.out` and queue the agent's voice for playback. Off by default.
    pub voice_out: bool,
    /// Full screen: send the element table of the app whose window is active
    /// (`Accessibility::active_target`), so the brain presses by name and
    /// knows the focused field. Off by default: full screen reads no tree.
    pub ax_full_screen: bool,
    /// The token the launcher started the brain with. Set: `start` sends
    /// the owner proof and fails unless the brain proves the same token, so
    /// nothing is captured for a program that only holds the port.
    pub owner_token: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            platform: platform_of(client_name).map(str::to_string),
            live: false,
            voice_out: false,
            ax_full_screen: false,
            owner_token: None,
        }
    }
}

/// `start` with an owner token, when the brain did not prove it holds it.
pub const NOT_OURS: &str = "brain not verified: the program at the brain's address did not prove it is the brain \
     this launch started, so nothing was sent. Another program may hold the port; close Freefall and start it again";

/// The brain's close reason when it serves only the app that started it
/// (in the brain's server/__init__.py).
const OWNER_ONLY_REASON: &str = "serves only the app that started it";

/// Said instead of a bare close when another Freefall's brain holds the port.
pub const ANOTHER_FREEFALL: &str = "another Freefall is running, and its brain serves only the Freefall that started it, \
     so this run sent nothing. Close that Freefall first (on Windows, the \"Freefall brain\" window on the taskbar), \
     then start Freefall again";

fn closed(reason: Option<String>) -> String {
    match reason {
        Some(r) => format!("brain closed the session: {r}"),
        None => "brain closed the session".into(),
    }
}

/// A session refused because another Freefall started the brain gets the
/// plain words; any other error stays as it is.
fn another_freefall(error: String) -> String {
    if error.contains(OWNER_ONLY_REASON) {
        ANOTHER_FREEFALL.into()
    } else {
        error
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

/// Frame mappings kept, as runs of consecutive frames with the same mapping
/// (`first_seq`, `last_seq`, mapping). A command names the frame the model
/// saw; with a slow model many frames go out meanwhile, and a per-frame
/// window of 16 lost that frame (`no_frame_mapping`) although its mapping
/// was still the current one.
const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;
/// Agent voice frames kept for playback; the oldest go first, so a stalled
/// player never grows memory or lags further behind.
pub const VOICE_OUT_QUEUE: usize = 64;
/// The longest a held confirmation waits, whatever countdown the brain sends.
const MAX_CONFIRM_WAIT: Duration = Duration::from_secs(120);

const POINTER_REFUSAL_HINT: &str =
    "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
const KEYBOARD_REFUSAL_HINT: &str = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";

struct InputRefusal {
    cmd_id: String,
    hint: &'static str,
}

/// Only attribute refusals when the plan identifies exactly one input family.
fn refusal_hint(events: &[plan::PlannedEvent]) -> Option<&'static str> {
    let (mut pointer, mut keys) = (false, false);
    for e in events {
        match e {
            plan::PlannedEvent::MouseMove { .. }
            | plan::PlannedEvent::MouseDown { .. }
            | plan::PlannedEvent::MouseUp { .. }
            | plan::PlannedEvent::Scroll { .. } => pointer = true,
            plan::PlannedEvent::KeyDown { .. }
            | plan::PlannedEvent::KeyUp { .. }
            | plan::PlannedEvent::Unicode { .. } => keys = true,
            plan::PlannedEvent::Sleep { .. } => {}
        }
    }
    match (pointer, keys) {
        (true, false) => Some(POINTER_REFUSAL_HINT),
        (false, true) => Some(KEYBOARD_REFUSAL_HINT),
        _ => None,
    }
}

/// Why the wait for a settled screen ended early.
enum Ended {
    /// The brain's next commands (or its close) are waiting in the stash.
    Commands,
    /// The user took over or pressed Esc twice.
    User,
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    frames: VecDeque<(u32, u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, TargetBinding, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Messages read early (see `capture_after_action`), handled first.
    stash: VecDeque<Incoming>,
    /// Input ran and no settled frame showed it yet: the capture's serial
    /// from before that input. A `done` or a refused line after it must not
    /// lose the frame.
    unshown: Option<Option<u64>>,
    /// Watching for a late reaction to the last action.
    late: Option<LateLook>,
    /// When the last `open` ran.
    opened: Option<Instant>,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    launcher: Option<Box<dyn Launcher>>,
    /// A confirmation held for the user (`ConfirmPolicy::Ask`) and when it expires.
    pending_confirm: Option<(ConfirmRequest, Instant)>,
    /// From session.created: speech-to-text runs locally, Live is refused.
    pub voice_local: bool,
    live: bool,
    audio_seq: u32,
    voice_out: VecDeque<Vec<u8>>,
    /// The last client.state sent (pointer and frontmost app for a revoke).
    last_state: Option<ClientState>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            monitor: None,
            launcher: None,
            pending_confirm: None,
            voice_local: false,
            live: false,
            audio_seq: 0,
            voice_out: VecDeque::new(),
            last_state: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            stash: VecDeque::new(),
            unshown: None,
            late: None,
            opened: None,
            refusals: Vec::new(),
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Whose elements the table shows: the bound target, or in full screen
    /// with `ax_full_screen` the app whose window is active.
    fn table_target(&mut self) -> Option<TargetBinding> {
        match self.binding() {
            Some(t) => Some(t),
            None if self.cfg.ax_full_screen => self.b.ax.active_target(),
            None => None,
        }
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() || self.cfg.ax_full_screen {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables: a bound target, or the active app
        }
        if self.cfg.live {
            capabilities.push(CAP_LIVE.to_string());
        }
        if self.cfg.voice_out {
            capabilities.push(CAP_VOICE_OUT.to_string());
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let capture = Some(if target_app.is_some() {
            CaptureKind::App
        } else {
            CaptureKind::Screen
        });
        let mut create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            platform: self.cfg.platform.clone(),
            capture,
            confirmations: None,
            app_notes: None,
            owner_nonce: None,
            owner_proof: None,
        };
        let mut expected = None;
        if let Some(token) = &self.cfg.owner_token {
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(token, owner::Role::App, &nonce));
            expected = Some(owner::proof(token, owner::Role::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        let Some(expected) = expected else {
            while Instant::now() < deadline {
                let event = self.pump(deadline - Instant::now()).map_err(another_freefall)?;
                if let Some(BrainEvent::SessionCreated(c)) = event {
                    return Ok(c);
                }
            }
            return Err("no session.created from the brain".into());
        };
        // Until the brain proves the token, nothing it sends is acted on:
        // only session.created is read and every other event is dropped (no
        // command runs, no element table or confirmation reply goes out), as
        // in the Mac app. A brain started with a token closes a session that
        // does not prove it; one that does not answer is no more ours.
        while Instant::now() < deadline {
            let text = match self.t.recv(deadline - Instant::now()) {
                Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                Ok(Some(Incoming::Text(t))) => t,
                Ok(Some(Incoming::Closed)) => {
                    let why = closed(self.t.close_reason());
                    return Err(another_freefall(format!("{NOT_OURS} ({why})")));
                }
                Err(e) => return Err(format!("{NOT_OURS} ({e})")),
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if !c.owner_proof.as_deref().is_some_and(|p| owner::matches(p, &expected)) {
                return Err(NOT_OURS.into());
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            return Ok(c);
        }
        Err(format!("{NOT_OURS} (no session.created from the brain)"))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// `capture_once` for a frame the brain waits for: a target window that
    /// is not repainted yet (`REPAINT_WAIT`) is tried again shortly instead
    /// of leaving the brain without a picture until the next regular frame.
    pub fn capture_awaited(&mut self) -> Result<bool, String> {
        let end = Instant::now() + REPAINT_WAIT;
        let logged = self.log.len();
        loop {
            if self.capture_once()? {
                self.log.truncate(logged); // only the refusals of the tries before
                return Ok(true);
            }
            let private = self.cfg.scope.binding().is_some();
            if !private || self.stopped || self.guard.tripped().is_some() || Instant::now() >= end {
                return Ok(false);
            }
            std::thread::sleep(REPAINT_POLL);
            if self.poll_user()? != Decision::Ignore {
                return Ok(false);
            }
            self.log.truncate(logged); // the next try says it again
        }
    }

    /// How long after the last frame a working session sends the next one.
    pub fn frame_every(&self) -> Duration {
        match self.opened {
            Some(t) if t.elapsed() < OPENING => FRAME_EVERY_OPENING,
            _ => FRAME_EVERY,
        }
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let captured = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        let mapping = Mapping {
            region: plan.region,
            frame: size,
        };
        match self.frames.back_mut() {
            Some((_, last, m)) if *m == mapping && *last + 1 == seq => *last = seq,
            _ => self.frames.push_back((seq, seq, mapping)),
        }
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.table_target() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, t, _)) = self.tables.back()
            && *t == target
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), target, elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`. A
    /// held confirmation whose time ran out is denied first.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        self.expire_confirm()?;
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let timeout = if self.late.is_some() {
            timeout.min(LATE_LOOK_POLL)
        } else {
            timeout
        };
        let next = match self.stash.pop_front() {
            Some(m) => Some(m),
            None => self.t.recv(timeout)?,
        };
        let text = match next {
            // Only when nothing has arrived: a stop already sent comes first.
            None => {
                self.run_queue()?;
                self.look_again()?;
                return Ok(None);
            }
            Some(Incoming::Binary(b)) => {
                self.on_binary(&b);
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err(closed(self.t.close_reason())),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => {
                self.session = Some(c.session.clone());
                self.voice_local = c.voice_local == Some(true);
            }
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.late = None;
                    self.release_input();
                }
                self.labels.push(l.label.clone());
            }
            BrainEvent::Say(s) => self.said.push(s.text.clone()),
            BrainEvent::Error(e) => self.log.push(format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                self.late = None; // this batch gets its own frame
                // Read before anything runs, so the first frame after it counts.
                let serial_before = self.b.capture.frame_serial();
                let results_before = self.results.len();
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
                // A `wait` still holds the rest back: the batch is not over,
                // and the periodic refresh shows its progress.
                if self.queue.is_empty() && !self.stopped {
                    // `done`, `say` and the like change nothing on screen: no
                    // settle (it waited the full first-change timeout for them).
                    let changes = |id: &str| {
                        c.cmds.iter().find(|w| w.cmd_id == id).is_some_and(|w| {
                            !matches!(crate::lines::parse(&w.line), Ok(crate::lines::Line::NoInput { .. }))
                        })
                    };
                    let acted = !self.cfg.mode.posts_nothing()
                        && self.results[results_before.min(self.results.len())..]
                            .iter()
                            .any(|r| r.ok && changes(&r.cmd_id));
                    if acted {
                        self.unshown = Some(serial_before);
                    }
                    if let Some(serial) = self.unshown {
                        self.capture_after_action(serial)?;
                    }
                }
            }
            BrainEvent::ConfirmRequest(r) if self.cfg.confirm == ConfirmPolicy::Ask && !self.stopped => {
                // One question at a time: a newer request replaces (denies) the older.
                self.deny_pending_confirm("superseded")?;
                let wait = if r.countdown_s.is_finite() && r.countdown_s > 0.0 {
                    Duration::from_secs_f64(r.countdown_s).min(MAX_CONFIRM_WAIT)
                } else {
                    Duration::ZERO
                };
                self.log.push(format!("confirm asked: {}", r.summary));
                self.pending_confirm = Some((r.clone(), Instant::now() + wait));
            }
            BrainEvent::ConfirmRequest(r) => {
                let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                self.send(
                    ev::CONFIRM_REPLY,
                    &ConfirmReply {
                        confirm_id: r.confirm_id.clone(),
                        approved,
                    },
                )?;
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.table_target(), self.frames.back().map(|(_, _, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::LiveState(l) if !l.on => {
                self.live = false;
                self.voice_out.clear();
            }
            BrainEvent::LiveState(_)
            | BrainEvent::TaskUpdated(_)
            | BrainEvent::SafetyStarted(_)
            | BrainEvent::SafetyFinished(_)
            | BrainEvent::InkDraw(_)
            | BrainEvent::LiveTranscript(_)
            | BrainEvent::LiveActivity(_)
            | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if self.cfg.mode != Mode::DryRun {
            // A button pressed just before does its work first.
            std::thread::sleep(self.b.ax.press_pending());
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(first, last, _)| (*first..=*last).contains(&seq))
            .map(|(_, _, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                if self.cfg.platform.as_deref() == Some("windows")
                    && self.cfg.mode == Mode::Background
                    && e == "off_target_window"
                    && let Some(hint) = refusal_hint(&events)
                {
                    self.refusals.push(InputRefusal {
                        cmd_id: c.cmd_id.clone(),
                        hint,
                    });
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    /// After a batch that acted: wait until the screen shows the reaction and
    /// has settled ([`settle`]), then send that frame at once instead of at
    /// the next refresh. User input is still polled every few milliseconds
    /// while waiting: a takeover or Esc twice ends the wait, and no frame is
    /// sent.
    ///
    /// The brain sends the next line of a plan as soon as the result arrives.
    /// When it comes during the wait, the wait ends (None) and that line runs
    /// first: the frame after the last line shows them all (a keypad entry
    /// took a settled capture and a table read per key).
    fn capture_after_action(&mut self, serial_before: Option<u64>) -> Result<Option<Outcome>, String> {
        let mut ended: Result<Option<Ended>, String> = self.next_commands_here().map(|c| c.then_some(Ended::Commands));
        // Some toolkits show a button pressed at once and run its action only
        // later: the change to wait for is the later one.
        let pending = self.b.ax.press_pending();
        let late = !pending.is_zero();
        let mut serial_before = serial_before;
        if late {
            // Early enough that the change itself is never taken for something
            // that was there before: then the wait for it ran out (1.5 s).
            let ahead = if serial_before.is_some() {
                LATE_PRESS_AHEAD
            } else {
                LISTEN_SLICE
            };
            self.listen(&mut ended, None, pending.saturating_sub(ahead));
            serial_before = serial_before.and_then(|_| self.b.capture.frame_serial());
        }
        let outcome = match serial_before {
            Some(start) => settle::settle(
                start,
                if self.cfg.mode == Mode::Drive {
                    Timing::default()
                } else {
                    Timing {
                        quiet: settle::QUIET_ELEMENTS,
                        cap: settle::SETTLE_CAP_ELEMENTS,
                        ..Timing::default()
                    }
                },
                |a, t| self.listen(&mut ended, Some(a), t),
                Instant::now,
            ),
            None => {
                let delay = if late {
                    LISTEN_SLICE + settle::LATE_PRESS_DELAY
                } else {
                    settle::FALLBACK_DELAY
                };
                self.listen(&mut ended, None, delay);
                Outcome::Settled { frames: 0 }
            }
        };
        match ended? {
            // The next line runs first; the frame is still owed.
            Some(Ended::Commands) => return Ok(None),
            Some(Ended::User) => {
                self.unshown = None;
                return Ok(Some(outcome));
            }
            None => {}
        }
        self.unshown = None;
        if !self.stopped {
            // Read before the frame: what is drawn during it counts as late.
            let seen = self.b.capture.redraws();
            self.capture_awaited()?;
            self.late = seen.map(|seen| LateLook {
                seen,
                until: Instant::now() + LATE_LOOK,
                left: LATE_LOOKS,
            });
        }
        Ok(Some(outcome))
    }

    /// The app drew something after the settled frame: once it is quiet
    /// again, send that too ([`LATE_LOOK`]). Commands and the user come
    /// first, as in `capture_after_action`.
    fn look_again(&mut self) -> Result<(), String> {
        let Some(LateLook { seen, until, left }) = self.late.take() else {
            return Ok(());
        };
        let Some(mut now) = self.b.capture.redraws() else {
            return Ok(());
        };
        if self.stopped || left == 0 || Instant::now() >= until {
            return Ok(());
        }
        if now == seen {
            self.late = Some(LateLook { seen, until, left });
            return Ok(());
        }
        let begun = Instant::now();
        let mut ended = Ok(None);
        loop {
            self.listen(&mut ended, None, settle::QUIET);
            if !matches!(ended, Ok(None)) {
                return ended.map(|_| ());
            }
            let newest = self.b.capture.redraws().unwrap_or(now);
            if newest == now || begun.elapsed() >= settle::SETTLE_CAP {
                now = newest;
                break;
            }
            now = newest;
        }
        self.capture_once()?;
        self.late = Some(LateLook {
            seen: now,
            until,
            left: left - 1,
        });
        Ok(())
    }

    /// Wait for a frame newer than `after` (None: for no frame, just the time)
    /// while hearing the brain and the user; `ended` says who ended it.
    fn listen(
        &mut self,
        ended: &mut Result<Option<Ended>, String>,
        after: Option<u64>,
        timeout: Duration,
    ) -> Option<u64> {
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || !matches!(ended, Ok(None)) {
                return None;
            }
            match after {
                Some(after) => {
                    if let Some(serial) = self.b.capture.wait_frame(after, left.min(LISTEN_SLICE)) {
                        return Some(serial);
                    }
                }
                None => std::thread::sleep(left.min(LISTEN_SLICE)),
            }
            *ended = match self.poll_user() {
                Ok(Decision::Ignore) => self.next_commands_here().map(|c| c.then_some(Ended::Commands)),
                Ok(_) => Ok(Some(Ended::User)),
                Err(e) => Err(e),
            };
        }
    }

    /// Whether the brain's next commands are here already (a label or other
    /// message may come first). Never waits; whatever was read is kept for
    /// `pump`, in order.
    fn next_commands_here(&mut self) -> Result<bool, String> {
        let ends_wait = |m: &Incoming| match m {
            Incoming::Text(t) => matches!(BrainEvent::parse(t), Ok(BrainEvent::Commands(_))),
            Incoming::Closed => true,
            Incoming::Binary(_) => false,
        };
        if self.stash.iter().any(ends_wait) {
            return Ok(true);
        }
        while let Some(m) = self.t.recv(Duration::ZERO)? {
            let ends = ends_wait(&m);
            self.stash.push_back(m);
            if ends {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The sequence number of the last frame sent (0: none yet).
    pub fn frame_seq(&self) -> u32 {
        self.seq
    }

    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; acting goes
    /// through the launcher, and a client without one says so instead of
    /// acknowledging it.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let mode = self.cfg.mode;
        match self.launcher.as_mut() {
            Some(l) => {
                // Full screen with element tables: the next table follows the
                // active app, so wait (bounded) until the opened app takes
                // over. Otherwise the brain's next turn sees the old app's
                // elements, or none while the new window is still mapping.
                let watch = self.cfg.ax_full_screen && self.cfg.mode != Mode::DryRun;
                let before = if watch { self.b.ax.active_target() } else { None };
                // Already in front: no other app will take over, and waiting
                // for one cost the full bound every time.
                let mut switched = before.is_some_and(|t| l.is_running_as(name, t.pid));
                l.open(name, mode)?;
                self.opened = Some(Instant::now());
                if watch && !switched {
                    let end = Instant::now() + OPEN_ACTIVATE_WAIT;
                    while Instant::now() < end && !self.stopped {
                        std::thread::sleep(Duration::from_millis(100));
                        let now = self.b.ax.active_target();
                        if now.is_some() && now != before {
                            switched = true;
                            break;
                        }
                    }
                }
                Ok(json!({ "via": "workspace", "activated": switched }))
            }
            None => Err("bad_command: this client cannot open apps or folders yet".into()),
        }
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        if self.binding().is_none() && !self.cfg.ax_full_screen {
            return Err("no_target_app".into());
        }
        let (target, table) = self
            .tables
            .iter()
            .find(|(t, _, _)| *t == r.table)
            .map(|(_, t, els)| (*t, els.clone()))
            .ok_or("stale_target")?;
        // The table's app must still be the bound target (private) or the
        // active one (full screen): a window switch makes the table stale.
        if self.binding().is_none() && self.b.ax.active_target() != Some(target) {
            return Err("stale_target".into());
        }
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, _, m)| *m).ok_or("no_frame_mapping")?;
        let started = Instant::now();
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        // The one object first; the whole tree only when it changed or the
        // backend cannot read one alone.
        let one = self.b.ax.recheck(target, &el, m.region, m.frame).filter(same);
        let read = if one.is_some() { "element" } else { "tree" };
        let current = match one {
            Some(e) => e,
            None => {
                let tree = self.b.ax.tree(target, m.region, m.frame)?;
                let (now, _) = privacy::element_table(&tree, target, m.frame);
                now.into_iter().find(same).ok_or("stale_target")?
            }
        };
        let check_ms = started.elapsed().as_millis() as u64;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let acting = Instant::now();
        let via = self.b.ax.act(target, &current, &action)?;
        // Where a slow press spent its time (the brain logs it, no model sees it).
        let ms = json!({ "check": check_ms, "act": acting.elapsed().as_millis() as u64, "read": read });
        Ok(json!({ "via": via, "element": read_back, "ms": ms }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let busy = interrupts && (!self.queue.is_empty() || !self.b.input.held().is_empty());
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                self.stopped = true;
                NackScope::Escape
            }
        };
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        if d == Decision::KillAll {
            self.end_after_stop()?;
        }
        Ok(d)
    }

    /// Stop everything as Esc twice does (a stop button or shortcut): the
    /// session refuses every later command, held input is let go, in-flight
    /// commands are NACKed, a held confirmation is denied and Live ends.
    /// Returns what was released.
    pub fn stop(&mut self) -> Result<Vec<String>, String> {
        self.stopped = true;
        self.arbiter.kill.trigger("stop");
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: stopped".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope: NackScope::Escape,
            cmd_ids,
            released: released.clone(),
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        self.end_after_stop()?;
        Ok(released)
    }

    fn end_after_stop(&mut self) -> Result<(), String> {
        self.deny_pending_confirm("stopped")?;
        if self.live {
            self.stop_live()?;
        }
        Ok(())
    }

    /// Take back drive consent: let go of everything the agent holds, drop
    /// to dry-run (every later acting command is refused) and tell the brain
    /// with `client.state` (`drive_consent: false`). A held confirmation is
    /// denied. Returns what was released.
    pub fn revoke_drive_consent(&mut self) -> Result<Vec<String>, String> {
        // Release while still in the acting mode: dry-run releases nothing.
        let released = self.release_input();
        self.cfg.drive_consent = false;
        self.cfg.mode = Mode::DryRun;
        self.deny_pending_confirm("drive consent revoked")?;
        let (pointer, frontmost_app) = match &self.last_state {
            Some(s) => (s.pointer, s.frontmost_app.clone()),
            None => (Point { x: 0.0, y: 0.0 }, None),
        };
        let state = ClientState {
            held: self.b.input.held(),
            frontmost_app,
            pointer,
            drive_consent: Some(false),
            ax_focus: None,
        };
        self.send(ev::CLIENT_STATE, &state)?;
        self.last_state = Some(state);
        Ok(released)
    }

    /// The opener for `open "name"` in acting modes.
    pub fn set_launcher(&mut self, launcher: Box<dyn Launcher>) {
        self.launcher = Some(launcher);
    }

    // -------------------------------------------------------------- confirmations

    /// The confirmation held for the user (`ConfirmPolicy::Ask`), if any.
    pub fn pending_confirm(&self) -> Option<&ConfirmRequest> {
        self.pending_confirm.as_ref().map(|(r, _)| r)
    }

    /// Answer the held confirmation. A stopped session always denies; an
    /// unknown id or one whose time ran out (denied then) is an error.
    pub fn reply_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        if self.expire_confirm()? {
            return Err("confirmation timed out".into());
        }
        match &self.pending_confirm {
            Some((r, _)) if r.confirm_id == confirm_id => {}
            _ => return Err(format!("no pending confirmation {confirm_id}")),
        }
        self.pending_confirm = None;
        let approved = approved && !self.stopped;
        self.log.push(format!("confirm {approved:?}: answered"));
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: confirm_id.to_string(),
                approved,
            },
        )
    }

    /// Deny the held confirmation if its time ran out; true when it did.
    pub fn expire_confirm(&mut self) -> Result<bool, String> {
        match &self.pending_confirm {
            Some((_, deadline)) if Instant::now() >= *deadline => {
                self.deny_pending_confirm("timed out")?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn deny_pending_confirm(&mut self, why: &str) -> Result<(), String> {
        let Some((r, _)) = self.pending_confirm.take() else {
            return Ok(());
        };
        self.log.push(format!("confirm false: {why}"));
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: r.confirm_id,
                approved: false,
            },
        )
    }

    // -------------------------------------------------------------- voice and Live

    /// One push-to-talk chunk (PCM16 24 kHz mono) as an `audio_in` frame.
    /// Call it only while the user holds the talk key (no hot mic).
    pub fn send_audio_chunk(&mut self, pcm: &[u8]) -> Result<(), String> {
        if self.stopped {
            return Err("stopped by the user".into());
        }
        if pcm.is_empty() {
            return Ok(());
        }
        self.audio_seq += 1;
        let frame = media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm);
        self.t.send_binary(frame)
    }

    /// `input.audio.end` (data exactly `{}`): the user let go of the talk key.
    pub fn send_audio_end(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// `live.start`. Refused when the brain runs speech-to-text locally
    /// (`voice_local`) or the session is stopped. `speak` asks for the
    /// agent's voice, and only takes effect with `voice_out` on.
    pub fn start_live(&mut self, speak: bool) -> Result<(), String> {
        if self.stopped {
            return Err("stopped by the user".into());
        }
        if self.voice_local {
            return Err("live is refused: speech-to-text runs locally".into());
        }
        let start = LiveStart {
            provider: None,
            speak: (speak && self.cfg.voice_out).then_some(true),
        };
        self.send(ev::LIVE_START, &start)?;
        self.live = true;
        Ok(())
    }

    /// `live.stop` (data `{}`); drops agent voice not played yet.
    pub fn stop_live(&mut self) -> Result<(), String> {
        self.live = false;
        self.voice_out.clear();
        self.send(ev::LIVE_STOP, &json!({}))
    }

    /// Whether this client started Live and has not stopped it (or heard it end).
    pub fn live(&self) -> bool {
        self.live
    }

    /// The agent voice received since the last call: PCM16 24 kHz mono
    /// payloads in order (at most `VOICE_OUT_QUEUE`).
    pub fn drain_voice_out(&mut self) -> Vec<Vec<u8>> {
        self.voice_out.drain(..).collect()
    }

    fn on_binary(&mut self, frame: &[u8]) {
        match media::decode(frame) {
            Ok((MediaKind::VoiceOut, _, _, pcm)) if self.cfg.voice_out && !self.stopped => {
                self.voice_out.push_back(pcm.to_vec());
                while self.voice_out.len() > VOICE_OUT_QUEUE {
                    self.voice_out.pop_front();
                }
            }
            Ok((kind, _, _, _)) => self.log.push(format!("ignored media frame {kind:?}")),
            Err(e) => self.log.push(format!("bad media frame: {e}")),
        }
    }

    // -------------------------------------------------------------- tasks and companion

    pub fn activate_task(&mut self, task_id: Value) -> Result<(), String> {
        self.send(ev::TASK_ACTIVATE, &TaskAction { task_id })
    }

    pub fn dismiss_task(&mut self, task_id: Value) -> Result<(), String> {
        self.send(ev::TASK_DISMISS, &TaskAction { task_id })
    }

    pub fn finish_task(&mut self, task_id: Value) -> Result<(), String> {
        self.send(ev::TASK_FINISH, &TaskAction { task_id })
    }

    /// `memory.set`: local memory as planner context (at most 2000
    /// characters); empty clears it.
    pub fn set_memory(&mut self, text: &str) -> Result<(), String> {
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("memory is longer than {MAX_TEXT_CHARS} characters"));
        }
        self.send(ev::MEMORY_SET, &MemorySet { text: text.to_string() })
    }

    /// `answer.insert`: the brain types `text` into the focused field through
    /// its safety gate, as commands this session still checks.
    pub fn insert_answer(&mut self, text: &str) -> Result<(), String> {
        if self.stopped {
            return Err("stopped by the user".into());
        }
        let n = text.chars().count();
        if text.trim().is_empty() || n > MAX_TEXT_CHARS {
            return Err(format!("an answer has 1 to {MAX_TEXT_CHARS} characters"));
        }
        self.send(ev::ANSWER_INSERT, &AnswerInsert { text: text.to_string() })
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        self.send_state_full(held, pointer, frontmost, None)
    }

    /// [`Client::send_state`] with the focused element. In Private mode the
    /// focus is sent only while the target is frontmost (never another app's).
    pub fn send_state_full(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
        ax_focus: Option<AxFocus>,
    ) -> Result<(), String> {
        let frontmost_app = privacy::frontmost_for_wire(frontmost, &self.cfg.scope);
        let private = matches!(self.cfg.scope, CaptureScope::Private { .. });
        let state = ClientState {
            held,
            ax_focus: if private && frontmost_app.is_none() {
                None
            } else {
                ax_focus
            },
            frontmost_app,
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)?;
        self.last_state = Some(state);
        Ok(())
    }

    /// The CLI prints these once at exit, after releasing input.
    pub fn refusal_hints(&self) -> impl Iterator<Item = String> + '_ {
        self.refusals.iter().map(|r| format!("{}: {}", r.cmd_id, r.hint))
    }
}

/// Exit, an error or a panic: never leave a key or button down.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.release_input();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_hint_needs_one_unambiguous_input_family() {
        use crate::lines::parse;
        use crate::plan::plan;
        let m = Mapping {
            region: [0.0, 0.0, 10.0, 10.0],
            frame: [10, 10],
        };
        let planned = |l: &str| plan(&parse(l).unwrap(), &m).unwrap();
        assert_eq!(refusal_hint(&planned("click 1 1")), Some(POINTER_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned(r#"type "x""#)), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("press a")), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("wait 10")), None, "sleeps only");
        assert_eq!(refusal_hint(&[]), None, "nothing to post");
        let mixed = [planned("click 1 1"), planned("press a")].concat();
        assert_eq!(refusal_hint(&mixed), None, "both families: no guess");
    }
}
