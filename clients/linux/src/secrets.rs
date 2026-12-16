//! Provider API keys in the desktop keyring (Secret Service, Linux only).
//!
//! Items carry `application=freefall` and `account=<ENV_VAR>`. The UI only
//! ever asks [`has_key`]; values leave this module only through
//! [`brain_env`], for `Command::env` of the managed brain, wrapped in
//! [`SecretValue`] (redacted `Debug`, no `Display`, wiped on drop).
//!
//! The rules (name check, attributes, labels, redaction) are pure and tested
//! on any OS; the D-Bus client is `cfg(target_os = "linux")`.

use std::collections::BTreeMap;
use std::ffi::OsStr;

/// The `application` attribute on every Freefall item.
pub const APPLICATION: &str = "freefall";
/// Env var the brain gets: comma-separated names that came from the keyring.
pub const APP_KEYS_ENV: &str = "FREEFALL_APP_KEYS";

/// `[A-Z][A-Z0-9_]{1,63}`: plain env var names only, so an attribute can
/// never match some other app's item or smuggle anything into the brain env.
pub fn valid_env_name(name: &str) -> bool {
    let b = name.as_bytes();
    (2..=64).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn check(name: &str) -> Result<(), String> {
    if valid_env_name(name) {
        Ok(())
    } else {
        Err("secrets: invalid env var name (want [A-Z][A-Z0-9_]{1,63})".into())
    }
}

/// The lookup attributes of the item for `env`.
pub fn attributes(env: &str) -> BTreeMap<&'static str, &str> {
    BTreeMap::from([("application", APPLICATION), ("account", env)])
}

/// The label the keyring UI shows.
pub fn item_label(env: &str) -> String {
    format!("Freefall: {env}")
}

/// Value of [`APP_KEYS_ENV`]: the names, never the values.
pub fn app_keys_value<S: AsRef<str>>(names: &[S]) -> String {
    names.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(",")
}

/// A secret value. `Debug` is redacted, there is no `Display`, and the buffer
/// is overwritten when dropped. Copies made by the D-Bus layer (the message
/// buffer) are outside our control; this keeps our own copy short-lived.
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    /// Only valid UTF-8 can go into an env var here; anything else is refused.
    pub fn new(bytes: Vec<u8>) -> Result<SecretValue, String> {
        let v = SecretValue(bytes);
        if std::str::from_utf8(&v.0).is_err() {
            return Err("secrets: stored value is not UTF-8".into());
        }
        Ok(v)
    }

    pub fn from_string(s: String) -> SecretValue {
        SecretValue(s.into_bytes())
    }

    pub fn as_str(&self) -> &str {
        // Checked in every constructor.
        std::str::from_utf8(&self.0).unwrap_or_default()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl AsRef<OsStr> for SecretValue {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Overwrite the whole allocation (spare capacity too) with volatile writes,
/// so the compiler can not drop them as dead stores.
fn wipe(buf: &mut Vec<u8>) {
    let cap = buf.capacity();
    let p = buf.as_mut_ptr();
    for i in 0..cap {
        // SAFETY: `p..p+cap` is the vector's own allocation; u8 has no
        // invalid bit patterns and no drop glue.
        unsafe { std::ptr::write_volatile(p.add(i), 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

#[cfg(target_os = "linux")]
pub use self::dbus::{brain_env, delete_key, has_key, set_key};

#[cfg(target_os = "linux")]
mod dbus {
    use std::collections::HashMap;
    use std::time::Duration;

    use zbus::blocking::Connection;
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    use super::{APP_KEYS_ENV, SecretValue, attributes, check, item_label};

    const DEST: &str = "org.freedesktop.secrets";
    const SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const SERVICE: &str = "org.freedesktop.Secret.Service";
    const COLLECTION: &str = "org.freedesktop.Secret.Collection";
    const ITEM: &str = "org.freedesktop.Secret.Item";
    const PROMPT: &str = "org.freedesktop.Secret.Prompt";
    const SESSION: &str = "org.freedesktop.Secret.Session";
    const CALL_TIMEOUT: Duration = Duration::from_secs(10);
    /// The user may be typing the keyring password.
    const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

    /// The `(oayays)` Secret struct: session, parameters, value, content type.
    type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

    fn e<E: std::fmt::Display>(err: E) -> String {
        format!("secrets: {err}")
    }

    fn no_prompt(p: &ObjectPath<'_>) -> bool {
        p.as_str() == "/"
    }

    struct Keyring {
        conn: Connection,
        session: OwnedObjectPath,
    }

    impl Keyring {
        fn open() -> Result<Keyring, String> {
            let conn = zbus::blocking::connection::Builder::session()
                .map_err(e)?
                .method_timeout(CALL_TIMEOUT)
                .build()
                .map_err(e)?;
            // "plain" sends the value unencrypted, but only over the local
            // session bus to the user's own keyring daemon, which any process
            // of the same user can already query; the DH variant would add a
            // crypto dependency without changing who can read it.
            let reply = conn
                .call_method(
                    Some(DEST),
                    SERVICE_PATH,
                    Some(SERVICE),
                    "OpenSession",
                    &("plain", Value::from("")),
                )
                .map_err(e)?;
            let (_out, session): (OwnedValue, OwnedObjectPath) = reply.body().deserialize().map_err(e)?;
            Ok(Keyring { conn, session })
        }

        fn call<B>(&self, path: &ObjectPath<'_>, iface: &str, method: &str, body: &B) -> Result<zbus::Message, String>
        where
            B: serde::Serialize + zbus::zvariant::DynamicType,
        {
            self.conn
                .call_method(Some(DEST), path, Some(iface), method, body)
                .map_err(e)
        }

        /// Unlocked and locked items for `env`.
        fn search(&self, env: &str) -> Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>), String> {
            let attrs: HashMap<&str, &str> = attributes(env).into_iter().collect();
            let reply = self.call(
                &ObjectPath::from_static_str_unchecked(SERVICE_PATH),
                SERVICE,
                "SearchItems",
                &(attrs,),
            )?;
            reply.body().deserialize().map_err(e)
        }

        /// Unlock `objects`, going through the keyring's prompt if it asks
        /// for one. Fails closed: a dismissed or timed-out prompt is an error.
        fn unlock(&self, objects: &[OwnedObjectPath]) -> Result<(), String> {
            if objects.is_empty() {
                return Ok(());
            }
            let reply = self.call(
                &ObjectPath::from_static_str_unchecked(SERVICE_PATH),
                SERVICE,
                "Unlock",
                &(objects,),
            )?;
            let (unlocked, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = reply.body().deserialize().map_err(e)?;
            if no_prompt(&prompt) {
                if unlocked.len() < objects.len() {
                    return Err("secrets: the keyring stayed locked".into());
                }
                return Ok(());
            }
            self.prompt(&prompt).map(|_| ())
        }

        /// Show a prompt and wait for `Completed`; returns its result value.
        fn prompt(&self, path: &ObjectPath<'_>) -> Result<OwnedValue, String> {
            let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&self.conn)
                .destination(DEST)
                .map_err(e)?
                .path(path.to_owned())
                .map_err(e)?
                .interface(PROMPT)
                .map_err(e)?
                .cache_properties(CacheProperties::No)
                .build()
                .map_err(e)?;
            // Subscribe before showing it so Completed can not be missed.
            let mut completed = proxy.receive_signal("Completed").map_err(e)?;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("freefall-secret-prompt".into())
                .spawn(move || {
                    let _ = tx.send(completed.next());
                })
                .map_err(|err| format!("secrets: prompt thread: {err}"))?;
            self.call(path, PROMPT, "Prompt", &("",))?;
            let msg = match rx.recv_timeout(PROMPT_TIMEOUT) {
                Ok(Some(msg)) => msg,
                Ok(None) => return Err("secrets: the keyring went away during a prompt".into()),
                Err(_) => {
                    // Take the dialog down (this also ends the waiting thread).
                    let _ = self.call(path, PROMPT, "Dismiss", &());
                    return Err(format!(
                        "secrets: no answer to the keyring prompt within {} s",
                        PROMPT_TIMEOUT.as_secs()
                    ));
                }
            };
            let (dismissed, result): (bool, OwnedValue) = msg.body().deserialize().map_err(e)?;
            if dismissed {
                return Err("secrets: the keyring prompt was dismissed".into());
            }
            Ok(result)
        }

        /// The first readable item for `env`, unlocking if needed.
        fn find(&self, env: &str) -> Result<Option<OwnedObjectPath>, String> {
            let (unlocked, locked) = self.search(env)?;
            if let Some(p) = unlocked.into_iter().next() {
                return Ok(Some(p));
            }
            let Some(p) = locked.into_iter().next() else {
                return Ok(None);
            };
            self.unlock(std::slice::from_ref(&p))?;
            Ok(Some(p))
        }

        fn get(&self, item: &ObjectPath<'_>) -> Result<SecretValue, String> {
            let reply = self.call(item, ITEM, "GetSecret", &(&self.session,))?;
            let (_s, _params, value, _ct): Secret = reply.body().deserialize().map_err(e)?;
            SecretValue::new(value)
        }

        fn default_collection(&self) -> Result<OwnedObjectPath, String> {
            let reply = self.call(
                &ObjectPath::from_static_str_unchecked(SERVICE_PATH),
                SERVICE,
                "ReadAlias",
                &("default",),
            )?;
            let (path,): (OwnedObjectPath,) = reply.body().deserialize().map_err(e)?;
            if no_prompt(&path) {
                return Err("secrets: the keyring has no default collection".into());
            }
            Ok(path)
        }

        fn create(&self, env: &str, value: &SecretValue) -> Result<(), String> {
            let collection = self.default_collection()?;
            self.unlock(std::slice::from_ref(&collection))?;
            let attrs: HashMap<&str, &str> = attributes(env).into_iter().collect();
            let label = item_label(env);
            let mut props: HashMap<&str, Value> = HashMap::new();
            props.insert("org.freedesktop.Secret.Item.Label", Value::from(label.as_str()));
            props.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attrs));
            let secret = (
                ObjectPath::from(&self.session),
                &[] as &[u8],
                value.as_bytes(),
                "text/plain; charset=utf8",
            );
            let reply = self.call(&collection, COLLECTION, "CreateItem", &(props, secret, true))?;
            let (_item, prompt): (OwnedObjectPath, OwnedObjectPath) = reply.body().deserialize().map_err(e)?;
            if !no_prompt(&prompt) {
                self.prompt(&prompt)?;
            }
            Ok(())
        }

        fn delete(&self, env: &str) -> Result<(), String> {
            let (unlocked, locked) = self.search(env)?;
            self.unlock(&locked)?;
            for item in unlocked.iter().chain(locked.iter()) {
                let reply = self.call(item, ITEM, "Delete", &())?;
                let (prompt,): (OwnedObjectPath,) = reply.body().deserialize().map_err(e)?;
                if !no_prompt(&prompt) {
                    self.prompt(&prompt)?;
                }
            }
            Ok(())
        }
    }

    impl Drop for Keyring {
        fn drop(&mut self) {
            let _ = self.call(&self.session.clone(), SESSION, "Close", &());
        }
    }

    /// Whether a key for `env` is stored. Any error (no keyring, locked and
    /// the prompt refused) counts as "no".
    pub fn has_key(env: &str) -> bool {
        check(env).is_ok()
            && Keyring::open()
                .and_then(|k| k.search(env))
                .is_ok_and(|(u, l)| !u.is_empty() || !l.is_empty())
    }

    /// Store (or replace) the key for `env`, labelled "Freefall: <ENV>".
    pub fn set_key(env: &str, value: SecretValue) -> Result<(), String> {
        check(env)?;
        if value.is_empty() {
            return Err("secrets: refusing to store an empty key".into());
        }
        Keyring::open()?.create(env, &value)
    }

    /// Delete every Freefall item for `env` (none is fine).
    pub fn delete_key(env: &str) -> Result<(), String> {
        check(env)?;
        Keyring::open()?.delete(env)
    }

    /// The stored keys among `envs`, plus [`APP_KEYS_ENV`] naming which ones
    /// came from the keyring. Only for `Command::env(s)` of the managed
    /// brain; missing keys are skipped, invalid names are an error.
    pub fn brain_env<S: AsRef<str>>(envs: &[S]) -> Result<Vec<(String, SecretValue)>, String> {
        for env in envs {
            check(env.as_ref())?;
        }
        let k = Keyring::open()?;
        let mut out = Vec::new();
        let mut names = Vec::new();
        for env in envs {
            let env = env.as_ref();
            if names.iter().any(|n| n == env) {
                continue;
            }
            let Some(item) = k.find(env)? else { continue };
            let value = k.get(&item)?;
            if value.is_empty() {
                continue;
            }
            names.push(env.to_string());
            out.push((env.to_string(), value));
        }
        out.push((
            APP_KEYS_ENV.to_string(),
            SecretValue::from_string(super::app_keys_value(&names)),
        ));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_names() {
        for ok in [
            "OPENAI_API_KEY",
            "AB",
            "X1",
            "FREEFALL_TEST_DUMMY",
            &format!("A{}", "B".repeat(63)),
        ] {
            assert!(valid_env_name(ok), "{ok}");
        }
        for bad in [
            "",
            "A",
            "openai_api_key",
            "1ABC",
            "_ABC",
            "A-B",
            "A B",
            "AB=C",
            "ÄB",
            &format!("A{}", "B".repeat(64)),
        ] {
            assert!(!valid_env_name(bad), "{bad}");
        }
    }

    #[test]
    fn attribute_map_and_label() {
        let a = attributes("OPENAI_API_KEY");
        assert_eq!(a.len(), 2);
        assert_eq!(a["application"], "freefall");
        assert_eq!(a["account"], "OPENAI_API_KEY");
        assert_eq!(item_label("OPENAI_API_KEY"), "Freefall: OPENAI_API_KEY");
    }

    #[test]
    fn app_keys_lists_names_only() {
        assert_eq!(app_keys_value::<&str>(&[]), "");
        assert_eq!(app_keys_value(&["A_KEY", "B_KEY"]), "A_KEY,B_KEY");
    }

    #[test]
    fn secret_debug_is_redacted() {
        let v = SecretValue::from_string("sk-test-not-real".into());
        let one = format!("{v:?}");
        let dbg = format!("{one} {:?}", vec![("K".to_string(), v)]);
        assert!(!dbg.contains("sk-test"), "{dbg}");
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn secret_rejects_non_utf8_and_reads_back() {
        assert!(SecretValue::new(vec![0xff, 0xfe]).is_err());
        let v = SecretValue::new(b"abc".to_vec()).unwrap();
        assert_eq!(v.as_str(), "abc");
        let os: &OsStr = v.as_ref();
        assert_eq!(os, "abc");
    }

    #[test]
    fn wipe_zeroes_whole_capacity() {
        let mut buf = Vec::with_capacity(16);
        buf.extend_from_slice(b"secret");
        let p = buf.as_ptr();
        let cap = buf.capacity();
        wipe(&mut buf);
        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), cap);
        // Still our allocation (not freed), so reading it back is sound.
        let raw = unsafe { std::slice::from_raw_parts(p, cap) };
        assert!(raw.iter().all(|b| *b == 0));
    }

    /// Live: `FREEFALL_DBUS_LIVE=1`. Touches only the FREEFALL_TEST_DUMMY item.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_keyring_round_trip() {
        if std::env::var("FREEFALL_DBUS_LIVE").as_deref() != Ok("1") {
            return;
        }
        const ENV: &str = "FREEFALL_TEST_DUMMY";
        delete_key(ENV).unwrap();
        assert!(!has_key(ENV));
        set_key(ENV, SecretValue::from_string("dummy-value-1".into())).unwrap();
        set_key(ENV, SecretValue::from_string("dummy-value-2".into())).unwrap();
        assert!(has_key(ENV));
        let env = brain_env(&[ENV, "FREEFALL_TEST_ABSENT"]).unwrap();
        assert_eq!(env.len(), 2);
        assert_eq!(env[0].0, ENV);
        assert_eq!(env[0].1.as_str(), "dummy-value-2", "replace=true keeps one item");
        assert_eq!(env[1].0, APP_KEYS_ENV);
        assert_eq!(env[1].1.as_str(), ENV);
        delete_key(ENV).unwrap();
        assert!(!has_key(ENV));
        assert!(brain_env(&["bad name"]).is_err());
    }
}
