//! The optional v1 parts of a session against a scripted brain in memory:
//! held confirmations (`ConfirmPolicy::Ask`), revoking drive consent, push-to-
//! talk audio, Live and the agent's voice, the launcher, tasks and companion
//! events. Fake OS backends only: nothing on this machine is touched.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use freefall_client_core::backend::Launcher;
use freefall_client_core::fakes::{self, FakeHandles};
use freefall_client_core::media::{self, MediaKind};
use freefall_client_core::privacy::{CaptureScope, TargetBinding};
use freefall_client_core::protocol::*;
use freefall_client_core::safety::{ConfirmPolicy, Decision, UserEvent, UserEventKind};
use freefall_client_core::session::VOICE_OUT_QUEUE;
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    fn next(&mut self) -> Incoming {
        self.0.recv(T).unwrap().expect("client sent nothing")
    }
    fn expect(&mut self, kind: &str) -> Value {
        match self.next() {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                assert_eq!(v["type"], json!(kind), "{v}");
                v["data"].clone()
            }
            other => panic!("expected {kind}, got {other:?}"),
        }
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session_with(
    cfg: impl FnOnce(&mut ClientConfig),
    created: Value,
) -> (Client<MemTransport>, Brain, FakeHandles, Value) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(Some(APP));
    let mut c = ClientConfig::new("freefall-test/0.1");
    cfg(&mut c);
    let mut brain = Brain(brain_end);
    brain.say("session.created", created);
    let mut client = Client::new(c, client_end, backends);
    client.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    (client, brain, handles, create)
}

fn session(cfg: impl FnOnce(&mut ClientConfig)) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (c, b, h, _) = session_with(cfg, json!({"session": "s_1", "brain": "freefall/0.2"}));
    (c, b, h)
}

fn confirm(brain: &mut Brain, c: &mut Client<MemTransport>, id: &str, countdown: f64) {
    brain.say(
        "confirm.request",
        json!({"confirm_id": id, "summary": "send it", "countdown_s": countdown}),
    );
    c.pump(T).unwrap();
}

fn esc(t: f64) -> UserEvent {
    UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    }
}

#[test]
fn ask_holds_the_confirmation_until_the_user_answers() {
    let (mut c, mut brain, _) = session(|cfg| cfg.confirm = ConfirmPolicy::Ask);
    confirm(&mut brain, &mut c, "k1", 10.0);
    assert!(brain.idle(), "nothing is answered before the user");
    assert_eq!(c.pending_confirm().unwrap().confirm_id, "k1");
    assert!(c.reply_confirm("other", true).is_err());
    c.reply_confirm("k1", true).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": true})
    );
    assert!(c.pending_confirm().is_none());
    assert!(c.reply_confirm("k1", true).is_err(), "answered once");

    // A newer request denies the older one.
    confirm(&mut brain, &mut c, "k2", 10.0);
    confirm(&mut brain, &mut c, "k3", 10.0);
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k2", "approved": false})
    );
    assert_eq!(c.pending_confirm().unwrap().confirm_id, "k3");
}

#[test]
fn ask_denies_on_timeout_and_on_stop() {
    let (mut c, mut brain, _) = session(|cfg| cfg.confirm = ConfirmPolicy::Ask);
    // No countdown: denied at the next pump, and a late yes is an error.
    confirm(&mut brain, &mut c, "k1", 0.0);
    c.pump(Duration::from_millis(1)).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": false})
    );
    assert!(c.reply_confirm("k1", true).is_err());

    confirm(&mut brain, &mut c, "k2", 10.0);
    c.on_user_event(esc(1.0)).unwrap();
    assert_eq!(c.on_user_event(esc(1.2)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k2", "approved": false})
    );
    assert!(c.pending_confirm().is_none());
    // Stopped: a new request is denied at once, never held.
    confirm(&mut brain, &mut c, "k3", 10.0);
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(false));
    assert!(c.pending_confirm().is_none());
}

#[test]
fn stop_denies_and_ends_live() {
    let (mut c, mut brain, _) = session(|cfg| {
        cfg.confirm = ConfirmPolicy::Ask;
        cfg.live = true;
    });
    c.start_live(false).unwrap();
    assert_eq!(brain.expect("live.start"), json!({}));
    confirm(&mut brain, &mut c, "k1", 10.0);
    c.stop().unwrap();
    assert!(c.stopped());
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(false));
    assert_eq!(brain.expect("live.stop"), json!({}));
    assert!(!c.live());
    assert!(c.start_live(false).is_err());
    assert!(c.send_audio_chunk(&[1, 2]).is_err());
}

#[test]
fn revoke_drops_to_dry_run_and_lets_go() {
    let (mut c, mut brain, h) = session(|cfg| {
        cfg.mode = Mode::Drive;
        cfg.drive_consent = true;
        cfg.confirm = ConfirmPolicy::Ask;
        cfg.scope = CaptureScope::FullScreen { display: 1 };
    });
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "hold control", "frame_seq": 1, "mode": "drive"}]}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("computer.command.results")["results"][0]["ok"],
        json!(true)
    );
    while !brain.idle() {}
    c.send_state(vec!["control".into()], Point { x: 5.0, y: 6.0 }, None)
        .unwrap();
    assert_eq!(brain.expect("client.state")["drive_consent"], json!(true));
    confirm(&mut brain, &mut c, "k1", 10.0);

    assert_eq!(c.revoke_drive_consent().unwrap(), ["control"]);
    assert!(h.held.borrow().is_empty());
    assert_eq!((c.cfg.mode, c.cfg.drive_consent), (Mode::DryRun, false));
    assert_eq!(brain.expect("confirm.reply")["approved"], json!(false));
    assert_eq!(
        brain.expect("client.state"),
        json!({"held": [], "frontmost_app": null, "pointer": {"x": 5.0, "y": 6.0}, "drive_consent": false})
    );
    // Later drive commands are refused, and nothing more is posted.
    let posted = h.posted.borrow().len();
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c2", "line": "press a", "frame_seq": 1, "mode": "drive"}]}),
    );
    c.pump(T).unwrap();
    let r = brain.expect("computer.command.results");
    assert_eq!(r["results"][0]["ok"], json!(false));
    assert_eq!(h.posted.borrow().len(), posted);
}

#[test]
fn audio_chunks_and_end() {
    let (mut c, mut brain, _) = session(|_| {});
    c.send_audio_chunk(&[]).unwrap(); // nothing to send
    c.send_audio_chunk(&[1, 0, 2, 0]).unwrap();
    c.send_audio_chunk(&[3, 0]).unwrap();
    for want in 1..=2u32 {
        match brain.next() {
            Incoming::Binary(b) => {
                let (kind, _, seq, pcm) = media::decode(&b).unwrap();
                assert_eq!((kind, seq), (MediaKind::AudioIn, want));
                assert!(!pcm.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }
    c.send_audio_end().unwrap();
    let Incoming::Text(t) = brain.next() else { panic!() };
    let v: Value = serde_json::from_str(&t).unwrap();
    assert_eq!(v["type"], json!("input.audio.end"));
    assert!(t.contains(r#""data":{}"#), "data is exactly {{}}: {t}");
}

#[test]
fn live_is_refused_when_voice_is_local() {
    let (mut c, mut brain, _, create) = session_with(
        |cfg| cfg.live = true,
        json!({"session": "s_1", "brain": "freefall/0.2", "voice_local": true}),
    );
    assert!(create["capabilities"].as_array().unwrap().contains(&json!("live")));
    assert!(!create["capabilities"].as_array().unwrap().contains(&json!("voice.out")));
    assert!(c.voice_local);
    assert!(c.start_live(true).is_err());
    assert!(brain.idle());
}

#[test]
fn voice_out_is_decoded_and_bounded() {
    let (mut c, mut brain, _, create) = session_with(
        |cfg| {
            cfg.live = true;
            cfg.voice_out = true;
        },
        json!({"session": "s_1", "brain": "freefall/0.2", "voice_local": false}),
    );
    assert!(create["capabilities"].as_array().unwrap().contains(&json!("voice.out")));
    c.start_live(true).unwrap();
    assert_eq!(brain.expect("live.start"), json!({"speak": true}));
    for i in 0..(VOICE_OUT_QUEUE as u32 + 3) {
        let pcm = i.to_le_bytes();
        brain
            .0
            .send_binary(media::encode(MediaKind::VoiceOut, 1.0, i, &pcm))
            .unwrap();
        assert_eq!(c.pump(T).unwrap(), None);
    }
    // Not agent voice: ignored.
    brain
        .0
        .send_binary(media::encode(MediaKind::ScreenFrame, 1.0, 1, b"x"))
        .unwrap();
    brain.0.send_binary(vec![3, 0]).unwrap();
    c.pump(T).unwrap();
    c.pump(T).unwrap();
    let voice = c.drain_voice_out();
    assert_eq!(voice.len(), VOICE_OUT_QUEUE, "bounded");
    assert_eq!(voice[0], 3u32.to_le_bytes(), "the oldest went first");
    assert!(c.drain_voice_out().is_empty());
    // live.state off ends Live and drops what was not played.
    brain
        .0
        .send_binary(media::encode(MediaKind::VoiceOut, 1.0, 99, b"ab"))
        .unwrap();
    c.pump(T).unwrap();
    brain.say("live.state", json!({"on": false}));
    c.pump(T).unwrap();
    assert!(!c.live());
    assert!(c.drain_voice_out().is_empty());
}

#[test]
fn voice_out_is_dropped_without_the_capability() {
    let (mut c, mut brain, _) = session(|_| {});
    brain
        .0
        .send_binary(media::encode(MediaKind::VoiceOut, 1.0, 1, b"ab"))
        .unwrap();
    c.pump(T).unwrap();
    assert!(c.drain_voice_out().is_empty());
}

struct Recorder(Rc<RefCell<Vec<(String, Mode)>>>);

impl Launcher for Recorder {
    fn open(&mut self, target: &str, mode: Mode) -> Result<(), String> {
        self.0.borrow_mut().push((target.to_string(), mode));
        Ok(())
    }
}

fn open_result(brain: &mut Brain, c: &mut Client<MemTransport>, mode: Mode, name: &str) -> Value {
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "o1", "line": format!("open \"{name}\""), "mode": mode.as_str()}]}),
    );
    c.pump(T).unwrap();
    let r = brain.expect("computer.command.results")["results"][0].clone();
    while !brain.idle() {}
    r
}

#[test]
fn open_goes_through_the_launcher_and_stays_on_target() {
    let private = |cfg: &mut ClientConfig| {
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    };
    // Without a launcher: refused as before.
    let (mut c, mut brain, _) = session(private);
    let r = open_result(&mut brain, &mut c, Mode::Background, "FixtureApp");
    assert_eq!(r["ok"], json!(false));

    let (mut c, mut brain, _) = session(private);
    let opened = Rc::new(RefCell::new(Vec::new()));
    c.set_launcher(Box::new(Recorder(opened.clone())));
    let r = open_result(&mut brain, &mut c, Mode::Background, "Downloads");
    assert_eq!(r["error"], json!("off_target_app"));
    let r = open_result(&mut brain, &mut c, Mode::Background, "FixtureApp");
    assert_eq!(
        (r["ok"].clone(), r["observed"]["via"].clone()),
        (json!(true), json!("workspace"))
    );
    assert_eq!(*opened.borrow(), [("FixtureApp".to_string(), Mode::Background)]);

    // Dry-run plans and never calls the launcher.
    let (mut c, mut brain, _) = session(|_| {});
    let opened = Rc::new(RefCell::new(Vec::new()));
    c.set_launcher(Box::new(Recorder(opened.clone())));
    let r = open_result(&mut brain, &mut c, Mode::DryRun, "Downloads");
    assert_eq!(r["observed"]["via"], json!("dry-run"));
    assert!(opened.borrow().is_empty());
}

#[test]
fn tasks_memory_answers_and_focus() {
    let (mut c, mut brain, _) = session(|cfg| {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    });
    c.activate_task(json!(1)).unwrap();
    assert_eq!(brain.expect("task.activate"), json!({"task_id": 1}));
    c.dismiss_task(json!("t2")).unwrap();
    assert_eq!(brain.expect("task.dismiss"), json!({"task_id": "t2"}));
    c.finish_task(json!(3)).unwrap();
    assert_eq!(brain.expect("task.finish"), json!({"task_id": 3}));
    c.set_memory("").unwrap();
    assert_eq!(brain.expect("memory.set"), json!({"text": ""}));
    assert!(c.set_memory(&"x".repeat(MAX_TEXT_CHARS + 1)).is_err());
    c.insert_answer("at 3 pm").unwrap();
    assert_eq!(brain.expect("answer.insert"), json!({"text": "at 3 pm"}));
    assert!(c.insert_answer("  ").is_err());
    assert!(brain.idle());

    let focus = AxFocus {
        role: "button".into(),
        title: "Send".into(),
        context: None,
        after_cmd: Some("c1".into()),
    };
    let p = Point { x: 1.0, y: 2.0 };
    c.send_state_full(vec![], p, Some(APP), Some(focus.clone())).unwrap();
    let s = brain.expect("client.state");
    assert_eq!(
        s["ax_focus"],
        json!({"role": "button", "title": "Send", "after_cmd": "c1"})
    );
    // Another app is frontmost: its focus is never sent.
    let other = TargetBinding { pid: 7, start_time: 5 };
    c.send_state_full(vec![], p, Some(other), Some(focus)).unwrap();
    let s = brain.expect("client.state");
    assert_eq!((s.get("ax_focus"), s["frontmost_app"].clone()), (None, Value::Null));
}
