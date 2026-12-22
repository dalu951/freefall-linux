//! Planned events to Linux input operations, and the background-mode rule.
//!
//! Background mode never touches the pointer or the keyboard: on Linux it
//! acts only through AT-SPI on the bound target's elements (`press #N`,
//! `type #N`, `focus #N`), so coordinate input is refused there. Drive mode
//! posts system input through XTest (X11) or the RemoteDesktop portal
//! (Wayland); both use the operations below.

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

use crate::keysyms;

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Absolute pointer position in global points (X11 root pixels).
    Motion {
        x: f64,
        y: f64,
    },
    Button {
        button: Button,
        press: bool,
    },
    /// X button 4 to 7, `count` clicks.
    Scroll {
        x_button: u8,
        count: u32,
    },
    Key {
        keysym: u32,
        press: bool,
    },
    Sleep {
        ms: u64,
    },
}

pub fn ops(events: &[PlannedEvent]) -> Result<Vec<Op>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => out.push(Op::Motion { x: *x, y: *y }),
            PlannedEvent::MouseDown { button } => out.push(Op::Button {
                button: *button,
                press: true,
            }),
            PlannedEvent::MouseUp { button } => out.push(Op::Button {
                button: *button,
                press: false,
            }),
            PlannedEvent::Scroll { dx, dy } => {
                for (b, n) in keysyms::scroll_buttons(*dx, *dy) {
                    out.push(Op::Scroll { x_button: b, count: n });
                }
            }
            PlannedEvent::KeyDown { key } => out.push(Op::Key {
                keysym: keysyms::keysym(key)?,
                press: true,
            }),
            PlannedEvent::KeyUp { key } => out.push(Op::Key {
                keysym: keysyms::keysym(key)?,
                press: false,
            }),
            PlannedEvent::Unicode { text } => {
                for c in text.chars() {
                    let keysym = keysyms::char_keysym(c).ok_or("bad_command: control character in text")?;
                    out.push(Op::Key { keysym, press: true });
                    out.push(Op::Key { keysym, press: false });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Op::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

/// Drive mode never starts while the user holds Shift, Ctrl, Alt or Super:
/// plain agent input would combine with it into another shortcut.
/// `is_down` answers for a modifier keysym from the server's key state, which
/// also shows keys the agent injected; `agent_holds` are those
/// ([`keysyms::held_modifier_keysyms`]) and are left out.
pub fn modifier_guard(is_down: &dyn Fn(u32) -> bool, agent_holds: &[u32]) -> Result<(), String> {
    if keysyms::MODIFIERS
        .iter()
        .any(|sym| !agent_holds.contains(sym) && is_down(*sym))
    {
        return Err("bad_command: release Shift, Ctrl, Alt and Super before Freefall types".into());
    }
    Ok(())
}

/// Private mode in drive: every point the pointer moves to, presses or
/// scrolls at must be on the bound app's own window (`on_target`), and keys
/// go out only while that app is in front (`keys_on_target`). Checked for
/// the whole batch before anything is sent. Releasing (key up, button up)
/// is always allowed. `cursor` is where the pointer is now.
pub fn require_on_target(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    on_target: &dyn Fn(f64, f64) -> bool,
    keys_on_target: bool,
) -> Result<(), String> {
    let mut at = cursor;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if !on_target(*x, *y) {
                    return Err("off_target_window".into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } if !on_target(at.0, at.1) => {
                return Err("off_target_window".into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !keys_on_target => {
                return Err("off_target_window: the target app is not in front".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Drive mode, pure. Turns every event into ops first (an unknown key or a
/// control character refuses the whole batch before anything is sent), then
/// emits them one by one and sleeps where the plan waits. `held` follows each
/// event whose ops all went out. When an op fails part way, it lets go of
/// everything: first a key left down in the middle of the failing event (a
/// typed character), then what the agent holds, as a stop does
/// (`Held::let_go_events`: a held button goes back to where it went down).
/// Release errors are ignored (best effort); the first error is returned.
pub fn drive_events(
    events: &[PlannedEvent],
    held: &mut Held,
    emit_op: &mut dyn FnMut(&Op) -> Result<(), String>,
    sleep: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let per_event: Vec<Vec<Op>> = events
        .iter()
        .map(|e| ops(std::slice::from_ref(e)))
        .collect::<Result<_, _>>()?;
    for (e, event_ops) in events.iter().zip(&per_event) {
        let mut down: Vec<Op> = Vec::new();
        for op in event_ops {
            if let Op::Sleep { ms } = op {
                sleep(*ms);
                continue;
            }
            if let Err(err) = emit_op(op) {
                let mut release: Vec<Op> = down.into_iter().rev().collect();
                release.extend(ops(&held.let_go_events()).unwrap_or_default());
                held.clear();
                for r in &release {
                    let _ = emit_op(r);
                }
                return Err(format!("input: {err}; held keys and buttons released"));
            }
            track_down(&mut down, op);
        }
        held.apply(e);
    }
    Ok(())
}

/// Within one event: the ups still owed for keys and buttons it put down.
fn track_down(down: &mut Vec<Op>, op: &Op) {
    match op {
        Op::Key { keysym, press: true } => down.push(Op::Key {
            keysym: *keysym,
            press: false,
        }),
        Op::Key { keysym, press: false } => down.retain(|d| {
            *d != Op::Key {
                keysym: *keysym,
                press: false,
            }
        }),
        Op::Button { button, press: true } => down.push(Op::Button {
            button: *button,
            press: false,
        }),
        Op::Button { button, press: false } => down.retain(|d| {
            *d != Op::Button {
                button: *button,
                press: false,
            }
        }),
        _ => {}
    }
}

pub const BACKGROUND_REFUSAL: &str = "bad_command: background mode on Linux acts on elements only (press #N, type #N, focus #N); pointer and keys need drive mode";

/// Background and dry-run input: posts nothing. Drive mode gets a real backend.
pub struct ElementsOnly;

impl Input for ElementsOnly {
    fn name(&self) -> &'static str {
        "at-spi"
    }
    fn post(
        &mut self,
        _events: &[PlannedEvent],
        mode: Mode,
        _target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        match mode {
            Mode::Background => Err(BACKGROUND_REFUSAL.into()),
            Mode::Drive => Err("bad_command: drive mode was not set up for this session".into()),
            Mode::DryRun | Mode::Guide => Err("bad_command: this mode posts nothing".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_commands_keep_the_page_direction() {
        // Public #322: `scroll X Y DX DY` is in screenshot pixels, DY > 0
        // down. 120 px (the brain's NOTCH_PX) are one click.
        use freefall_client_core::lines::parse;
        use freefall_client_core::plan::{Mapping, plan};

        let map = Mapping {
            region: [0.0, 0.0, 128.0, 96.0],
            frame: [128, 96],
        };
        let scroll = |s: &str| ops(&plan(&parse(s).unwrap(), &map).unwrap()).unwrap();
        assert_eq!(
            scroll("scroll 64 48 0 360")[1..],
            [Op::Scroll { x_button: 5, count: 3 }]
        );
        assert_eq!(
            scroll("scroll 64 48 80 -120")[1..],
            [
                Op::Scroll { x_button: 4, count: 1 },
                Op::Scroll { x_button: 7, count: 1 },
            ]
        );
        assert_eq!(scroll("scroll 64 48 0 3")[1..], [Op::Scroll { x_button: 5, count: 1 }]);
        assert_eq!(
            scroll("scroll 64 48 -80000 0")[1..],
            [Op::Scroll {
                x_button: 6,
                count: 100
            }]
        );
    }

    #[test]
    fn events_to_ops() {
        let ev = vec![
            PlannedEvent::MouseMove { x: 10.5, y: 20.5 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Scroll { dx: 0, dy: -6 },
            PlannedEvent::KeyDown { key: "ctrl".into() },
            PlannedEvent::KeyUp { key: "ctrl".into() },
            PlannedEvent::Unicode { text: "é\n".into() },
            PlannedEvent::Sleep { ms: 5 },
        ];
        let o = ops(&ev).unwrap();
        assert_eq!(o[0], Op::Motion { x: 10.5, y: 20.5 });
        assert_eq!(o[3], Op::Scroll { x_button: 5, count: 2 });
        assert_eq!(
            o[4],
            Op::Key {
                keysym: 0xffe3,
                press: true
            }
        );
        assert_eq!(
            &o[6..10],
            &[
                Op::Key {
                    keysym: 0xe9,
                    press: true
                },
                Op::Key {
                    keysym: 0xe9,
                    press: false
                },
                Op::Key {
                    keysym: 0xff0d,
                    press: true
                },
                Op::Key {
                    keysym: 0xff0d,
                    press: false
                },
            ]
        );
        assert!(ops(&[PlannedEvent::KeyDown { key: "hyper".into() }]).is_err());
        assert!(ops(&[PlannedEvent::Unicode { text: "\u{7}".into() }]).is_err());
    }

    #[test]
    fn background_never_posts_coordinates() {
        let mut i = ElementsOnly;
        let r = i.post(&[PlannedEvent::MouseMove { x: 1.0, y: 1.0 }], Mode::Background, None);
        assert_eq!(r, Err(BACKGROUND_REFUSAL.into()));
        assert!(i.post(&[], Mode::Guide, None).is_err());
    }

    #[test]
    fn modifier_guard_refuses_while_the_user_holds_one() {
        assert!(modifier_guard(&|_| false, &[]).is_ok());
        for sym in keysyms::MODIFIERS {
            assert!(modifier_guard(&|s| s == sym, &[]).is_err(), "{sym:#x} held");
        }
        assert!(
            modifier_guard(&|s| s == 0x61, &[]).is_ok(),
            "a letter is not a modifier"
        );
        assert!(
            modifier_guard(&|s| s == 0xffe5, &[]).is_ok(),
            "caps lock is not a modifier"
        );
    }

    #[test]
    fn keys_the_agent_holds_are_left_out_of_the_guard() {
        // `hold control` went out: the server now reports left ctrl down.
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "control".into() });
        let agent = keysyms::held_modifier_keysyms(&held);
        assert_eq!(agent, vec![0xffe3]);
        assert!(modifier_guard(&|s| s == 0xffe3, &agent).is_ok());
        // The user holding the other ctrl, or shift, still blocks.
        assert!(modifier_guard(&|s| s == 0xffe3 || s == 0xffe4, &agent).is_err());
        assert!(modifier_guard(&|s| s == 0xffe3 || s == 0xffe1, &agent).is_err());
    }

    #[test]
    fn private_mode_drive_stays_on_the_target() {
        let on = |x: f64, _y: f64| x < 500.0; // the target's window covers x < 500
        let click = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert!(require_on_target(&click(100.0), (900.0, 0.0), &on, true).is_ok());
        assert_eq!(
            require_on_target(&click(800.0), (100.0, 0.0), &on, true),
            Err("off_target_window".into())
        );
        // A press or scroll where the pointer already is: checked at the cursor.
        let press = [PlannedEvent::MouseDown { button: Button::Left }];
        assert!(require_on_target(&press, (900.0, 0.0), &on, true).is_err());
        assert!(require_on_target(&press, (100.0, 0.0), &on, true).is_ok());
        let scroll = [PlannedEvent::Scroll { dx: 0, dy: 1 }];
        assert!(require_on_target(&scroll, (100.0, 0.0), &on, true).is_ok());
        assert!(require_on_target(&scroll, (900.0, 0.0), &on, true).is_err());
        // A drag that leaves the window is refused as a whole.
        let drag = [
            PlannedEvent::MouseMove { x: 100.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 700.0, y: 10.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert!(require_on_target(&drag, (0.0, 0.0), &on, true).is_err());
        // Keys only while the target is in front; letting go and waiting always work.
        for typing in [
            PlannedEvent::Unicode { text: "hi".into() },
            PlannedEvent::KeyDown { key: "a".into() },
        ] {
            assert_eq!(
                require_on_target(std::slice::from_ref(&typing), (0.0, 0.0), &on, false),
                Err("off_target_window: the target app is not in front".into())
            );
            assert!(require_on_target(&[typing], (0.0, 0.0), &on, true).is_ok());
        }
        let let_go = [
            PlannedEvent::KeyUp { key: "control".into() },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Sleep { ms: 5 },
        ];
        assert!(require_on_target(&let_go, (900.0, 0.0), &on, false).is_ok());
        assert!(require_on_target(&[], (900.0, 0.0), &on, false).is_ok());
    }

    fn key(keysym: u32, press: bool) -> Op {
        Op::Key { keysym, press }
    }

    #[test]
    fn drive_tracks_holds_and_sleeps_in_order() {
        let mut held = Held::default();
        let mut log: Vec<String> = Vec::new();
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Sleep { ms: 5 },
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        let log_cell = std::cell::RefCell::new(&mut log);
        drive_events(
            &events,
            &mut held,
            &mut |op| {
                log_cell.borrow_mut().push(format!("{op:?}"));
                Ok(())
            },
            &mut |ms| log_cell.borrow_mut().push(format!("sleep {ms}")),
        )
        .unwrap();
        assert_eq!(
            log,
            vec![
                format!("{:?}", key(0xffe3, true)),
                "sleep 5".to_string(),
                format!("{:?}", Op::Motion { x: 10.0, y: 10.0 }),
                format!(
                    "{:?}",
                    Op::Button {
                        button: Button::Left,
                        press: true
                    }
                ),
            ]
        );
        assert_eq!(held.names(), ["control", "mouse_left"]);
        // A later batch that lets go empties it.
        drive_events(
            &[
                PlannedEvent::MouseUp { button: Button::Left },
                PlannedEvent::KeyUp { key: "control".into() },
            ],
            &mut held,
            &mut |_| Ok(()),
            &mut |_| {},
        )
        .unwrap();
        assert!(held.is_empty());
    }

    #[test]
    fn a_bad_event_refuses_the_batch_before_anything_is_sent() {
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "shift".into() });
        let mut calls = 0;
        let mut sleeps = 0;
        for bad in [
            PlannedEvent::KeyDown { key: "hyper".into() },
            PlannedEvent::Unicode { text: "a\u{7}".into() },
        ] {
            let r = drive_events(
                &[
                    PlannedEvent::KeyDown { key: "control".into() },
                    PlannedEvent::Sleep { ms: 1 },
                    bad,
                ],
                &mut held,
                &mut |_| {
                    calls += 1;
                    Ok(())
                },
                &mut |_| sleeps += 1,
            );
            assert!(r.is_err());
        }
        assert_eq!((calls, sleeps), (0, 0));
        assert_eq!(held.names(), ["shift"], "nothing changed");
    }

    #[test]
    fn a_failed_op_releases_the_half_typed_key_and_everything_held() {
        let mut held = Held::default();
        // From an earlier post: shift held, a drag started at (5, 5).
        for e in [
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::MouseMove { x: 5.0, y: 5.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 50.0, y: 50.0 },
        ] {
            held.apply(&e);
        }
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Unicode { text: "ab".into() },
            PlannedEvent::KeyDown { key: "alt".into() },
        ];
        let mut sent: Vec<Op> = Vec::new();
        // ctrl down, a down, a up, b down go out; b up fails.
        let r = drive_events(
            &events,
            &mut held,
            &mut |op| {
                if sent.len() == 4 {
                    sent.push(op.clone());
                    return Err("XTest refused".into());
                }
                sent.push(op.clone());
                Ok(())
            },
            &mut |_| {},
        );
        let err = r.unwrap_err();
        assert!(err.contains("XTest refused") && err.contains("released"), "{err}");
        assert!(held.is_empty());
        assert_eq!(
            sent[5..],
            [
                key(0x62, false),
                Op::Motion { x: 5.0, y: 5.0 },
                Op::Button {
                    button: Button::Left,
                    press: false
                },
                key(0xffe3, false),
                key(0xffe1, false),
            ],
            "the half-typed 'b', the button back where it went down, then ctrl and shift in reverse order"
        );
        assert!(!sent.contains(&key(0xffe9, true)), "nothing after the failure is sent");
    }

    #[test]
    fn release_errors_do_not_stop_the_release() {
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "shift".into() });
        held.apply(&PlannedEvent::KeyDown { key: "control".into() });
        let mut tried: Vec<Op> = Vec::new();
        // The portal session is gone: every op fails.
        let r = drive_events(
            &[PlannedEvent::KeyDown { key: "a".into() }],
            &mut held,
            &mut |op| {
                tried.push(op.clone());
                Err("session closed".into())
            },
            &mut |_| {},
        );
        assert!(r.unwrap_err().starts_with("input: session closed"));
        assert_eq!(
            tried,
            vec![key(0x61, true), key(0xffe3, false), key(0xffe1, false)],
            "the failed 'a' is not owed an up; every release is still tried"
        );
        assert!(held.is_empty());
    }
}
