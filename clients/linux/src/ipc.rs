//! Session D-Bus control: `ai.freefall.LinuxControl` at
//! `/ai/freefall/LinuxControl`, so a desktop shortcut can run
//! `freefall-linux --stop` (or `--toggle`, `--ptt-*`) against the running app.
//!
//! The server only forwards each call as an [`IpcCommand`] over a channel;
//! the app decides what to do. `Status()` answers from a snapshot the app
//! keeps current (state and mode only, never secrets). Any process of the
//! same user can reach the session bus, which is the same trust boundary as
//! the user's own keyboard shortcuts.
//!
//! The command and flag mapping and the status JSON are pure and tested on
//! any OS; the D-Bus parts are `cfg(target_os = "linux")`.

pub const BUS_NAME: &str = "ai.freefall.LinuxControl";
pub const OBJECT_PATH: &str = "/ai/freefall/LinuxControl";
pub const INTERFACE: &str = "ai.freefall.LinuxControl";

/// One control request from a shortcut or the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcCommand {
    Stop,
    Toggle,
    PttStart,
    PttStop,
    PttToggle,
}

impl IpcCommand {
    pub const ALL: [IpcCommand; 5] = [
        IpcCommand::Stop,
        IpcCommand::Toggle,
        IpcCommand::PttStart,
        IpcCommand::PttStop,
        IpcCommand::PttToggle,
    ];

    /// The D-Bus method name.
    pub fn method(self) -> &'static str {
        match self {
            IpcCommand::Stop => "Stop",
            IpcCommand::Toggle => "Toggle",
            IpcCommand::PttStart => "PttStart",
            IpcCommand::PttStop => "PttStop",
            IpcCommand::PttToggle => "PttToggle",
        }
    }

    /// The CLI flag.
    pub fn flag(self) -> &'static str {
        match self {
            IpcCommand::Stop => "--stop",
            IpcCommand::Toggle => "--toggle",
            IpcCommand::PttStart => "--ptt-start",
            IpcCommand::PttStop => "--ptt-stop",
            IpcCommand::PttToggle => "--ptt-toggle",
        }
    }
}

/// The IPC command named by the first matching flag in `args` (program name
/// included or not), or `None` for a normal start.
pub fn parse_ipc_flag<S: AsRef<str>>(args: &[S]) -> Option<IpcCommand> {
    args.iter()
        .find_map(|a| IpcCommand::ALL.into_iter().find(|c| c.flag() == a.as_ref()))
}

/// `{"state":"…","mode":"…"}`.
pub fn status_json(state: &str, mode: &str) -> String {
    format!(r#"{{"state":"{}","mode":"{}"}}"#, json_escape(state), json_escape(mode))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub use self::dbus::{IpcServer, call, serve, status};

#[cfg(target_os = "linux")]
mod dbus {
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use zbus::blocking::Connection;
    use zbus::fdo::{RequestNameFlags, RequestNameReply};

    use super::{BUS_NAME, INTERFACE, IpcCommand, OBJECT_PATH, status_json};

    /// A shortcut must not hang when the app is wedged.
    const CALL_TIMEOUT: Duration = Duration::from_secs(2);

    fn e<E: std::fmt::Display>(err: E) -> String {
        format!("ipc: {err}")
    }

    #[derive(Clone)]
    struct Snapshot(Arc<Mutex<(String, String)>>);

    impl Snapshot {
        fn json(&self) -> String {
            let g = self.0.lock().unwrap_or_else(|p| p.into_inner());
            status_json(&g.0, &g.1)
        }
    }

    struct Control {
        tx: Mutex<Sender<IpcCommand>>,
        status: Snapshot,
    }

    impl Control {
        fn forward(&self, cmd: IpcCommand) -> zbus::fdo::Result<()> {
            let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
            tx.send(cmd)
                .map_err(|_| zbus::fdo::Error::Failed("Freefall is shutting down".into()))
        }
    }

    #[zbus::interface(name = "ai.freefall.LinuxControl")]
    impl Control {
        fn stop(&self) -> zbus::fdo::Result<()> {
            self.forward(IpcCommand::Stop)
        }
        fn toggle(&self) -> zbus::fdo::Result<()> {
            self.forward(IpcCommand::Toggle)
        }
        fn ptt_start(&self) -> zbus::fdo::Result<()> {
            self.forward(IpcCommand::PttStart)
        }
        fn ptt_stop(&self) -> zbus::fdo::Result<()> {
            self.forward(IpcCommand::PttStop)
        }
        fn ptt_toggle(&self) -> zbus::fdo::Result<()> {
            self.forward(IpcCommand::PttToggle)
        }
        fn status(&self) -> String {
            self.status.json()
        }
    }

    /// The served name. Calls are handled on zbus's own executor thread, so
    /// the app thread never blocks on the bus. Dropping it releases the name.
    pub struct IpcServer {
        conn: Connection,
        status: Snapshot,
    }

    impl IpcServer {
        /// What `Status()` reports from now on.
        pub fn set_status(&self, state: &str, mode: &str) {
            let mut g = self.status.0.lock().unwrap_or_else(|p| p.into_inner());
            *g = (state.to_string(), mode.to_string());
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            let _ = self.conn.release_name(BUS_NAME);
        }
    }

    /// Own `ai.freefall.LinuxControl` and forward calls to `tx`. Fails when
    /// another instance already owns the name (never queues for it).
    pub fn serve(tx: Sender<IpcCommand>) -> Result<IpcServer, String> {
        let status = Snapshot(Arc::new(Mutex::new(("idle".into(), "dry_run".into()))));
        let control = Control {
            tx: Mutex::new(tx),
            status: status.clone(),
        };
        let conn = zbus::blocking::connection::Builder::session()
            .map_err(e)?
            .serve_at(OBJECT_PATH, control)
            .map_err(e)?
            .build()
            .map_err(e)?;
        // The builder's own `name()` would queue behind a running instance;
        // ask with DoNotQueue and accept nothing but primary ownership.
        let reply = conn
            .request_name_with_flags(BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .map_err(e)?;
        if reply != RequestNameReply::PrimaryOwner {
            return Err(format!("ipc: {BUS_NAME} is already owned (Freefall already running?)"));
        }
        Ok(IpcServer { conn, status })
    }

    fn client() -> Result<Connection, String> {
        zbus::blocking::connection::Builder::session()
            .map_err(e)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .map_err(e)
    }

    /// One blocking call to the running app (no introspection, no proxy).
    pub fn call(cmd: IpcCommand) -> Result<(), String> {
        client()?
            .call_method(Some(BUS_NAME), OBJECT_PATH, Some(INTERFACE), cmd.method(), &())
            .map(|_| ())
            .map_err(e)
    }

    /// The running app's `Status()` JSON.
    pub fn status() -> Result<String, String> {
        let reply = client()?
            .call_method(Some(BUS_NAME), OBJECT_PATH, Some(INTERFACE), "Status", &())
            .map_err(e)?;
        reply.body().deserialize::<String>().map_err(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_map_to_commands() {
        assert_eq!(parse_ipc_flag(&["freefall-linux", "--stop"]), Some(IpcCommand::Stop));
        assert_eq!(parse_ipc_flag(&["--toggle"]), Some(IpcCommand::Toggle));
        assert_eq!(parse_ipc_flag(&["x", "--ptt-start"]), Some(IpcCommand::PttStart));
        assert_eq!(parse_ipc_flag(&["x", "--ptt-stop"]), Some(IpcCommand::PttStop));
        assert_eq!(parse_ipc_flag(&["x", "--ptt-toggle"]), Some(IpcCommand::PttToggle));
        assert_eq!(parse_ipc_flag(&["x", "--demo"]), None);
        assert_eq!(parse_ipc_flag::<&str>(&[]), None);
        assert_eq!(parse_ipc_flag(&["x", "--STOP", "--stopx"]), None);
    }

    #[test]
    fn methods_and_flags_are_distinct() {
        for (i, a) in IpcCommand::ALL.iter().enumerate() {
            for b in &IpcCommand::ALL[i + 1..] {
                assert_ne!(a.method(), b.method());
                assert_ne!(a.flag(), b.flag());
            }
            assert_eq!(parse_ipc_flag(&[a.flag()]), Some(*a));
        }
    }

    #[test]
    fn status_is_escaped_json() {
        assert_eq!(status_json("idle", "dry_run"), r#"{"state":"idle","mode":"dry_run"}"#);
        assert_eq!(status_json("a\"b\\c\n", "m"), r#"{"state":"a\"b\\c\u000a","mode":"m"}"#);
    }

    /// Live: `FREEFALL_DBUS_LIVE=1`. Serves the real name on the session bus.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_round_trip() {
        if std::env::var("FREEFALL_DBUS_LIVE").as_deref() != Ok("1") {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let server = serve(tx).unwrap();
        assert!(serve(std::sync::mpsc::channel().0).is_err(), "second owner refused");
        server.set_status("listening", "guide");
        for cmd in IpcCommand::ALL {
            let t = std::time::Instant::now();
            call(cmd).unwrap();
            eprintln!("ipc {} took {:?}", cmd.method(), t.elapsed());
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), cmd);
        }
        assert_eq!(status().unwrap(), r#"{"state":"listening","mode":"guide"}"#);
        drop(server);
        assert!(call(IpcCommand::Stop).is_err(), "name released on drop");
    }
}
