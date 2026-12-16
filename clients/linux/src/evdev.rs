//! Kernel input events from /dev/input, pure so they are tested on any OS.
//! The reader is in `evdev_monitor` (Linux only).
//!
//! The fallback stop monitor for Wayland compositors without the
//! GlobalShortcuts portal: Esc twice, user takeover (any real key, button,
//! wheel or pointer motion while the agent acts) and Ctrl+Space push-to-talk.
//! Only event types and the few codes below are looked at; nothing is logged.
//! Devices on `BUS_VIRTUAL` (uinput, the portal's virtual input) are never
//! opened, so the agent's own drive-mode input never reads as the user's.

use freefall_client_core::safety::{UserEvent, UserEventKind};

use crate::monitor::Signal;

/// `struct input_event` size: a `timeval` (two longs), then u16 type, u16
/// code, i32 value. 24 bytes with 64-bit longs, 16 with 32-bit.
pub const EVENT_SIZE_64: usize = 24;
pub const EVENT_SIZE_32: usize = 16;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const SYN_REPORT: u16 = 0;

pub const KEY_ESC: u16 = 1;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_A: u16 = 30;
pub const KEY_SPACE: u16 = 57;
pub const KEY_RIGHTCTRL: u16 = 97;
/// Codes from here on are buttons (mouse, joystick, touch, stylus).
pub const BTN_MISC: u16 = 0x100;
pub const BTN_LEFT: u16 = 0x110;
/// Codes from here on are keys again (KEY_OK and up).
pub const KEY_OK: u16 = 0x160;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;

/// `id/bustype` of uinput and other software devices.
pub const BUS_VIRTUAL: u16 = 0x06;

/// One `input_event`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawEvent {
    /// Seconds (the event's timeval).
    pub t: f64,
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// Whole events in `buf` (native byte order); a trailing partial record is
/// dropped. `size` is `EVENT_SIZE_64` or `EVENT_SIZE_32`.
pub fn parse_events(buf: &[u8], size: usize) -> Vec<RawEvent> {
    let half = size / 2 - 4; // bytes per timeval field
    buf.chunks_exact(size)
        .map(|c| {
            let long = |b: &[u8]| -> f64 {
                if half == 8 {
                    i64::from_ne_bytes(b.try_into().unwrap_or([0; 8])) as f64
                } else {
                    i32::from_ne_bytes(b.try_into().unwrap_or([0; 4])) as f64
                }
            };
            let tv = 2 * half;
            RawEvent {
                t: long(&c[..half]) + long(&c[half..tv]) / 1e6,
                kind: u16::from_ne_bytes([c[tv], c[tv + 1]]),
                code: u16::from_ne_bytes([c[tv + 2], c[tv + 3]]),
                value: i32::from_ne_bytes([c[tv + 4], c[tv + 5], c[tv + 6], c[tv + 7]]),
            }
        })
        .collect()
}

/// The event size for this build.
pub const fn native_event_size() -> usize {
    if cfg!(target_pointer_width = "64") {
        EVENT_SIZE_64
    } else {
        EVENT_SIZE_32
    }
}

/// A sysfs capability bitmap (`capabilities/key`): hex words, most
/// significant first, each `word_bits` wide (the kernel's long).
pub fn parse_bitmap(text: &str) -> Vec<u64> {
    let mut words: Vec<u64> = text
        .split_whitespace()
        .map(|w| u64::from_str_radix(w, 16).unwrap_or(0))
        .collect();
    words.reverse();
    words
}

pub fn has_bit(words: &[u64], bit: usize, word_bits: usize) -> bool {
    words
        .get(bit / word_bits)
        .is_some_and(|w| w >> (bit % word_bits) & 1 == 1)
}

/// What a device is good for, from sysfs (`id/bustype`, `capabilities/ev`,
/// `capabilities/key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRole {
    Keyboard,
    Pointer,
    Ignore,
}

pub fn device_role(bustype: &str, ev: &str, key: &str, word_bits: usize) -> DeviceRole {
    if u16::from_str_radix(bustype.trim(), 16).ok() == Some(BUS_VIRTUAL) {
        return DeviceRole::Ignore;
    }
    let ev = parse_bitmap(ev);
    if !has_bit(&ev, EV_KEY as usize, word_bits) {
        return DeviceRole::Ignore;
    }
    let key = parse_bitmap(key);
    let k = |c: u16| has_bit(&key, c as usize, word_bits);
    if k(KEY_ESC) && k(KEY_SPACE) && k(KEY_A) {
        DeviceRole::Keyboard
    } else if k(BTN_LEFT) {
        DeviceRole::Pointer
    } else {
        DeviceRole::Ignore
    }
}

/// Turns raw events from every opened device into monitor signals.
/// Key repeats are ignored (a held Esc is not Esc twice). Pointer motion is
/// one `MouseMove` per report, not per axis.
#[derive(Debug, Default)]
pub struct EvdevState {
    ctrl: [bool; 2],
    ptt: bool,
    moved: bool,
}

impl EvdevState {
    pub fn feed(&mut self, e: RawEvent) -> Vec<Signal> {
        let user = |kind| Signal::User(UserEvent { kind, tag: 0, t: e.t });
        let mut out = Vec::new();
        match (e.kind, e.code) {
            (EV_SYN, SYN_REPORT) if self.moved => {
                self.moved = false;
                out.push(user(UserEventKind::MouseMove));
            }
            (EV_REL, REL_X | REL_Y) if e.value != 0 => self.moved = true,
            (EV_REL, REL_WHEEL | REL_HWHEEL) if e.value != 0 => out.push(user(UserEventKind::Scroll)),
            (EV_KEY, code) if e.value == 0 || e.value == 1 => {
                let press = e.value == 1;
                let button = (BTN_MISC..KEY_OK).contains(&code);
                out.push(user(match (button, press) {
                    (true, true) => UserEventKind::MouseDown,
                    (true, false) => UserEventKind::MouseUp,
                    (false, true) => UserEventKind::KeyDown {
                        escape: code == KEY_ESC,
                    },
                    (false, false) => UserEventKind::KeyUp,
                }));
                match code {
                    KEY_LEFTCTRL => self.ctrl[0] = press,
                    KEY_RIGHTCTRL => self.ctrl[1] = press,
                    _ => {}
                }
                let ctrl = self.ctrl[0] || self.ctrl[1];
                if code == KEY_SPACE && press && ctrl && !self.ptt {
                    self.ptt = true;
                    out.push(Signal::PttDown);
                } else if self.ptt && ((code == KEY_SPACE && !press) || !ctrl) {
                    self.ptt = false;
                    out.push(Signal::PttUp);
                }
            }
            _ => {}
        }
        out
    }

    /// A device went away (or the reader stops): end a push-to-talk that
    /// can no longer see its key go up, so the mic never stays open.
    pub fn reset(&mut self) -> Vec<Signal> {
        self.ctrl = [false; 2];
        self.moved = false;
        if std::mem::take(&mut self.ptt) {
            vec![Signal::PttUp]
        } else {
            Vec::new()
        }
    }
}

/// Why the fallback monitor is (not) running, for the UI and the doctor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvdevStatus {
    /// Reading this many keyboards and pointers.
    Running { devices: usize },
    /// /dev/input is not readable: the user is not in the `input` group.
    NoAccess(String),
    /// Readable, but no real keyboard was found.
    NoKeyboard(String),
    /// Not on Linux.
    Unsupported(String),
}

impl EvdevStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, EvdevStatus::Running { .. })
    }
}

pub const NO_ACCESS_HINT: &str = "Esc twice and Ctrl+Space need to read /dev/input, which only members of the `input` group may do. \
     Add yourself (`sudo usermod -aG input $USER`, then log out and back in), or bind the stop and \
     push-to-talk commands (`freefall-linux --stop`, `--ptt-toggle`) to keys in your desktop's settings. \
     Note: members of `input` can read every keystroke.";

#[cfg(test)]
mod tests {
    use super::*;

    fn record(sec: i64, usec: i64, kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(sec.to_ne_bytes());
        b.extend(usec.to_ne_bytes());
        b.extend(kind.to_ne_bytes());
        b.extend(code.to_ne_bytes());
        b.extend(value.to_ne_bytes());
        b
    }

    fn ev(kind: u16, code: u16, value: i32) -> RawEvent {
        RawEvent {
            t: 1.0,
            kind,
            code,
            value,
        }
    }

    #[test]
    fn input_events_parse_in_both_widths() {
        let mut buf = record(10, 500_000, EV_KEY, KEY_ESC, 1);
        buf.extend(record(10, 600_000, EV_SYN, SYN_REPORT, 0));
        assert_eq!(buf.len(), 2 * EVENT_SIZE_64);
        buf.extend([0u8; 7]); // a partial record
        let e = parse_events(&buf, EVENT_SIZE_64);
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].kind, e[0].code, e[0].value), (EV_KEY, KEY_ESC, 1));
        assert!((e[0].t - 10.5).abs() < 1e-9);
        let mut b32 = Vec::new();
        b32.extend(3i32.to_ne_bytes());
        b32.extend(250_000i32.to_ne_bytes());
        b32.extend(EV_REL.to_ne_bytes());
        b32.extend(REL_WHEEL.to_ne_bytes());
        b32.extend((-1i32).to_ne_bytes());
        let e = parse_events(&b32, EVENT_SIZE_32);
        assert_eq!(
            e,
            vec![RawEvent {
                t: 3.25,
                kind: EV_REL,
                code: REL_WHEEL,
                value: -1
            }]
        );
        assert_eq!(native_event_size() % 8, 0);
    }

    #[test]
    fn devices_from_sysfs_capabilities() {
        // A USB keyboard: EV_SYN, EV_KEY, EV_MSC, EV_LED, EV_REP; keys 1..=127 or so.
        let kb_key = "1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe";
        assert_eq!(device_role("0003", "120013", kb_key, 64), DeviceRole::Keyboard);
        // The same keyboard made by uinput: never opened.
        assert_eq!(device_role("0006", "120013", kb_key, 64), DeviceRole::Ignore);
        // A mouse: EV_KEY and EV_REL, BTN_LEFT..BTN_TASK.
        let mouse_key = "ff0000 0 0 0 0";
        assert!(has_bit(&parse_bitmap(mouse_key), BTN_LEFT as usize, 64));
        assert_eq!(device_role("0003", "17", mouse_key, 64), DeviceRole::Pointer);
        // A power button: EV_KEY with KEY_POWER only.
        assert_eq!(device_role("0019", "3", "10000000000000 0", 64), DeviceRole::Ignore);
        // An audio jack: no EV_KEY.
        assert_eq!(device_role("0000", "21", "", 64), DeviceRole::Ignore);
        // 32-bit longs split the same bitmap into more words.
        assert!(has_bit(&parse_bitmap("1 0"), 32, 32));
        assert!(!has_bit(&parse_bitmap("1 0"), 32, 64));
        assert!(!has_bit(&[], 3, 64));
    }

    fn kinds(out: &[Signal]) -> Vec<String> {
        out.iter()
            .map(|s| match s {
                Signal::User(u) => format!("{:?}", u.kind),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn keys_buttons_wheel_and_motion() {
        let mut s = EvdevState::default();
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_ESC, 1))), ["KeyDown { escape: true }"]);
        assert!(
            s.feed(ev(EV_KEY, KEY_ESC, 2)).is_empty(),
            "a repeat is not a second Esc"
        );
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_ESC, 0))), ["KeyUp"]);
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_A, 1))), ["KeyDown { escape: false }"]);
        assert_eq!(kinds(&s.feed(ev(EV_KEY, BTN_LEFT, 1))), ["MouseDown"]);
        assert_eq!(kinds(&s.feed(ev(EV_KEY, BTN_LEFT, 0))), ["MouseUp"]);
        assert_eq!(kinds(&s.feed(ev(EV_REL, REL_WHEEL, -1))), ["Scroll"]);
        assert!(s.feed(ev(EV_REL, REL_X, 3)).is_empty());
        assert!(s.feed(ev(EV_REL, REL_Y, -2)).is_empty());
        assert_eq!(
            kinds(&s.feed(ev(EV_SYN, SYN_REPORT, 0))),
            ["MouseMove"],
            "one per report"
        );
        assert!(s.feed(ev(EV_SYN, SYN_REPORT, 0)).is_empty());
        assert!(s.feed(ev(0x04, 4, 7)).is_empty(), "EV_MSC scan codes are ignored");
    }

    #[test]
    fn esc_twice_reaches_the_arbiter() {
        use freefall_client_core::safety::{Decision, InputArbiter};
        let mut s = EvdevState::default();
        let mut a = InputArbiter::new();
        let mut kill = false;
        for (t, v) in [(1.0, 1), (1.05, 0), (1.2, 1)] {
            for sig in s.feed(RawEvent {
                t,
                kind: EV_KEY,
                code: KEY_ESC,
                value: v,
            }) {
                if let Signal::User(u) = sig {
                    kill |= a.observe(u, true) == Decision::KillAll;
                }
            }
        }
        assert!(kill);
    }

    #[test]
    fn ctrl_space_is_push_to_talk() {
        let mut s = EvdevState::default();
        assert!(!kinds(&s.feed(ev(EV_KEY, KEY_SPACE, 1))).contains(&"PttDown".to_string()));
        s.feed(ev(EV_KEY, KEY_SPACE, 0));
        s.feed(ev(EV_KEY, KEY_RIGHTCTRL, 1));
        assert_eq!(
            kinds(&s.feed(ev(EV_KEY, KEY_SPACE, 1))),
            ["KeyDown { escape: false }", "PttDown"]
        );
        assert!(s.feed(ev(EV_KEY, KEY_SPACE, 2)).is_empty(), "repeats keep talking");
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_SPACE, 0))), ["KeyUp", "PttUp"]);
        // Letting go of Ctrl first also ends it, once.
        s.feed(ev(EV_KEY, KEY_SPACE, 1));
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_RIGHTCTRL, 0))), ["KeyUp", "PttUp"]);
        assert_eq!(kinds(&s.feed(ev(EV_KEY, KEY_SPACE, 0))), ["KeyUp"]);
        // A vanished keyboard never leaves the mic open.
        s.feed(ev(EV_KEY, KEY_LEFTCTRL, 1));
        s.feed(ev(EV_KEY, KEY_SPACE, 1));
        assert_eq!(s.reset(), vec![Signal::PttUp]);
        assert!(s.reset().is_empty());
        assert!(EvdevStatus::Running { devices: 2 }.is_running());
        assert!(!EvdevStatus::NoAccess(NO_ACCESS_HINT.into()).is_running());
    }
}
