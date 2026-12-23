//! The Rust protocol against protocol/freefall-protocol.v1.json: the same
//! events in each direction, client payloads with only spec keys and every
//! required key, and every brain example parses.

use std::collections::BTreeSet;
use std::path::PathBuf;

use freefall_client_core::media::HEADER_BYTES;
use freefall_client_core::privacy::{AxNode, CaptureScope, TargetBinding, element_table};
use freefall_client_core::protocol::*;
use serde_json::{Value, json};

fn spec() -> Value {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let p = dir.join("protocol/freefall-protocol.v1.json");
        if p.is_file() {
            return serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        }
        assert!(dir.pop(), "protocol/freefall-protocol.v1.json not found");
    }
}

fn events(spec: &Value, direction: &str) -> BTreeSet<String> {
    spec["$defs"]
        .as_object()
        .unwrap()
        .values()
        .filter(|d| d["x-direction"] == direction)
        .flat_map(|d| d["x-events"].as_array().cloned().unwrap_or_default())
        .map(|e| e.as_str().unwrap().to_string())
        .collect()
}

const INPUT_AUDIO_END_EV: &str = ev::INPUT_AUDIO_END;
const LIVE_STOP_EV: &str = ev::LIVE_STOP;

fn keys_fit(spec: &Value, def: &str, payload: &impl serde::Serialize) {
    props_fit(&spec["$defs"][def], def, payload);
}

/// `payload`'s keys against one object schema (a `$defs` entry or a nested property).
fn props_fit(schema: &Value, def: &str, payload: &impl serde::Serialize) {
    let v = serde_json::to_value(payload).unwrap();
    let props: BTreeSet<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let keys: BTreeSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(
        keys.is_subset(&props),
        "{def}: {:?} not in the spec",
        keys.difference(&props).collect::<Vec<_>>()
    );
    for r in schema["required"].as_array().into_iter().flatten() {
        assert!(keys.contains(r.as_str().unwrap()), "{def}: missing required {r}");
    }
}

#[test]
fn same_events_media_header_and_modes() {
    let s = spec();
    let c2b: BTreeSet<String> = CLIENT_TO_BRAIN.iter().map(|e| e.to_string()).collect();
    let b2c: BTreeSet<String> = BRAIN_TO_CLIENT.iter().map(|e| e.to_string()).collect();
    assert_eq!(c2b, events(&s, "client-to-brain"));
    assert_eq!(b2c, events(&s, "brain-to-client"));
    assert_eq!(s["x-media"]["header_bytes"], json!(HEADER_BYTES));
    assert_eq!(s["x-default-mode"], json!(Mode::default().as_str()));
    // Every mode of the spec, guide included (the client refuses to act in guide).
    let modes: Vec<String> = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide]
        .iter()
        .map(|m| m.as_str().into())
        .collect();
    assert_eq!(s["x-modes"], json!(modes));
    assert_eq!(s["x-endpoint"]["default_url"], json!(DEFAULT_BRAIN_URL));
    for cap in CAPABILITIES.iter().chain(&[CAP_LIVE, CAP_VOICE_OUT]) {
        assert!(s["x-capabilities"].as_array().unwrap().contains(&json!(cap)));
    }
    assert_eq!(s["x-media"]["kinds"]["2"]["name"], json!("audio_in"));
    assert_eq!(s["x-media"]["kinds"]["3"]["name"], json!("voice_out"));
}

#[test]
fn client_payloads_fit_the_spec() {
    let s = spec();
    let display = DisplayInfo {
        id: 1,
        width_pt: 1280.0,
        height_pt: 800.0,
        scale: 1.0,
        origin: [0.0, 0.0],
    };
    keys_fit(&s, "Display", &display);
    keys_fit(
        &s,
        "SessionCreate",
        &SessionCreate {
            client: "freefall-windows/0.1".into(),
            displays: vec![display],
            modes: vec![Mode::DryRun, Mode::Background],
            mode: Mode::Background,
            input_backend: "uia".into(),
            target_app: Some("FixtureApp".into()),
            capabilities: CAPABILITIES.iter().map(|c| c.to_string()).collect(),
            drive_consent: None,
            platform: Some("windows".into()),
            capture: None,
            confirmations: None,
            app_notes: None,
            owner_nonce: Some("0123456789abcdef".repeat(4)),
            owner_proof: Some("414478ee5e3b3849c5c20943ae231d5df63f434a806eda17eb925f534425b349".into()),
        },
    );
    // Every optional v1 field, with values from the spec's enums.
    keys_fit(
        &s,
        "SessionCreate",
        &SessionCreate {
            client: "freefall-linux/0.1".into(),
            displays: vec![],
            modes: vec![Mode::DryRun],
            mode: Mode::DryRun,
            input_backend: "dry-run".into(),
            target_app: None,
            capabilities: vec![CAP_LIVE.into(), CAP_VOICE_OUT.into()],
            drive_consent: Some(false),
            platform: Some("linux".into()),
            capture: Some(CaptureKind::App),
            confirmations: Some(true),
            app_notes: Some(false),
            owner_nonce: None,
            owner_proof: None,
        },
    );
    let captures: Vec<Value> = [CaptureKind::Screen, CaptureKind::App]
        .iter()
        .map(|c| serde_json::to_value(c).unwrap())
        .collect();
    assert_eq!(
        json!(captures),
        s["$defs"]["SessionCreate"]["properties"]["capture"]["enum"]
    );
    let platforms: Vec<&str> = s["$defs"]["SessionCreate"]["properties"]["platform"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(platforms, PLATFORMS);
    keys_fit(
        &s,
        "FrameMeta",
        &FrameMeta {
            seq: 1,
            width: 2,
            height: 3,
            display: 1,
            scale: 1.0,
            changed_rect: Some(vec![]),
            region: Some([0.0; 4]),
            windows: Some(1),
            captured: Some(0.5),
        },
    );
    keys_fit(&s, "CommandResults", &CommandResults { results: vec![] });
    keys_fit(
        &s,
        "CommandResult",
        &CommandResult {
            cmd_id: "c".into(),
            ok: false,
            at: 1.0,
            error: Some("stale_target".into()),
            observed: Some(json!({})),
        },
    );
    keys_fit(
        &s,
        "InputNack",
        &InputNack {
            scope: NackScope::Escape,
            cmd_ids: vec![],
            released: vec![],
        },
    );
    keys_fit(
        &s,
        "ConfirmReply",
        &ConfirmReply {
            confirm_id: "c".into(),
            approved: false,
        },
    );
    keys_fit(
        &s,
        "ClientState",
        &ClientState {
            held: vec![],
            frontmost_app: None,
            pointer: Point { x: 1.0, y: 2.0 },
            drive_consent: Some(false),
            ax_focus: None,
        },
    );
    let focus = AxFocus {
        role: "button".into(),
        title: "Send".into(),
        context: Some("Compose".into()),
        after_cmd: Some("c1".into()),
    };
    keys_fit(
        &s,
        "ClientState",
        &ClientState {
            held: vec!["control".into()],
            frontmost_app: Some("FixtureApp".into()),
            pointer: Point { x: 1.0, y: 2.0 },
            drive_consent: Some(true),
            ax_focus: Some(focus.clone()),
        },
    );
    props_fit(&s["$defs"]["ClientState"]["properties"]["ax_focus"], "ax_focus", &focus);
    props_fit(
        &s["$defs"]["ClientState"]["properties"]["ax_focus"],
        "ax_focus",
        &AxFocus {
            role: "text".into(),
            title: "To".into(),
            ..Default::default()
        },
    );
    keys_fit(&s, "TaskAction", &TaskAction { task_id: json!(1) });
    keys_fit(&s, "MemorySet", &MemorySet { text: String::new() });
    keys_fit(&s, "AnswerInsert", &AnswerInsert { text: "at 3".into() });
    assert_eq!(
        s["$defs"]["MemorySet"]["properties"]["text"]["maxLength"],
        json!(MAX_TEXT_CHARS)
    );
    assert_eq!(
        s["$defs"]["AnswerInsert"]["properties"]["text"]["maxLength"],
        json!(MAX_TEXT_CHARS)
    );
    keys_fit(&s, "LiveStart", &LiveStart::default());
    keys_fit(
        &s,
        "LiveStart",
        &LiveStart {
            provider: Some("fake-live".into()),
            speak: Some(true),
        },
    );
    // input.audio.end and live.stop carry exactly {}.
    keys_fit(&s, "Empty", &json!({}));
    assert_eq!(
        s["$defs"]["Empty"]["x-events"],
        json!([INPUT_AUDIO_END_EV, LIVE_STOP_EV])
    );
    // The brain's optional field, as the brain would send it.
    keys_fit(
        &s,
        "SessionCreated",
        &SessionCreated {
            session: "s".into(),
            brain: "b".into(),
            provider: None,
            decider: None,
            stt: None,
            voice_local: Some(true),
            owner_proof: None,
        },
    );
    let me = TargetBinding { pid: 1, start_time: 2 };
    let node = AxNode {
        role: "button".into(),
        title: Some("Go".into()),
        enabled: false,
        owner: Some(me),
        rect: [1, 1, 4, 4],
        ..Default::default()
    };
    let (els, _) = element_table(&[node], me, [10, 10]);
    keys_fit(&s, "AXElement", &els[0]);
    let (els, _) = element_table(&dialog_tree(), me, [128, 96]);
    assert!(els.iter().any(|e| e.dialog.is_some()));
    for e in &els {
        keys_fit(&s, "AXElement", e);
    }
    keys_fit(
        &s,
        "AXElements",
        &AxElements {
            table: "t1".into(),
            frame_seq: 1,
            frame: [10, 10],
            elements: Some(els.clone()),
            truncated: Some(true),
            unchanged: None,
        },
    );
    keys_fit(
        &s,
        "AXResult",
        &AxResult {
            query_id: "q".into(),
            app: None,
            elements: els,
            frame: Some([10, 10]),
        },
    );
    assert_eq!(serde_json::to_value(NackScope::UserInput).unwrap(), json!("user-input"));
    let _ = CaptureScope::FullScreen { display: 1 };
}

#[test]
fn every_brain_example_parses() {
    let s = spec();
    let mut parsed = 0;
    for (name, def) in s["$defs"].as_object().unwrap() {
        if def["x-direction"] != "brain-to-client" {
            continue;
        }
        for kind in def["x-events"].as_array().into_iter().flatten() {
            for example in def["examples"].as_array().into_iter().flatten() {
                let env = json!({"type": kind, "id": "e", "session": "s", "ts": 1.0, "data": example});
                BrainEvent::parse(&env.to_string()).unwrap_or_else(|e| panic!("{name} {kind}: {e}"));
                parsed += 1;
            }
        }
    }
    assert!(parsed >= 15);
}

#[test]
fn optional_brain_events_decode() {
    let parse = |kind: &str, data: Value| {
        BrainEvent::parse(&json!({"type": kind, "id": "e", "session": "s", "ts": 1.0, "data": data}).to_string())
            .unwrap()
    };
    match parse(ev::SAFETY_STARTED, json!({"cmd_id": "c1"})) {
        BrainEvent::SafetyStarted(e) => assert_eq!((e.cmd_id.as_str(), e.outcome), ("c1", None)),
        other => panic!("{other:?}"),
    }
    match parse(
        ev::SAFETY_FINISHED,
        json!({"cmd_id": "c1", "outcome": "block", "risk": null}),
    ) {
        BrainEvent::SafetyFinished(e) => assert_eq!(e.outcome, Some(SafetyOutcome::Block)),
        other => panic!("{other:?}"),
    }
    match parse(
        ev::LIVE_TRANSCRIPT,
        json!({"role": "user", "text": "hi", "final": true}),
    ) {
        BrainEvent::LiveTranscript(t) => assert_eq!(t.is_final, Some(true)),
        other => panic!("{other:?}"),
    }
    match parse(ev::SESSION_CREATED, json!({"session": "s", "brain": "b"})) {
        BrainEvent::SessionCreated(c) => assert_eq!(c.voice_local, None),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(ev::INK_DRAW, json!({"shape": "clear", "params": {}})),
        BrainEvent::InkDraw(_)
    ));
    assert!(matches!(
        parse(ev::LIVE_STATE, json!({"on": false, "error": "no key"})),
        BrainEvent::LiveState(_)
    ));
    assert!(matches!(
        parse(ev::LIVE_ACTIVITY, json!({"who": "agent", "active": true})),
        BrainEvent::LiveActivity(_)
    ));
}

/// A window with a "Delete report?" dialog, as the Windows and Linux
/// mappings hand it to the core (owner pid 1, start time 2), in a 128x96
/// frame (the Python brain tests' screen).
fn dialog_tree() -> Vec<AxNode> {
    let me = TargetBinding { pid: 1, start_time: 2 };
    let node = |role: &str, title: &str, rect: [i64; 4], children: Vec<AxNode>| AxNode {
        role: role.into(),
        title: Some(title.into()),
        enabled: true,
        owner: Some(me),
        rect,
        children,
        ..Default::default()
    };
    let mut dialog = node(
        "window",
        "Delete report?",
        [20, 20, 90, 60],
        vec![
            node(
                "text",
                "Report 12 will be deleted. This cannot be undone.",
                [24, 28, 80, 8],
                vec![],
            ),
            node("button", "OK", [30, 60, 24, 8], vec![]),
            node("button", "Cancel", [60, 60, 24, 8], vec![]),
        ],
    );
    dialog.dialog = true;
    vec![node(
        "window",
        "Reports",
        [0, 0, 128, 96],
        vec![node("button", "New report", [2, 2, 30, 8], vec![]), dialog],
    )]
}

/// The element table the Windows and Linux clients send for `dialog_tree`
/// is the one the Python brain's tests feed the safety gate and routine
/// replay (tests/test_gate_rust_dialog.py): the two sides agree on the
/// `dialog` field.
#[test]
fn dialog_elements_match_the_shared_fixture() {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.push("fixtures/dialog_elements.json");
    let me = TargetBinding { pid: 1, start_time: 2 };
    let (els, truncated) = element_table(&dialog_tree(), me, [128, 96]);
    let got = json!({ "frame": [128, 96], "truncated": truncated, "elements": els });
    let want: Value = serde_json::from_str(&std::fs::read_to_string(&dir).unwrap()).unwrap();
    assert_eq!(got, want, "regenerate {} from this test's output", dir.display());
}
