//! The app's own settings: `$XDG_CONFIG_HOME/freefall/linux-app.json`.
//!
//! Only non-secret choices live here. API keys belong in the keyring; a
//! custom OpenAI-compatible endpoint stores its base URL and the *name* of
//! the environment variable that holds its key. Anything that looks like a
//! key is refused on save, and a file that holds one is not loaded.
//!
//! The file is parsed field by field with `serde_json::Value`: unknown fields
//! are ignored, a field with the wrong type falls back to its default, and a
//! file that is not JSON at all is kept as `linux-app.json.bak` before the
//! defaults are used. Writes are atomic (temp file + rename) with mode 0600.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode};
use serde_json::{Map, Value, json};

pub const FILE_NAME: &str = "linux-app.json";

/// A custom OpenAI-compatible endpoint: where it is, and which environment
/// variable (filled from the keyring) holds its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEndpoint {
    pub base_url: String,
    pub key_env: String,
}

/// The brain's risk tolerance (`freefall serve --risk-level`, config
/// `risk_level`). No level lowers the brain's floor: deny rules, the delete
/// and send shortcuts, typed line breaks and risky names (send, delete, pay,
/// credentials) always ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RiskLevel {
    /// Also asks on a middle risk score and when the risk model fails.
    Careful,
    /// The brain's default.
    #[default]
    Normal,
    /// Opening a tab, menu or disclosure triangle by its element skips the risk model.
    Relaxed,
}

impl RiskLevel {
    pub const ALL: [RiskLevel; 3] = [RiskLevel::Careful, RiskLevel::Normal, RiskLevel::Relaxed];

    pub fn as_str(self) -> &'static str {
        match self {
            RiskLevel::Careful => "careful",
            RiskLevel::Normal => "normal",
            RiskLevel::Relaxed => "relaxed",
        }
    }

    pub fn parse(s: &str) -> Option<RiskLevel> {
        RiskLevel::ALL.into_iter().find(|l| l.as_str() == s)
    }

    /// The settings window's label.
    pub fn label(self) -> &'static str {
        match self {
            RiskLevel::Careful => "Careful (Vorsichtig)",
            RiskLevel::Normal => "Normal",
            RiskLevel::Relaxed => "Relaxed (Locker)",
        }
    }

    /// One line on what the level does, for the settings window.
    pub fn explain(self) -> &'static str {
        match self {
            RiskLevel::Careful => {
                "Asks more often: also on a medium risk score and whenever the risk check fails; \
                 the risk check always sees the screenshot."
            }
            RiskLevel::Normal => {
                "Asks before sending, deleting, paying or entering credentials, and on a high risk score."
            }
            RiskLevel::Relaxed => {
                "Like Normal, but opening a tab, menu or expander skips the risk check. \
                 Sending, deleting, paying and credentials still ask."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// `vendor:model` for the planner; None = the brain's own default.
    pub provider: Option<String>,
    pub decider: Option<String>,
    pub stt: Option<String>,
    pub stt_language: Option<String>,
    /// Never Drive unless `drive_allowed` (see [`Settings::start_mode`]).
    pub default_mode: Mode,
    pub drive_allowed: bool,
    pub confirmations: bool,
    pub speak_replies: bool,
    /// Hands-free talk: a click on the mic (or the toggle) keeps it open and
    /// each pause sends what was said, also while a task runs.
    pub hands_free: bool,
    pub auto_start_brain: bool,
    pub brain_url: String,
    pub onboarding_done: bool,
    pub custom_endpoint: Option<CustomEndpoint>,
    /// Push-to-talk keys on X11, like "ctrl+space" (see [`check_ptt_chord`]).
    pub ptt_chord: String,
    /// The brain's risk tolerance; the brain restarts when it changes.
    pub risk_level: RiskLevel,
    /// Ceiling for pre-authorized purchases ("Kauf ... bei Amazon, bis 20 €"),
    /// in whole units of the shop's currency; 0 turns them off. The brain
    /// restarts when it changes.
    pub preauth_max: u32,
}

/// The brain's default `preauth_max`.
pub const DEFAULT_PREAUTH_MAX: u32 = 25;
/// The highest ceiling the settings accept (the brain refuses more).
pub const MAX_PREAUTH_MAX: u32 = 10_000;

pub const DEFAULT_PTT_CHORD: &str = "ctrl+space";

/// The X11 push-to-talk chord syntax (`x11::PttChord::parse`), checked on
/// any OS: modifiers joined with '+', then one key that is no modifier.
pub fn check_ptt_chord(chord: &str) -> Result<(), String> {
    let parts: Vec<&str> = chord.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last().ok_or("empty push-to-talk chord")?;
    if key.is_empty() || crate::keysyms::modifier_keysym(key).is_some() {
        return Err(format!("push-to-talk chord needs a key that is no modifier: {chord}"));
    }
    crate::keysyms::keysym(key)?;
    for m in mods {
        let known =
            matches!(m.to_ascii_lowercase().as_str(), "logo" | "meta") || crate::keysyms::modifier_keysym(m).is_some();
        if !known {
            return Err(format!("not a modifier: {m}"));
        }
    }
    Ok(())
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            provider: None,
            decider: None,
            stt: None,
            stt_language: None,
            default_mode: Mode::DryRun,
            drive_allowed: false,
            confirmations: true,
            speak_replies: false,
            hands_free: false,
            auto_start_brain: true,
            brain_url: DEFAULT_BRAIN_URL.into(),
            onboarding_done: false,
            custom_endpoint: None,
            ptt_chord: DEFAULT_PTT_CHORD.into(),
            risk_level: RiskLevel::Normal,
            preauth_max: DEFAULT_PREAUTH_MAX,
        }
    }
}

impl Settings {
    /// The mode a new session starts in: Drive only with the stored consent.
    pub fn start_mode(&self) -> Mode {
        match self.default_mode {
            Mode::Drive if !self.drive_allowed => Mode::DryRun,
            m => m,
        }
    }

    /// From parsed JSON, field by field; bad or missing fields keep defaults.
    pub fn from_json(v: &Value) -> Settings {
        let d = Settings::default();
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let opt = |k: &str| s(k).filter(|x| !x.trim().is_empty());
        let b = |k: &str, def: bool| v.get(k).and_then(Value::as_bool).unwrap_or(def);
        let custom_endpoint = v.get("custom_endpoint").and_then(|c| {
            Some(CustomEndpoint {
                base_url: c.get("base_url")?.as_str()?.to_string(),
                key_env: c.get("key_env")?.as_str()?.to_string(),
            })
        });
        Settings {
            provider: opt("provider"),
            decider: opt("decider"),
            stt: opt("stt"),
            stt_language: opt("stt_language"),
            default_mode: s("default_mode")
                .and_then(|m| Mode::parse(&m))
                .unwrap_or(d.default_mode),
            drive_allowed: b("drive_allowed", d.drive_allowed),
            confirmations: b("confirmations", d.confirmations),
            speak_replies: b("speak_replies", d.speak_replies),
            hands_free: b("hands_free", d.hands_free),
            auto_start_brain: b("auto_start_brain", d.auto_start_brain),
            brain_url: opt("brain_url").unwrap_or(d.brain_url),
            onboarding_done: b("onboarding_done", d.onboarding_done),
            custom_endpoint,
            ptt_chord: opt("ptt_chord")
                .filter(|c| check_ptt_chord(c).is_ok())
                .unwrap_or(d.ptt_chord),
            // Missing: Normal. A value this app does not know (a typo, a
            // level from a newer version): fail closed to Careful.
            risk_level: match v.get("risk_level") {
                None | Some(Value::Null) => d.risk_level,
                Some(x) => x.as_str().and_then(RiskLevel::parse).unwrap_or(RiskLevel::Careful),
            },
            // Missing: the default. Anything else that is not a whole number
            // in range fails closed to 0 (pre-authorization off).
            preauth_max: match v.get("preauth_max") {
                None | Some(Value::Null) => d.preauth_max,
                Some(x) => x
                    .as_u64()
                    .filter(|n| *n <= u64::from(MAX_PREAUTH_MAX))
                    .map_or(0, |n| n as u32),
            },
        }
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        let mut put = |k: &str, v: Value| {
            m.insert(k.into(), v);
        };
        for (k, v) in [
            ("provider", &self.provider),
            ("decider", &self.decider),
            ("stt", &self.stt),
            ("stt_language", &self.stt_language),
        ] {
            if let Some(v) = v {
                put(k, json!(v));
            }
        }
        put("default_mode", json!(self.default_mode.as_str()));
        put("drive_allowed", json!(self.drive_allowed));
        put("confirmations", json!(self.confirmations));
        put("speak_replies", json!(self.speak_replies));
        put("hands_free", json!(self.hands_free));
        put("auto_start_brain", json!(self.auto_start_brain));
        put("brain_url", json!(self.brain_url));
        put("onboarding_done", json!(self.onboarding_done));
        put("ptt_chord", json!(self.ptt_chord));
        put("risk_level", json!(self.risk_level.as_str()));
        put("preauth_max", json!(self.preauth_max));
        if let Some(c) = &self.custom_endpoint {
            put("custom_endpoint", json!({"base_url": c.base_url, "key_env": c.key_env}));
        }
        Value::Object(m)
    }

    /// Refuses anything that looks like a secret, and a malformed key_env.
    pub fn validate(&self) -> Result<(), String> {
        refuse_secrets(&self.to_json(), "")?;
        check_ptt_chord(&self.ptt_chord)?;
        if let Some(c) = self.custom_endpoint.as_ref().filter(|c| !is_env_name(&c.key_env)) {
            return Err(format!(
                "custom_endpoint.key_env must be the name of an environment variable (like MY_PROVIDER_API_KEY), \
                 not the key itself; got {} characters that are not a variable name",
                c.key_env.len()
            ));
        }
        Ok(())
    }
}

/// `$<var>` when it is an absolute path, else `$HOME/<fallback>` (XDG base dirs).
pub fn xdg_dir(env: &dyn Fn(&str) -> Option<String>, var: &str, fallback: &str) -> Option<PathBuf> {
    if let Some(v) = env(var).filter(|v| Path::new(v).is_absolute()) {
        return Some(PathBuf::from(v));
    }
    env("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| Path::new(&h).join(fallback))
}

/// `$XDG_CONFIG_HOME/freefall/linux-app.json`.
pub fn settings_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    xdg_dir(env, "XDG_CONFIG_HOME", ".config").map(|d| d.join("freefall").join(FILE_NAME))
}

/// The settings and, when the file could not be used, why (for the UI).
/// A missing file gives the defaults silently; an unreadable or invalid one is
/// renamed to `<name>.bak` so the user's data is kept, not overwritten later.
pub fn load(path: &Path) -> (Settings, Option<String>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Settings::default(), None),
        Err(e) => {
            return (
                Settings::default(),
                Some(format!("could not read {}: {e}", path.display())),
            );
        }
    };
    let problem = match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() => {
            let s = Settings::from_json(&v);
            // A file someone edited by hand to hold a key: do not use it.
            match refuse_secrets(&v, "").and_then(|_| s.validate()) {
                Ok(()) => return (s, None),
                Err(e) => e,
            }
        }
        Ok(_) => "not a JSON object".to_string(),
        Err(e) => e.to_string(),
    };
    let bak = backup_path(path);
    let kept = match fs::rename(path, &bak) {
        Ok(()) => {
            let _ = set_private(&bak);
            format!("kept as {}", bak.display())
        }
        Err(e) => format!("could not keep a backup: {e}"),
    };
    (
        Settings::default(),
        Some(format!(
            "settings file {} was not usable ({problem}); {kept}; using defaults",
            path.display()
        )),
    )
}

/// Validates, then writes atomically with mode 0600 (directory 0700).
pub fn save(path: &Path, s: &Settings) -> Result<(), String> {
    s.validate()?;
    let dir = path.parent().ok_or("settings path has no directory")?;
    create_private_dir(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let mut text = serde_json::to_string_pretty(&s.to_json()).map_err(|e| e.to_string())?;
    text.push('\n');
    let tmp = dir.join(format!(".{FILE_NAME}.tmp-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let _ = fs::remove_file(&tmp);
        let mut f = create_private_file(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("could not write {}: {e}", path.display())
    })
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".bak");
    path.with_file_name(name)
}

/// New file, readable by the owner only.
pub(crate) fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

pub(crate) fn set_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Field names that only a secret would have (`key_env` names a variable).
fn secret_field(name: &str) -> bool {
    let n = name.to_ascii_lowercase().replace('-', "_");
    if n == "key_env" {
        return false;
    }
    [
        "api_key",
        "apikey",
        "secret",
        "token",
        "password",
        "passwd",
        "bearer",
        "credential",
    ]
    .iter()
    .any(|w| n.contains(w))
        || n == "key"
        || n.ends_with("_key")
}

/// Walks a JSON value; the first secret-looking field name or value is an error.
fn refuse_secrets(v: &Value, at: &str) -> Result<(), String> {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                let here = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
                if secret_field(k) {
                    return Err(format!(
                        "refusing to store `{here}`: API keys and tokens go in the keyring, not in settings"
                    ));
                }
                refuse_secrets(child, &here)?;
            }
            Ok(())
        }
        Value::Array(a) => a.iter().try_for_each(|c| refuse_secrets(c, at)),
        Value::String(s) if looks_like_secret(s) => Err(format!(
            "refusing to store `{at}`: the value looks like an API key or token; keys go in the keyring"
        )),
        _ => Ok(()),
    }
}

/// Known key prefixes, bearer headers, URLs with credentials, and long
/// high-entropy tokens. Model specs (`vendor:model/name`) and env var names pass.
pub fn looks_like_secret(s: &str) -> bool {
    let t = s.trim();
    const PREFIXES: [&str; 14] = [
        "sk-",
        "sk_",
        "pk_live",
        "rk_live",
        "AIza",
        "ghp_",
        "gho_",
        "ghs_",
        "github_pat_",
        "xox",
        "glpat-",
        "hf_",
        "gsk_",
        "AKIA",
    ];
    if PREFIXES.iter().any(|p| t.starts_with(p) && t.len() >= p.len() + 8) {
        return true;
    }
    if t.to_ascii_lowercase().starts_with("bearer ") {
        return true;
    }
    if let Some((_, rest)) = t.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return true;
        }
        if let Some(q) = rest.split_once('?').map(|(_, q)| q) {
            for pair in q.split('&') {
                let (k, val) = pair.split_once('=').unwrap_or((pair, ""));
                if secret_field(k) || k.eq_ignore_ascii_case("key") || looks_like_token(val) {
                    return true;
                }
            }
        }
        return rest.split(['/', '?', '#', '&', '=']).any(looks_like_token);
    }
    t.split([':', '/', ' ']).any(looks_like_token)
}

/// One run of key characters long and random enough to be a credential.
fn looks_like_token(t: &str) -> bool {
    if t.len() < 24 || !t.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+=".contains(c)) {
        return false;
    }
    let hex = t.chars().all(|c| c.is_ascii_hexdigit());
    if hex && t.len() >= 32 {
        return true;
    }
    let upper = t.chars().any(|c| c.is_ascii_uppercase());
    let lower = t.chars().any(|c| c.is_ascii_lowercase());
    let digit = t.chars().any(|c| c.is_ascii_digit());
    upper && lower && digit && entropy(t) >= 3.5
}

/// Shannon entropy in bits per character.
fn entropy(t: &str) -> f64 {
    let mut counts = [0u32; 256];
    for b in t.bytes() {
        counts[b as usize] += 1;
    }
    let n = t.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// `^[A-Z_][A-Z0-9_]*$`, at most 128 characters.
fn is_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && s.len() <= 128
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built from parts so no tracked file holds a key-shaped literal.
    fn fake_key() -> String {
        format!("sk-{}", "Ab3dE5gH7jK9mN1pQ3sT5vW7yZ9")
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ff-settings-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn defaults_fail_closed() {
        let s = Settings::default();
        assert_eq!(s.default_mode, Mode::DryRun);
        assert!(!s.drive_allowed && s.confirmations && !s.speak_replies && s.auto_start_brain);
        assert!(!s.onboarding_done);
        assert_eq!(s.brain_url, DEFAULT_BRAIN_URL);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn ptt_chord_is_checked_and_defaulted() {
        for ok in ["ctrl+space", "super+shift+f9", "logo+F10", "alt + a"] {
            assert!(check_ptt_chord(ok).is_ok(), "{ok}");
        }
        for bad in ["", "ctrl", "ctrl+", "hyper+space", "ctrl+nosuchkey"] {
            assert!(check_ptt_chord(bad).is_err(), "{bad}");
        }
        let s = Settings::from_json(&json!({"ptt_chord": "ctrl"}));
        assert_eq!(s.ptt_chord, DEFAULT_PTT_CHORD, "a bad chord falls back");
        let s = Settings::from_json(&json!({"ptt_chord": "super+f9"}));
        assert_eq!(s.ptt_chord, "super+f9");
        assert_eq!(Settings::from_json(&s.to_json()), s);
        let bad = Settings {
            ptt_chord: "ctrl".into(),
            ..Settings::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn drive_needs_stored_consent_to_be_the_start_mode() {
        let mut s = Settings {
            default_mode: Mode::Drive,
            ..Settings::default()
        };
        assert_eq!(s.start_mode(), Mode::DryRun);
        s.drive_allowed = true;
        assert_eq!(s.start_mode(), Mode::Drive);
        s.default_mode = Mode::Guide;
        assert_eq!(s.start_mode(), Mode::Guide);
    }

    #[test]
    fn json_round_trip_ignores_unknown_and_bad_fields() {
        let s = Settings {
            provider: Some("openrouter:google/gemini-3.1-flash-lite".into()),
            decider: Some("local".into()),
            stt: Some("parakeet:v3".into()),
            stt_language: Some("de".into()),
            default_mode: Mode::Guide,
            speak_replies: true,
            onboarding_done: true,
            custom_endpoint: Some(CustomEndpoint {
                base_url: "http://127.0.0.1:1234/v1".into(),
                key_env: "MY_PROVIDER_API_KEY".into(),
            }),
            ..Settings::default()
        };
        assert!(s.validate().is_ok());
        assert_eq!(Settings::from_json(&s.to_json()), s);

        let v: Value = serde_json::from_str(
            r#"{"future_field": 1, "default_mode": "warp", "confirmations": "yes", "provider": "", "speak_replies": true}"#,
        )
        .unwrap();
        let got = Settings::from_json(&v);
        assert_eq!(got.default_mode, Mode::DryRun);
        assert!(got.confirmations);
        assert_eq!(got.provider, None);
        assert!(got.speak_replies);
    }

    #[test]
    fn preauth_max_round_trips_and_fails_closed() {
        assert_eq!(Settings::default().preauth_max, DEFAULT_PREAUTH_MAX);
        for n in [0, 10, DEFAULT_PREAUTH_MAX, MAX_PREAUTH_MAX] {
            let s = Settings {
                preauth_max: n,
                ..Settings::default()
            };
            assert!(s.validate().is_ok());
            assert_eq!(s.to_json()["preauth_max"], n);
            assert_eq!(Settings::from_json(&s.to_json()), s);
        }
        let max = |text: &str| Settings::from_json(&serde_json::from_str(text).unwrap()).preauth_max;
        assert_eq!(max("{}"), DEFAULT_PREAUTH_MAX);
        assert_eq!(max(r#"{"preauth_max": null}"#), DEFAULT_PREAUTH_MAX);
        // A broken or out-of-range value turns pre-authorization off.
        for bad in ["-1", "2.5", r#""50""#, "true", "10001", "1e12"] {
            assert_eq!(max(&format!(r#"{{"preauth_max": {bad}}}"#)), 0, "{bad}");
        }
    }

    #[test]
    fn risk_level_round_trips_and_fails_closed() {
        assert_eq!(Settings::default().risk_level, RiskLevel::Normal);
        for l in RiskLevel::ALL {
            let s = Settings {
                risk_level: l,
                ..Settings::default()
            };
            assert!(s.validate().is_ok());
            assert_eq!(s.to_json()["risk_level"], l.as_str());
            assert_eq!(Settings::from_json(&s.to_json()), s);
            assert_eq!(RiskLevel::parse(l.as_str()), Some(l));
        }
        let level = |text: &str| Settings::from_json(&serde_json::from_str(text).unwrap()).risk_level;
        assert_eq!(level("{}"), RiskLevel::Normal);
        assert_eq!(level(r#"{"risk_level": null}"#), RiskLevel::Normal);
        for bad in [r#""yolo""#, r#""Relaxed""#, "1", "true", "[]"] {
            assert_eq!(
                level(&format!(r#"{{"risk_level": {bad}}}"#)),
                RiskLevel::Careful,
                "{bad}"
            );
        }
    }

    #[test]
    fn secrets_are_refused() {
        let key = fake_key();
        for bad in [
            key.clone(),
            format!("Bearer {}", &key[3..]),
            "AbCdEfGh12345678IjKlMnOp9876".into(),
            "0123456789abcdef0123456789abcdef".into(),
            // Userinfo in a URL, built here so the repo leak scan sees no literal one.
            format!("https://{}@api.example.com/v1", ["user", "pw"].join(":")),
            "https://api.example.com/v1?api_key=x".into(),
            format!("openai:{key}"),
        ] {
            assert!(looks_like_secret(&bad), "{bad}");
        }
        for ok in [
            "openrouter:google/gemini-3.1-flash-lite",
            "openai:gpt-4o-mini-transcribe",
            "gemini-3.1-flash-lite-preview-09-2025",
            "ws://127.0.0.1:8765/v1/session",
            "http://localhost:11434/v1",
            "MY_CUSTOM_PROVIDER_API_KEY_V2",
            "parakeet:v3",
            "de",
        ] {
            assert!(!looks_like_secret(ok), "{ok}");
        }

        let s = Settings {
            provider: Some(key.clone()),
            ..Settings::default()
        };
        let err = s.validate().unwrap_err();
        assert!(err.contains("provider") && err.contains("keyring"), "{err}");
        assert!(!err.contains(&key), "the error never echoes the secret");

        let s = Settings {
            custom_endpoint: Some(CustomEndpoint {
                base_url: "http://127.0.0.1:1234/v1".into(),
                key_env: "not a name".into(),
            }),
            ..Settings::default()
        };
        assert!(s.validate().unwrap_err().contains("key_env"));

        let v: Value = serde_json::from_str(r#"{"openai_api_key": "x"}"#).unwrap();
        assert!(refuse_secrets(&v, "").unwrap_err().contains("openai_api_key"));
        let v: Value = serde_json::from_str(r#"{"custom_endpoint": {"key_env": "A_KEY", "token": "x"}}"#).unwrap();
        assert!(refuse_secrets(&v, "").unwrap_err().contains("custom_endpoint.token"));
    }

    #[test]
    fn paths_follow_xdg() {
        let env = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some("/cfg".to_string()),
            "HOME" => Some("/h".to_string()),
            _ => None,
        };
        assert_eq!(settings_path(&env), Some(PathBuf::from("/cfg/freefall/linux-app.json")));
        let rel = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some("relative".to_string()),
            "HOME" => Some("/h".to_string()),
            _ => None,
        };
        assert_eq!(
            settings_path(&rel),
            Some(PathBuf::from("/h/.config/freefall/linux-app.json"))
        );
        assert_eq!(settings_path(&|_| None), None);
    }

    #[test]
    fn save_load_backup() {
        let dir = tmp_dir("io");
        let path = dir.join("freefall").join(FILE_NAME);
        assert_eq!(load(&path), (Settings::default(), None));

        let s = Settings {
            onboarding_done: true,
            stt: Some("parakeet:v3".into()),
            ..Settings::default()
        };
        save(&path, &s).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(load(&path), (s.clone(), None));
        // Overwrite keeps working (the temp file is gone after the rename).
        save(&path, &Settings::default()).unwrap();
        assert_eq!(load(&path).0, Settings::default());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        let bad = Settings {
            decider: Some(fake_key()),
            ..Settings::default()
        };
        assert!(save(&path, &bad).is_err());
        assert_eq!(
            load(&path).0,
            Settings::default(),
            "a refused save leaves the file alone"
        );

        fs::write(&path, "{ not json").unwrap();
        let (got, why) = load(&path);
        assert_eq!(got, Settings::default());
        assert!(why.unwrap().contains(".bak"));
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), "{ not json");

        // A hand-edited key is not used either.
        fs::write(&path, format!(r#"{{"provider": "{}"}}"#, fake_key())).unwrap();
        let (got, why) = load(&path);
        assert_eq!(got.provider, None);
        assert!(why.unwrap().contains("keyring"));
        let _ = fs::remove_dir_all(&dir);
    }
}
