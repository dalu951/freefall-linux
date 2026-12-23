//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
}

pub trait Capture {
    /// Re-read the display layout before bounds are used for a frame
    /// (#748). Default: no-op for backends that already read live
    /// coordinates (X11) or cannot change (portal snapshots). The session
    /// calls this at the top of every capture cycle.
    fn refresh(&mut self) {}
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
    /// How many frames the compositor delivered so far, for a capture that
    /// gets a frame only when the screen changes (PipeWire on Wayland).
    /// None: this backend cannot tell (the client then waits a fixed delay).
    fn frame_serial(&self) -> Option<u64> {
        None
    }
    /// Block until a frame newer than serial `after` arrives (returns the
    /// newest serial) or `timeout` passes (None). See [`crate::settle`].
    fn wait_frame(&self, _after: u64, _timeout: std::time::Duration) -> Option<u64> {
        None
    }
    /// A number that grows whenever the shared picture was drawn on, looked
    /// up now and without waiting. Unlike `frame_serial` it may miss when
    /// drawing began, so it only tells whether another look is worth it.
    /// None: this backend cannot tell.
    fn redraws(&self) -> Option<u64> {
        self.frame_serial()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
    /// Read one element of the last tree again, right before acting on it,
    /// instead of the whole tree: Some with its current state only when the
    /// same object still shows with the same role, name and place. None (the
    /// default, and whenever anything differs): the session reads the tree.
    fn recheck(
        &mut self,
        _target: TargetBinding,
        _element: &AxElement,
        _region: [f64; 4],
        _frame: [u32; 2],
    ) -> Option<AxElement> {
        None
    }
    /// How long until the last press does its work. Some toolkits show a
    /// button pressed first and run its action after that; a screen read
    /// before then still shows the old state.
    fn press_pending(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// Full screen: the app whose window is active, so its elements can be
    /// pressed by name. None (the default): full screen reads no tree.
    fn active_target(&mut self) -> Option<TargetBinding> {
        None
    }
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post events. Background mode delivers to `target` only (no pointer
    /// takeover); drive mode posts system input. Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String>;
    /// Keys and buttons the agent holds down now (`plan::Held::names`). A
    /// backend that posts system input tracks them, leaves them out of its
    /// "user holds a modifier" check, and lets go of them in `release_all`.
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    /// Let go of everything the agent holds; returns what was released. The
    /// session calls it on Esc twice, user takeover, a failed post, `release
    /// all` and exit. A backend whose post fails part way through also
    /// releases before returning the error.
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Let go as a stop does (Esc twice, takeover, a failed post, exit): a
    /// held mouse button first goes back to where it went down
    /// (`Held::let_go_events`), so the control it was dragged onto does not
    /// fire. Backends that hold a button override it.
    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_all()
    }
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
}

/// Opens an app or a folder for `open "name"` (no input events). Optional:
/// set it with `Client::set_launcher`; without one, acting modes refuse
/// `open`. The session checks the target app (Private mode) and the mode
/// before calling it; an implementation never runs a shell.
pub trait Launcher {
    /// Background opens without bringing anything forward; drive brings it forward.
    fn open(&mut self, target: &str, mode: Mode) -> Result<(), String>;
    /// Whether process `pid` is the app `target` names, so `open` need not
    /// wait for it to come to the front when it is there already. False (the
    /// default) when this launcher cannot tell.
    fn is_running_as(&self, _target: &str, _pid: u32) -> bool {
        false
    }
}
