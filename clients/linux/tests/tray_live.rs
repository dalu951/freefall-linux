//! The tray on the real session bus. Skipped unless FREEFALL_TRAY_LIVE=1, so
//! CI stays offline; compiled only on Linux. With a StatusNotifierWatcher
//! running (KDE, COSMIC, Waybar, GNOME + AppIndicator) the icon shows for a
//! few seconds, walks through every state, and one notification appears.
//!
//! FREEFALL_TRAY_LIVE=1 cargo test -p freefall-linux --test tray_live -- --nocapture

#![cfg(target_os = "linux")]

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use freefall_client_core::protocol::Mode;
use freefall_linux::tray::{MenuView, Notification, TrayState, Urgency};
use freefall_linux::tray_dbus::{Tray, TrayStatus};

#[test]
fn tray_on_the_session_bus() {
    if std::env::var("FREEFALL_TRAY_LIVE").as_deref() != Ok("1") {
        eprintln!("skipped: set FREEFALL_TRAY_LIVE=1");
        return;
    }
    let (tx, rx) = channel();
    let tray = Tray::spawn(tx, TrayState::Idle, MenuView::default());
    let start = Instant::now();
    while tray.status() == TrayStatus::Starting && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = tray.status();
    eprintln!("tray status: {status:?}");
    assert!(
        matches!(status, TrayStatus::Registered | TrayStatus::NoWatcher),
        "{status:?}"
    );

    for state in TrayState::ALL {
        tray.set_state(state);
        std::thread::sleep(Duration::from_millis(600));
    }
    tray.set_view(MenuView {
        mode: Mode::Guide,
        window_visible: true,
    });
    tray.notify(Notification::new("Tray test", "Freefall tray live test.", Urgency::Low));
    let wait = std::env::var("FREEFALL_TRAY_LIVE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let deadline = Instant::now() + Duration::from_secs(wait);
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            eprintln!("tray event: {ev:?}");
        }
    }
    drop(tray);
}
