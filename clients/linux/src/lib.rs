//! Freefall client for Linux.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Linux backends:
//!
//! - X11 ([`x11`]): full screen from the root window (the default); Private
//!   mode pastes only the bound process's own window pixmaps (Composite,
//!   `_NET_WM_PID` plus the /proc start time) onto a black frame, and fails
//!   closed: a window shows only after the Damage extension reports the app
//!   drew into it. Drive-mode input with XTest. Esc twice from XInput2 raw events.
//! - Wayland ([`portal_dbus`]): the ScreenCast portal (monitor source for full
//!   screen, window source for Private mode) with frames from PipeWire
//!   (`pipewire` feature); drive-mode input through the RemoteDesktop portal;
//!   the GlobalShortcuts portal binds a stop shortcut that stops everything.
//! - Accessibility on both ([`atspi`], [`ax`], [`atspi_dbus`]): AT-SPI over
//!   D-Bus, only the target's own connections (pid plus start time), checked
//!   again for every bus name met while walking. Background mode acts through
//!   Action, EditableText and Component.GrabFocus, never the pointer. Password
//!   text is never read. Full-screen sessions do not touch AT-SPI at all.
//!
//! `platform: "linux"` in session.create comes from the client name (core
//! `platform_of`). User input reaches the session through the core runner's
//! `RunHooks.user_events`; acting modes are refused without a working stop
//! monitor.
//!
//! Everything OS-specific is behind `cfg(target_os = "linux")`; the rules
//! (pixels, ownership, paint tracking, the AT-SPI walk, key maps, event
//! mapping, portal parsing) are pure and tested on any OS.

pub mod atspi;
pub mod audio;
pub mod ax;
pub mod brain_proc;
pub mod desktop_shortcut;
pub mod display;
pub mod evdev;
pub mod input;
pub mod ipc;
pub mod keysyms;
pub mod launcher;
pub mod monitor;
pub mod pixels;
pub mod portal;
pub mod proc;
pub mod secrets;
pub mod settings;
pub mod target;
pub mod tray;
pub mod ui_state;
pub mod voice_session;
pub mod windows;

#[cfg(target_os = "linux")]
pub mod atspi_dbus;
#[cfg(target_os = "linux")]
pub mod audio_cmd;
#[cfg(target_os = "linux")]
pub mod evdev_monitor;
#[cfg(all(target_os = "linux", feature = "gui"))]
pub mod gui;
#[cfg(target_os = "linux")]
pub mod portal_dbus;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub mod pw;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub mod pw_audio;
#[cfg(target_os = "linux")]
pub mod tray_dbus;
#[cfg(target_os = "linux")]
pub mod wl_window;
#[cfg(target_os = "linux")]
pub mod x11;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use freefall_client_core::backend::{Backends, Launcher};
use freefall_client_core::consent::Gate;
use freefall_client_core::fakes;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::session::UserMonitor;

use crate::monitor::{ChannelMonitor, Signal};

pub const CLIENT_NAME: &str = concat!(
    "freefall-linux/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);

/// Shown before the first frame: what is shared, with whom, and how to stop.
pub fn disclosure(a: &Args) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. \
         Press Esc twice to stop everything (on Wayland: the stop shortcut you confirm).",
        a.brain
    )
}

/// What must live as long as the run: dropping the Wayland shortcut
/// session closes it, and the monitor reads that as a stop.
pub type KeepAlive = Vec<Box<dyn std::any::Any>>;

/// The real backends for one run, with the app instance `--private` resolved
/// to and the user-input monitor (None when none could start).
pub struct Real {
    pub backends: Backends,
    pub target: Option<TargetBinding>,
    pub monitor: Option<ChannelMonitor>,
    /// Hold this until the session ends.
    pub keep_alive: KeepAlive,
    /// Full screen with the active app's elements (AT-SPI reachable and not
    /// turned off with FREEFALL_FULLSCREEN_AX=0): set `ax_full_screen`.
    pub ax_full_screen: bool,
    /// Why no monitor started; folded into the "needs a way to stop" refusal
    /// so a portal error (for example "An app id is required") is visible.
    pub monitor_error: Option<String>,
}

/// Full screen reads the active app's elements unless FREEFALL_FULLSCREEN_AX=0.
pub fn full_screen_ax_wanted(env: &dyn Fn(&str) -> Option<String>) -> bool {
    !matches!(
        env("FREEFALL_FULLSCREEN_AX").as_deref().map(str::trim),
        Some("0" | "off" | "false" | "no")
    )
}

/// A started monitor whose guard must outlive the session: the guard goes
/// into `keep`; the error stays an error.
pub fn keep_guard<G: 'static>(started: Result<G, String>, keep: &mut KeepAlive) -> Result<(), String> {
    started.map(|g| keep.push(Box::new(g)))
}

/// The primary stop monitor, else the fallback (only for acting modes: a
/// dry run reads no /dev/input it does not need).
pub fn monitor_or_fallback(
    mode: Mode,
    primary: Result<(), String>,
    fallback: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match primary {
        Ok(()) => Ok(()),
        Err(_) if mode.posts_nothing() => primary,
        Err(first) => fallback().map_err(|second| format!("{first}; fallback: {second}")),
    }
}

/// `--stop`, `--toggle`, `--ptt-*`: a quick command for the running app,
/// sent before anything else starts.
pub fn quick_command(args: &[String]) -> Option<ipc::IpcCommand> {
    ipc::parse_ipc_flag(args)
}

/// The core's app launcher on top of `.desktop` entries. Dry-run opens
/// nothing (the session plans it instead; this is the second lock).
pub struct AppLauncher {
    open: OpenFn,
    /// Finds the program `open` would start; None: cannot tell what runs.
    desktop: Option<launcher::DesktopLauncher>,
}

/// Opens an app or folder by name.
pub type OpenFn = Box<dyn FnMut(&str) -> Result<(), String>>;

impl AppLauncher {
    pub fn new(open: OpenFn) -> AppLauncher {
        AppLauncher { open, desktop: None }
    }

    /// From the XDG directories of this process.
    pub fn desktop() -> Result<AppLauncher, String> {
        let mut l = launcher::DesktopLauncher::from_env()?;
        Ok(AppLauncher {
            open: Box::new(move |t| l.open(t)),
            desktop: Some(launcher::DesktopLauncher::from_env()?),
        })
    }
}

impl Launcher for AppLauncher {
    fn open(&mut self, target: &str, mode: Mode) -> Result<(), String> {
        if mode == Mode::DryRun {
            return Err("bad_command: dry-run opens nothing".into());
        }
        (self.open)(target)
    }

    fn is_running_as(&self, target: &str, pid: u32) -> bool {
        let Some(launcher::Launch::App { argv, .. }) = self.desktop.as_ref().and_then(|d| d.resolve(target).ok())
        else {
            return false;
        };
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| launcher::same_program(&argv, &raw))
    }
}

/// Push-to-talk signals the session loop takes from the monitor.
pub type PttQueue = Rc<RefCell<VecDeque<Signal>>>;

/// [`user_monitor`] that keeps `PttDown`/`PttUp` for the voice loop instead
/// of dropping them; stop and user events go to the core as before.
pub fn split_monitor(mut monitor: ChannelMonitor) -> (UserMonitor, PttQueue) {
    let queue: PttQueue = Rc::new(RefCell::new(VecDeque::new()));
    let q = queue.clone();
    let start = std::time::Instant::now();
    let poll = Box::new(move || {
        let mut out = Vec::new();
        for s in monitor.drain_all() {
            match s {
                Signal::User(e) => out.push(e),
                Signal::Stop => out.extend(monitor::stop_events(start.elapsed().as_secs_f64())),
                ptt @ (Signal::PttDown | Signal::PttUp) => q.borrow_mut().push_back(ptt),
            }
        }
        out
    });
    (poll, queue)
}

/// Acting modes need a way for the user to stop the agent.
pub fn require_monitor(mode: Mode, monitor: Option<ChannelMonitor>) -> Result<ChannelMonitor, String> {
    match monitor {
        Some(m) => Ok(m),
        None if mode.posts_nothing() => Ok(ChannelMonitor::idle()),
        None => Err(format!(
            "{} mode needs a way to stop the agent (Esc twice on X11, a bound stop shortcut on Wayland: the GlobalShortcuts portal, /dev/input or a COSMIC shortcut), and none is available",
            mode.as_str()
        )),
    }
}

/// The refusal with why the stop monitor did not start (public #906): the
/// portal's own words, such as "An app id is required", instead of only
/// "none is available".
pub fn with_cause(why: String, cause: Option<String>) -> String {
    match cause {
        Some(c) => format!("{why}: {c}"),
        None => why,
    }
}

/// The Linux client's own flag, after the shared ones in `--help`.
pub const MAX_WIDTH_USAGE: &str = "       [--max-width N]  scale screenshots down to at most N px wide (default 1920; \
     1280 helps a slow model on this computer, public #1225)";

/// Smallest and largest `--max-width`.
pub const MAX_WIDTH_RANGE: std::ops::RangeInclusive<u32> = 320..=7680;

/// Take `--max-width N` out of the arguments (the shared parser does not know
/// it): the rest, and the width when given.
pub fn take_max_width(args: Vec<String>) -> Result<(Vec<String>, Option<u32>), String> {
    let mut rest = Vec::with_capacity(args.len());
    let mut width = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg != "--max-width" {
            rest.push(arg);
            continue;
        }
        let value = it.next().ok_or("--max-width needs a value")?;
        let w: u32 = value
            .parse()
            .ok()
            .filter(|w| MAX_WIDTH_RANGE.contains(w))
            .ok_or_else(|| {
                format!(
                    "--max-width must be a number from {} to {}",
                    MAX_WIDTH_RANGE.start(),
                    MAX_WIDTH_RANGE.end()
                )
            })?;
        width = Some(w);
    }
    Ok((rest, width))
}

/// Run against the brain with the real Linux backends.
pub fn run_real(a: &Args, output: impl FnMut(String)) -> Result<(), String> {
    let real = real_backends(a.mode, a.private.as_deref())?;
    // Held to the end of the run (the Wayland shortcut session).
    let _keep_alive = real.keep_alive;
    let monitor = require_monitor(a.mode, real.monitor).map_err(|why| with_cause(why, real.monitor_error))?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: real.target.unwrap_or(FAKE_TARGET),
        user_events: user_monitor(monitor),
        ax_full_screen: real.ax_full_screen,
        // As in the window: `open "Name"` starts apps from .desktop entries.
        launcher: AppLauncher::desktop()
            .ok()
            .map(|l| Box::new(l) as Box<dyn freefall_client_core::backend::Launcher>),
        // What is shared, printed once the user said yes.
        consent: Some(Gate::terminal(a.yes).sharing(disclosure(a))),
        owner_token: None,
    };
    runner::run_with_output(CLIENT_NAME, a, real.backends, hooks, output)
}

/// The core's `UserMonitor`: the session polls it between brain messages and
/// before every command.
pub fn user_monitor(mut monitor: ChannelMonitor) -> UserMonitor {
    Box::new(move || monitor.drain())
}

/// The binary: `--fake` runs the fake backends on any OS; otherwise the real
/// Linux backends (Linux only).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (args, max_width) = match take_max_width(args) {
        Ok(split) => split,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if let Some(width) = max_width {
        pixels::set_frame_width(width);
    }
    if let Some(cmd) = quick_command(&args) {
        return send_quick(cmd);
    }
    // GUI entry (feature `gui`): `--gui`, or no arguments at all. Without
    // the feature the command line behaves as before.
    #[cfg(all(target_os = "linux", feature = "gui"))]
    if gui::wants_gui(&args) {
        return gui::run(&args);
    }
    let a = match runner::parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            if e.starts_with("usage:") || e.contains("\nusage:") {
                eprintln!("{MAX_WIDTH_USAGE}");
            }
            return 2;
        }
    };
    let print = |line: String| println!("{line}");
    // A run without --text only checks the connection: it builds no screen
    // backend at all (on Wayland that would open the screen-share dialog and
    // a PipeWire stream), so the fake ones stand in and no frame is sent.
    let result = if a.fake || a.text.is_none() {
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run_with_output(CLIENT_NAME, &a, backends, RunHooks::fake(), print)
    } else {
        run_real(&a, print)
    };
    runner::exit_code(result)
}

#[cfg(target_os = "linux")]
fn send_quick(cmd: ipc::IpcCommand) -> i32 {
    match ipc::call(cmd) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!(
                "freefall-linux {}: the app did not answer ({e}). Is it running?",
                cmd.flag()
            );
            1
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn send_quick(cmd: ipc::IpcCommand) -> i32 {
    eprintln!("freefall-linux {}: quick commands need Linux", cmd.flag());
    2
}

/// The Linux backends for this session, with the push-to-talk chord from
/// the saved settings (the default when there are none).
pub fn real_backends(mode: Mode, private: Option<&str>) -> Result<Real, String> {
    let env = |k: &str| std::env::var(k).ok();
    let chord = settings::settings_path(&env)
        .map(|p| settings::load(&p).0.ptt_chord)
        .unwrap_or_else(|| settings::DEFAULT_PTT_CHORD.into());
    real_backends_with(mode, private, &chord)
}

/// [`real_backends`] with an explicit push-to-talk chord ("ctrl+space").
pub fn real_backends_with(mode: Mode, private: Option<&str>, ptt_chord: &str) -> Result<Real, String> {
    #[cfg(target_os = "linux")]
    {
        linux::build(mode, private, ptt_chord)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mode, private, ptt_chord);
        Err("the real Linux backends run on Linux only; use --fake here".into())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use freefall_client_core::backend::{Accessibility, AxAction, Input};
    use freefall_client_core::privacy::{AxNode, ProcessProbe};
    use freefall_client_core::protocol::AxElement;

    use crate::display::{self, DisplayServer};
    use crate::proc::ProcProbe;
    use crate::target::{self, Candidate};

    /// How long `--private NAME` waits for the app to register on the AT-SPI
    /// bus after `DbusSource::connect` turned accessibility on, and how often
    /// it looks (see [`target::resolve_waiting`]).
    const REGISTER_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    const REGISTER_POLL: std::time::Duration = std::time::Duration::from_millis(250);

    fn atspi_candidates(src: &mut atspi_dbus::DbusSource, probe: &ProcProbe) -> Vec<Candidate> {
        src.app_names()
            .into_iter()
            .filter_map(|(pid, name)| {
                let start_time = probe.start_time(pid)?;
                let mut names = crate::proc::names(pid);
                names.push(name);
                Some(Candidate {
                    binding: TargetBinding { pid, start_time },
                    names,
                })
            })
            .collect()
    }

    /// The target's window through the compositor's own capture protocols,
    /// or None (then the portal is used).
    fn window_capture(target: TargetBinding, front: atspi::SharedFront) -> Option<wl_window::WindowCapture> {
        let wl = wl_window::WindowCapturer::connect().ok()?;
        let mut src = atspi_dbus::DbusSource::connect().ok()?;
        let windows = Box::new(move || atspi::own_windows(&mut src, target, &ProcProbe));
        Some(wl_window::WindowCapture::new(wl, target, windows, front))
    }

    /// Last stop path on Wayland: a desktop shortcut (COSMIC) that runs
    /// `freefall-linux --stop`. The call reaches the window's own control
    /// (it stops the session there) or, in a CLI run, a control served here
    /// that turns it into a stop for this run. The sender stays alive for
    /// the run, so the monitor does not read as dead.
    fn desktop_stop(tx: std::sync::mpsc::Sender<Signal>, keep: &mut KeepAlive) -> Result<(), String> {
        use crate::desktop_shortcut as ds;
        let env = |k: &str| std::env::var(k).ok();
        if !ds::is_cosmic(&env) {
            return Err("desktop shortcut: only set up on COSMIC".into());
        }
        let path = ds::cosmic_custom_path(&env).ok_or("desktop shortcut: no config folder")?;
        let exe = ds::stop_command_exe(&env).ok_or("desktop shortcut: own path unknown")?;
        let added = ds::ensure_cosmic_stop(&path, &exe).map_err(|e| format!("desktop shortcut: {e}"))?;
        eprintln!(
            "stop shortcut: {} (COSMIC custom shortcut{})",
            ds::LABEL,
            if added { ", added now" } else { "" }
        );
        let (fwd_tx, fwd_rx) = std::sync::mpsc::channel();
        if let Ok(server) = crate::ipc::serve(fwd_tx) {
            let stop_tx = tx.clone();
            std::thread::Builder::new()
                .name("freefall-stopkey".into())
                .spawn(move || {
                    for cmd in fwd_rx {
                        if cmd == crate::ipc::IpcCommand::Stop && stop_tx.send(Signal::Stop).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| format!("desktop shortcut: {e}"))?;
            keep.push(Box::new(server));
        }
        keep.push(Box::new(tx));
        Ok(())
    }

    pub fn build(mode: Mode, private: Option<&str>, ptt_chord: &str) -> Result<Real, String> {
        let server = display::detect(&|k| std::env::var(k).ok());
        let probe = ProcProbe;
        let (monitor, tx) = ChannelMonitor::new();
        let mut keep_alive = KeepAlive::new();
        let evdev = |tx| match evdev_monitor::start(tx) {
            s if s.is_running() => Ok(()),
            s => Err(format!("evdev: {s:?}")),
        };
        // AT-SPI only in Private mode: full screen reads no app's tree, so it
        // neither connects to the accessibility bus nor turns it on.
        // Wayland Private mode without Drive captures the app's own window
        // (wl_window): positions relative to that window land on the frame.
        let window_coords = server == DisplayServer::Wayland && mode != Mode::Drive;
        let mut atspi = match private {
            Some(_) => Some(
                atspi_dbus::DbusSource::connect()
                    .map(|s| if window_coords { s.window_coordinates() } else { s })
                    .map_err(|err| format!("Private mode needs the AT-SPI bus (at-spi2-core): {err}"))?,
            ),
            // Full screen: the active app's elements, when the bus is there.
            None if full_screen_ax_wanted(&|k| std::env::var(k).ok()) => atspi_dbus::DbusSource::connect().ok(),
            None => None,
        };
        let ax_full_screen = private.is_none() && atspi.is_some();
        let no_positions = ax_full_screen && server == DisplayServer::Wayland;
        match server {
            DisplayServer::None => Err("no graphical session (DISPLAY or WAYLAND_DISPLAY is not set)".into()),
            DisplayServer::X11 => {
                let x = x11::X11::connect()?;
                let target = match (private, atspi.as_mut()) {
                    (Some(name), Some(a)) => Some(target::resolve_waiting(name, REGISTER_WAIT, REGISTER_POLL, || {
                        let mut candidates = x.candidates(&probe);
                        candidates.extend(atspi_candidates(a, &probe));
                        candidates
                    })?),
                    _ => None,
                };
                let capture = x11::X11Capture::new(x, target)?;
                let input: Box<dyn Input> = if mode == Mode::Drive {
                    Box::new(x11::XTestInput::new(x11::X11::connect()?)?)
                } else {
                    Box::new(input::ElementsOnly)
                };
                let primary = x11::start_monitor_with(tx.clone(), &x11::PttChord::parse(ptt_chord).unwrap_or_default());
                let (monitor, monitor_error) = match monitor_or_fallback(mode, primary, || evdev(tx)) {
                    Ok(()) => (Some(monitor), None),
                    Err(err) => (None, Some(err)),
                };
                Ok(Real {
                    backends: Backends {
                        capture: Box::new(capture),
                        ax: ax_backend(atspi, no_positions, None),
                        input,
                        probe: Box::new(ProcProbe),
                    },
                    target,
                    monitor,
                    keep_alive,
                    ax_full_screen,
                    monitor_error,
                })
            }
            DisplayServer::Wayland => {
                let target = match (private, atspi.as_mut()) {
                    (Some(name), Some(a)) => Some(target::resolve_waiting(name, REGISTER_WAIT, REGISTER_POLL, || {
                        atspi_candidates(a, &probe)
                    })?),
                    _ => None,
                };
                // Private mode without Drive: capture the app's own window
                // through the compositor when it offers that (COSMIC). No
                // portal dialog, and the window may stay behind others, so
                // Background mode works while the user uses another app.
                let front = atspi::SharedFront::default();
                if let (Some(t), false) = (target, mode == Mode::Drive)
                    && let Some(capture) = window_capture(t, front.clone())
                {
                    let started = monitor_or_fallback(
                        mode,
                        keep_guard(portal_dbus::start_shortcut_monitor(tx.clone()), &mut keep_alive),
                        || evdev(tx.clone()),
                    )
                    .or_else(|first| {
                        if mode.posts_nothing() {
                            return Err(first);
                        }
                        desktop_stop(tx, &mut keep_alive).map_err(|second| format!("{first}; {second}"))
                    });
                    let (monitor, monitor_error) = match started {
                        Ok(()) => (Some(monitor), None),
                        Err(err) => (None, Some(err)),
                    };
                    return Ok(Real {
                        backends: Backends {
                            capture: Box::new(capture),
                            ax: ax_backend(atspi, false, Some(front)),
                            input: Box::new(input::ElementsOnly),
                            probe: Box::new(ProcProbe),
                        },
                        target: Some(t),
                        monitor,
                        keep_alive,
                        ax_full_screen,
                        monitor_error,
                    });
                }
                let mut session = portal_dbus::Portal::connect()?.start(target.is_some(), mode == Mode::Drive)?;
                let frames = frame_source(session.fd.take().ok_or("no PipeWire remote")?, &session.stream)?;
                let session = std::rc::Rc::new(session);
                let capture = portal_dbus::PortalCapture::new(session.clone(), frames, target);
                let input: Box<dyn Input> = if mode == Mode::Drive {
                    Box::new(portal_dbus::RemoteInput::new(session))
                } else {
                    Box::new(input::ElementsOnly)
                };
                // The guard lives in `keep_alive` for the whole run: dropping it
                // closes the shortcut session, which reads as a stop. No bound
                // stop shortcut and no readable /dev/input means no monitor:
                // acting modes are refused, and the reason is shown.
                let primary = keep_guard(portal_dbus::start_shortcut_monitor(tx.clone()), &mut keep_alive);
                let desktop_tx = tx.clone();
                let started = monitor_or_fallback(mode, primary, || evdev(tx)).or_else(|first| {
                    if mode.posts_nothing() {
                        return Err(first);
                    }
                    desktop_stop(desktop_tx, &mut keep_alive).map_err(|second| format!("{first}; {second}"))
                });
                let (monitor, monitor_error) = match started {
                    Ok(()) => (Some(monitor), None),
                    Err(err) => (None, Some(err)),
                };
                Ok(Real {
                    backends: Backends {
                        capture: Box::new(capture),
                        ax: ax_backend(atspi, no_positions, None),
                        input,
                        probe: Box::new(ProcProbe),
                    },
                    target,
                    monitor,
                    keep_alive,
                    ax_full_screen,
                    monitor_error,
                })
            }
        }
    }

    fn ax_backend(
        atspi: Option<atspi_dbus::DbusSource>,
        no_positions: bool,
        front: Option<atspi::SharedFront>,
    ) -> Box<dyn Accessibility> {
        match atspi {
            Some(src) => {
                let mut ax = ax::AtspiAx::new(src, Box::new(ProcProbe));
                ax.no_positions = no_positions;
                ax.front = front;
                Box::new(ax)
            }
            None => Box::new(NoAccessibility),
        }
    }

    /// Full screen: no target, so no app's tree is ever read.
    struct NoAccessibility;

    impl Accessibility for NoAccessibility {
        fn tree(&mut self, _t: TargetBinding, _r: [f64; 4], _f: [u32; 2]) -> Result<Vec<AxNode>, String> {
            Ok(Vec::new())
        }
        fn act(&mut self, _t: TargetBinding, _e: &AxElement, _a: &AxAction) -> Result<&'static str, String> {
            Err("no_target_app".into())
        }
    }

    #[cfg(feature = "pipewire")]
    fn frame_source(
        fd: zbus::zvariant::OwnedFd,
        stream: &crate::portal::Stream,
    ) -> Result<Box<dyn portal_dbus::FrameSource>, String> {
        Ok(Box::new(pw::PipeWireFrames::start(fd, stream.node)?))
    }

    #[cfg(not(feature = "pipewire"))]
    fn frame_source(
        _fd: zbus::zvariant::OwnedFd,
        _stream: &crate::portal::Stream,
    ) -> Result<Box<dyn portal_dbus::FrameSource>, String> {
        Err("this build has no PipeWire support (Wayland capture); rebuild with --features pipewire".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::protocol::platform_of;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn max_width_is_taken_out_before_the_shared_parser() {
        // public #1225: a slow local model answers with smaller screenshots.
        let (rest, width) = take_max_width(s(&["--mode", "guide", "--max-width", "1280", "--text", "hi"])).unwrap();
        assert_eq!(rest, s(&["--mode", "guide", "--text", "hi"]));
        assert_eq!(width, Some(1280));
        assert!(runner::parse_args(&rest).is_ok(), "the shared parser never sees it");
        let (rest, width) = take_max_width(s(&["--fake"])).unwrap();
        assert_eq!((rest, width), (s(&["--fake"]), None));
        // The last one wins, as for the shared flags.
        assert_eq!(
            take_max_width(s(&["--max-width", "800", "--max-width", "960"]))
                .unwrap()
                .1,
            Some(960)
        );
        for bad in [
            &["--max-width"][..],
            &["--max-width", "0"],
            &["--max-width", "100"],
            &["--max-width", "wide"],
        ] {
            assert!(take_max_width(s(bad)).is_err(), "{bad:?}");
        }
        assert!(MAX_WIDTH_USAGE.contains("--max-width"));
    }

    #[test]
    fn the_frame_width_defaults_to_1920_and_follows_the_flag() {
        assert_eq!(pixels::MAX_FRAME_WIDTH, 1920);
        let before = pixels::frame_width();
        pixels::set_frame_width(1280);
        let canvas = pixels::Canvas::black(1920, 1080);
        let fitted = canvas.fit_width(pixels::frame_width());
        assert_eq!((fitted.width, fitted.height), (960, 540), "a whole factor: 1920 / 2");
        pixels::set_frame_width(before);
    }

    #[test]
    fn client_name_reports_the_package_release() {
        let release = CLIENT_NAME.strip_prefix("freefall-linux/").unwrap();
        assert!(release.split('.').eq(env!("CARGO_PKG_VERSION").split('.').take(2)));
    }

    #[test]
    fn disclosure_platform_and_the_stop_monitor_rule() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        assert!(disclosure(&full).contains("full screen") && disclosure(&full).contains("Esc twice"));
        let private = runner::parse_args(&["--private".to_string(), "gedit".to_string()]).unwrap();
        assert!(disclosure(&private).contains("only the windows of gedit"));
        assert_eq!(platform_of(CLIENT_NAME), Some("linux"));
        assert!(require_monitor(Mode::DryRun, None).is_ok());
        assert!(require_monitor(Mode::Guide, None).is_ok());
        assert!(
            require_monitor(Mode::Background, None)
                .unwrap_err()
                .contains("stop the agent")
        );
        assert!(require_monitor(Mode::Background, Some(ChannelMonitor::new().0)).is_ok());
        // public #906: the portal's reason reaches the refusal.
        let why = require_monitor(Mode::Background, None).unwrap_err();
        let full = with_cause(why.clone(), Some("An app id is required".into()));
        assert!(
            full.starts_with(&why) && full.ends_with(": An app id is required"),
            "{full}"
        );
        assert_eq!(with_cause(why.clone(), None), why);
        let (m, tx) = ChannelMonitor::new();
        let mut poll = user_monitor(m);
        tx.send(monitor::Signal::Stop).unwrap();
        let events = poll();
        assert_eq!(events.len(), 2, "a stop reaches the session as Esc twice");
        assert!(poll().is_empty());
        #[cfg(not(target_os = "linux"))]
        assert!(real_backends(Mode::DryRun, None).err().unwrap().contains("Linux only"));
    }

    #[test]
    fn quick_commands_are_recognised() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(quick_command(&args(&["--stop"])), Some(ipc::IpcCommand::Stop));
        assert_eq!(
            quick_command(&args(&["--ptt-toggle"])),
            Some(ipc::IpcCommand::PttToggle)
        );
        assert_eq!(quick_command(&args(&["--toggle"])), Some(ipc::IpcCommand::Toggle));
        assert_eq!(quick_command(&args(&["--fake", "--text", "hi"])), None);
        // Drive opt-in still reaches the core runner.
        let a = runner::parse_args(&args(&["--mode", "drive", "--yes-drive", "--confirm"])).unwrap();
        assert!(a.drive_consent && a.interactive_confirm && a.mode == Mode::Drive);
    }

    #[test]
    fn the_shortcut_guard_lives_as_long_as_the_run() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let closed = Arc::new(AtomicBool::new(false));
        let mut keep = KeepAlive::new();
        assert!(keep_guard(Ok(Guard(closed.clone())), &mut keep).is_ok());
        assert!(
            !closed.load(Ordering::SeqCst),
            "a started monitor is not closed at once"
        );
        assert!(keep_guard::<Guard>(Err("no portal".into()), &mut keep).is_err());
        assert_eq!(keep.len(), 1);
        drop(keep);
        assert!(closed.load(Ordering::SeqCst));
    }

    #[test]
    fn fallback_monitor_only_for_acting_modes() {
        let used = std::cell::Cell::new(false);
        let fb = || {
            used.set(true);
            Ok(())
        };
        assert!(monitor_or_fallback(Mode::Drive, Ok(()), fb).is_ok());
        assert!(!used.get());
        assert!(monitor_or_fallback(Mode::DryRun, Err("x".into()), || Ok(())).is_err());
        assert!(monitor_or_fallback(Mode::Background, Err("x".into()), fb).is_ok());
        assert!(used.get());
        let e = monitor_or_fallback(Mode::Drive, Err("portal".into()), || Err("no access".into())).unwrap_err();
        assert!(e.contains("portal") && e.contains("no access"));
    }

    #[test]
    fn launcher_opens_nothing_in_dry_run() {
        let opened = Rc::new(RefCell::new(Vec::new()));
        let o = opened.clone();
        let mut l = AppLauncher::new(Box::new(move |t| {
            o.borrow_mut().push(t.to_string());
            Ok(())
        }));
        assert!(l.open("gedit", Mode::DryRun).is_err());
        l.open("gedit", Mode::Background).unwrap();
        l.open("Documents", Mode::Drive).unwrap();
        assert_eq!(*opened.borrow(), ["gedit", "Documents"]);
    }

    #[test]
    fn split_monitor_keeps_push_to_talk_for_the_voice_loop() {
        use freefall_client_core::safety::{UserEvent, UserEventKind};
        let (m, tx) = ChannelMonitor::new();
        let (mut poll, ptt) = split_monitor(m);
        let key = UserEvent {
            kind: UserEventKind::KeyDown { escape: false },
            tag: 0,
            t: 0.0,
        };
        tx.send(Signal::PttDown).unwrap();
        tx.send(Signal::User(key)).unwrap();
        tx.send(Signal::PttUp).unwrap();
        assert_eq!(poll().len(), 1);
        assert_eq!(
            ptt.borrow_mut().drain(..).collect::<Vec<_>>(),
            [Signal::PttDown, Signal::PttUp]
        );
        tx.send(Signal::Stop).unwrap();
        assert_eq!(poll().len(), 2, "a stop is Esc twice for the core");
        drop(tx);
        assert_eq!(poll().len(), 2, "a dead monitor is a stop");
    }

    #[test]
    fn a_dry_run_without_a_stop_monitor_keeps_running() {
        use freefall_client_core::safety::Decision;
        use freefall_client_core::transport::{Transport, mem_pair};
        use freefall_client_core::{Client, ClientConfig};
        use std::time::Duration;

        // Wayland without GlobalShortcuts, or a cancelled bind dialog: no monitor.
        for mode in [Mode::DryRun, Mode::Guide] {
            let (client_end, mut brain) = mem_pair();
            let created = r#"{"type":"session.created","id":"e","session":"s_1","ts":1.0,"data":{"session":"s_1","brain":"freefall/0.2"}}"#;
            brain.send_text(created.into()).unwrap();
            let mut cfg = ClientConfig::new(CLIENT_NAME);
            cfg.mode = mode;
            let mut c = Client::new(cfg, client_end, fakes::backends(None).0);
            c.set_user_monitor(user_monitor(require_monitor(mode, None).unwrap()));
            c.start(Duration::from_secs(1)).unwrap();
            for frame in 1..=3 {
                assert_eq!(
                    c.poll_user().unwrap(),
                    Decision::Ignore,
                    "{} poll {frame}",
                    mode.as_str()
                );
                assert!(c.capture_once().unwrap(), "{} frame {frame} sent", mode.as_str());
            }
            assert!(!c.stopped());
        }
    }
}
