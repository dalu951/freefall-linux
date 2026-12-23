//! Wayland window capture without the portal dialog (COSMIC and other
//! compositors that offer `ext_foreign_toplevel_list_v1`,
//! `ext_foreign_toplevel_image_capture_source_manager_v1` and
//! `ext_image_copy_capture_manager_v1` to ordinary clients).
//!
//! Background mode works in an app the user is not looking at: its window may
//! sit behind others. The ScreenCast portal would ask the user to pick that
//! window on every run; these protocols capture one toplevel's own pixels
//! (never what covers it) with no dialog. Which toplevel is the target app is
//! decided by [`pick`]: its title must be one of the target process's own
//! AT-SPI window titles, and exactly one toplevel may match, else nothing is
//! captured (fails closed).

use std::collections::HashMap;

use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;

use crate::atspi::{ObjRef, OwnWindow, SharedFront};
use crate::pixels::{self, Canvas};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;

use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as handle_v1, ext_foreign_toplevel_list_v1 as list_v1,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as source_mgr_v1, ext_image_capture_source_v1 as source_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame_v1, ext_image_copy_capture_manager_v1 as copy_mgr_v1,
    ext_image_copy_capture_session_v1 as session_v1,
};

/// One toplevel as the compositor lists it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Toplevel {
    pub app_id: String,
    pub title: String,
    pub identifier: String,
}

/// The toplevel whose title is one of `titles` (the target process's own
/// AT-SPI window titles). None when no toplevel or more than one matches:
/// another app's window must never be captured by mistake.
pub fn pick<'a>(toplevels: &'a [Toplevel], titles: &[String]) -> Option<&'a Toplevel> {
    let wanted: Vec<&str> = titles.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    let mut hits = toplevels.iter().filter(|t| wanted.contains(&t.title.trim()));
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

const NO_WINDOW: &str = "no_target_window: no single window of the app to capture";

/// The one window without a title of its own that belongs to the app, for a
/// dialog that has none. Toolkits fill the gaps in different ways: GTK 4 gives
/// it the app's name as app id, Qt as title. `app_id` is that of a window of
/// the app found by its title. None when there are two.
fn untitled<'a>(toplevels: &'a [Toplevel], app_id: Option<&str>, app: &str) -> Option<&'a Toplevel> {
    let app_id = app_id.filter(|a| !a.is_empty())?;
    let app = app.trim();
    let mut hits = toplevels.iter().filter(|t| match t.title.trim() {
        "" => t.app_id == app_id || (!app.is_empty() && t.app_id == app),
        title => title == app && t.app_id == app_id,
    });
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

#[derive(Default)]
struct Session {
    size: Option<(u32, u32)>,
    shm_formats: Vec<u32>,
    done: bool,
    stopped: bool,
}

/// Which of the two sessions an event belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Slot {
    /// One picture, now.
    Shot = 0,
    /// Kept open: its next frame comes when the window is drawn on.
    Watch = 1,
}

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    list: Option<list_v1::ExtForeignToplevelListV1>,
    sources: Option<source_mgr_v1::ExtForeignToplevelImageCaptureSourceManagerV1>,
    copy: Option<copy_mgr_v1::ExtImageCopyCaptureManagerV1>,
    handles: HashMap<u32, (handle_v1::ExtForeignToplevelHandleV1, Toplevel, bool)>,
    /// By `Slot`.
    sessions: [Session; 2],
    /// By `Slot`. Some(true): ready, Some(false): failed.
    frames: [Option<bool>; 2],
    /// By `Slot`: the frame under way shows something drawn since the last one.
    damaged: [bool; 2],
    /// Windows came, went or changed their title since the last look.
    toplevels_changed: bool,
}

const ARGB8888: u32 = 0;
const XRGB8888: u32 = 1;
const ABGR8888: u32 = 0x3432_4241; // "AB24": R, G, B, A in memory (COSMIC offers only these)
const XBGR8888: u32 = 0x3432_4258; // "XB24"

pub struct WindowCapturer {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl WindowCapturer {
    /// Connect and check the compositor offers the three protocols.
    pub fn connect() -> Result<WindowCapturer, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state).map_err(|e| format!("wayland: {e}"))?;
        if state.shm.is_none() || state.list.is_none() || state.sources.is_none() || state.copy.is_none() {
            return Err("the compositor offers no window capture without the portal".into());
        }
        // The list sends every toplevel, then `done` for each.
        queue.roundtrip(&mut state).map_err(|e| format!("wayland: {e}"))?;
        Ok(WindowCapturer { conn, queue, state })
    }

    /// Toplevels as of now.
    pub fn toplevels(&mut self) -> Vec<Toplevel> {
        let _ = self.queue.roundtrip(&mut self.state);
        let mut v: Vec<Toplevel> = self
            .state
            .handles
            .values()
            .filter(|h| h.2)
            .map(|h| h.1.clone())
            .collect();
        v.sort_by(|a, b| a.identifier.cmp(&b.identifier));
        v
    }

    /// Capture one toplevel's pixels. Returns width, height and RGB bytes.
    pub fn capture(&mut self, identifier: &str) -> Result<(u32, u32, Vec<u8>), String> {
        let qh = self.queue.handle();
        let handle = self
            .state
            .handles
            .values()
            .find(|h| h.2 && h.1.identifier == identifier)
            .map(|h| h.0.clone())
            .ok_or("the window is gone")?;
        let (Some(sources), Some(copy), Some(shm)) = (
            self.state.sources.clone(),
            self.state.copy.clone(),
            self.state.shm.clone(),
        ) else {
            return Err("window capture unavailable".into());
        };
        let source = sources.create_source(&handle, &qh, ());
        self.state.sessions[Slot::Shot as usize] = Session::default();
        let session = copy.create_session(&source, copy_mgr_v1::Options::empty(), &qh, Slot::Shot);
        let result = self.capture_with(&session, &shm, &qh);
        session.destroy();
        source.destroy();
        let _ = self.conn.flush();
        result
    }

    fn capture_with(
        &mut self,
        session: &session_v1::ExtImageCopyCaptureSessionV1,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<State>,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let buffer = self.buffer(Slot::Shot, shm, qh)?;
        let frame = buffer.request(session, Slot::Shot, &mut self.state, qh);
        let outcome = loop {
            if let Some(ok) = self.state.frames[Slot::Shot as usize] {
                break ok;
            }
            if self.queue.blocking_dispatch(&mut self.state).is_err() {
                break false;
            }
        };
        frame.destroy();
        if !outcome {
            return Err("the compositor did not capture the window".into());
        }
        buffer.read()
    }

    /// A buffer of the size and format a new session asks for.
    fn buffer(&mut self, slot: Slot, shm: &wl_shm::WlShm, qh: &QueueHandle<State>) -> Result<Buffer, String> {
        while !self.state.sessions[slot as usize].done && !self.state.sessions[slot as usize].stopped {
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(|e| format!("wayland: {e}"))?;
        }
        if self.state.sessions[slot as usize].stopped {
            return Err("the window can no longer be captured".into());
        }
        let (w, h) = self.state.sessions[slot as usize].size.ok_or("no buffer size")?;
        let format = [XRGB8888, ARGB8888, XBGR8888, ABGR8888]
            .into_iter()
            .find(|f| self.state.sessions[slot as usize].shm_formats.contains(f))
            .ok_or_else(|| {
                format!(
                    "no 32-bit shm format offered: {:x?}",
                    self.state.sessions[slot as usize].shm_formats
                )
            })?;
        let stride = w * 4;
        let size = (stride * h) as usize;
        let file = shm_file(size)?;
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let fmt = match format {
            XRGB8888 => wl_shm::Format::Xrgb8888,
            ARGB8888 => wl_shm::Format::Argb8888,
            XBGR8888 => wl_shm::Format::Xbgr8888,
            _ => wl_shm::Format::Abgr8888,
        };
        let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, qh, ());
        Ok(Buffer {
            size: (w, h),
            format,
            file,
            pool,
            buffer,
            filled: Default::default(),
        })
    }

    /// Start watching a window for redraws, or None when it cannot be.
    fn watch(&mut self, identifier: &str) -> Option<Watch> {
        let qh = self.queue.handle();
        let handle = self
            .state
            .handles
            .values()
            .find(|h| h.2 && h.1.identifier == identifier)?
            .0
            .clone();
        let (sources, copy, shm) = (
            self.state.sources.clone()?,
            self.state.copy.clone()?,
            self.state.shm.clone()?,
        );
        let source = sources.create_source(&handle, &qh, ());
        self.state.sessions[Slot::Watch as usize] = Session::default();
        let session = copy.create_session(&source, copy_mgr_v1::Options::empty(), &qh, Slot::Watch);
        let Ok(buffer) = self.buffer(Slot::Watch, &shm, &qh) else {
            session.destroy();
            source.destroy();
            return None;
        };
        let frame = buffer.request(&session, Slot::Watch, &mut self.state, &qh);
        let watch = Watch {
            source,
            session,
            buffer,
            frame,
            asked: std::time::Instant::now(),
        };
        // The first frame comes at once: it is what stands there already.
        while self.state.frames[Slot::Watch as usize].is_none() {
            self.queue.blocking_dispatch(&mut self.state).ok()?;
        }
        Some(watch)
    }

    /// Whether the window was drawn on since the last look. None: this watch
    /// is over (window gone or resized).
    fn redrawn(&mut self, watch: &mut Watch) -> Option<bool> {
        let at = Slot::Watch as usize;
        let session = &self.state.sessions[at];
        if session.stopped || session.size != Some(watch.buffer.size) || self.state.frames[at] == Some(false) {
            return None;
        }
        let answered = self.state.frames[at].is_some();
        Some(answered && std::mem::take(&mut self.state.damaged[at]))
    }

    /// Ask for the next frame once the last one is here. Returns how long
    /// there is nothing to ask yet.
    fn ask(&mut self, watch: &mut Watch, now: bool) -> std::time::Duration {
        if self.state.frames[Slot::Watch as usize].is_none() {
            return LOOK_EVERY; // under way: its answer ends the wait
        }
        let early = LOOK_EVERY.saturating_sub(watch.asked.elapsed());
        if now || early.is_zero() {
            watch.frame.destroy();
            let qh = self.queue.handle();
            watch.frame = watch.buffer.request(&watch.session, Slot::Watch, &mut self.state, &qh);
            watch.asked = std::time::Instant::now();
            return LOOK_EVERY;
        }
        early
    }

    /// Handle events for at most `timeout`; back early once there were some.
    fn listen(&mut self, timeout: std::time::Duration) {
        if self.queue.dispatch_pending(&mut self.state).unwrap_or(0) > 0 {
            let _ = self.conn.flush();
            return;
        }
        let _ = self.conn.flush();
        let Some(guard) = self.queue.prepare_read() else {
            return;
        };
        // Rounded up: 0 would turn the last part of a wait into a busy loop.
        let ms = timeout.as_micros().div_ceil(1000) as u64;
        let end = rustix::event::Timespec {
            tv_sec: (ms / 1000) as i64,
            tv_nsec: (ms % 1000 * 1_000_000) as _,
        };
        let ready = {
            let fd = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
            rustix::event::poll(&mut fds, Some(&end)).unwrap_or(0) > 0
        };
        if ready {
            let _ = guard.read();
            let _ = self.queue.dispatch_pending(&mut self.state);
        }
    }
}

/// Shared memory the compositor draws a window into.
struct Buffer {
    size: (u32, u32),
    format: u32,
    file: std::fs::File,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    /// A frame was asked for already.
    filled: std::cell::Cell<bool>,
}

impl Buffer {
    fn request(
        &self,
        session: &session_v1::ExtImageCopyCaptureSessionV1,
        slot: Slot,
        state: &mut State,
        qh: &QueueHandle<State>,
    ) -> frame_v1::ExtImageCopyCaptureFrameV1 {
        state.frames[slot as usize] = None;
        state.damaged[slot as usize] = false;
        let frame = session.create_frame(qh, slot);
        frame.attach_buffer(&self.buffer);
        if !self.filled.replace(true) {
            // Nothing in it yet. Later on this must not be sent: COSMIC then
            // draws everything again at once instead of waiting for a change.
            frame.damage_buffer(0, 0, self.size.0 as i32, self.size.1 as i32);
        }
        frame.capture();
        frame
    }

    fn read(mut self) -> Result<(u32, u32, Vec<u8>), String> {
        let (w, h) = self.size;
        let mut bgrx = vec![0u8; (w * h * 4) as usize];
        self.file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        self.file.read_exact(&mut bgrx).map_err(|e| e.to_string())?;
        Ok((w, h, to_rgb(&bgrx, self.format)))
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// How often a watched window is asked about. The protocol lets a compositor
/// answer only once something was drawn; COSMIC answers at once either way.
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_millis(10);

/// A capture session kept open for one window. Each frame says which part was
/// drawn on since the one before: none, or a redraw, also when the picture
/// ends up the same (the same sum typed again). Its pixels are never looked
/// at: every picture that is sent comes from a session of its own
/// (`WindowCapturer::capture`).
struct Watch {
    source: source_v1::ExtImageCaptureSourceV1,
    session: session_v1::ExtImageCopyCaptureSessionV1,
    buffer: Buffer,
    frame: frame_v1::ExtImageCopyCaptureFrameV1,
    asked: std::time::Instant,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.frame.destroy();
        self.session.destroy();
        self.source.destroy();
    }
}

/// 32-bit wl_shm pixels (little-endian: XRGB is B, G, R, X in memory; XBGR
/// is R, G, B, X) to packed RGB.
fn to_rgb(px: &[u8], format: u32) -> Vec<u8> {
    let bgr = matches!(format, XRGB8888 | ARGB8888);
    let mut rgb = Vec::with_capacity(px.len() / 4 * 3);
    for p in px.chunks_exact(4) {
        if bgr {
            rgb.extend_from_slice(&[p[2], p[1], p[0]]);
        } else {
            rgb.extend_from_slice(&[p[0], p[1], p[2]]);
        }
    }
    rgb
}

/// An unlinked, owner-only file of `size` bytes in XDG_RUNTIME_DIR for the
/// shared buffer.
fn shm_file(size: usize) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
    for n in 0..16u32 {
        let path = std::path::Path::new(&dir).join(format!(
            "freefall-capture-{}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => {
                let _ = std::fs::remove_file(&path);
                f.set_len(size as u64).map_err(|e| e.to_string())?;
                return Ok(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("capture buffer: {e}")),
        }
    }
    Err("capture buffer: no free name".into())
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            match interface.as_str() {
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_list_v1" => state.list = Some(registry.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    state.sources = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => state.copy = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<list_v1::ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &list_v1::ExtForeignToplevelListV1,
        event: list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let list_v1::Event::Toplevel { toplevel } = event {
            state
                .handles
                .insert(toplevel.id().protocol_id(), (toplevel, Toplevel::default(), false));
        }
    }

    wayland_client::event_created_child!(State, list_v1::ExtForeignToplevelListV1, [
        list_v1::EVT_TOPLEVEL_OPCODE => (handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<handle_v1::ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &handle_v1::ExtForeignToplevelHandleV1,
        event: handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        state.toplevels_changed = true;
        if let handle_v1::Event::Closed = event {
            state.handles.remove(&id);
            handle.destroy();
            return;
        }
        let Some((_, t, ready)) = state.handles.get_mut(&id) else {
            return;
        };
        match event {
            handle_v1::Event::Title { title } => t.title = title,
            handle_v1::Event::AppId { app_id } => t.app_id = app_id,
            handle_v1::Event::Identifier { identifier } => t.identifier = identifier,
            handle_v1::Event::Done => *ready = true,
            _ => {}
        }
    }
}

impl Dispatch<session_v1::ExtImageCopyCaptureSessionV1, Slot> for State {
    fn event(
        state: &mut Self,
        _: &session_v1::ExtImageCopyCaptureSessionV1,
        event: session_v1::Event,
        slot: &Slot,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session_v1::Event::BufferSize { width, height } => {
                state.sessions[*slot as usize].size = Some((width, height))
            }
            session_v1::Event::ShmFormat { format } => {
                let f = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(u) => u,
                };
                state.sessions[*slot as usize].shm_formats.push(f);
            }
            session_v1::Event::Done => state.sessions[*slot as usize].done = true,
            session_v1::Event::Stopped => state.sessions[*slot as usize].stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ExtImageCopyCaptureFrameV1, Slot> for State {
    fn event(
        state: &mut Self,
        _: &frame_v1::ExtImageCopyCaptureFrameV1,
        event: frame_v1::Event,
        slot: &Slot,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame_v1::Event::Damage { .. } => state.damaged[*slot as usize] = true,
            frame_v1::Event::Ready => state.frames[*slot as usize] = Some(true),
            frame_v1::Event::Failed { .. } => state.frames[*slot as usize] = Some(false),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore source_v1::ExtImageCaptureSourceV1);
delegate_noop!(State: ignore source_mgr_v1::ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ignore copy_mgr_v1::ExtImageCopyCaptureManagerV1);

type OwnWindows = Box<dyn FnMut() -> Vec<OwnWindow>>;

/// Private-mode capture of one window of the target, behind others or not.
/// With several, [`Front`](crate::atspi::Front) says which.
/// The window is its own display at 0,0 (like a portal window stream), so
/// AT-SPI's window-relative positions on Wayland land on the frame.
///
/// The compositor sends no "the window changed" event here, so
/// [`Capture::wait_frame`] captures again every few ms and counts a frame
/// whose pixels differ: the session then waits for the app to settle after a
/// press (a calculator shows its result a moment after "=").
pub struct WindowCapture {
    wl: std::cell::RefCell<WindowCapturer>,
    target: TargetBinding,
    /// The target process's own windows (AT-SPI), read on every grab.
    windows: std::cell::RefCell<OwnWindows>,
    front: SharedFront,
    /// Compositor ids of the windows found so far. Afterwards their titles may
    /// change or repeat (a browser loading a page).
    ids: std::cell::RefCell<HashMap<ObjRef, String>>,
    /// The app id of the target's windows, once one was found by its title.
    app_id: std::cell::RefCell<Option<String>>,
    /// The picture `refresh` took, for the `grab` that follows.
    fresh: std::cell::RefCell<Option<(u32, u32, Vec<u8>)>>,
    size: std::cell::Cell<Option<(u32, u32)>>,
    /// The window's id and its watch, once somebody asked for redraws.
    watch: std::cell::RefCell<Option<(String, Watch)>>,
    /// How often the window was seen redrawn.
    redrawn: std::cell::Cell<u64>,
}

/// How often `wait_frame` tries again to find the window it cannot watch.
const POLL: std::time::Duration = std::time::Duration::from_millis(50);

impl WindowCapture {
    pub fn new(wl: WindowCapturer, target: TargetBinding, windows: OwnWindows, front: SharedFront) -> Self {
        let c = WindowCapture {
            wl: std::cell::RefCell::new(wl),
            target,
            windows: std::cell::RefCell::new(windows),
            front,
            ids: Default::default(),
            app_id: Default::default(),
            fresh: Default::default(),
            size: std::cell::Cell::new(None),
            watch: std::cell::RefCell::new(None),
            redrawn: std::cell::Cell::new(0),
        };
        // Learn the window's size now: the session maps element positions
        // with the display bounds it reads before the first grab.
        let _ = c.grab_rgb();
        c
    }

    /// The id of the target's window to work in.
    fn window(&self) -> Result<String, String> {
        let windows = (self.windows.borrow_mut())();
        let tops = self.wl.borrow_mut().toplevels();
        let mut front = self.front.borrow_mut();
        let mut app_id = self.app_id.borrow_mut();
        let mut ids = self.ids.borrow_mut();
        let mut wanted = front.choose(&windows).ok_or(NO_WINDOW)?;
        if let Some(id) = ids.get(&wanted.obj)
            && tops.iter().any(|t| t.identifier == *id)
        {
            return Ok(id.clone());
        }
        let shown: Vec<String> = tops.iter().map(|t| t.identifier.clone()).collect();
        // A window already known to be another one of the app's is not it.
        let tops: Vec<Toplevel> = tops
            .into_iter()
            .filter(|t| !ids.values().any(|id| *id == t.identifier))
            .collect();
        let top = match pick(&tops, std::slice::from_ref(&wanted.title)) {
            Some(t) => t,
            None => match untitled(&tops, app_id.as_deref(), &wanted.app).filter(|_| wanted.title.trim().is_empty()) {
                Some(t) => t,
                None => {
                    // Not on screen yet, or its title names two windows: the
                    // only one that can be told apart, if there is one.
                    let missing = wanted.obj;
                    let known = windows
                        .iter()
                        .find_map(|w| Some((w, ids.get(&w.obj)?)))
                        .filter(|(_, id)| shown.contains(id));
                    if let Some((w, id)) = known {
                        front.instead(&windows, &missing, w);
                        return Ok(id.clone());
                    }
                    let titles: Vec<String> = windows.iter().map(|w| w.title.clone()).collect();
                    let t = pick(&tops, &titles).ok_or(NO_WINDOW)?;
                    let w = windows.iter().find(|w| w.title.trim() == t.title.trim());
                    wanted = w.ok_or(NO_WINDOW)?.clone();
                    front.instead(&windows, &missing, &wanted);
                    t
                }
            },
        };
        if !top.title.trim().is_empty() {
            *app_id = Some(top.app_id.clone());
        }
        ids.retain(|obj, _| windows.iter().any(|w| w.obj == *obj));
        ids.insert(wanted.obj, top.identifier.clone());
        Ok(top.identifier.clone())
    }

    fn grab_rgb(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let id = self.window()?;
        if self.watch.borrow().as_ref().is_some_and(|(watched, _)| *watched != id) {
            self.wl.borrow_mut().state.toplevels_changed = true; // watch this one
        }
        let (w, h, rgb) = self.wl.borrow_mut().capture(&id)?;
        self.size.set(Some((w, h)));
        Ok((w, h, rgb))
    }

    /// Take in what the compositor says for at most `timeout`, and count a
    /// redraw. `now`: ask at once, not only every `LOOK_EVERY`. False: the
    /// window cannot be watched right now.
    fn look(&self, timeout: std::time::Duration, now: bool) -> bool {
        let mut watch = self.watch.borrow_mut();
        {
            let mut wl = self.wl.borrow_mut();
            let timeout = watch.as_mut().map_or(timeout, |(_, w)| timeout.min(wl.ask(w, now)));
            wl.listen(timeout);
        }
        // Another window may be the app's only one now.
        if std::mem::take(&mut self.wl.borrow_mut().state.toplevels_changed) || watch.is_none() {
            let id = self.window().ok();
            if watch.as_ref().map(|w| &w.0) != id.as_ref() {
                *watch = None;
            }
            if watch.is_none() {
                *watch = id.and_then(|id| self.wl.borrow_mut().watch(&id).map(|w| (id, w)));
                self.wl.borrow_mut().state.toplevels_changed = false;
                if watch.is_some() {
                    // Not watched before: whatever it shows is new.
                    self.redrawn.set(self.redrawn.get() + 1);
                }
                return watch.is_some();
            }
        }
        let Some((_, w)) = watch.as_mut() else { return false };
        match self.wl.borrow_mut().redrawn(w) {
            Some(false) => {}
            Some(true) => self.redrawn.set(self.redrawn.get() + 1),
            None => {
                // Resized or gone: the next look starts over.
                *watch = None;
                self.redrawn.set(self.redrawn.get() + 1);
            }
        }
        true
    }
}

impl Capture for WindowCapture {
    fn refresh(&mut self) {
        // The window's size is known only from its picture, and the session
        // places the elements by it: a dialog is smaller than its app.
        *self.fresh.borrow_mut() = self.grab_rgb().ok();
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        let (w, h) = self.size.get().unwrap_or((1280, 720));
        vec![DisplayInfo {
            id: 1,
            width_pt: w as f64,
            height_pt: h as f64,
            scale: 1.0,
            origin: [0.0, 0.0],
        }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        let (w, h) = self.size.get().unwrap_or((1280, 720));
        (display == 1).then_some([0.0, 0.0, w as f64, h as f64])
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let (w, h) = self.size.get().unwrap_or((1280, 720));
        vec![WindowInfo {
            owner: self.target,
            rect: [0.0, 0.0, w as f64, h as f64],
            on_screen: true,
        }]
    }

    fn frame_serial(&self) -> Option<u64> {
        // What was drawn before now must not count as a reaction later, and
        // what is drawn from now on must: the answer to a question asked now
        // tells them apart. A compositor that only answers a redraw stays
        // silent, then nothing was drawn.
        let begun = std::time::Instant::now();
        loop {
            let left = LOOK_EVERY.saturating_sub(begun.elapsed());
            if left.is_zero() || !self.look(left, true) {
                break;
            }
            let answered = self.wl.borrow().state.frames[Slot::Watch as usize].is_some();
            let new = self.watch.borrow().as_ref().is_some_and(|(_, w)| w.asked >= begun);
            if answered && new {
                break;
            }
        }
        Some(self.redrawn.get())
    }

    fn wait_frame(&self, after: u64, timeout: std::time::Duration) -> Option<u64> {
        let end = std::time::Instant::now() + timeout;
        loop {
            if self.redrawn.get() > after {
                return Some(self.redrawn.get());
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if !self.look(left, false) {
                std::thread::sleep(POLL.min(left));
            }
            if left.is_zero() && self.redrawn.get() <= after {
                return None;
            }
        }
    }

    fn redraws(&self) -> Option<u64> {
        self.look(std::time::Duration::ZERO, false);
        Some(self.redrawn.get())
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let fresh = self.fresh.borrow_mut().take();
        let (w, h, rgb) = fresh.map_or_else(|| self.grab_rgb(), Ok)?;
        let canvas = Canvas {
            width: w,
            height: h,
            rgb,
        }
        .fit_long_edge(pixels::max_frame_edge());
        Ok(Frame {
            jpeg: canvas.jpeg(pixels::JPEG_QUALITY)?,
            width: canvas.width,
            height: canvas.height,
            // Only the target's own window's pixels: a Private-mode frame.
            owner: plan.keep.is_some().then_some(self.target),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(title: &str, id: &str) -> Toplevel {
        Toplevel {
            app_id: "x".into(),
            title: title.into(),
            identifier: id.into(),
        }
    }

    #[test]
    fn both_byte_orders_become_rgb() {
        let px = [1, 2, 3, 255];
        assert_eq!(to_rgb(&px, XRGB8888), [3, 2, 1]);
        assert_eq!(to_rgb(&px, XBGR8888), [1, 2, 3]);
    }

    #[test]
    fn a_window_without_a_title_needs_the_apps_own_id() {
        let id = |all: &[Toplevel], app_id, app| untitled(all, app_id, app).map(|t| t.identifier.clone());
        let mut all = vec![t("Calc", "1"), t("", "2")];
        assert_eq!(id(&all, Some("x"), "calc").as_deref(), Some("2"));
        assert_eq!(id(&all, Some("org.calc"), "x").as_deref(), Some("2"), "GTK 4");
        assert_eq!(id(&all, Some("y"), "calc"), None);
        assert_eq!(id(&all, None, "x"), None);
        all.push(t(" ", "3"));
        assert_eq!(id(&all, Some("x"), "calc"), None);
        let qt = [t("Calc", "1"), t("calc", "2")];
        assert_eq!(id(&qt, Some("x"), "calc").as_deref(), Some("2"), "Qt");
    }

    #[test]
    fn only_one_window_with_the_targets_own_title_is_picked() {
        let all = [t("Taschenrechner", "1"), t("n8n — Mozilla Firefox", "2")];
        let picked = pick(&all, &["Taschenrechner".into()]).unwrap();
        assert_eq!(picked.identifier, "1");
        // No title from the target: nothing.
        assert!(pick(&all, &[]).is_none());
        assert!(pick(&all, &["  ".into()]).is_none());
        // Two windows with that title (two calculators): ambiguous, nothing.
        let two = [t("Taschenrechner", "1"), t("Taschenrechner", "3")];
        assert!(pick(&two, &["Taschenrechner".into()]).is_none());
    }
}
