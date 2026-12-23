//! A stop shortcut bound by the desktop itself, for Wayland compositors with
//! no GlobalShortcuts portal (COSMIC 1.0) when /dev/input is not readable.
//!
//! COSMIC keeps custom shortcuts in a RON map at
//! `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom` and
//! reloads it on change. Freefall adds one entry, Ctrl+Alt+Escape running
//! `freefall-linux --stop`, which reaches the running app over its session
//! D-Bus control (`ipc`). An entry the user already has for `--stop` is kept
//! as it is. Nothing else in the file changes.
//!
//! The text handling is pure and tested on any OS.

use std::path::{Path, PathBuf};

/// The key combination Freefall binds (free in COSMIC's defaults).
pub const MODIFIERS: &str = "Ctrl, Alt";
pub const KEY: &str = "Escape";
/// Shown to the user.
pub const LABEL: &str = "Ctrl+Alt+Esc";

/// Is this a COSMIC session?
pub fn is_cosmic(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("XDG_CURRENT_DESKTOP")
        .map(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("cosmic")))
        .unwrap_or(false)
}

/// COSMIC's custom shortcuts file.
pub fn cosmic_custom_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let base = env("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(".config")))?;
    Some(base.join("cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom"))
}

/// Does the file already run a Freefall stop?
pub fn has_stop(text: &str) -> bool {
    // Our own entry by its description too: the program may have any name.
    text.contains("description: Some(\"Freefall: stop\")")
        || text
            .lines()
            .any(|l| l.contains("Spawn(") && l.to_lowercase().contains("freefall") && l.contains("--stop"))
}

/// Is Ctrl+Alt+Escape already taken by another entry?
fn combo_taken(text: &str) -> bool {
    let flat: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    flat.contains("modifiers:[Ctrl,Alt,],key:\"Escape\"")
        || flat.contains("modifiers:[Ctrl,Alt],key:\"Escape\"")
        || flat.contains("modifiers:[Alt,Ctrl,],key:\"Escape\"")
        || flat.contains("modifiers:[Alt,Ctrl],key:\"Escape\"")
}

fn entry(exe: &str) -> String {
    let exe = exe.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "    (\n        modifiers: [\n            Ctrl,\n            Alt,\n        ],\n        key: \"{KEY}\",\n        description: Some(\"Freefall: stop\"),\n    ): Spawn(\"{exe} --stop\"),\n"
    )
}

/// The file with the stop entry added, or None when nothing needs changing
/// (`Ok(None)`) . Err when the file is not a map this can extend safely or the
/// combination belongs to something else.
pub fn with_stop(text: &str, exe: &str) -> Result<Option<String>, String> {
    if has_stop(text) {
        return Ok(None);
    }
    if combo_taken(text) {
        return Err(format!("{LABEL} is already bound to something else in COSMIC"));
    }
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return Ok(Some(format!("{{\n{}}}", entry(exe))));
    }
    if !trimmed.trim_start().starts_with('{') || !trimmed.ends_with('}') {
        return Err("COSMIC's custom shortcuts file is not a map Freefall can extend".into());
    }
    let body = trimmed[..trimmed.len() - 1].trim_end();
    let sep = if body.ends_with('{') || body.ends_with(',') {
        ""
    } else {
        ","
    };
    Ok(Some(format!("{body}{sep}\n{}}}", entry(exe))))
}

/// Make sure COSMIC runs `exe --stop` on Ctrl+Alt+Escape. Returns true when
/// it added the entry now, false when one was there.
pub fn ensure_cosmic_stop(path: &Path, exe: &str) -> Result<bool, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match with_stop(&text, exe)? {
        None => Ok(false),
        Some(new) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let tmp = path.with_extension("freefall-tmp");
            std::fs::write(&tmp, new).map_err(|e| format!("{}: {e}", tmp.display()))?;
            std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(true)
        }
    }
}

/// The path the shortcut should run: the AppImage when running from one
/// (its mount point changes every start), else this binary.
pub fn stop_command_exe(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env("APPIMAGE")
        .filter(|p| !p.is_empty())
        .or_else(|| std::env::current_exe().ok().map(|p| p.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DANIEL: &str = "{\n    (\n        modifiers: [\n            Super,\n        ],\n        key: \"v\",\n        description: Some(\"Clip Keep\"),\n    ): Spawn(\"flatpak run x --toggle\"),\n}";

    #[test]
    fn adds_one_entry_and_keeps_the_rest() {
        let out = with_stop(DANIEL, "/opt/freefall/usr/bin/freefall-linux")
            .unwrap()
            .unwrap();
        assert!(out.starts_with(DANIEL.trim_end_matches('}').trim_end()));
        assert!(out.contains("Spawn(\"flatpak run x --toggle\")"));
        assert!(out.contains("Spawn(\"/opt/freefall/usr/bin/freefall-linux --stop\")"));
        assert!(out.trim_end().ends_with('}'));
        assert!(has_stop(&out));
        assert_eq!(with_stop(&out, "/x").unwrap(), None, "a second call changes nothing");
        for exe in ["/home/me/Freefall.AppImage", "/home/me/ff"] {
            let out = with_stop(DANIEL, exe).unwrap().unwrap();
            assert_eq!(with_stop(&out, exe).unwrap(), None, "{exe}");
        }
    }

    #[test]
    fn an_empty_or_missing_file_gets_a_new_map() {
        let out = with_stop("", "/a/freefall-linux").unwrap().unwrap();
        assert!(out.starts_with("{\n") && out.ends_with('}') && has_stop(&out));
        assert_eq!(
            with_stop("{}", "/a/freefall-linux")
                .unwrap()
                .unwrap()
                .matches("--stop")
                .count(),
            1
        );
    }

    #[test]
    fn a_taken_combination_or_odd_file_is_refused() {
        let taken = "{\n    (modifiers: [Ctrl, Alt], key: \"Escape\"): Spawn(\"other\"),\n}";
        assert!(with_stop(taken, "/a").is_err());
        assert!(with_stop("not ron", "/a").is_err());
    }

    #[test]
    fn quotes_in_the_path_are_escaped() {
        let out = with_stop("", "/we\"ird/freefall-linux").unwrap().unwrap();
        assert!(out.contains("Spawn(\"/we\\\"ird/freefall-linux --stop\")"));
    }

    #[test]
    fn finds_cosmic_and_its_file() {
        let env = |k: &str| match k {
            "XDG_CURRENT_DESKTOP" => Some("COSMIC".to_string()),
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        assert!(is_cosmic(&env));
        assert_eq!(
            cosmic_custom_path(&env).unwrap(),
            PathBuf::from("/home/u/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom")
        );
        assert!(!is_cosmic(&|_: &str| Some("GNOME".to_string())));
    }

    #[test]
    fn writes_the_file_once() {
        let dir = std::env::temp_dir().join(format!("ff-shortcut-{}", std::process::id()));
        let path = dir.join("v1/custom");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ensure_cosmic_stop(&path, "/a/freefall-linux").unwrap());
        assert!(!ensure_cosmic_stop(&path, "/a/freefall-linux").unwrap());
        assert!(has_stop(&std::fs::read_to_string(&path).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
