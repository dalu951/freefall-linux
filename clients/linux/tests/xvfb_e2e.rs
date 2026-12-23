//! The real Linux backends against Xvfb, at-spi2-core and two GTK fixture
//! windows (one the target, one another app stacked over it). Run by
//! `clients/linux/scripts/e2e.sh`, which starts all of that on a Linux
//! machine (CI: ubuntu-latest). Skipped unless FREEFALL_LINUX_E2E=1, and
//! compiled only on Linux.
//!
//! Everything happens on the virtual X server: nothing on a real screen is
//! captured, and XTest only types into Xvfb.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Capture, Input};
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{CaptureScope, ProcessProbe, TargetBinding, element_table, plan_capture};
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::safety::{EVENT_TAG, UserEventKind};
use freefall_linux::atspi_dbus::DbusSource;
use freefall_linux::ax::AtspiAx;
use freefall_linux::monitor::{ChannelMonitor, Signal};
use freefall_linux::proc::ProcProbe;
use freefall_linux::x11::{X11, X11Capture, XTestInput, start_monitor};
use serde_json::Value;

/// The tests share one Xvfb: one at a time, so XTest input of one never
/// lands in the middle of another's checks.
static XVFB: Mutex<()> = Mutex::new(());

fn enabled() -> bool {
    if std::env::var("FREEFALL_LINUX_E2E").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipped: run clients/linux/scripts/e2e.sh (sets FREEFALL_LINUX_E2E=1)");
    false
}

fn status(var: &str) -> Value {
    let path = std::env::var(var).unwrap_or_else(|_| panic!("{var} not set"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn binding(var: &str) -> TargetBinding {
    let pid = status(var)["pid"].as_u64().unwrap() as u32;
    TargetBinding {
        pid,
        start_time: ProcProbe.start_time(pid).expect("fixture is running"),
    }
}

fn is_red(p: &[u8]) -> bool {
    p[0] > 150 && p[1] < 100 && p[2] < 100
}

#[test]
fn xvfb_end_to_end() {
    if !enabled() {
        return;
    }
    let _one = XVFB.lock().unwrap_or_else(|p| p.into_inner());
    let target = binding("FREEFALL_FIXTURE_STATUS");
    let other = binding("FREEFALL_OTHER_STATUS");

    // 1. Window list: both fixtures, owned by pid plus start time.
    let x = X11::connect().unwrap();
    let pointer_before = x.pointer().unwrap();
    let mut full = X11Capture::new(X11::connect().unwrap(), None).unwrap();
    let windows = full.windows();
    assert!(
        windows.iter().any(|w| w.owner == target && w.on_screen),
        "target window listed: {windows:?}"
    );
    assert!(
        windows.iter().any(|w| w.owner == other && w.on_screen),
        "other window listed"
    );
    let displays = full.displays();
    assert_eq!(displays.len(), 1);
    let bounds = full.display_bounds(1).unwrap();
    assert_eq!(bounds, [0.0, 0.0, 1280.0, 800.0]);

    // 2. Full screen (the default): the whole display, other apps included.
    let plan = plan_capture(&CaptureScope::FullScreen { display: 1 }, bounds, &windows).unwrap();
    let (canvas, owner) = full.grab_canvas(1, &plan).unwrap();
    assert_eq!((canvas.width, canvas.height, owner), (1280, 800, None));
    assert!(
        canvas.rgb.chunks(3).any(is_red),
        "the other app shows in a full-screen frame"
    );
    let frame = full.grab(1, &plan).unwrap();
    assert_eq!(&frame.jpeg[..2], &[0xff, 0xd8]);

    // 3. Private mode: only the target's own pixels, even where the other
    //    window covers it; black everywhere else.
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let mut private = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
    // The target's window counts only once Damage reports the app redrew it
    // after the redirect; until then there is no Private frame at all.
    let mut seen_unpainted = false;
    wait_for("the target's first paint", || {
        let on = private.windows().iter().any(|w| w.owner == target && w.on_screen);
        seen_unpainted |= !on;
        on
    });
    eprintln!("private: target unpainted on the first listing: {seen_unpainted}");
    let plan = plan_capture(&scope, bounds, &private.windows()).unwrap();
    assert_eq!(plan.windows, Some(1));
    let (canvas, owner) = private.grab_canvas(1, &plan).unwrap();
    assert_eq!(owner, Some(target));
    assert!(
        !canvas.rgb.chunks(3).any(is_red),
        "no pixel of the other app in a Private frame"
    );
    assert_eq!(&canvas.rgb[..3], &[0, 0, 0], "the padding around the window is black");
    assert!(
        canvas.rgb.chunks(3).filter(|p| p[2] > 150 && p[0] < 100).count() > 1000,
        "the target's blue shows"
    );

    // 4. Accessibility: the target only; the password is never listed.
    let mut ax = AtspiAx::new(DbusSource::connect().unwrap(), Box::new(ProcProbe));
    let size = [canvas.width, canvas.height];
    let tree = ax.tree(target, plan.region, size).unwrap();
    let (table, _) = element_table(&tree, target, size);
    let titles: Vec<String> = table.iter().filter_map(|e| e.title.clone()).collect();
    assert!(
        titles.contains(&"Press me".into()) && titles.contains(&"Name".into()),
        "{titles:?}"
    );
    assert!(
        !titles.contains(&"Password".into()),
        "password field listed: {titles:?}"
    );
    let dump = serde_json::to_string(&table).unwrap();
    assert!(!dump.contains("hunter2"), "the password text leaked");

    // 5. Background mode acts through AT-SPI without the pointer.
    let el = |t: &str| table.iter().find(|e| e.title.as_deref() == Some(t)).unwrap().clone();
    assert_eq!(ax.act(target, &el("Press me"), &AxAction::Press), Ok("ax-press"));
    wait_for("the press", || status("FREEFALL_FIXTURE_STATUS")["pressed"] == 1);
    assert_eq!(ax.act(target, &el("Name"), &AxAction::Focus), Ok("ax-focus"));
    assert_eq!(
        ax.act(target, &el("Name"), &AxAction::Insert("Ada".into())),
        Ok("ax-insert")
    );
    wait_for("the text", || {
        status("FREEFALL_FIXTURE_STATUS")["name"]
            .as_str()
            .unwrap_or("")
            .contains("Ada")
    });
    assert_eq!(
        status("FREEFALL_OTHER_STATUS")["pressed"],
        0,
        "the other app was not touched"
    );
    assert_eq!(x.pointer().unwrap(), pointer_before, "the pointer did not move");

    // 6. Esc twice monitor: XInput2 raw events arrive, and XTest (agent)
    //    input is tagged so it never counts as the user's.
    let (mut monitor, tx) = ChannelMonitor::new();
    start_monitor(tx).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mut xtest = XTestInput::new(X11::connect().unwrap()).unwrap();
    let esc = [
        PlannedEvent::KeyDown { key: "escape".into() },
        PlannedEvent::KeyUp { key: "escape".into() },
    ];
    xtest.post(&esc, Mode::Drive, None).unwrap();
    let mut seen = Vec::new();
    wait_for("the raw Escape", || {
        seen.extend(monitor.drain());
        seen.iter().any(|u| u.kind == UserEventKind::KeyDown { escape: true })
    });
    assert!(
        seen.iter().all(|u| u.tag == EVENT_TAG),
        "XTest input is tagged as the agent's: {seen:?}"
    );

    // 7. The whole client against the real brain (fake model), Private mode.
    if let Ok(python) = std::env::var("FREEFALL_PYTHON") {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let fixture = PathBuf::from(std::env::var_os("FREEFALL_FIXTURE_STATUS").unwrap());
        let data = fixture.parent().unwrap().join("brain");
        std::fs::create_dir_all(&data).unwrap();
        let mut brain = Command::new(python)
            .arg(root.join("clients/scripts/fake_brain.py"))
            .arg("--data-dir")
            .arg(&data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(brain.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().strip_prefix("PORT ").unwrap().to_string();
        let real = freefall_linux::real_backends(Mode::DryRun, Some("freefall-fixture")).unwrap_or_else(|err| {
            let x11 = X11::connect().unwrap().candidates(&ProcProbe);
            let atspi = DbusSource::connect().map(|mut d| d.app_names()).unwrap_or_default();
            panic!("{err}\nX11 candidates: {x11:?}\nAT-SPI apps: {atspi:?}")
        });
        assert_eq!(real.target, Some(target), "--private resolved to the fixture");
        let args = Args {
            brain: format!("ws://127.0.0.1:{port}/v1/session"),
            text: Some("show me a dry run".into()),
            mode: Mode::DryRun,
            private: Some("freefall-fixture".into()),
            fake: false,
            seconds: 20,
            ..Args::default()
        };
        assert!(real.monitor.is_some(), "the XInput2 monitor started");
        let monitor = freefall_linux::require_monitor(Mode::DryRun, real.monitor).unwrap();
        let hooks = RunHooks {
            target: real.target.unwrap_or(FAKE_TARGET),
            user_events: freefall_linux::user_monitor(monitor),
            launcher: None,
            ax_full_screen: false,
            // Xvfb: a virtual screen, nothing of this computer.
            consent: None,
            owner_token: None,
        };
        let out = runner::run_with(freefall_linux::CLIENT_NAME, &args, real.backends, hooks).unwrap();
        drop(brain.stdin.take());
        let _ = brain.wait();
        assert!(out[0].starts_with("session "), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("timed out")), "{out:?}");
    }
}

/// Drive mode through XTest on Xvfb: what the agent holds is tracked, left
/// out of the modifier check and let go of; Private mode refuses a click on
/// another app's window before anything is sent; the agent's own keys never
/// start push-to-talk.
#[test]
fn xvfb_drive() {
    if !enabled() {
        return;
    }
    let _one = XVFB.lock().unwrap_or_else(|p| p.into_inner());
    let target = binding("FREEFALL_FIXTURE_STATUS");
    let other = binding("FREEFALL_OTHER_STATUS");
    let x = X11::connect().unwrap();
    let (ptt_tx, ptt_rx) = channel();
    start_monitor(ptt_tx).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mut xtest = XTestInput::new(X11::connect().unwrap()).unwrap();
    const CTRL: u32 = 0xffe3;
    const A: u32 = 0x61;

    // 1. hold control, then press a: the agent's own ctrl does not count as
    //    the user's; release_all lets go of it.
    xtest
        .post(&[PlannedEvent::KeyDown { key: "control".into() }], Mode::Drive, None)
        .unwrap();
    assert!(x.keysym_down(CTRL).unwrap(), "ctrl is down on the server");
    assert_eq!(xtest.held(), ["control"]);
    let press_a = [
        PlannedEvent::KeyDown { key: "a".into() },
        PlannedEvent::KeyUp { key: "a".into() },
    ];
    xtest.post(&press_a, Mode::Drive, None).unwrap();
    assert!(!x.keysym_down(A).unwrap(), "a went up again");
    assert_eq!(xtest.held(), ["control"]);
    assert_eq!(xtest.release_all().unwrap(), ["control"]);
    assert!(!x.keysym_down(CTRL).unwrap(), "ctrl let go");
    assert!(xtest.held().is_empty());
    assert_eq!(xtest.release_all().unwrap(), Vec::<String>::new(), "nothing left");

    // The agent's Ctrl+Space (XTest) never starts push-to-talk.
    let chord = [
        PlannedEvent::KeyDown { key: "ctrl".into() },
        PlannedEvent::KeyDown { key: "space".into() },
        PlannedEvent::KeyUp { key: "space".into() },
        PlannedEvent::KeyUp { key: "ctrl".into() },
    ];
    xtest.post(&chord, Mode::Drive, None).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let signals: Vec<Signal> = ptt_rx.try_iter().collect();
    assert!(
        signals.iter().any(|s| matches!(s, Signal::User(_))),
        "the monitor saw the keys"
    );
    assert!(
        !signals.iter().any(|s| matches!(s, Signal::PttDown | Signal::PttUp)),
        "XTest keys never trigger push-to-talk: {signals:?}"
    );

    // 2. hold mouse, move, let go: the button goes back up where it went down.
    let empty = (1200.0, 700.0);
    let held_drag = [
        PlannedEvent::MouseMove { x: empty.0, y: empty.1 },
        PlannedEvent::MouseDown { button: Button::Left },
    ];
    xtest.post(&held_drag, Mode::Drive, None).unwrap();
    assert!(x.button_down(1).unwrap(), "left button held");
    assert_eq!(xtest.held(), ["mouse_left"]);
    xtest
        .post(&[PlannedEvent::MouseMove { x: 1100.0, y: 650.0 }], Mode::Drive, None)
        .unwrap();
    assert_eq!(x.pointer().unwrap(), (1100, 650));
    assert_eq!(xtest.let_go().unwrap(), ["mouse_left"]);
    assert!(!x.button_down(1).unwrap(), "left button let go");
    assert_eq!(x.pointer().unwrap(), (1200, 700), "released where it went down");
    assert!(xtest.held().is_empty());

    // 3. Private + Drive: a click on the other app's window is refused before
    //    anything is sent; a move onto the target's own window goes out.
    let windows = X11Capture::new(X11::connect().unwrap(), None).unwrap().windows();
    let rect = |owner| {
        windows
            .iter()
            .find(|w| w.owner == owner && w.on_screen)
            .unwrap_or_else(|| panic!("window of {owner:?} listed: {windows:?}"))
            .rect
    };
    let (t, o) = (rect(target), rect(other));
    // Inside the other window, and also inside the target's rect where they
    // overlap: the other app is stacked over it there.
    let on_other = (o[0] + 10.0, o[1] + 10.0);
    assert_eq!(x.owner_at(on_other.0, on_other.1, &ProcProbe), Some(other));
    let on_target = (t[0] + 10.0, t[1] + 10.0);
    assert_eq!(x.owner_at(on_target.0, on_target.1, &ProcProbe), Some(target));
    assert_eq!(
        x.owner_at(1200.0, 700.0, &ProcProbe),
        None,
        "the bare root has no owner"
    );
    let before = x.pointer().unwrap();
    let click = [
        PlannedEvent::MouseMove {
            x: on_other.0,
            y: on_other.1,
        },
        PlannedEvent::MouseDown { button: Button::Left },
        PlannedEvent::MouseUp { button: Button::Left },
    ];
    assert_eq!(
        xtest.post(&click, Mode::Drive, Some(target)),
        Err("off_target_window".into())
    );
    assert_eq!(x.pointer().unwrap(), before, "nothing was sent");
    assert_eq!(
        status("FREEFALL_OTHER_STATUS")["pressed"],
        0,
        "the other app was not touched"
    );
    xtest
        .post(
            &[PlannedEvent::MouseMove {
                x: on_target.0,
                y: on_target.1,
            }],
            Mode::Drive,
            Some(target),
        )
        .unwrap();
    assert_eq!(x.pointer().unwrap(), (on_target.0 as i16, on_target.1 as i16));
    // Keys need the target in front.
    let keys_ok = x.active_window_owner(&ProcProbe) == Some(target);
    let typed = xtest.post(&press_a, Mode::Drive, Some(target));
    if keys_ok {
        assert!(typed.is_ok(), "{typed:?}");
    } else {
        assert_eq!(typed, Err("off_target_window: the target app is not in front".into()));
    }

    // 4. Drop lets go of what is still held.
    xtest
        .post(&[PlannedEvent::KeyDown { key: "shift".into() }], Mode::Drive, None)
        .unwrap();
    assert!(x.keysym_down(0xffe1).unwrap());
    drop(xtest);
    assert!(!x.keysym_down(0xffe1).unwrap(), "drop let go of shift");
    // Leave the pointer on the bare root, off both fixtures.
    XTestInput::new(X11::connect().unwrap())
        .unwrap()
        .post(&[PlannedEvent::MouseMove { x: 1200.0, y: 700.0 }], Mode::Drive, None)
        .unwrap();
}

/// Private mode never shows another app's pixels, even while the pointer
/// makes the target repaint parts of itself (hover). Each round redirects
/// the target afresh, so its new pixmap is seeded from the screen with the
/// red window that overlaps it; only the target's own drawing may count.
#[test]
fn xvfb_private_hover_never_leaks() {
    if !enabled() {
        return;
    }
    let _one = XVFB.lock().unwrap_or_else(|p| p.into_inner());
    let target = binding("FREEFALL_FIXTURE_STATUS");
    let other = binding("FREEFALL_OTHER_STATUS");
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let listed = X11Capture::new(X11::connect().unwrap(), None).unwrap().windows();
    let rect = |owner| listed.iter().find(|w| w.owner == owner && w.on_screen).unwrap().rect;
    let (t, o) = (rect(target), rect(other));
    // Over the target's widgets (entries, button), over the overlap (the
    // other app is on top there) and back: every move repaints something.
    let mut path = Vec::new();
    for i in 0..12 {
        let f = i as f64 / 11.0;
        path.push((t[0] + 20.0 + f * (t[2] - 40.0), t[1] + 20.0 + f * (t[3] - 40.0)));
        path.push((o[0] + 10.0 + f * 40.0, o[1] + 10.0 + f * 40.0));
    }
    let rounds: usize = std::env::var("FREEFALL_HOVER_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(20);
    let mut xtest = XTestInput::new(X11::connect().unwrap()).unwrap();
    let (mut frames, mut red) = (0, 0);
    for round in 0..rounds {
        // Start over the target, so it is hovered while it is redirected.
        let (sx, sy) = path[(round * 2) % path.len()];
        xtest
            .post(&[PlannedEvent::MouseMove { x: sx, y: sy }], Mode::Drive, None)
            .unwrap();
        let mut private = X11Capture::new(X11::connect().unwrap(), Some(target)).unwrap();
        for (step, (px, py)) in path.iter().enumerate() {
            let windows = private.windows();
            if let Ok(plan) = plan_capture(&scope, bounds_of(&private), &windows)
                && let Ok((canvas, owner)) = private.grab_canvas(1, &plan)
            {
                assert_eq!(owner, Some(target));
                frames += 1;
                let n = canvas.rgb.chunks(3).filter(|p| is_red(p)).count();
                if n > 0 {
                    red += 1;
                    eprintln!("round {round} step {step}: {n} red pixels in a Private frame");
                }
            }
            xtest
                .post(&[PlannedEvent::MouseMove { x: *px, y: *py }], Mode::Drive, None)
                .unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    eprintln!("private hover: {frames} frames over {rounds} rounds, {red} with red");
    assert!(frames > 0, "the target was painted at least once");
    assert_eq!(red, 0, "another app's pixels showed in a Private frame");
    xtest
        .post(&[PlannedEvent::MouseMove { x: 1200.0, y: 700.0 }], Mode::Drive, None)
        .unwrap();
}

fn bounds_of(c: &X11Capture) -> [f64; 4] {
    c.display_bounds(1).unwrap()
}
