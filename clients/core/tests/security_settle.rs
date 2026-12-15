//! Security regressions for the frame a client sends after a batch acts
//! (core settle, `Session::capture_after_action`): the extra capture must
//! never outlive a stop, never follow a batch that posted nothing, and never
//! widen what a private session shows. Fake backends only; nothing on this
//! machine is captured or touched.

use std::time::Duration;

use freefall_client_core::fakes::{self, FakeHandles};
use freefall_client_core::privacy::{CaptureScope, TargetBinding};
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::{UserEvent, UserEventKind};
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const T: Duration = Duration::from_millis(200);

fn say(brain: &mut MemTransport, kind: &str, data: Value) {
    let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
    brain.send_text(env.to_string()).unwrap();
}

/// Every message kind the client sent until it went quiet.
fn drain(brain: &mut MemTransport) -> Vec<String> {
    let mut kinds = Vec::new();
    while let Some(m) = brain.recv(Duration::from_millis(20)).unwrap() {
        kinds.push(match m {
            Incoming::Text(t) => serde_json::from_str::<Value>(&t).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string(),
            Incoming::Binary(_) => "media".into(),
            Incoming::Closed => panic!("closed"),
        });
    }
    kinds
}

fn start(mode: Mode, private: bool) -> (Client<MemTransport>, MemTransport, FakeHandles) {
    let (client_end, mut brain) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    cfg.drive_consent = mode == Mode::Drive;
    if private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    }
    say(
        &mut brain,
        "session.created",
        json!({"session": "s_1", "brain": "freefall/0.2"}),
    );
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    assert!(c.capture_once().unwrap());
    drain(&mut brain);
    (c, brain, handles)
}

fn esc(t: f64) -> UserEvent {
    UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    }
}

#[test]
fn escape_twice_mid_batch_sends_no_frame_after_the_results() {
    // c1 acts, then the user presses Esc twice: the session is stopped and
    // must not capture the screen again for that batch.
    let (mut c, mut brain, _h) = start(Mode::Background, true);
    let mut polls = vec![vec![], vec![esc(1.0), esc(1.2)]].into_iter();
    c.set_user_monitor(Box::new(move || polls.next().unwrap_or_default()));
    let bg = |id: &str, n: u32| json!({"cmd_id": id, "line": format!("click {n} {n}"), "frame_seq": 1, "mode": "background"});
    let seq = c.frame_seq();
    say(
        &mut brain,
        "computer.commands",
        json!({"cmds": [bg("c1", 10), bg("c2", 20)]}),
    );
    c.pump(T).unwrap();
    assert!(c.stopped());
    assert_eq!(drain(&mut brain), ["computer.input.nack", "computer.command.results"]);
    assert_eq!(c.frame_seq(), seq, "no capture after a stop");
}

#[test]
fn guide_mode_never_sends_an_after_action_frame() {
    let (mut c, mut brain, _h) = start(Mode::Guide, false);
    let seq = c.frame_seq();
    say(
        &mut brain,
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"}]}),
    );
    c.pump(T).unwrap();
    assert_eq!(drain(&mut brain), ["computer.command.results"]);
    assert_eq!(c.frame_seq(), seq);
}

#[test]
fn a_batch_that_failed_everywhere_sends_no_frame() {
    // Nothing posted (every command refused): nothing changed on screen,
    // so there is nothing new to show.
    let (mut c, mut brain, _h) = start(Mode::Background, true);
    let seq = c.frame_seq();
    say(
        &mut brain,
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "open \"Notepad\"", "frame_seq": 1, "mode": "background"}]}),
    );
    c.pump(T).unwrap();
    assert_eq!(drain(&mut brain), ["computer.command.results"]);
    assert_eq!(c.frame_seq(), seq);
}

#[test]
fn a_private_session_sends_its_after_action_frame_for_the_target_only() {
    // The extra frame goes through the same capture path as every other
    // frame, so a private session stays scoped to the bound app.
    let (mut c, mut brain, _h) = start(Mode::Background, true);
    let seq = c.frame_seq();
    say(
        &mut brain,
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]}),
    );
    c.pump(T).unwrap();
    let mut meta = None;
    let mut kinds = Vec::new();
    while let Some(m) = brain.recv(Duration::from_millis(20)).unwrap() {
        match m {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                let k = v["type"].as_str().unwrap().to_string();
                if k == "media.frame.meta" {
                    meta = Some(v["data"].clone());
                }
                kinds.push(k);
            }
            Incoming::Binary(_) => kinds.push("media".into()),
            Incoming::Closed => panic!("closed"),
        }
    }
    assert_eq!(
        kinds,
        ["computer.command.results", "media", "media.frame.meta", "ax.elements"]
    );
    assert_eq!(c.frame_seq(), seq + 1);
    // Cropped to the bound window, as every other private frame.
    let meta = meta.unwrap();
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]), "{meta}");
    assert_eq!(meta["windows"], json!(1));
}

#[test]
fn a_reused_pid_blocks_the_after_action_frame() {
    // The target quit and its pid now names another process: the settled
    // frame must not show that process.
    let (mut c, mut brain, h) = start(Mode::Background, true);
    let seq = c.frame_seq();
    say(
        &mut brain,
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]}),
    );
    h.alive.borrow_mut().insert(APP.pid, 999);
    let _ = c.pump(T);
    let kinds = drain(&mut brain);
    assert!(!kinds.iter().any(|k| k == "media"), "{kinds:?}");
    assert_eq!(c.frame_seq(), seq);
}
