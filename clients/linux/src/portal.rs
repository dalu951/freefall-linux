//! xdg-desktop-portal rules for Wayland, pure so they are tested on any OS.
//! The D-Bus calls are in `portal_dbus` (Linux only).
//!
//! - ScreenCast: full screen is a monitor source; Private mode a window
//!   source, so the compositor streams that one window and nothing else.
//!   The user picks the source in the compositor's dialog.
//! - RemoteDesktop (drive mode): keyboard and pointer, in the same session
//!   as the screencast so absolute pointer positions map to the stream.
//! - GlobalShortcuts: the stop shortcut (see `monitor`).

use freefall_client_core::privacy::{TargetBinding, WindowInfo};

pub const DESTINATION: &str = "org.freedesktop.portal.Desktop";
pub const OBJECT: &str = "/org/freedesktop/portal/desktop";

/// ScreenCast source types.
pub const SOURCE_MONITOR: u32 = 1;
pub const SOURCE_WINDOW: u32 = 2;
/// RemoteDesktop device types.
pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;
/// ScreenCast cursor mode: drawn into the frames (so the model sees it).
pub const CURSOR_EMBEDDED: u32 = 2;
/// `persist_mode`: the permission lasts until the user revokes it, so the
/// next run starts with the restore token and no picker.
pub const PERSIST_UNTIL_REVOKED: u32 = 2;
/// Restore-token cache file, under `$XDG_STATE_HOME/freefall/`.
pub const TOKEN_FILE: &str = "portal-token.json";

pub fn source_type(private: bool) -> u32 {
    if private { SOURCE_WINDOW } else { SOURCE_MONITOR }
}

/// The Request object a portal call will answer on: the sender's unique
/// name without ':' and with '.' as '_', then the handle token.
pub fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("{OBJECT}/request/{sender}/{token}")
}

/// Request.Response codes.
pub fn response(code: u32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        1 => Err("the user cancelled the portal dialog".into()),
        _ => Err("the portal request failed".into()),
    }
}

/// What a restore token was issued for: a token only restores the same
/// kind of session (screen or screen plus remote input).
pub fn session_kind(remote: bool) -> &'static str {
    if remote { "remote-monitor" } else { "monitor" }
}

/// Restore tokens are for full screen only. Private mode always shows the
/// picker: the user's pick is what binds the window to the app, and a
/// restored window could belong to another instance by now.
pub fn persist_allowed(private: bool) -> bool {
    !private
}

/// `$XDG_STATE_HOME/freefall/portal-token.json` (default `~/.local/state`).
/// Relative XDG paths are ignored, as the spec says.
pub fn token_path(env: &dyn Fn(&str) -> Option<String>) -> Option<std::path::PathBuf> {
    let abs = |v: String| (!v.is_empty() && v.starts_with('/')).then(|| std::path::PathBuf::from(v));
    let state = env("XDG_STATE_HOME")
        .and_then(abs)
        .or_else(|| env("HOME").and_then(abs).map(|h| h.join(".local").join("state")))?;
    Some(state.join("freefall").join(TOKEN_FILE))
}

/// A token as the portal hands it out: short, printable, no whitespace.
fn sane_token(t: &str) -> bool {
    !t.is_empty() && t.len() <= 512 && t.chars().all(|c| c.is_ascii_graphic())
}

/// The cached token for `kind`, or None (missing, other kind, malformed).
pub fn parse_token_cache(text: &str, kind: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let token = v.get("restore_token")?.as_str()?;
    (v.get("kind")?.as_str()? == kind && sane_token(token)).then(|| token.to_string())
}

/// The cache file: the token and its session kind, nothing else.
pub fn token_cache_json(token: &str, kind: &str) -> Option<String> {
    sane_token(token).then(|| serde_json::json!({ "kind": kind, "restore_token": token }).to_string())
}

/// One PipeWire stream the portal started.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stream {
    pub node: u32,
    /// Position in the compositor's logical space (monitor sources).
    pub position: Option<[i32; 2]>,
    pub size: Option<[i32; 2]>,
    pub source_type: Option<u32>,
}

impl Stream {
    /// `[x, y, w, h]` in logical points, from the stream properties (or the
    /// frame size when the compositor gives none).
    pub fn bounds(&self, frame: Option<[u32; 2]>) -> Option<[f64; 4]> {
        let [x, y] = self.position.unwrap_or([0, 0]);
        let [w, h] = match (self.size, frame) {
            (Some(s), _) => s,
            (None, Some(f)) => [f[0] as i32, f[1] as i32],
            (None, None) => return None,
        };
        (w > 0 && h > 0).then_some([x as f64, y as f64, w as f64, h as f64])
    }
}

/// The window list a Wayland session can offer: in Private mode the one
/// window the user picked for the target, filling the stream. Wayland does
/// not say which process owns that window; the binding is the user's pick.
pub fn private_window(stream: &Stream, target: TargetBinding, frame: Option<[u32; 2]>) -> Vec<WindowInfo> {
    match (stream.source_type, stream.bounds(frame)) {
        (Some(SOURCE_WINDOW), Some(b)) => vec![WindowInfo {
            owner: target,
            rect: [0.0, 0.0, b[2], b[3]],
            on_screen: true,
        }],
        _ => Vec::new(),
    }
}

/// A drive-mode point (global points, as the capture reports them) to the
/// stream's own coordinates for `NotifyPointerMotionAbsolute`.
///
/// A monitor stream sits at `position` in the compositor's layout, so that
/// is subtracted. A window stream (Private mode) is its own display with
/// origin 0,0 (see `PortalCapture::bounds`), so nothing is. Points outside
/// the stream are refused; Private mode also refuses a monitor stream and a
/// window stream of unknown size.
pub fn stream_point(x: f64, y: f64, stream: &Stream, is_private: bool) -> Result<(f64, f64), String> {
    let window = match stream.source_type {
        Some(SOURCE_WINDOW) => true,
        Some(_) if is_private => return Err("off_target_window: Private mode without a window stream".into()),
        Some(_) => false,
        None => is_private,
    };
    if !(x.is_finite() && y.is_finite()) {
        return Err("bad_command: point is not a number".into());
    }
    let (px, py) = match (window, stream.position) {
        (false, Some([ox, oy])) => (x - ox as f64, y - oy as f64),
        _ => (x, y),
    };
    match stream.size {
        Some([w, h]) if px >= 0.0 && py >= 0.0 && px < w as f64 && py < h as f64 => Ok((px, py)),
        Some(_) if window => Err("off_target_window".into()),
        Some(_) => Err("bad_command: point outside the shared screen".into()),
        None if window => Err("off_target_window: window size unknown".into()),
        None if px >= 0.0 && py >= 0.0 => Ok((px, py)),
        None => Err("bad_command: point outside the shared screen".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_points_monitor_and_window() {
        let monitor = Stream {
            node: 1,
            position: Some([1920, 0]),
            size: Some([2560, 1440]),
            source_type: Some(SOURCE_MONITOR),
        };
        assert_eq!(stream_point(1920.0, 0.0, &monitor, false), Ok((0.0, 0.0)));
        assert_eq!(stream_point(2000.5, 100.0, &monitor, false), Ok((80.5, 100.0)));
        assert!(
            stream_point(100.0, 100.0, &monitor, false).is_err(),
            "left of the monitor"
        );
        assert!(
            stream_point(1920.0 + 2560.0, 0.0, &monitor, false).is_err(),
            "right edge is out"
        );
        assert!(stream_point(f64::NAN, 0.0, &monitor, false).is_err());
        assert!(
            stream_point(2000.0, 10.0, &monitor, true)
                .unwrap_err()
                .contains("off_target_window"),
            "Private mode never drives a monitor stream"
        );
        // The window stream keeps whatever position the compositor reports:
        // it is never subtracted (the Private-mode coordinate bug).
        let window = Stream {
            node: 2,
            position: Some([300, 200]),
            size: Some([800, 600]),
            source_type: Some(SOURCE_WINDOW),
        };
        assert_eq!(stream_point(10.0, 20.0, &window, true), Ok((10.0, 20.0)));
        assert_eq!(stream_point(799.0, 599.0, &window, true), Ok((799.0, 599.0)));
        assert_eq!(
            stream_point(800.0, 10.0, &window, true),
            Err("off_target_window".into())
        );
        assert!(stream_point(-1.0, 10.0, &window, true).is_err());
        let unknown = Stream {
            size: None,
            source_type: None,
            ..window.clone()
        };
        assert!(
            stream_point(1.0, 1.0, &unknown, true).is_err(),
            "fail closed without a size"
        );
        let bare = Stream {
            node: 3,
            ..Default::default()
        };
        assert_eq!(stream_point(5.0, 6.0, &bare, false), Ok((5.0, 6.0)));
        assert!(stream_point(-5.0, 6.0, &bare, false).is_err());
    }

    #[test]
    fn restore_token_cache() {
        assert_eq!(PERSIST_UNTIL_REVOKED, 2);
        assert_eq!(session_kind(false), "monitor");
        assert_eq!(session_kind(true), "remote-monitor");
        assert!(persist_allowed(false) && !persist_allowed(true));
        let json = token_cache_json("a1b2-c3", "monitor").unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 2, "only the token and its kind");
        assert_eq!(parse_token_cache(&json, "monitor"), Some("a1b2-c3".into()));
        assert_eq!(parse_token_cache(&json, "remote-monitor"), None, "other kind");
        assert_eq!(parse_token_cache("not json", "monitor"), None);
        assert_eq!(parse_token_cache(r#"{"restore_token":"x"}"#, "monitor"), None);
        assert_eq!(
            parse_token_cache(r#"{"kind":"monitor","restore_token":"has space"}"#, "monitor"),
            None
        );
        assert_eq!(token_cache_json("", "monitor"), None);
        assert_eq!(token_cache_json(&"x".repeat(513), "monitor"), None);
        assert_eq!(token_cache_json("a\nb", "monitor"), None);
        assert_eq!(token_cache_json("tab\there", "monitor"), None);
    }

    #[test]
    fn token_path_follows_xdg() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(
            token_path(&env(&[("XDG_STATE_HOME", "/s"), ("HOME", "/h")])),
            Some(std::path::PathBuf::from("/s/freefall/portal-token.json"))
        );
        assert_eq!(
            token_path(&env(&[("XDG_STATE_HOME", "rel"), ("HOME", "/h")])),
            Some(std::path::PathBuf::from("/h/.local/state/freefall/portal-token.json"))
        );
        assert_eq!(token_path(&env(&[])), None);
    }

    #[test]
    fn paths_codes_and_streams() {
        assert_eq!(
            request_path(":1.42", "ff_1"),
            "/org/freedesktop/portal/desktop/request/1_42/ff_1"
        );
        assert!(response(0).is_ok());
        assert!(response(1).unwrap_err().contains("cancelled"));
        assert!(response(2).is_err());
        assert_eq!(source_type(true), SOURCE_WINDOW);
        let monitor = Stream {
            node: 40,
            position: Some([1920, 0]),
            size: Some([2560, 1440]),
            source_type: Some(SOURCE_MONITOR),
        };
        assert_eq!(monitor.bounds(None), Some([1920.0, 0.0, 2560.0, 1440.0]));
        let t = TargetBinding { pid: 5, start_time: 6 };
        assert!(
            private_window(&monitor, t, None).is_empty(),
            "a monitor stream is never a Private-mode window"
        );
        let window = Stream {
            node: 41,
            position: None,
            size: None,
            source_type: Some(SOURCE_WINDOW),
        };
        assert_eq!(window.bounds(None), None);
        let w = private_window(&window, t, Some([800, 600]));
        assert_eq!(
            w,
            vec![WindowInfo {
                owner: t,
                rect: [0.0, 0.0, 800.0, 600.0],
                on_screen: true
            }]
        );
    }
}
