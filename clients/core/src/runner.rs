//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|guide] [--private NAME] [--seconds N]
//!                  [--confirm] [--mode drive --allow-drive | --mode drive --yes-drive --confirm]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation; `--confirm` asks them
//! on the terminal instead (denied on timeout, Esc twice or without a TTY).
//! Drive needs consent: `--allow-drive` asks for it on the terminal,
//! `--yes-drive` gives it up front and only together with `--confirm`.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding, private_display};
use crate::protocol::{BrainEvent, ConfirmRequest, DEFAULT_BRAIN_URL, Mode};
use crate::safety::ConfirmPolicy;
use crate::session::{Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Drive consent given up front (`--yes-drive`). Without it a drive run
    /// asks on the terminal before connecting (`--allow-drive`).
    pub drive_consent: bool,
    /// Ask confirmations on the terminal (`--confirm`) instead of denying them.
    pub interactive_confirm: bool,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            brain: DEFAULT_BRAIN_URL.into(),
            text: None,
            mode: Mode::DryRun,
            private: None,
            fake: false,
            seconds: 30,
            drive_consent: false,
            interactive_confirm: false,
        }
    }
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let (mut allow_drive, mut yes_drive) = (false, false);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--confirm" => a.interactive_confirm = true,
            "--allow-drive" => allow_drive = true,
            "--yes-drive" => yes_drive = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // Drive needs an explicit opt-in: `--allow-drive` (asked on the
    // terminal before connecting) or `--yes-drive` with `--confirm`, so a
    // consent given up front still leaves every risky step to the user.
    // TODO(drive): the drive fixes from the #55 review (held keys, takeover
    // while a batch runs, Private-mode target checks) are tested with fakes
    // but have not run on a real Windows desktop yet.
    if allow_drive && yes_drive {
        return Err("use --allow-drive or --yes-drive, not both".into());
    }
    if (allow_drive || yes_drive) && a.mode != Mode::Drive {
        return Err("--allow-drive and --yes-drive go with --mode drive".into());
    }
    if a.mode == Mode::Drive {
        if yes_drive && !a.interactive_confirm {
            return Err("--yes-drive needs --confirm, so risky steps are still asked".into());
        }
        if !allow_drive && !yes_drive {
            return Err(
                "drive mode needs consent: add --allow-drive (asked on the terminal) or --yes-drive --confirm".into(),
            );
        }
        a.drive_consent = yes_drive;
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] \
     [--seconds N] [--confirm] [--mode drive --allow-drive | --mode drive --yes-drive --confirm]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    exit_code(run_with_output(client_name, &a, backends, RunHooks::fake(), |line| {
        println!("{line}")
    }))
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// Opens apps and folders for `open "Name"` (the OS's launcher). None:
    /// the session refuses `open`.
    pub launcher: Option<Box<dyn crate::backend::Launcher>>,
    /// Full screen: send the active app's elements (`ClientConfig::ax_full_screen`).
    pub ax_full_screen: bool,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target and no user input.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            launcher: None,
            ax_full_screen: false,
        }
    }
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once.
    if a.text.is_some() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.ax_full_screen = hooks.ax_full_screen;
    if a.mode == Mode::Drive {
        // Fail closed: no terminal or no clear yes keeps drive consent off
        // (the session then refuses every acting command).
        cfg.drive_consent = a.drive_consent
            || ask_tty(
                "Freefall wants to drive this computer's real keyboard and mouse. \
                 Esc twice stops it. Allow? [y/N] ",
                Duration::from_secs(60),
            );
        if !cfg.drive_consent {
            return Err("drive consent was not given".into());
        }
    }
    if a.interactive_confirm {
        cfg.confirm = ConfirmPolicy::Ask;
    }
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if cfg.platform.as_deref() == Some("windows") {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => private_display(hooks.target, displays, &backends.capture.windows())
                    .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(l) = hooks.launcher {
        c.set_launcher(l);
    }
    let created = c.start(Duration::from_secs(5))?;
    output(format!("session {} with {}", created.session, created.brain));
    c.capture_once()?;
    let outcome = match &a.text {
        None => Ok(()), // a connection check
        Some(text) => {
            c.send_text(text)?;
            let start = Instant::now();
            wait_for_task(&mut c, Duration::from_secs(a.seconds), || start.elapsed(), ask_confirm)
        }
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        output(format!("say: {s}"));
    }
    if c.stopped() {
        output("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    outcome
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut confirm: impl FnMut(&ConfirmRequest) -> bool,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        let sent_before = c.frame_seq();
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if c.frame_seq() != sent_before {
            // A batch ran and its settled frame went out: the refresh counts from it.
            last_frame = elapsed();
        }
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        if let Some(req) = c.pending_confirm().cloned() {
            let approved = confirm(&req);
            // A late answer was already denied by the session: not an error.
            if let Err(e) = c.reply_confirm(&req.confirm_id, approved) {
                c.log.push(format!("confirm: {e}"));
            }
        }
        if let Some(BrainEvent::TaskUpdated(t)) = event {
            match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            }
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

/// Ask a held confirmation on the terminal, within its countdown.
fn ask_confirm(req: &ConfirmRequest) -> bool {
    let wait = if req.countdown_s.is_finite() && req.countdown_s > 0.0 {
        Duration::from_secs_f64(req.countdown_s.min(120.0))
    } else {
        Duration::ZERO
    };
    ask_tty(&format!("Confirm: {} [y/N] ", req.summary), wait)
}

/// A yes/no question on the terminal. Anything but y or yes, no terminal,
/// a closed stdin or the timeout is a no.
fn ask_tty(question: &str, timeout: Duration) -> bool {
    if !std::io::stdin().is_terminal() || timeout.is_zero() {
        return false;
    }
    let rx = stdin_lines();
    let Ok(rx) = rx.lock() else { return false };
    while rx.try_recv().is_ok() {} // drop lines typed before the question
    eprint!("{question}");
    let _ = std::io::stderr().flush();
    match rx.recv_timeout(timeout) {
        Ok(line) => is_yes(&line),
        Err(RecvTimeoutError::Timeout) => {
            eprintln!("(no answer: denied)");
            false
        }
        Err(RecvTimeoutError::Disconnected) => false,
    }
}

fn is_yes(line: &str) -> bool {
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// One reader thread for stdin, so a question that timed out does not leave
/// a blocked read behind that eats the next answer.
fn stdin_lines() -> &'static Mutex<Receiver<String>> {
    static LINES: OnceLock<Mutex<Receiver<String>>> = OnceLock::new();
    LINES.get_or_init(|| {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mutex::new(rx)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget), |_| false);
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(!parse_args(&s(&["--fake"])).unwrap().drive_consent);
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }

    #[test]
    fn drive_needs_an_explicit_opt_in() {
        // --allow-drive: consent is asked on the terminal at run time.
        let a = parse_args(&s(&["--mode", "drive", "--allow-drive"])).unwrap();
        assert_eq!(
            (a.mode, a.drive_consent, a.interactive_confirm),
            (Mode::Drive, false, false)
        );
        // --yes-drive only with --confirm, so risky steps are still asked.
        assert!(parse_args(&s(&["--mode", "drive", "--yes-drive"])).is_err());
        let a = parse_args(&s(&["--mode", "drive", "--yes-drive", "--confirm"])).unwrap();
        assert_eq!(
            (a.mode, a.drive_consent, a.interactive_confirm),
            (Mode::Drive, true, true)
        );
        assert!(parse_args(&s(&["--mode", "drive", "--allow-drive", "--yes-drive", "--confirm"])).is_err());
        assert!(parse_args(&s(&["--allow-drive"])).is_err());
        assert!(parse_args(&s(&["--mode", "background", "--yes-drive", "--confirm"])).is_err());
        let a = parse_args(&s(&["--confirm"])).unwrap();
        assert_eq!(
            (a.mode, a.drive_consent, a.interactive_confirm),
            (Mode::DryRun, false, true)
        );
        assert!(is_yes(" Yes\n") && is_yes("y") && !is_yes("") && !is_yes("yep"));
    }

    #[test]
    fn a_held_confirmation_is_answered_in_the_task_loop() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let mut cfg = ClientConfig::new("test");
        cfg.confirm = ConfirmPolicy::Ask;
        let mut c = Client::new(cfg, transport, fakes::backends(None).0);
        let req = json!({"confirm_id": "k1", "summary": "send the mail", "countdown_s": 10});
        brain
            .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 1.0, 1, &req))
            .unwrap();
        let task = json!({"task_id": 1, "state": "done", "title": "t"});
        brain
            .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
            .unwrap();
        let mut asked = Vec::new();
        let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_millis);
        let outcome = wait_for_task(
            &mut c,
            Duration::from_secs(5),
            || clock.next().unwrap_or(Duration::ZERO),
            |r| {
                asked.push(r.summary.clone());
                true
            },
        );
        assert_eq!(outcome, Ok(()));
        assert_eq!(asked, ["send the mail"]);
        assert!(c.pending_confirm().is_none());
        let reply = loop {
            match brain.recv(Duration::from_millis(100)).unwrap() {
                Some(crate::transport::Incoming::Text(t)) if t.contains("confirm.reply") => break t,
                Some(_) => continue,
                None => panic!("no confirm.reply"),
            }
        };
        assert!(reply.contains(r#""approved":true"#), "{reply}");
    }
}
