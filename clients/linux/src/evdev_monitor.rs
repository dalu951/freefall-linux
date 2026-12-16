//! The /dev/input fallback stop monitor (Linux only): for Wayland
//! compositors without the GlobalShortcuts portal. Read-only and
//! non-blocking; never grabs a device, so the user's input still reaches
//! their apps. The rules are in `evdev` (pure, tested on any OS).
//!
//! Without read access to /dev/input (the user is not in the `input`
//! group) it does not start and says why; it never asks for root.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::evdev::{self, DeviceRole, EvdevState, EvdevStatus};
use crate::monitor::Signal;

/// `O_NONBLOCK` (asm-generic; the few architectures that differ are listed).
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const O_NONBLOCK: i32 = 0x80;
#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const O_NONBLOCK: i32 = 0x4000;
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
const O_NONBLOCK: i32 = 0o4000;

const WORD_BITS: usize = usize::BITS as usize;
/// Nothing to read: wait this long before trying again.
const IDLE: Duration = Duration::from_millis(10);
/// Look for plugged-in keyboards this often.
const RESCAN: Duration = Duration::from_secs(2);

fn sys_read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap_or_default()
}

/// Every event node with a real keyboard or pointer behind it.
fn candidates() -> Vec<(PathBuf, DeviceRole)> {
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, DeviceRole)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("event") {
                return None;
            }
            let dev = e.path().join("device");
            let role = evdev::device_role(
                &sys_read(&dev, "id/bustype"),
                &sys_read(&dev, "capabilities/ev"),
                &sys_read(&dev, "capabilities/key"),
                WORD_BITS,
            );
            (role != DeviceRole::Ignore).then(|| (Path::new("/dev/input").join(name), role))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn open(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(path)
}

/// Opens what it can; the status says why nothing opened.
fn open_all(known: &[PathBuf]) -> (Vec<(PathBuf, File)>, Option<EvdevStatus>) {
    let found = candidates();
    let mut opened = Vec::new();
    let mut denied = false;
    for (path, _) in found.iter().filter(|(p, _)| !known.contains(p)) {
        match open(path) {
            Ok(f) => opened.push((path.clone(), f)),
            Err(err) if err.kind() == ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    let has_keyboard = found.iter().any(|(_, r)| *r == DeviceRole::Keyboard);
    let status = if !has_keyboard {
        Some(EvdevStatus::NoKeyboard("no keyboard found under /dev/input".into()))
    } else if denied && opened.is_empty() && known.is_empty() {
        Some(EvdevStatus::NoAccess(evdev::NO_ACCESS_HINT.into()))
    } else {
        None
    };
    (opened, status)
}

/// Whether the fallback could run, without starting it (for the doctor).
pub fn probe() -> EvdevStatus {
    match open_all(&[]) {
        (_, Some(status)) => status,
        (opened, None) => EvdevStatus::Running { devices: opened.len() },
    }
}

/// Start reading on its own thread. Not running is a status, not an error:
/// the caller falls back to `require_monitor` refusing acting modes.
pub fn start(tx: Sender<Signal>) -> EvdevStatus {
    let (devices, status) = open_all(&[]);
    if let Some(status) = status {
        return status;
    }
    if devices.is_empty() {
        return EvdevStatus::NoAccess(evdev::NO_ACCESS_HINT.into());
    }
    let n = devices.len();
    let spawned = std::thread::Builder::new()
        .name("freefall-evdev".into())
        .spawn(move || run(devices, tx));
    match spawned {
        Ok(_) => EvdevStatus::Running { devices: n },
        Err(err) => EvdevStatus::Unsupported(format!("evdev thread: {err}")),
    }
}

fn run(mut devices: Vec<(PathBuf, File)>, tx: Sender<Signal>) {
    let size = evdev::native_event_size();
    let mut buf = vec![0u8; size * 64];
    let mut state = EvdevState::default();
    let mut last_scan = Instant::now();
    loop {
        let mut idle = true;
        let mut lost = false;
        let mut hung_up = false;
        devices.retain_mut(|(_, f)| {
            loop {
                match f.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(n) => {
                        idle = false;
                        for e in evdev::parse_events(&buf[..n], size) {
                            for s in state.feed(e) {
                                if tx.send(s).is_err() {
                                    hung_up = true;
                                    return false;
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    // ENODEV: unplugged.
                    Err(_) => {
                        lost = true;
                        return false;
                    }
                }
            }
        });
        if hung_up {
            return;
        }
        if lost {
            for s in state.reset() {
                if tx.send(s).is_err() {
                    return;
                }
            }
        }
        if last_scan.elapsed() >= RESCAN {
            last_scan = Instant::now();
            let known: Vec<PathBuf> = devices.iter().map(|(p, _)| p.clone()).collect();
            devices.extend(open_all(&known).0);
        }
        // Every keyboard and pointer is gone: the thread ends, and the
        // session reads its hang-up as a stop (no way left to stop the agent).
        if devices.is_empty() {
            return;
        }
        if idle {
            std::thread::sleep(IDLE);
        }
    }
}
