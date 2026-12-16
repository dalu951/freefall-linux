//! The brain the app manages: find it, start it on loopback, stop it.
//!
//! Search order: `FREEFALL_BRAIN_PYTHON`, the AppImage's bundled
//! `<exe>/../../python/bin/python3`, a `.venv/bin/python` in a directory
//! above the executable (a source checkout), then a `freefall` script in PATH.
//!
//! When something already listens on 127.0.0.1:8765 the app uses it and
//! injects no secrets: it did not start that process and cannot know who did.
//! Otherwise it starts `python -I -m freefall.cli serve --host 127.0.0.1
//! --port 8765` with stdin held open and `FREEFALL_EXIT_WITH_APP=1`: the
//! brain exits when that pipe closes, so a crashed app never leaves a brain
//! with old keys behind. Keys from the keyring go in as environment variables
//! only, never on the command line, in a log or in Debug output. stdout and
//! stderr go to `$XDG_STATE_HOME/freefall/brain.log` (0600).

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use crate::settings::{create_private_dir, set_private, xdg_dir};

pub const BRAIN_PORT: u16 = 8765;
const POLL: Duration = Duration::from_millis(100);
const STOP_GRACE: Duration = Duration::from_secs(2);

/// How to run the brain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainLauncher {
    /// A Python with the `freefall` package: run with `-I -m freefall.cli`.
    Python(PathBuf),
    /// The `freefall` console script.
    Script(PathBuf),
}

impl BrainLauncher {
    fn command(&self, cli_args: &[&str]) -> Command {
        let mut cmd = match self {
            BrainLauncher::Python(py) => {
                let mut c = Command::new(py);
                // -I: no user site, no PYTHON* variables, no cwd on sys.path.
                c.args(["-I", "-m", "freefall.cli"]);
                c
            }
            BrainLauncher::Script(bin) => Command::new(bin),
        };
        cmd.args(cli_args);
        cmd
    }

    /// The program and arguments for `freefall serve` on loopback.
    pub fn serve_command(&self, port: u16) -> Command {
        let port = port.to_string();
        self.command(&["serve", "--host", "127.0.0.1", "--port", &port])
    }

    /// `freefall speech-model <args>` (install|status|remove [model]): the
    /// on-device speech-to-text download. It prints `progress 0.42` lines,
    /// then `ready` or `error <why>`. No keys are passed to it.
    pub fn speech_model_command(&self, args: &[&str]) -> Command {
        let mut all = vec!["speech-model"];
        all.extend_from_slice(args);
        self.command(&all)
    }

    pub fn program(&self) -> &Path {
        match self {
            BrainLauncher::Python(p) | BrainLauncher::Script(p) => p,
        }
    }
}

/// The first brain that exists, in the documented order. `env` and `is_file`
/// are injected so the order is tested on any OS.
pub fn locate(
    env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&Path) -> bool,
    exe: Option<&Path>,
) -> Option<BrainLauncher> {
    if let Some(p) = env("FREEFALL_BRAIN_PYTHON").filter(|p| !p.is_empty()) {
        // Set explicitly (AppRun does): use it or nothing, never a fallback.
        let p = PathBuf::from(p);
        return is_file(&p).then_some(BrainLauncher::Python(p));
    }
    let exe_dir = exe.and_then(Path::parent);
    if let Some(dir) = exe_dir {
        // AppImage: $APPDIR/usr/bin/freefall-linux next to $APPDIR/python.
        if let Some(root) = dir.parent().and_then(Path::parent) {
            let py = root.join("python").join("bin").join("python3");
            if is_file(&py) {
                return Some(BrainLauncher::Python(py));
            }
        }
        // Source checkout: clients/target/<profile>/freefall-linux under the repo.
        for anc in dir.ancestors() {
            let py = anc.join(".venv").join("bin").join("python");
            if is_file(&py) {
                return Some(BrainLauncher::Python(py));
            }
        }
    }
    let path = env("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("freefall"))
        .find(|p| is_file(p))
        .map(BrainLauncher::Script)
}

/// `$XDG_STATE_HOME/freefall/brain.log` (`~/.local/state/...` without it).
pub fn log_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    xdg_dir(env, "XDG_STATE_HOME", ".local/state").map(|d| d.join("freefall").join("brain.log"))
}

/// The log, opened for append, owner-only even when it already existed.
pub fn open_log(path: &Path) -> io::Result<fs::File> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let mut o = fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let f = o.open(path)?;
    set_private(path)?;
    Ok(f)
}

/// True when something accepts a TCP connection on 127.0.0.1:`port`.
pub fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// A child we started, stopped on Drop: close stdin (the brain's
/// exit-with-app watcher sends itself SIGTERM), SIGTERM, wait up to 2 s,
/// then SIGKILL.
struct ManagedChild {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl ManagedChild {
    fn spawn(mut cmd: Command, log: Option<&fs::File>) -> io::Result<ManagedChild> {
        cmd.stdin(Stdio::piped());
        match log {
            Some(f) => {
                cmd.stdout(Stdio::from(f.try_clone()?));
                cmd.stderr(Stdio::from(f.try_clone()?));
            }
            None => {
                cmd.stdout(Stdio::null());
                cmd.stderr(Stdio::null());
            }
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        Ok(ManagedChild { child, stdin })
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn stop(&mut self) {
        drop(self.stdin.take());
        if self.exited().is_some() {
            return;
        }
        terminate(&self.child);
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline {
            if self.exited().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.stop();
    }
}

/// SIGTERM. std has no portable signal API and this crate takes no libc, so
/// this runs `kill -TERM <pid>` (procps or util-linux; no shell). The pid
/// cannot have been reused: the child is not reaped until we wait on it.
/// Without `kill` the SIGKILL fallback still ends the process.
#[cfg(unix)]
fn terminate(child: &Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// No SIGTERM off Unix: the closed stdin, then `Child::kill`.
#[cfg(not(unix))]
fn terminate(_child: &Child) {}

/// The brain the app talks to: one it started (and stops), or one that was
/// already listening (left alone).
pub struct BrainProcess {
    launcher: Option<BrainLauncher>,
    log: Option<PathBuf>,
    port: u16,
    secrets: Vec<(String, String)>,
    child: Option<ManagedChild>,
}

impl std::fmt::Debug for BrainProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Names of the injected variables at most, never their values.
        let names: Vec<&str> = self.secrets.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("BrainProcess")
            .field("launcher", &self.launcher)
            .field("log", &self.log)
            .field("port", &self.port)
            .field("secret_env", &names)
            .field("pid", &self.pid())
            .finish()
    }
}

impl BrainProcess {
    /// Locate the brain from this process's environment and start it on
    /// 127.0.0.1:8765, or use the one already there. `secrets` are keyring
    /// values as (env var, value), set only on a brain this app starts.
    pub fn start(secrets: Vec<(String, String)>) -> Result<BrainProcess, String> {
        let env = |k: &str| std::env::var(k).ok();
        let exe = std::env::current_exe().ok();
        let launcher = locate(&env, &|p: &Path| p.is_file(), exe.as_deref());
        Self::start_with(launcher, log_path(&env), BRAIN_PORT, secrets)
    }

    pub fn start_with(
        launcher: Option<BrainLauncher>,
        log: Option<PathBuf>,
        port: u16,
        secrets: Vec<(String, String)>,
    ) -> Result<BrainProcess, String> {
        let mut b = BrainProcess {
            launcher,
            log,
            port,
            secrets,
            child: None,
        };
        b.ensure()?;
        Ok(b)
    }

    /// Start our brain unless one already listens.
    fn ensure(&mut self) -> Result<(), String> {
        if port_open(self.port) {
            return Ok(());
        }
        let launcher = self.launcher.as_ref().ok_or(
            "no brain found: set FREEFALL_BRAIN_PYTHON, use the AppImage, or install freefall (pipx install freefall)",
        )?;
        let mut cmd = launcher.serve_command(self.port);
        cmd.env("FREEFALL_EXIT_WITH_APP", "1");
        cmd.envs(self.secrets.iter().map(|(k, v)| (k, v)));
        let log = match &self.log {
            Some(p) => Some(open_log(p).map_err(|e| format!("could not open the brain log {}: {e}", p.display()))?),
            None => None,
        };
        let child = ManagedChild::spawn(cmd, log.as_ref())
            .map_err(|e| format!("could not start the brain ({}): {e}", launcher.program().display()))?;
        self.child = Some(child);
        Ok(())
    }

    /// True when the brain was already running and this app did not start it.
    pub fn is_external(&self) -> bool {
        self.child.is_none()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.child.id())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/v1/session", self.port)
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log.as_deref()
    }

    pub fn launcher(&self) -> Option<&BrainLauncher> {
        self.launcher.as_ref()
    }

    /// After a settings or key change: stop our brain and start a new one
    /// with `secrets` (None keeps the current ones). An external brain is
    /// left alone; it keeps its own settings.
    pub fn restart(&mut self, secrets: Option<Vec<(String, String)>>) -> Result<(), String> {
        if let Some(s) = secrets {
            self.secrets = s;
        }
        if self.child.is_none() && port_open(self.port) {
            return Ok(());
        }
        if let Some(mut c) = self.child.take() {
            c.stop();
        }
        // The old process may hold the port a moment after it exits.
        let deadline = Instant::now() + STOP_GRACE;
        while port_open(self.port) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        self.ensure()
    }

    /// Polls the port until the brain accepts connections. Fails early when
    /// the brain we started exits (the log says why).
    pub fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            // Our child first: if it died, whatever answers on the port is
            // not the brain we started.
            if let Some(status) = self.child.as_mut().and_then(ManagedChild::exited) {
                self.child = None;
                return Err(format!("the brain exited ({status}); see {}", self.log_hint()));
            }
            if port_open(self.port) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the brain did not listen on 127.0.0.1:{} within {} s; see {}",
                    self.port,
                    timeout.as_secs(),
                    self.log_hint()
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    /// The on-device speech model command (`install`/`status`/`remove`
    /// [model]); None when no brain was found. Run it with piped stdout and
    /// read its `progress`/`ready`/`error` lines.
    pub fn speech_model_cmd(&self, args: &[&str]) -> Option<Command> {
        self.launcher.as_ref().map(|l| l.speech_model_command(args))
    }

    fn log_hint(&self) -> String {
        self.log
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the brain log".into())
    }
}

impl Drop for BrainProcess {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            c.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn args(c: &Command) -> Vec<String> {
        c.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn search_order() {
        let files: HashSet<PathBuf> = [
            "/opt/py/bin/python3",
            "/app/python/bin/python3",
            "/src/repo/.venv/bin/python",
            "/usr/local/bin/freefall",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let is_file = |p: &Path| files.contains(p);
        let env_with = |py: Option<&'static str>| {
            move |k: &str| match k {
                "FREEFALL_BRAIN_PYTHON" => py.map(String::from),
                "PATH" => Some("relative:/usr/bin:/usr/local/bin".into()),
                _ => None,
            }
        };
        let py = |p: &str| Some(BrainLauncher::Python(PathBuf::from(p)));

        let appimage = Path::new("/app/usr/bin/freefall-linux");
        let checkout = Path::new("/src/repo/clients/target/debug/freefall-linux");
        let elsewhere = Path::new("/opt/other/bin/freefall-linux");

        assert_eq!(
            locate(&env_with(Some("/opt/py/bin/python3")), &is_file, Some(appimage)),
            py("/opt/py/bin/python3")
        );
        // An explicit choice that does not exist is not silently replaced.
        assert_eq!(
            locate(&env_with(Some("/missing/python")), &is_file, Some(appimage)),
            None
        );
        assert_eq!(
            locate(&env_with(None), &is_file, Some(appimage)),
            py("/app/python/bin/python3")
        );
        assert_eq!(
            locate(&env_with(None), &is_file, Some(checkout)),
            py("/src/repo/.venv/bin/python")
        );
        let script = Some(BrainLauncher::Script(PathBuf::from("/usr/local/bin/freefall")));
        assert_eq!(locate(&env_with(None), &is_file, Some(elsewhere)), script);
        assert_eq!(locate(&env_with(None), &is_file, None), script);
        assert_eq!(locate(&|_| None, &is_file, Some(elsewhere)), None);
    }

    #[test]
    fn commands_are_loopback_and_isolated() {
        let py = BrainLauncher::Python(PathBuf::from("/app/python/bin/python3"));
        let serve = py.serve_command(BRAIN_PORT);
        assert_eq!(serve.get_program(), "/app/python/bin/python3");
        assert_eq!(
            args(&serve),
            [
                "-I",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8765"
            ]
        );
        assert_eq!(
            args(&py.speech_model_command(&["install", "parakeet:v3"])),
            ["-I", "-m", "freefall.cli", "speech-model", "install", "parakeet:v3"]
        );
        let script = BrainLauncher::Script(PathBuf::from("/usr/bin/freefall"));
        assert_eq!(
            args(&script.serve_command(9000)),
            ["serve", "--host", "127.0.0.1", "--port", "9000"]
        );
        assert_eq!(
            args(&script.speech_model_command(&["status"])),
            ["speech-model", "status"]
        );
    }

    #[test]
    fn log_path_follows_xdg_state() {
        let env = |k: &str| match k {
            "XDG_STATE_HOME" => Some("/state".to_string()),
            _ => None,
        };
        assert_eq!(log_path(&env), Some(PathBuf::from("/state/freefall/brain.log")));
        let home = |k: &str| (k == "HOME").then(|| "/h".to_string());
        assert_eq!(
            log_path(&home),
            Some(PathBuf::from("/h/.local/state/freefall/brain.log"))
        );
    }

    #[test]
    fn log_is_private() {
        let dir = std::env::temp_dir().join(format!("ff-brainlog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("freefall").join("brain.log");
        drop(open_log(&path).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            drop(open_log(&path).unwrap());
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_never_shows_secret_values() {
        let b = BrainProcess {
            launcher: None,
            log: None,
            port: BRAIN_PORT,
            secrets: vec![("OPENROUTER_API_KEY".into(), "value-that-must-not-show".into())],
            child: None,
        };
        let s = format!("{b:?}");
        assert!(s.contains("OPENROUTER_API_KEY") && !s.contains("value-that-must-not-show"));
        assert!(b.is_external() && b.speech_model_cmd(&["status"]).is_none());
        assert_eq!(b.url(), "ws://127.0.0.1:8765/v1/session");
    }

    /// The two tests that free a port and expect it to stay free run one at a time.
    static PORT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn port_probe_and_readiness() {
        let _serial = PORT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(port_open(port));
        // Something already listens: used as is, nothing started, no launcher needed.
        let mut b = BrainProcess::start_with(None, None, port, vec![("K".into(), "v".into())]).unwrap();
        assert!(b.is_external());
        b.wait_ready(Duration::from_secs(1)).unwrap();
        b.restart(None).unwrap();
        assert!(b.is_external());
        drop(l);
        // A parallel test may take the freed port at once; only check when it is free.
        if !port_open(port) {
            assert!(
                BrainProcess::start_with(None, None, port, Vec::new())
                    .unwrap_err()
                    .contains("no brain found")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_started_child_is_stopped_on_drop() {
        // `cat` exits when its stdin closes, like the brain with FREEFALL_EXIT_WITH_APP.
        let mut cat = ManagedChild::spawn(Command::new("cat"), None).unwrap();
        assert!(cat.exited().is_none());
        let t = Instant::now();
        cat.stop();
        assert!(cat.exited().is_some() && t.elapsed() < STOP_GRACE);

        // `sleep` ignores stdin: SIGTERM ends it.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let sleeper = ManagedChild::spawn(cmd, None).unwrap();
        let t = Instant::now();
        drop(sleeper);
        assert!(t.elapsed() < STOP_GRACE, "SIGTERM, not the SIGKILL fallback");
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_exits_fails_wait_ready() {
        let _serial = PORT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // A freed ephemeral port can answer again (reused, or a TCP
        // self-connect of the probe): take the first one that stays quiet.
        let mut b = (0..10)
            .find_map(|_| {
                let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                let port = l.local_addr().unwrap().port();
                drop(l);
                // `false` as a fake script: exits at once, never listens.
                let fake = BrainLauncher::Script(PathBuf::from("false"));
                let b = BrainProcess::start_with(Some(fake), None, port, Vec::new()).unwrap();
                (!b.is_external()).then_some(b)
            })
            .expect("a free port");
        let err = b.wait_ready(Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("exited"), "{err}");
        assert!(b.speech_model_cmd(&["status"]).is_some());
    }
}
