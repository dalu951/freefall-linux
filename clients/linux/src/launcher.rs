//! `open "name"` on Linux: a well-known home folder or an installed app.
//!
//! Resolution is pure apart from reading directories, and every directory
//! comes in through [`XdgDirs`], so tests run on fixture `.desktop` files on
//! any OS. Rules (fail closed):
//!
//! - Folders: `home`, `desktop`, `documents`, `downloads`, `music`,
//!   `pictures`, `videos` (`movies`), `public`, `templates` from
//!   `user-dirs.dirs` (falling back to the English name under `$HOME`), and
//!   `~` or `~/sub/dir`: no `..`, canonicalized (symlinks followed) and still
//!   inside `$HOME`. Only existing directories, never files: a file handed
//!   to `xdg-open` may be a `.desktop` launcher or a script. Absolute paths
//!   are refused. Folders open with `xdg-open <dir>`.
//! - Apps: the Desktop Entry files of `$XDG_DATA_HOME/applications` and
//!   `$XDG_DATA_DIRS/*/applications` (first one wins for the same desktop
//!   file ID; `Hidden=true` there deletes the entry). Matched
//!   case-insensitively on `Name` (any locale), the desktop file ID,
//!   `StartupWMClass` or the `Exec` program's file name, in that order.
//!   Skipped: `Type` other than `Application`, `NoDisplay=true` (handlers and
//!   helpers the user never sees as apps). Refused: `Terminal=true` (it
//!   needs a terminal running a command line) and an `Exec` whose program is
//!   a shell (`sh -c ...` runs a command line, not an app).
//! - `Exec` is split as the Desktop Entry spec says, without a shell: field
//!   codes (`%f %F %u %U %i %c %k` and the deprecated ones) are dropped,
//!   `%%` is a literal `%`, an unquoted reserved character refuses the entry.
//!
//! Nothing here goes through `sh`: the argv runs with `Command::new`.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Where to look, injected so tests use a temp dir.
#[derive(Debug, Clone, PartialEq)]
pub struct XdgDirs {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, holding `user-dirs.dirs`.
    pub config_home: PathBuf,
    /// `applications` directories in priority order.
    pub app_dirs: Vec<PathBuf>,
}

impl XdgDirs {
    /// From the environment, with the spec's defaults. Relative XDG values
    /// are invalid per the spec and ignored. (XDG paths are Unix paths, so
    /// "absolute" means a leading `/` on every OS the tests run on.)
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<XdgDirs, String> {
        let home = get("HOME")
            .filter(|h| h.starts_with('/'))
            .map(PathBuf::from)
            .ok_or("open: HOME is not set")?;
        let abs = |k: &str| get(k).filter(|v| v.starts_with('/')).map(PathBuf::from);
        let config_home = abs("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let data_home = abs("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let data_dirs: Vec<PathBuf> = get("XDG_DATA_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into())
            .split(':')
            .filter(|d| d.starts_with('/'))
            .map(PathBuf::from)
            .collect();
        let mut app_dirs = Vec::new();
        for d in std::iter::once(data_home).chain(data_dirs) {
            let a = d.join("applications");
            if !app_dirs.contains(&a) {
                app_dirs.push(a);
            }
        }
        Ok(XdgDirs {
            home,
            config_home,
            app_dirs,
        })
    }
}

/// What a target resolved to.
#[derive(Debug, Clone, PartialEq)]
pub enum Launch {
    Folder(PathBuf),
    App {
        /// Desktop file ID, e.g. `org.gnome.TextEditor`.
        id: String,
        name: String,
        argv: Vec<String>,
    },
}

impl Launch {
    /// The command line to run (never through a shell).
    pub fn argv(&self) -> Vec<String> {
        match self {
            Launch::Folder(p) => vec!["xdg-open".into(), p.to_string_lossy().into_owned()],
            Launch::App { argv, .. } => argv.clone(),
        }
    }
}

/// Runs an argv; injected so tests launch nothing.
pub type Spawn = Box<dyn FnMut(&[String]) -> Result<(), String>>;

pub struct DesktopLauncher {
    dirs: XdgDirs,
    spawn: Spawn,
}

impl DesktopLauncher {
    pub fn new(dirs: XdgDirs) -> DesktopLauncher {
        DesktopLauncher::with_spawn(dirs, Box::new(spawn_detached))
    }

    pub fn from_env() -> Result<DesktopLauncher, String> {
        Ok(DesktopLauncher::new(XdgDirs::from_env(&|k| std::env::var(k).ok())?))
    }

    pub fn with_spawn(dirs: XdgDirs, spawn: Spawn) -> DesktopLauncher {
        DesktopLauncher { dirs, spawn }
    }

    pub fn resolve(&self, target: &str) -> Result<Launch, String> {
        resolve(target, &self.dirs)
    }

    /// Open a folder or start an app. The mode gate is the caller's.
    pub fn open(&mut self, target: &str) -> Result<(), String> {
        let launch = self.resolve(target)?;
        (self.spawn)(&launch.argv())
    }
}

/// Whether a process command line (`/proc/<pid>/cmdline`, NUL-separated) is
/// the program a desktop entry starts: the same file name, also as the script
/// an interpreter runs (`python3 /usr/bin/app`). Wrappers that start many
/// different apps (`env`, `flatpak`, `snap`, ...) never count.
pub fn same_program(argv: &[String], cmdline: &[u8]) -> bool {
    const WRAPPERS: [&str; 6] = ["env", "flatpak", "snap", "gapplication", "gtk-launch", "xdg-open"];
    let file = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let Some(want) = argv.first().map(|p| file(p)) else {
        return false;
    };
    // `python3 app.py`: the interpreter alone says nothing about the app.
    if want.is_empty() || WRAPPERS.contains(&want.as_str()) || is_interpreter(&want) {
        return false;
    }
    let mut parts = cmdline.split(|b| *b == 0).map(|p| file(&String::from_utf8_lossy(p)));
    match parts.next() {
        Some(p) if p == want => true,
        Some(p) if is_interpreter(&p) => parts.next().is_some_and(|script| script == want),
        _ => false,
    }
}

fn is_interpreter(program: &str) -> bool {
    ["python", "perl", "ruby", "node", "gjs", "java", "bash", "sh"]
        .iter()
        .any(|i| {
            program
                .strip_prefix(i)
                .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        })
}

/// Start without a shell, detached from our stdio; a thread reaps it.
fn spawn_detached(argv: &[String]) -> Result<(), String> {
    let (bin, args) = argv.split_first().ok_or("open: empty command")?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("open: could not start {bin}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Spoken folder name -> `user-dirs.dirs` key and English fallback. `None`
/// is the home folder itself.
const FOLDERS: &[(&str, Option<(&str, &str)>)] = &[
    ("home", None),
    ("home folder", None),
    ("desktop", Some(("XDG_DESKTOP_DIR", "Desktop"))),
    ("documents", Some(("XDG_DOCUMENTS_DIR", "Documents"))),
    ("downloads", Some(("XDG_DOWNLOAD_DIR", "Downloads"))),
    ("music", Some(("XDG_MUSIC_DIR", "Music"))),
    ("pictures", Some(("XDG_PICTURES_DIR", "Pictures"))),
    ("videos", Some(("XDG_VIDEOS_DIR", "Videos"))),
    ("movies", Some(("XDG_VIDEOS_DIR", "Videos"))),
    ("public", Some(("XDG_PUBLICSHARE_DIR", "Public"))),
    ("templates", Some(("XDG_TEMPLATES_DIR", "Templates"))),
];

pub fn resolve(target: &str, dirs: &XdgDirs) -> Result<Launch, String> {
    let t = target.trim();
    if t.is_empty() || t.contains('\0') {
        return Err("open needs an app or folder name".into());
    }
    if t == "~" || t.starts_with("~/") {
        return home_path(t.trim_start_matches('~').trim_start_matches('/'), dirs).map(Launch::Folder);
    }
    if t.starts_with('~') || t.contains('/') {
        return Err(format!(
            "open: {t} is not a folder name, an app name or a path under ~/"
        ));
    }
    let low = t.to_lowercase();
    if let Some((_, folder)) = FOLDERS.iter().find(|(n, _)| *n == low) {
        let path = match folder {
            None => dirs.home.clone(),
            Some((key, english)) => user_dir(&dirs.config_home, &dirs.home, key).unwrap_or(dirs.home.join(english)),
        };
        return existing_dir(&path).map(Launch::Folder);
    }
    find_app(&low, &dirs.app_dirs)
}

/// `~/rest`: no `..`, and after following symlinks still inside home.
fn home_path(rest: &str, dirs: &XdgDirs) -> Result<PathBuf, String> {
    let rel = Path::new(rest);
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err("open: paths under ~/ may not contain .. or start at the root".into());
    }
    let home = dirs
        .home
        .canonicalize()
        .map_err(|e| format!("open: home folder: {e}"))?;
    let path = existing_dir(&dirs.home.join(rel))?;
    if !path.starts_with(&home) {
        return Err("open: that folder is outside the home folder".into());
    }
    Ok(path)
}

fn existing_dir(p: &Path) -> Result<PathBuf, String> {
    match p.canonicalize() {
        Ok(c) if c.is_dir() => Ok(c),
        Ok(_) => Err(format!("open: {} is not a folder", p.display())),
        Err(_) => Err(format!("open: no folder {}", p.display())),
    }
}

/// One `XDG_*_DIR` from `user-dirs.dirs`: `"$HOME/sub"` or an absolute path.
fn user_dir(config_home: &Path, home: &Path, key: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(config_home.join("user-dirs.dirs")).ok()?;
    parse_user_dir(&text, home, key)
}

pub fn parse_user_dir(text: &str, home: &Path, key: &str) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let (k, v) = line.trim().split_once('=')?;
        if k.trim() != key {
            return None;
        }
        let v = v.trim().strip_prefix('"')?.strip_suffix('"')?;
        if v == "$HOME" || v == "$HOME/" {
            // Unset dirs point at home; that is not the named folder.
            None
        } else if let Some(rest) = v.strip_prefix("$HOME/") {
            Some(home.join(rest))
        } else if v.starts_with('/') {
            Some(PathBuf::from(v))
        } else {
            None
        }
    })
}

/// One parsed `[Desktop Entry]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesktopEntry {
    pub id: String,
    pub name: String,
    /// `Name` in every locale given, `Name` first.
    pub names: Vec<String>,
    /// `GenericName` and `Keywords` in every locale ("Rechner" for the
    /// GNOME Calculator in German): matched only when no name matches.
    pub keywords: Vec<String>,
    pub exec: Option<String>,
    pub wm_class: Option<String>,
    pub kind: Option<String>,
    pub hidden: bool,
    pub no_display: bool,
    pub terminal: bool,
}

/// Keys of the `[Desktop Entry]` group only; other groups (actions) and
/// comments are skipped. Values are unescaped (`\s \n \t \r \\`).
pub fn parse_desktop_entry(id: &str, text: &str) -> DesktopEntry {
    let mut e = DesktopEntry {
        id: id.into(),
        ..Default::default()
    };
    let mut in_main = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), unescape_value(v.trim()));
        let yes = v == "true";
        match k {
            "Name" => {
                e.name = v.clone();
                e.names.insert(0, v);
            }
            _ if k.starts_with("Name[") => e.names.push(v),
            _ if k == "GenericName" || k.starts_with("GenericName[") => e.keywords.push(v),
            _ if k == "Keywords" || k.starts_with("Keywords[") => {
                e.keywords
                    .extend(v.split(';').map(str::trim).filter(|w| !w.is_empty()).map(String::from));
            }
            "Exec" => e.exec = Some(v),
            "StartupWMClass" => e.wm_class = Some(v),
            "Type" => e.kind = Some(v),
            "Hidden" => e.hidden = yes,
            "NoDisplay" => e.no_display = yes,
            "Terminal" => e.terminal = yes,
            _ => {}
        }
    }
    e
}

/// The general string escapes of the Desktop Entry spec.
fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Characters that must be quoted in `Exec` (spec "reserved").
const RESERVED: &str = " \t\n\"'\\><~|&;$*?#()`";

/// `Exec` (already string-unescaped) to an argv, as the spec quotes it.
/// Field codes are dropped; a code inside a word is removed from it.
pub fn parse_exec(exec: &str) -> Result<Vec<String>, String> {
    let bad = |why: &str| Err(format!("open: unusable Exec line ({why})"));
    let mut argv: Vec<String> = Vec::new();
    let mut chars = exec.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| *c == ' ') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut word = String::new();
        let mut had_code = false;
        let mut quoted = false;
        while let Some(&c) = chars.peek() {
            if c == ' ' {
                break;
            }
            chars.next();
            match c {
                '"' => {
                    quoted = true;
                    loop {
                        match chars.next() {
                            None => return bad("unclosed quote"),
                            Some('"') => break,
                            Some('\\') => match chars.next() {
                                Some(e @ ('"' | '`' | '$' | '\\')) => word.push(e),
                                _ => return bad("bad escape in quotes"),
                            },
                            Some(q) => word.push(q),
                        }
                    }
                }
                '%' => match chars.next() {
                    Some('%') => word.push('%'),
                    Some('f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {
                        had_code = true
                    }
                    _ => return bad("unknown field code"),
                },
                _ if RESERVED.contains(c) => return bad("unquoted reserved character"),
                _ => word.push(c),
            }
        }
        if !(word.is_empty() && had_code && !quoted) {
            argv.push(word);
        }
    }
    if argv.first().is_none_or(|p| p.is_empty()) {
        return bad("no program");
    }
    Ok(argv)
}

const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "fish", "ksh", "mksh", "csh", "tcsh"];

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Every desktop file under the app dirs, first ID wins (Hidden included,
/// so a user's `Hidden=true` masks the system entry).
pub fn scan_entries(app_dirs: &[PathBuf]) -> Vec<DesktopEntry> {
    let mut out: Vec<DesktopEntry> = Vec::new();
    for dir in app_dirs {
        let mut files = Vec::new();
        collect_desktop_files(dir, "", &mut files, 0);
        files.sort();
        for (id, path) in files {
            if out.iter().any(|e| e.id == id) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push(parse_desktop_entry(&id, &text));
            }
        }
    }
    out
}

/// Subdirectories make the ID with `-` (spec "desktop file ID").
fn collect_desktop_files(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>, depth: u32) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let path = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if depth < 4 {
                collect_desktop_files(&path, &format!("{prefix}{name}-"), out, depth + 1);
            }
        } else if let Some(stem) = name.strip_suffix(".desktop") {
            out.push((format!("{prefix}{stem}"), path));
        }
    }
}

fn find_app(low: &str, app_dirs: &[PathBuf]) -> Result<Launch, String> {
    let entries: Vec<DesktopEntry> = scan_entries(app_dirs)
        .into_iter()
        .filter(|e| !e.hidden && !e.no_display && e.kind.as_deref() == Some("Application"))
        .collect();
    let program = |e: &DesktopEntry| {
        e.exec
            .as_deref()
            .and_then(|x| parse_exec(x).ok())
            .map(|a| basename(&a[0]).to_lowercase())
    };
    let tiers: [&dyn Fn(&DesktopEntry) -> bool; 4] = [
        &|e| e.names.iter().any(|n| n.to_lowercase() == low),
        &|e| e.id.to_lowercase() == low,
        &|e| e.wm_class.as_deref().is_some_and(|w| w.to_lowercase() == low),
        &|e| program(e).as_deref() == Some(low),
    ];
    let by_keyword = || {
        // A keyword or generic name counts only when one app has it.
        let mut hits = entries
            .iter()
            .filter(|e| e.keywords.iter().any(|k| k.to_lowercase() == low));
        match (hits.next(), hits.next()) {
            (Some(one), None) => Some(one),
            _ => None,
        }
    };
    let hit = tiers
        .iter()
        .find_map(|matches| entries.iter().find(|e| matches(e)))
        .or_else(by_keyword)
        .ok_or_else(|| format!("open: no app or folder named {low}"))?;
    if hit.terminal {
        return Err(format!(
            "open: {} runs in a terminal; Freefall does not start those",
            hit.name
        ));
    }
    let argv = parse_exec(hit.exec.as_deref().ok_or("open: the app has no Exec line")?)?;
    if SHELLS.contains(&basename(&argv[0])) {
        return Err(format!(
            "open: {} starts a shell command line; Freefall does not run those",
            hit.name
        ));
    }
    Ok(Launch::App {
        id: hit.id.clone(),
        name: hit.name.clone(),
        argv,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh fixture tree under the OS temp dir, removed on drop.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Fixture {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "freefall-launcher-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Fixture(dir)
        }
        fn write(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        fn mkdir(&self, rel: &str) {
            std::fs::create_dir_all(self.0.join(rel)).unwrap();
        }
        fn dirs(&self) -> XdgDirs {
            XdgDirs {
                home: self.0.join("home"),
                config_home: self.0.join("home/.config"),
                app_dirs: vec![
                    self.0.join("home/.local/share/applications"),
                    self.0.join("usr/share/applications"),
                ],
            }
        }
        fn canon(&self, rel: &str) -> PathBuf {
            self.0.join(rel).canonicalize().unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn app(name: &str, exec: &str, extra: &str) -> String {
        format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n{extra}")
    }

    fn argv_of(l: Result<Launch, String>) -> Vec<String> {
        match l.unwrap() {
            Launch::App { argv, .. } => argv,
            other => panic!("not an app: {other:?}"),
        }
    }

    #[test]
    fn a_running_process_is_matched_by_its_program_never_by_a_wrapper() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let calc = argv(&["gnome-calculator"]);
        assert!(same_program(
            &calc,
            b"/usr/bin/gnome-calculator\0--gapplication-service\0"
        ));
        assert!(same_program(
            &argv(&["/usr/bin/gedit"]),
            b"python3.12\0/usr/bin/gedit\0"
        ));
        assert!(!same_program(&calc, b"/usr/bin/gnome-calendar\0"));
        assert!(!same_program(&calc, b""));
        // The app's name as a mere argument is not the app.
        assert!(!same_program(&calc, b"less\0gnome-calculator\0"));
        let flatpak = argv(&["flatpak", "run", "org.a"]);
        assert!(!same_program(&flatpak, b"flatpak\0run\0org.b\0"));
        assert!(!same_program(&argv(&["python3", "a.py"]), b"python3\0b.py\0"));
        assert!(!same_program(&[], b"x\0"));
    }

    #[test]
    fn env_defaults_and_overrides() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        let d = XdgDirs::from_env(&env(&[("HOME", "/h")])).unwrap();
        assert_eq!(d.config_home, PathBuf::from("/h/.config"));
        assert_eq!(
            d.app_dirs,
            [
                "/h/.local/share/applications",
                "/usr/local/share/applications",
                "/usr/share/applications"
            ]
            .map(PathBuf::from)
        );
        let d = XdgDirs::from_env(&env(&[
            ("HOME", "/h"),
            ("XDG_DATA_HOME", "/d"),
            ("XDG_CONFIG_HOME", "rel"),
            ("XDG_DATA_DIRS", "/a:rel:/b:/a"),
        ]))
        .unwrap();
        assert_eq!(d.config_home, PathBuf::from("/h/.config"), "relative is ignored");
        assert_eq!(
            d.app_dirs,
            ["/d/applications", "/a/applications", "/b/applications"].map(PathBuf::from)
        );
        assert!(XdgDirs::from_env(&env(&[])).is_err());
        assert!(XdgDirs::from_env(&env(&[("HOME", "relative")])).is_err());
    }

    #[test]
    fn user_dirs_file() {
        let text = "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Herunterladen\"\nXDG_MUSIC_DIR=\"/srv/music\"\nXDG_PUBLICSHARE_DIR=\"$HOME/\"\nXDG_VIDEOS_DIR=relative\n";
        let home = Path::new("/h");
        assert_eq!(
            parse_user_dir(text, home, "XDG_DOWNLOAD_DIR"),
            Some(PathBuf::from("/h/Herunterladen"))
        );
        assert_eq!(
            parse_user_dir(text, home, "XDG_MUSIC_DIR"),
            Some(PathBuf::from("/srv/music"))
        );
        assert_eq!(parse_user_dir(text, home, "XDG_PUBLICSHARE_DIR"), None);
        assert_eq!(parse_user_dir(text, home, "XDG_VIDEOS_DIR"), None);
        assert_eq!(parse_user_dir(text, home, "XDG_DESKTOP_DIR"), None);
    }

    #[test]
    fn known_folders_and_paths_under_home() {
        let f = Fixture::new();
        for d in ["home/Desktop", "home/Herunterladen", "home/Documents/Work", "outside"] {
            f.mkdir(d);
        }
        f.write(
            "home/.config/user-dirs.dirs",
            "XDG_DOWNLOAD_DIR=\"$HOME/Herunterladen\"\n",
        );
        f.write("home/notes.txt", "x");
        let dirs = f.dirs();
        let folder = |t: &str| resolve(t, &dirs);
        assert_eq!(folder("Downloads"), Ok(Launch::Folder(f.canon("home/Herunterladen"))));
        assert_eq!(folder("desktop"), Ok(Launch::Folder(f.canon("home/Desktop"))));
        assert_eq!(folder("Home"), Ok(Launch::Folder(f.canon("home"))));
        assert_eq!(folder("~"), Ok(Launch::Folder(f.canon("home"))));
        assert_eq!(
            folder("~/Documents/Work"),
            Ok(Launch::Folder(f.canon("home/Documents/Work")))
        );
        assert_eq!(
            folder("~/Documents/./Work/"),
            Ok(Launch::Folder(f.canon("home/Documents/Work")))
        );
        assert!(folder("music").unwrap_err().contains("no folder"), "missing");
        assert!(
            folder("~/notes.txt").unwrap_err().contains("not a folder"),
            "files never open"
        );
        assert!(folder("~/Documents/../Desktop").unwrap_err().contains(".."));
        assert!(folder("~/../outside").is_err());
        assert!(folder("~//etc").is_err());
        assert!(folder("/etc").is_err(), "absolute paths are refused");
        assert!(folder("~someone").is_err());
        assert!(folder("Documents/Work").is_err());
        assert!(folder("").is_err());
        assert!(folder("a\0b").is_err());
        let argv = Launch::Folder(PathBuf::from("/h/Downloads")).argv();
        assert_eq!(argv, ["xdg-open", "/h/Downloads"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_home_is_refused() {
        let f = Fixture::new();
        f.mkdir("home");
        f.mkdir("outside");
        std::os::unix::fs::symlink(f.0.join("outside"), f.0.join("home/escape")).unwrap();
        assert!(
            resolve("~/escape", &f.dirs())
                .unwrap_err()
                .contains("outside the home folder")
        );
    }

    #[test]
    fn exec_lines_split_without_a_shell() {
        let p = |s: &str| parse_exec(s);
        assert_eq!(p("gedit %U"), Ok(vec!["gedit".to_string()]));
        assert_eq!(
            p("/usr/bin/flatpak run --branch=stable org.gnome.Maps %u"),
            Ok(["/usr/bin/flatpak", "run", "--branch=stable", "org.gnome.Maps"]
                .map(String::from)
                .to_vec())
        );
        assert_eq!(
            p(r#""/opt/My App/app"  --name "a \"b\" \$c \\d" %F"#),
            Ok(["/opt/My App/app", "--name", r#"a "b" $c \d"#]
                .map(String::from)
                .to_vec())
        );
        assert_eq!(
            p("app --icon=%i %c %k --x"),
            Ok(["app", "--icon=", "--x"].map(String::from).to_vec())
        );
        assert_eq!(p("app 100%%"), Ok(["app", "100%"].map(String::from).to_vec()));
        assert_eq!(
            p(r#"app """#),
            Ok(["app", ""].map(String::from).to_vec()),
            "an empty quoted arg stays"
        );
        for bad in [
            "",
            "  %U",
            "app %z",
            "app 'x'",
            "app | rm",
            "app; rm",
            "app $HOME",
            "app > out",
            "app `id`",
            r#"app "open"#,
            r#"app "\n""#,
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn desktop_entries_parse_the_main_group_only() {
        let e = parse_desktop_entry(
            "org.x.Edit",
            "# c\n[Desktop Entry]\nName=Text Editor\nName[de]=Texteditor\nExec=edit\\s--new %U\nStartupWMClass=XEdit\nType=Application\nNoDisplay=false\nTerminal=false\n\n[Desktop Action new]\nName=New Window\nExec=evil\n",
        );
        assert_eq!(e.name, "Text Editor");
        assert_eq!(e.names, ["Text Editor", "Texteditor"]);
        assert_eq!(e.exec.as_deref(), Some("edit --new %U"));
        assert_eq!(e.wm_class.as_deref(), Some("XEdit"));
        assert_eq!(e.kind.as_deref(), Some("Application"));
        assert!(!e.hidden && !e.no_display && !e.terminal);
    }

    #[test]
    fn a_unique_keyword_finds_the_app() {
        let f = Fixture::new();
        f.mkdir("home");
        let sys = "usr/share/applications";
        f.write(
            &format!("{sys}/org.gnome.Calculator.desktop"),
            &app(
                "Calculator",
                "/usr/bin/flatpak run --command=gnome-calculator org.gnome.Calculator",
                "Name[de]=Taschenrechner\nKeywords[de]=Taschenrechner;Rechner;Arithmetisch;\n",
            ),
        );
        f.write(
            &format!("{sys}/a.desktop"),
            &app("Alpha", "alpha", "Keywords=shared;\n"),
        );
        f.write(
            &format!("{sys}/b.desktop"),
            &app("Beta", "beta", "GenericName=shared\n"),
        );
        let dirs = f.dirs();
        assert_eq!(argv_of(resolve("Taschenrechner", &dirs))[0], "/usr/bin/flatpak");
        assert_eq!(argv_of(resolve("rechner", &dirs))[0], "/usr/bin/flatpak");
        assert!(
            resolve("shared", &dirs).is_err(),
            "a keyword two apps share opens neither"
        );
    }

    #[test]
    fn apps_resolve_from_desktop_files() {
        let f = Fixture::new();
        f.mkdir("home");
        let sys = "usr/share/applications";
        f.write(
            &format!("{sys}/org.gnome.TextEditor.desktop"),
            &app(
                "Text Editor",
                "gnome-text-editor %U",
                "Name[de]=Texteditor\nStartupWMClass=gnome-text-editor-win\n",
            ),
        );
        f.write(
            &format!("{sys}/firefox.desktop"),
            &app("Firefox Web Browser", "/usr/lib/firefox/firefox %u", ""),
        );
        f.write(&format!("{sys}/kde/dolphin.desktop"), &app("Dolphin", "dolphin %u", ""));
        f.write(&format!("{sys}/htop.desktop"), &app("Htop", "htop", "Terminal=true\n"));
        f.write(
            &format!("{sys}/helper.desktop"),
            &app("Helper", "helper %u", "NoDisplay=true\n"),
        );
        f.write(
            &format!("{sys}/link.desktop"),
            "[Desktop Entry]\nType=Link\nName=Link\nURL=https://example.org\n",
        );
        f.write(
            &format!("{sys}/wrapped.desktop"),
            &app("Wrapped", r#"sh -c "echo hi""#, ""),
        );
        f.write(&format!("{sys}/broken.desktop"), &app("Broken", "broken 'x'", ""));
        f.write(&format!("{sys}/masked.desktop"), &app("Masked", "masked", ""));
        f.write(&format!("{sys}/notes.txt"), &app("Notes", "notes", ""));
        // The user's copy overrides the system one with the same ID.
        f.write(
            "home/.local/share/applications/masked.desktop",
            "[Desktop Entry]\nHidden=true\n",
        );
        f.write(
            "home/.local/share/applications/firefox.desktop",
            &app("Firefox", "/opt/firefox-nightly/firefox --private-window %u", ""),
        );
        let dirs = f.dirs();
        let r = |t: &str| resolve(t, &dirs);
        assert_eq!(
            r("text editor"),
            Ok(Launch::App {
                id: "org.gnome.TextEditor".into(),
                name: "Text Editor".into(),
                argv: vec!["gnome-text-editor".into()]
            })
        );
        assert_eq!(argv_of(r("Texteditor")), ["gnome-text-editor"], "localized name");
        assert_eq!(
            argv_of(r("org.gnome.texteditor")),
            ["gnome-text-editor"],
            "desktop file ID"
        );
        assert_eq!(argv_of(r("GNOME-TEXT-EDITOR-WIN")), ["gnome-text-editor"], "WM class");
        assert_eq!(argv_of(r("gnome-text-editor")), ["gnome-text-editor"], "Exec program");
        assert_eq!(
            argv_of(r("firefox")),
            ["/opt/firefox-nightly/firefox", "--private-window"],
            "the user's entry wins"
        );
        assert_eq!(argv_of(r("kde-dolphin")), ["dolphin"], "subdirectory IDs use -");
        assert_eq!(argv_of(r("dolphin")), ["dolphin"]);
        assert!(r("htop").unwrap_err().contains("terminal"));
        assert!(r("helper").unwrap_err().contains("no app"), "NoDisplay is skipped");
        assert!(r("link").unwrap_err().contains("no app"), "not an Application");
        assert!(r("wrapped").unwrap_err().contains("shell"));
        assert!(r("broken").unwrap_err().contains("Exec"));
        assert!(
            r("masked").unwrap_err().contains("no app"),
            "Hidden in the user dir masks it"
        );
        assert!(r("notes").unwrap_err().contains("no app"), "only .desktop files");
        assert!(r("nonexistent").is_err());
    }

    #[test]
    fn open_spawns_the_resolved_argv_only() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let f = Fixture::new();
        f.mkdir("home/Downloads");
        f.write(
            "usr/share/applications/calc.desktop",
            &app("Calculator", "gnome-calculator", ""),
        );
        let ran: Rc<RefCell<Vec<Vec<String>>>> = Rc::default();
        let log = ran.clone();
        let mut l = DesktopLauncher::with_spawn(
            f.dirs(),
            Box::new(move |argv| {
                log.borrow_mut().push(argv.to_vec());
                Ok(())
            }),
        );
        l.open("calculator").unwrap();
        l.open("downloads").unwrap();
        assert!(l.open("nothing here").is_err());
        let downloads = f.canon("home/Downloads").to_string_lossy().into_owned();
        assert_eq!(
            *ran.borrow(),
            vec![
                vec!["gnome-calculator".to_string()],
                vec!["xdg-open".to_string(), downloads]
            ]
        );
    }
}
