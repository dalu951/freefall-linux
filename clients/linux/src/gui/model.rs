//! Pure helpers the GTK views draw from: labels, the privacy badge, hotkey
//! instructions, speech-model progress lines. No toolkit, so they are unit
//! tested without a display.

use freefall_client_core::protocol::Mode;

use crate::tray::TrayState;
use crate::ui_state::{Phase, UiState};

/// The modes in the switcher, in order (index = dropdown position).
pub const MODES: [Mode; 4] = [Mode::DryRun, Mode::Background, Mode::Guide, Mode::Drive];

/// The on-device speech models `freefall speech-model` knows.
pub const SPEECH_MODELS: [&str; 6] = [
    "cohere:transcribe-2",
    "cohere:transcribe-2-nano",
    "parakeet:v3",
    "canary:180m-flash",
    "whisper:small",
    "whisper:turbo",
];

/// Key variables offered in Settings; the brain reads these names.
pub const KNOWN_KEY_ENVS: [&str; 8] = [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "DEEPGRAM_API_KEY",
    "DASHSCOPE_API_KEY",
];

/// Most activity rows kept; older ones scroll away.
pub const FEED_MAX: usize = 200;

pub fn mode_index(mode: Mode) -> u32 {
    MODES.iter().position(|m| *m == mode).unwrap_or(0) as u32
}

pub fn mode_at(index: u32) -> Mode {
    MODES.get(index as usize).copied().unwrap_or(Mode::DryRun)
}

pub fn tray_state(phase: Phase) -> TrayState {
    match phase {
        Phase::Idle => TrayState::Idle,
        Phase::Listening => TrayState::Listening,
        Phase::Working => TrayState::Working,
        Phase::Confirm => TrayState::Confirm,
        Phase::Error => TrayState::Error,
    }
}

/// The IPC `Status()` state word.
pub fn phase_word(phase: Phase) -> &'static str {
    match phase {
        Phase::Idle => "idle",
        Phase::Listening => "listening",
        Phase::Working => "working",
        Phase::Confirm => "confirm",
        Phase::Error => "error",
    }
}

/// The status line under the title.
pub fn status_line(s: &UiState) -> String {
    let what = tray_state(s.phase()).describe();
    if s.connected {
        what.to_string()
    } else {
        format!("{what} · not connected to the brain")
    }
}

/// Who sees the screen: shown at all times next to the status.
pub fn privacy_badge(demo: bool, private_app: Option<&str>, provider: Option<&str>) -> String {
    if demo {
        return "Demo · nothing on this computer is captured".into();
    }
    match private_app {
        Some(app) => format!("Private: {app}"),
        None => format!("Screen → {}", provider.unwrap_or("the brain's default model")),
    }
}

/// One line of `freefall speech-model` output.
#[derive(Debug, Clone, PartialEq)]
pub enum SpeechLine {
    Progress(f64),
    Ready,
    Error(String),
    Other(String),
}

pub fn parse_speech_line(line: &str) -> SpeechLine {
    let line = line.trim();
    if let Some(p) = line.strip_prefix("progress ") {
        if let Ok(v) = p.trim().parse::<f64>() {
            if v.is_finite() {
                return SpeechLine::Progress(v.clamp(0.0, 1.0));
            }
        }
    }
    if line == "ready" {
        return SpeechLine::Ready;
    }
    if let Some(why) = line.strip_prefix("error") {
        return SpeechLine::Error(why.trim().to_string());
    }
    SpeechLine::Other(line.to_string())
}

/// A desktop and how to bind the safety commands there.
pub struct HotkeyHelp {
    pub desktop: &'static str,
    pub how: &'static str,
    /// Lines to copy (a command or a config line).
    pub lines: Vec<String>,
}

/// The commands a global shortcut runs; they reach the running app over D-Bus.
pub const HOTKEY_COMMANDS: [(&str, &str); 3] = [
    ("Stop everything", "freefall-linux --stop"),
    ("Push-to-talk (toggle)", "freefall-linux --ptt-toggle"),
    ("Show or hide the window", "freefall-linux --toggle"),
];

pub fn hotkey_help() -> Vec<HotkeyHelp> {
    let commands = || HOTKEY_COMMANDS.iter().map(|(_, c)| c.to_string()).collect::<Vec<_>>();
    vec![
        HotkeyHelp {
            desktop: "COSMIC",
            how: "Settings → Input Devices → Keyboard → Keyboard shortcuts → Custom shortcuts → Add, then paste a command.",
            lines: commands(),
        },
        HotkeyHelp {
            desktop: "GNOME",
            how: "Settings → Keyboard → View and Customize Shortcuts → Custom Shortcuts → +, then paste a command.",
            lines: commands(),
        },
        HotkeyHelp {
            desktop: "KDE Plasma",
            how: "System Settings → Keyboard → Shortcuts → Add New → Command or Script, then paste a command.",
            lines: commands(),
        },
        HotkeyHelp {
            desktop: "Hyprland",
            how: "Add these lines to ~/.config/hypr/hyprland.conf (pick your own keys).",
            lines: vec![
                "bind = SUPER SHIFT, Escape, exec, freefall-linux --stop".into(),
                "bind = SUPER, F9, exec, freefall-linux --ptt-toggle".into(),
                "bind = SUPER, F10, exec, freefall-linux --toggle".into(),
            ],
        },
    ]
}

/// The last `max` bytes of a log, cut at a line start, each line redacted.
pub fn log_tail(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let mut cut = &text[start..];
    if start > 0 {
        if let Some(nl) = cut.find('\n') {
            cut = &cut[nl + 1..];
        }
    }
    cut.lines().map(crate::tray::redact).collect::<Vec<_>>().join("\n")
}

/// How far a speech-model download is, from one output line.
pub fn progress_fraction(line: &SpeechLine) -> Option<f64> {
    match line {
        SpeechLine::Progress(p) => Some(*p),
        SpeechLine::Ready => Some(1.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip() {
        for m in MODES {
            assert_eq!(mode_at(mode_index(m)), m);
        }
        assert_eq!(mode_at(99), Mode::DryRun, "an unknown row is the safe mode");
    }

    #[test]
    fn badge() {
        assert!(privacy_badge(true, Some("gedit"), None).starts_with("Demo"));
        assert_eq!(privacy_badge(false, Some("gedit"), Some("x:y")), "Private: gedit");
        assert_eq!(privacy_badge(false, None, Some("openai:gpt")), "Screen → openai:gpt");
        assert!(privacy_badge(false, None, None).contains("default model"));
    }

    #[test]
    fn status_and_phase_words() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert!(status_line(&s).contains("not connected"));
        s.connected = true;
        assert_eq!(status_line(&s), "Idle");
        assert_eq!(phase_word(Phase::Confirm), "confirm");
        assert_eq!(tray_state(Phase::Error), TrayState::Error);
    }

    #[test]
    fn speech_lines() {
        assert_eq!(parse_speech_line("progress 0.42\n"), SpeechLine::Progress(0.42));
        assert_eq!(parse_speech_line("progress 7"), SpeechLine::Progress(1.0));
        assert_eq!(
            parse_speech_line("progress nan"),
            SpeechLine::Other("progress nan".into())
        );
        assert_eq!(parse_speech_line("ready"), SpeechLine::Ready);
        assert_eq!(
            parse_speech_line("error disk full"),
            SpeechLine::Error("disk full".into())
        );
        assert_eq!(progress_fraction(&SpeechLine::Ready), Some(1.0));
        assert_eq!(progress_fraction(&SpeechLine::Other("x".into())), None);
    }

    #[test]
    fn hotkeys_cover_the_desktops_and_commands() {
        let help = hotkey_help();
        let names: Vec<_> = help.iter().map(|h| h.desktop).collect();
        assert_eq!(names, ["COSMIC", "GNOME", "KDE Plasma", "Hyprland"]);
        for h in &help {
            for flag in ["--stop", "--ptt-toggle", "--toggle"] {
                assert!(h.lines.iter().any(|l| l.ends_with(flag)), "{} {flag}", h.desktop);
            }
        }
    }

    #[test]
    fn log_tail_cuts_at_a_line_and_redacts() {
        let log = "first line\nsecond sk-abcdefghijklmnop\nthird\n";
        assert_eq!(log_tail(log, 1000), "first line\nsecond [redacted]\nthird");
        assert_eq!(log_tail(log, 8), "third");
        assert_eq!(log_tail("ü\nx", 2), "x");
    }
}
