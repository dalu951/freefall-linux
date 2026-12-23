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

#[derive(Default)]
struct Session {
    size: Option<(u32, u32)>,
    shm_formats: Vec<u32>,
    done: bool,
    stopped: bool,
}

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    list: Option<list_v1::ExtForeignToplevelListV1>,
    sources: Option<source_mgr_v1::ExtForeignToplevelImageCaptureSourceManagerV1>,
    copy: Option<copy_mgr_v1::ExtImageCopyCaptureManagerV1>,
    handles: HashMap<u32, (handle_v1::ExtForeignToplevelHandleV1, Toplevel, bool)>,
    session: Session,
    /// Some(true): ready, Some(false): failed.
    frame: Option<bool>,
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
        self.state.session = Session::default();
        let session = copy.create_session(&source, copy_mgr_v1::Options::empty(), &qh, ());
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
        while !self.state.session.done && !self.state.session.stopped {
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(|e| format!("wayland: {e}"))?;
        }
        if self.state.session.stopped {
            return Err("the window can no longer be captured".into());
        }
        let (w, h) = self.state.session.size.ok_or("no buffer size")?;
        let format = [XRGB8888, ARGB8888, XBGR8888, ABGR8888]
            .into_iter()
            .find(|f| self.state.session.shm_formats.contains(f))
            .ok_or_else(|| format!("no 32-bit shm format offered: {:x?}", self.state.session.shm_formats))?;
        let stride = w * 4;
        let size = (stride * h) as usize;
        let mut file = shm_file(size)?;
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let fmt = match format {
            XRGB8888 => wl_shm::Format::Xrgb8888,
            ARGB8888 => wl_shm::Format::Argb8888,
            XBGR8888 => wl_shm::Format::Xbgr8888,
            _ => wl_shm::Format::Abgr8888,
        };
        let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, qh, ());
        self.state.frame = None;
        let frame = session.create_frame(qh, ());
        frame.attach_buffer(&buffer);
        frame.damage_buffer(0, 0, w as i32, h as i32);
        frame.capture();
        let outcome = loop {
            if let Some(ok) = self.state.frame {
                break ok;
            }
            if self.queue.blocking_dispatch(&mut self.state).is_err() {
                break false;
            }
        };
        frame.destroy();
        buffer.destroy();
        pool.destroy();
        if !outcome {
            return Err("the compositor did not capture the window".into());
        }
        let mut bgrx = vec![0u8; size];
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.read_exact(&mut bgrx).map_err(|e| e.to_string())?;
        Ok((w, h, to_rgb(&bgrx, format)))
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

impl Dispatch<session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &session_v1::ExtImageCopyCaptureSessionV1,
        event: session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session_v1::Event::BufferSize { width, height } => state.session.size = Some((width, height)),
            session_v1::Event::ShmFormat { format } => {
                let f = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(u) => u,
                };
                state.session.shm_formats.push(f);
            }
            session_v1::Event::Done => state.session.done = true,
            session_v1::Event::Stopped => state.session.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &frame_v1::ExtImageCopyCaptureFrameV1,
        event: frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame_v1::Event::Ready => state.frame = Some(true),
            frame_v1::Event::Failed { .. } => state.frame = Some(false),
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

/// Private-mode capture of the target's one window, behind others or not.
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
    /// The target process's own window titles (AT-SPI), read on every grab.
    titles: std::cell::RefCell<Box<dyn FnMut() -> Vec<String>>>,
    size: std::cell::Cell<Option<(u32, u32)>>,
    /// (frames that differed so far, hash of the last pixels)
    seen: std::cell::Cell<(u64, u64)>,
}

/// How often `wait_frame` looks at the window.
const POLL: std::time::Duration = std::time::Duration::from_millis(50);

impl WindowCapture {
    pub fn new(wl: WindowCapturer, target: TargetBinding, titles: Box<dyn FnMut() -> Vec<String>>) -> Self {
        let c = WindowCapture {
            wl: std::cell::RefCell::new(wl),
            target,
            titles: std::cell::RefCell::new(titles),
            size: std::cell::Cell::new(None),
            seen: std::cell::Cell::new((0, 0)),
        };
        // Learn the window's size now: the session maps element positions
        // with the display bounds it reads before the first grab.
        let _ = c.grab_rgb();
        c
    }

    fn grab_rgb(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let titles = (self.titles.borrow_mut())();
        let mut wl = self.wl.borrow_mut();
        let tops = wl.toplevels();
        let id = pick(&tops, &titles)
            .map(|t| t.identifier.clone())
            .ok_or("no_target_window: no single window of the app to capture")?;
        let (w, h, rgb) = wl.capture(&id)?;
        self.size.set(Some((w, h)));
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (w, h).hash(&mut hasher);
            rgb.hash(&mut hasher);
            hasher.finish()
        };
        let (serial, last) = self.seen.get();
        if hash != last {
            self.seen.set((serial + 1, hash));
        }
        Ok((w, h, rgb))
    }
}

impl Capture for WindowCapture {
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
        Some(self.seen.get().0)
    }

    fn wait_frame(&self, after: u64, timeout: std::time::Duration) -> Option<u64> {
        let end = std::time::Instant::now() + timeout;
        loop {
            if self.grab_rgb().is_ok() && self.seen.get().0 > after {
                return Some(self.seen.get().0);
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::sleep(POLL.min(left));
        }
    }

    fn redraws(&self) -> Option<u64> {
        // Counted by looking; a failed look counts nothing.
        let _ = self.grab_rgb();
        self.frame_serial()
    }

    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let (w, h, rgb) = self.grab_rgb()?;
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
