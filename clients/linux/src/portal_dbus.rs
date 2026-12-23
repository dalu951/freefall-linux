//! Wayland backends over xdg-desktop-portal (Linux only): ScreenCast capture
//! (frames from PipeWire), RemoteDesktop input for drive mode, and the
//! GlobalShortcuts stop and push-to-talk shortcuts.
//!
//! Full-screen sessions ask for `persist_mode` 2 and keep the restore token
//! (only the token and its session kind) in
//! `$XDG_STATE_HOME/freefall/portal-token.json`, mode 0600, so the next run
//! skips the picker until the user revokes it. Private mode never does.
//!
//! Never run on real Linux by its author: cross-checked from macOS. Needs a
//! portal backend (GNOME, KDE, wlroots, Hyprland) and, for frames, the
//! `pipewire` feature.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_client_core::backend::{Capture, Frame, Input};
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::{DisplayInfo, Mode};
use zbus::blocking::Connection;
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::input::{self, Op};
use crate::keysyms;
use crate::monitor;
use crate::pixels::{self, Canvas, PixelFormat};
use crate::portal::{self, DESTINATION, OBJECT, Stream};

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("portal: {err}")
}

type Options<'a> = HashMap<&'a str, Value<'a>>;

/// One portal session on the session bus (closed when dropped).
pub struct Portal {
    conn: Connection,
    tokens: u32,
}

/// A portal method call itself (not the user's answer) must not hang.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a Response may take: the user may be looking at a picker.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

impl Portal {
    pub fn connect() -> Result<Portal, String> {
        let conn = zbus::blocking::connection::Builder::session()
            .map_err(e)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .map_err(e)?;
        Ok(Portal { conn, tokens: 0 })
    }

    fn token(&mut self) -> String {
        self.tokens += 1;
        format!("freefall_{}_{}", std::process::id(), self.tokens)
    }

    /// Call a portal method that answers through a Request object, and wait
    /// for its Response (the user may be looking at a dialog).
    fn request<B>(
        &self,
        iface: &str,
        method: &str,
        token: &str,
        body: &B,
    ) -> Result<HashMap<String, OwnedValue>, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let unique = self
            .conn
            .unique_name()
            .ok_or("no unique name on the session bus")?
            .to_string();
        let path = portal::request_path(&unique, token);
        let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&self.conn)
            .destination(DESTINATION)
            .map_err(e)?
            .path(path.clone())
            .map_err(e)?
            .interface("org.freedesktop.portal.Request")
            .map_err(e)?
            .cache_properties(CacheProperties::No)
            .build()
            .map_err(e)?;
        // Subscribe before the call so the Response can not be missed; wait
        // for it on a helper thread so a portal that never answers times out.
        let mut responses = proxy.receive_signal("Response").map_err(e)?;
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("freefall-portal-response".into())
            .spawn(move || {
                let _ = answer.send(responses.next());
            })
            .map_err(|err| format!("portal thread: {err}"))?;
        self.conn
            .call_method(Some(DESTINATION), OBJECT, Some(iface), method, body)
            .map_err(e)?;
        let msg = match answered.recv_timeout(RESPONSE_TIMEOUT) {
            Ok(Some(msg)) => msg,
            Ok(None) => return Err("the portal went away".into()),
            Err(_) => {
                // Best effort: take the dialog off the user's screen.
                let _ = self.conn.call_method(
                    Some(DESTINATION),
                    path.as_str(),
                    Some("org.freedesktop.portal.Request"),
                    "Close",
                    &(),
                );
                return Err(format!(
                    "the portal did not answer {method} within {} s",
                    RESPONSE_TIMEOUT.as_secs()
                ));
            }
        };
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize().map_err(e)?;
        portal::response(code)?;
        Ok(results)
    }

    fn session_handle(results: &HashMap<String, OwnedValue>) -> Result<OwnedObjectPath, String> {
        let v = results.get("session_handle").ok_or("no session handle")?;
        let s: String = match &**v {
            Value::Str(s) => s.to_string(),
            Value::ObjectPath(p) => p.to_string(),
            _ => return Err("bad session handle".into()),
        };
        OwnedObjectPath::try_from(s).map_err(e)
    }

    fn create_session(&mut self, iface: &str) -> Result<OwnedObjectPath, String> {
        let token = self.token();
        let session_token = self.token();
        let mut o = Options::new();
        o.insert("handle_token", Value::from(token.as_str()));
        o.insert("session_handle_token", Value::from(session_token.as_str()));
        let r = self.request(iface, "CreateSession", &token, &(o,))?;
        Self::session_handle(&r)
    }

    /// Start a screencast (and, for drive mode, remote input in the same
    /// session). Shows the compositor's picker, unless a cached restore
    /// token (full screen only) lets the portal skip it.
    pub fn start(mut self, private: bool, remote: bool) -> Result<PortalSession, String> {
        const SC: &str = "org.freedesktop.portal.ScreenCast";
        const RD: &str = "org.freedesktop.portal.RemoteDesktop";
        let kind = portal::session_kind(remote);
        let cache = portal::persist_allowed(private)
            .then(|| portal::token_path(&|k| std::env::var(k).ok()))
            .flatten();
        let restore = cache.as_deref().and_then(|p| load_token(p, kind));
        let mut persisted = cache.is_some();
        let session = self.create_session(if remote { RD } else { SC })?;
        let handle = ObjectPath::from(&session);
        if remote {
            // RemoteDesktop sessions take persist_mode on SelectDevices.
            let try_devices = |p: &mut Portal, persist: bool| {
                let token = p.token();
                let mut o = Options::new();
                o.insert("handle_token", Value::from(token.as_str()));
                o.insert("types", Value::from(portal::DEVICE_KEYBOARD | portal::DEVICE_POINTER));
                if persist {
                    persist_options(&mut o, restore.as_deref());
                }
                p.request(RD, "SelectDevices", &token, &(&handle, o))
            };
            match try_devices(&mut self, persisted) {
                Err(err) if persisted && !cancelled(&err) => {
                    // An older portal rejects persist_mode: ask without it.
                    persisted = false;
                    try_devices(&mut self, false)?;
                }
                r => {
                    r?;
                }
            }
        }
        // (embedded cursor, persist) from best to plainest. Some backends do
        // not offer an embedded cursor, some reject persist_mode.
        let sc_persist = persisted && !remote;
        let attempts: &[(bool, bool)] = if sc_persist {
            &[(true, true), (false, true), (true, false), (false, false)]
        } else {
            &[(true, false), (false, false)]
        };
        let mut last = Err(String::new());
        for &(cursor, persist) in attempts {
            let token = self.token();
            let mut o = Options::new();
            o.insert("handle_token", Value::from(token.as_str()));
            o.insert("types", Value::from(portal::source_type(private)));
            o.insert("multiple", Value::from(false));
            if cursor {
                o.insert("cursor_mode", Value::from(portal::CURSOR_EMBEDDED));
            }
            if persist {
                persist_options(&mut o, restore.as_deref());
            }
            last = self.request(SC, "SelectSources", &token, &(&handle, o));
            match &last {
                Ok(_) => {
                    if sc_persist && !persist {
                        persisted = false;
                    }
                    break;
                }
                Err(err) if cancelled(err) => break,
                Err(_) => {}
            }
        }
        last?;
        let token = self.token();
        let mut o = Options::new();
        o.insert("handle_token", Value::from(token.as_str()));
        let results = self.request(if remote { RD } else { SC }, "Start", &token, &(&handle, "", o))?;
        if let (Some(path), true) = (cache.as_deref(), persisted) {
            // A token is good for one restore: keep the new one, or none.
            match results.get("restore_token").and_then(|v| str_value(v)) {
                Some(t) => {
                    let _ = save_token(path, &t, kind);
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let streams = results.get("streams").map(|v| parse_streams(v)).unwrap_or_default();
        let stream = streams.into_iter().next().ok_or("the portal started no stream")?;
        if private && stream.source_type.is_some_and(|t| t != portal::SOURCE_WINDOW) {
            return Err("Private mode needs a window, and a whole screen was picked".into());
        }
        let fd: OwnedFd = self
            .conn
            .call_method(
                Some(DESTINATION),
                OBJECT,
                Some(SC),
                "OpenPipeWireRemote",
                &(&handle, Options::new()),
            )
            .map_err(e)?
            .body()
            .deserialize()
            .map_err(e)?;
        Ok(PortalSession {
            conn: self.conn,
            handle: session,
            stream,
            private,
            fd: Some(fd),
        })
    }
}

fn cancelled(err: &str) -> bool {
    err.contains("cancelled")
}

fn persist_options(o: &mut Options<'_>, restore: Option<&str>) {
    o.insert("persist_mode", Value::from(portal::PERSIST_UNTIL_REVOKED));
    if let Some(t) = restore {
        o.insert("restore_token", Value::from(t.to_string()));
    }
}

fn str_value(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::Value(inner) => str_value(inner),
        _ => None,
    }
}

/// The cached restore token for this session kind, if any.
fn load_token(path: &Path, kind: &str) -> Option<String> {
    portal::parse_token_cache(&std::fs::read_to_string(path).ok()?, kind)
}

/// Write the cache atomically (temp file in the same directory, 0600, then
/// rename), in a 0700 directory.
fn save_token(path: &Path, token: &str, kind: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let json = portal::token_cache_json(token, kind)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed restore token"))?;
    let dir = path.parent().ok_or(std::io::ErrorKind::NotFound)?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp: PathBuf = dir.join(format!(".{}.{}.tmp", portal::TOKEN_FILE, std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let written = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
    drop(f);
    match written.and_then(|_| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn parse_streams(v: &Value) -> Vec<Stream> {
    let v = if let Value::Value(inner) = v { &**inner } else { v };
    let Value::Array(items) = v else { return Vec::new() };
    let mut out = Vec::new();
    for item in items.iter() {
        let item = if let Value::Value(inner) = item { &**inner } else { item };
        let Value::Structure(s) = item else { continue };
        let (Some(Value::U32(node)), Some(Value::Dict(props))) = (s.fields().first(), s.fields().get(1)) else {
            continue;
        };
        let mut stream = Stream {
            node: *node,
            ..Default::default()
        };
        for (k, val) in props.iter() {
            let val = if let Value::Value(inner) = val { &**inner } else { val };
            let pair = |v: &Value| match v {
                Value::Structure(p) => match p.fields() {
                    [Value::I32(a), Value::I32(b)] => Some([*a, *b]),
                    _ => None,
                },
                _ => None,
            };
            match (k, val) {
                (Value::Str(k), v) if k.as_str() == "position" => stream.position = pair(v),
                (Value::Str(k), v) if k.as_str() == "size" => stream.size = pair(v),
                (Value::Str(k), Value::U32(t)) if k.as_str() == "source_type" => stream.source_type = Some(*t),
                (Value::Str(k), Value::U64(n)) if k.as_str() == "pipewire-serial" => stream.serial = Some(*n),
                _ => {}
            }
        }
        out.push(stream);
    }
    out
}

/// BindShortcuts results: `shortcuts` is `a(sa{sv})`; each id with its
/// `trigger_description` (empty when the compositor gives none).
fn parse_shortcuts(v: &Value) -> Vec<(String, String)> {
    let v = if let Value::Value(inner) = v { &**inner } else { v };
    let Value::Array(items) = v else { return Vec::new() };
    let mut out = Vec::new();
    for item in items.iter() {
        let item = if let Value::Value(inner) = item { &**inner } else { item };
        let Value::Structure(s) = item else { continue };
        let (Some(Value::Str(id)), Some(Value::Dict(props))) = (s.fields().first(), s.fields().get(1)) else {
            continue;
        };
        let mut trigger = String::new();
        for (k, val) in props.iter() {
            let val = if let Value::Value(inner) = val { &**inner } else { val };
            if let (Value::Str(k), Value::Str(t)) = (k, val)
                && k.as_str() == "trigger_description"
            {
                trigger = t.to_string();
            }
        }
        out.push((id.to_string(), trigger));
    }
    out
}

/// A started screencast (and remote desktop) session.
pub struct PortalSession {
    conn: Connection,
    handle: OwnedObjectPath,
    pub stream: Stream,
    /// Private mode: a window stream, its own display at 0,0.
    pub private: bool,
    /// The PipeWire remote; taken by the frame source.
    pub fd: Option<OwnedFd>,
}

impl PortalSession {
    fn notify<B>(&self, method: &str, body: &B) -> Result<(), String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .call_method(
                Some(DESTINATION),
                OBJECT,
                Some("org.freedesktop.portal.RemoteDesktop"),
                method,
                body,
            )
            .map(|_| ())
            .map_err(e)
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(DESTINATION),
            &self.handle,
            Some("org.freedesktop.portal.Session"),
            "Close",
            &(),
        );
    }
}

// ------------------------------------------------------------------ frames

/// The newest frame PipeWire delivered.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

pub trait FrameSource {
    fn latest(&self) -> Option<RawFrame>;
    /// Frames delivered so far (PipeWire sends one per redraw). None: unknown.
    fn serial(&self) -> Option<u64> {
        None
    }
    /// Block until a frame newer than `after` arrives or `timeout` passes.
    fn wait_newer(&self, _after: u64, _timeout: std::time::Duration) -> Option<u64> {
        None
    }
}

/// Capture over a portal stream.
pub struct PortalCapture {
    session: Rc<PortalSession>,
    frames: Box<dyn FrameSource>,
    /// Private mode: the app instance the user picked the window for.
    target: Option<TargetBinding>,
}

impl PortalCapture {
    pub fn new(session: Rc<PortalSession>, frames: Box<dyn FrameSource>, target: Option<TargetBinding>) -> Self {
        PortalCapture {
            session,
            frames,
            target,
        }
    }

    fn frame_size(&self) -> Option<[u32; 2]> {
        self.frames.latest().map(|f| [f.width, f.height])
    }

    fn bounds(&self) -> Option<[f64; 4]> {
        let b = self.session.stream.bounds(self.frame_size())?;
        // A window stream is its own display: origin at 0,0.
        Some(if self.target.is_some() {
            [0.0, 0.0, b[2], b[3]]
        } else {
            b
        })
    }
}

impl Capture for PortalCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let Some(b) = self.bounds() else { return Vec::new() };
        let scale = self.frame_size().map(|f| f[0] as f64 / b[2]).unwrap_or(1.0);
        vec![DisplayInfo {
            id: 1,
            width_pt: b[2],
            height_pt: b[3],
            scale,
            origin: [b[0], b[1]],
        }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == 1).then(|| self.bounds()).flatten()
    }

    fn windows(&self) -> Vec<WindowInfo> {
        match self.target {
            Some(t) => portal::private_window(&self.session.stream, t, self.frame_size()),
            None => Vec::new(),
        }
    }

    fn frame_serial(&self) -> Option<u64> {
        self.frames.serial()
    }

    fn wait_frame(&self, after: u64, timeout: std::time::Duration) -> Option<u64> {
        self.frames.wait_newer(after, timeout)
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let f = self.frames.latest().ok_or("no frame from the compositor yet")?;
        let bounds = self.bounds().ok_or("unknown stream size")?;
        let rgb = pixels::to_rgb(&f.data, f.width, f.height, f.stride, f.format)?;
        let full = Canvas {
            width: f.width,
            height: f.height,
            rgb,
        };
        // The plan's region in buffer pixels (HiDPI buffers are larger than points).
        let region = [
            plan.region[0] - bounds[0],
            plan.region[1] - bounds[1],
            plan.region[2],
            plan.region[3],
        ];
        let r = pixels::to_canvas(region, [0.0, 0.0, bounds[2], bounds[3]], [f.width, f.height]);
        let mut canvas = Canvas::black(r[2].max(1) as u32, r[3].max(1) as u32);
        canvas.paste(&full.rgb, full.width, full.height, -r[0], -r[1], [0, 0, r[2], r[3]]);
        let owner = match (plan.keep.is_some(), self.target) {
            (false, _) => None,
            // The compositor streams only the picked window.
            (true, Some(t)) if self.session.stream.source_type == Some(portal::SOURCE_WINDOW) => Some(t),
            (true, _) => return Err("Private mode without a window stream".into()),
        };
        let canvas = canvas
            .fit_long_edge(pixels::max_frame_edge())
            .fit_width(pixels::frame_width());
        Ok(Frame {
            jpeg: canvas.jpeg(pixels::JPEG_QUALITY)?,
            width: canvas.width,
            height: canvas.height,
            owner,
        })
    }
}

// ------------------------------------------------------------------ drive-mode input

/// RemoteDesktop portal input for drive mode (the user allowed it in the
/// compositor's dialog). Tracks what the agent holds and lets go of it on
/// a stop, a failed post and drop. Wayland gives no keyboard state, so the
/// "user holds a modifier" check is X11 only.
pub struct RemoteInput {
    session: Rc<PortalSession>,
    held: Held,
    is_private: bool,
    /// Where the agent last moved the pointer (global points).
    cursor: Option<(f64, f64)>,
}

impl RemoteInput {
    pub fn new(session: Rc<PortalSession>) -> Self {
        let is_private = session.private;
        RemoteInput {
            session,
            held: Held::default(),
            is_private,
            cursor: None,
        }
    }

    fn emit(session: &PortalSession, is_private: bool, op: &Op) -> Result<(), String> {
        let s = session;
        let handle = ObjectPath::from(&s.handle);
        match *op {
            Op::Motion { x, y } => {
                let (px, py) = portal::stream_point(x, y, &s.stream, is_private)?;
                s.notify(
                    "NotifyPointerMotionAbsolute",
                    &(&handle, Options::new(), s.stream.node, px, py),
                )
            }
            Op::Button { button, press } => s.notify(
                "NotifyPointerButton",
                &(&handle, Options::new(), keysyms::evdev_button(button), press as u32),
            ),
            Op::Scroll { x_button, count } => {
                let axis: u32 = if x_button >= 6 { 1 } else { 0 };
                let steps = if x_button == 4 || x_button == 6 {
                    -(count as i32)
                } else {
                    count as i32
                };
                s.notify("NotifyPointerAxisDiscrete", &(&handle, Options::new(), axis, steps))
            }
            Op::Key { keysym, press } => s.notify(
                "NotifyKeyboardKeysym",
                &(&handle, Options::new(), keysym as i32, press as u32),
            ),
            Op::Sleep { ms } => {
                std::thread::sleep(Duration::from_millis(ms));
                Ok(())
            }
        }
    }

    /// Send `events` best effort (releases), then forget what was held.
    fn release(&mut self, events: Vec<PlannedEvent>) -> Vec<String> {
        let names = self.held.names();
        for op in input::ops(&events).unwrap_or_default() {
            let _ = Self::emit(&self.session, self.is_private, &op);
        }
        self.held.clear();
        names
    }
}

impl Input for RemoteInput {
    fn name(&self) -> &'static str {
        "portal-remote-desktop"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if mode != Mode::Drive {
            return input::ElementsOnly.post(events, mode, target);
        }
        // Every point is checked before anything is sent.
        let (stream, private) = (&self.session.stream, self.is_private);
        let on_stream = |x: f64, y: f64| portal::stream_point(x, y, stream, private).is_ok();
        for e in events {
            if let PlannedEvent::MouseMove { x, y } = e {
                portal::stream_point(*x, *y, stream, private)?;
            }
        }
        if private {
            // A press or scroll where the pointer is: only if the agent put it
            // on the window (an unknown position is refused).
            let cursor = self.cursor.unwrap_or((f64::NAN, f64::NAN));
            input::require_on_target(events, cursor, &on_stream, true)?;
        }
        let session = self.session.clone();
        let result = input::drive_events(
            events,
            &mut self.held,
            &mut |op| Self::emit(&session, private, op),
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
        );
        self.cursor = match &result {
            Ok(()) => events
                .iter()
                .rev()
                .find_map(|e| match e {
                    PlannedEvent::MouseMove { x, y } => Some((*x, *y)),
                    _ => None,
                })
                .or(self.cursor),
            Err(_) => None,
        };
        result.map(|_| "hid-events")
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        let events = self.held.release_events();
        Ok(self.release(events))
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        let events = self.held.let_go_events();
        Ok(self.release(events))
    }
}

impl Drop for RemoteInput {
    fn drop(&mut self) {
        if !self.held.is_empty() {
            let _ = self.let_go();
        }
    }
}

// ------------------------------------------------------------------ stop and push-to-talk shortcuts

/// What the shortcut thread and its guard share: the session's end of the
/// channel (gone once the guard drops or the portal closes the session) and
/// whether push-to-talk is down.
struct ShortcutShared {
    tx: Option<Sender<monitor::Signal>>,
    ptt: bool,
}

impl ShortcutShared {
    fn send(&mut self, s: monitor::Signal) -> bool {
        match s {
            monitor::Signal::PttDown => self.ptt = true,
            monitor::Signal::PttUp => self.ptt = false,
            _ => {}
        }
        self.tx.as_ref().is_some_and(|tx| tx.send(s).is_ok())
    }

    /// Hang up: a push-to-talk still down goes up first (the mic closes),
    /// then the dropped sender reads as a stop to the session.
    fn hang_up(&mut self) {
        if self.ptt {
            self.send(monitor::Signal::PttUp);
        }
        self.tx = None;
    }
}

/// The bound GlobalShortcuts session. Dropping it closes the portal session
/// and hangs up the channel, which the session reads as a stop: keep it for
/// as long as the stop shortcut must work.
#[must_use = "dropping the guard unbinds the stop shortcut"]
pub struct ShortcutGuard {
    conn: Connection,
    session: OwnedObjectPath,
    shared: Arc<Mutex<ShortcutShared>>,
    /// The keys the compositor bound to stop, as it describes them.
    pub stop_trigger: String,
    /// The keys bound to push-to-talk, if the compositor bound any.
    pub ptt_trigger: Option<String>,
}

impl Drop for ShortcutGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.shared.lock() {
            s.hang_up();
        }
        let _ = self.conn.call_method(
            Some(DESTINATION),
            &self.session,
            Some("org.freedesktop.portal.Session"),
            "Close",
            &(),
        );
    }
}

/// Bind the stop shortcut (and push-to-talk) through the GlobalShortcuts
/// portal and report `Activated` / `Deactivated` from a thread. Fails when
/// the portal backend lacks it or the compositor bound no keys to stop.
pub fn start_shortcut_monitor(tx: Sender<monitor::Signal>) -> Result<ShortcutGuard, String> {
    const GS: &str = "org.freedesktop.portal.GlobalShortcuts";
    const SESSION: &str = "org.freedesktop.portal.Session";
    let mut p = Portal::connect()?;
    // An unsandboxed client must name an app id on the bus before it can bind
    // GlobalShortcuts; GNOME refuses with "An app id is required" (public
    // #906). Registering must be the connection's first portal call, and it
    // is best-effort: older portals have no Registry (monitor::bind_error).
    let app_id = monitor::app_id(std::env::var("FREEFALL_APP_ID").ok());
    let registered = p
        .conn
        .call_method(
            Some(DESTINATION),
            OBJECT,
            Some("org.freedesktop.host.portal.Registry"),
            "Register",
            &(app_id.as_str(), Options::new()),
        )
        .map(|_| ())
        .map_err(e);
    // Only signals from the portal itself: another client on the bus must
    // not be able to open the mic with a forged Activated.
    let owner = zbus::blocking::fdo::DBusProxy::new(&p.conn)
        .map_err(e)?
        .get_name_owner(zbus::names::BusName::try_from(DESTINATION).map_err(e)?)
        .map_err(e)?;
    let session = p.create_session(GS)?;
    let token = p.token();
    let mut o = Options::new();
    o.insert("handle_token", Value::from(token.as_str()));
    let shortcut = |description: &'static str, trigger: &'static str| {
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("description", Value::from(description));
        props.insert("preferred_trigger", Value::from(trigger));
        props
    };
    let shortcuts = vec![
        (
            monitor::STOP_SHORTCUT_ID,
            shortcut("Stop Freefall (everything it is doing)", monitor::STOP_SHORTCUT_TRIGGER),
        ),
        (
            monitor::PTT_SHORTCUT_ID,
            shortcut("Freefall push-to-talk (hold to speak)", monitor::PTT_SHORTCUT_TRIGGER),
        ),
    ];
    let close = |conn: &Connection, session: &OwnedObjectPath| {
        let _ = conn.call_method(Some(DESTINATION), session, Some(SESSION), "Close", &());
    };
    let results = match p.request(
        GS,
        "BindShortcuts",
        &token,
        &(ObjectPath::from(&session), shortcuts, "", o),
    ) {
        Ok(r) => r,
        Err(err) => {
            close(&p.conn, &session);
            return Err(monitor::bind_error(err, &app_id, &registered));
        }
    };
    // Only a shortcut the compositor bound to real keys can stop the agent.
    let bound = results.get("shortcuts").map(|v| parse_shortcuts(v)).unwrap_or_default();
    let stop_trigger = match monitor::bound_trigger(&bound) {
        Ok(t) => t,
        Err(err) => {
            close(&p.conn, &session);
            return Err(monitor::bind_error(err, &app_id, &registered));
        }
    };
    let ptt_trigger = monitor::trigger_for(&bound, monitor::PTT_SHORTCUT_ID);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.clone())
        .map_err(e)?
        .path_namespace(OBJECT)
        .map_err(e)?
        .build();
    let signals = zbus::blocking::MessageIterator::for_match_rule(rule, &p.conn, None).map_err(e)?;
    let shared = Arc::new(Mutex::new(ShortcutShared {
        tx: Some(tx),
        ptt: false,
    }));
    let guard = ShortcutGuard {
        conn: p.conn.clone(),
        session: session.clone(),
        shared: shared.clone(),
        stop_trigger,
        ptt_trigger,
    };
    std::thread::Builder::new()
        .name("freefall-shortcuts".into())
        .spawn(move || {
            let _keep = p;
            for msg in signals {
                let Ok(msg) = msg else { continue };
                let header = msg.header();
                if header.sender().map(|s| s.as_str()) != Some(owner.as_str()) {
                    continue;
                }
                let iface = header.interface().map(|i| i.as_str().to_string());
                let member = header.member().map(|m| m.as_str().to_string());
                let on_session = header.path().is_some_and(|p| p.as_str() == session.as_str());
                let signal = match (iface.as_deref(), member.as_deref()) {
                    (Some(SESSION), Some("Closed")) if on_session => {
                        // The compositor or the user ended the binding.
                        if let Ok(mut s) = shared.lock() {
                            s.hang_up();
                        }
                        return;
                    }
                    (Some(GS), Some(m @ ("Activated" | "Deactivated"))) => {
                        let Ok((handle, id, _ts, _o)) =
                            msg.body()
                                .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
                        else {
                            continue;
                        };
                        if handle != session {
                            continue;
                        }
                        if m == "Activated" {
                            monitor::shortcut_activated(&id)
                        } else {
                            monitor::shortcut_deactivated(&id)
                        }
                    }
                    _ => None,
                };
                let Some(signal) = signal else { continue };
                let Ok(mut s) = shared.lock() else { return };
                if !s.send(signal) {
                    // Hung up (guard dropped or session gone): nothing to tell.
                    return;
                }
            }
        })
        .map_err(|err| format!("shortcut thread: {err}"))?;
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams(props: HashMap<&'static str, Value<'static>>) -> Vec<Stream> {
        parse_streams(&Value::Value(Box::new(Value::from(vec![(99u32, props)]))))
    }

    #[test]
    fn a_stream_keeps_its_pipewire_serial() {
        let props = HashMap::from([
            ("source_type", Value::from(portal::SOURCE_MONITOR)),
            ("pipewire-serial", Value::from(4242u64)),
        ]);
        let want = Stream {
            node: 99,
            source_type: Some(portal::SOURCE_MONITOR),
            serial: Some(4242),
            ..Default::default()
        };
        assert_eq!(streams(props), vec![want]);
    }

    #[test]
    fn a_stream_without_a_serial_still_parses() {
        let props = HashMap::from([("size", Value::from((1920i32, 1080i32)))]);
        let want = Stream {
            node: 99,
            size: Some([1920, 1080]),
            ..Default::default()
        };
        assert_eq!(streams(props), vec![want]);
    }
}
