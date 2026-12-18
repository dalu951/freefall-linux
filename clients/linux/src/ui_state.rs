//! What the app shows and does, as a deterministic reducer.
//!
//! Events from the brain, the session, the tray, the D-Bus control interface,
//! the window and a 1 s timer go into [`UiState::reduce`]; it returns the
//! [`UiCommand`]s the app must carry out. No clock, no I/O, no toolkit: the
//! GTK window and the tray only draw [`UiState`] and run the commands, so every
//! safety rule here is tested on any OS.
//!
//! Fail closed: a confirmation is denied when its countdown reaches 0, on Stop,
//! on a closed dialog or window and on an error; Drive needs consent, and a
//! revoke drops to dry-run and releases held input; live voice is refused when
//! the user chose to keep voice on this device.

use freefall_client_core::protocol::Mode;

/// Longest confirmation countdown, in seconds (also the default).
pub const CONFIRM_SECONDS: u32 = 60;

/// The status the tray icon and the window indicator show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Listening,
    Working,
    Confirm,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveConsent {
    /// Not given: Drive is refused until the consent modal is accepted.
    None,
    /// The consent modal is showing.
    Requested,
    Granted,
}

/// A confirmation waiting for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConfirm {
    pub confirm_id: String,
    pub summary: String,
    pub remaining_s: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    // Brain.
    /// Connected; `voice_local` from session.created (voice stays on device).
    BrainConnected {
        voice_local: bool,
    },
    BrainLost(String),
    BrainError(String),
    TaskStarted,
    TaskDone,
    ConfirmRequested {
        confirm_id: String,
        summary: String,
        countdown_s: f64,
    },
    // Session.
    /// The session stopped itself (Esc twice, the stop shortcut, takeover).
    SessionStopped,
    // User: window, tray or D-Bus.
    Stop,
    ToggleWindow,
    WindowClosed,
    PttDown,
    PttUp,
    PttToggle,
    StartLive,
    StopLive,
    SetMode(Mode),
    ConsentGranted,
    ConsentDenied,
    RevokeDrive,
    ConfirmApprove(String),
    ConfirmDeny(String),
    ConfirmDialogClosed,
    SubmitText(String),
    DismissError,
    // Timer, once a second.
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    SendConfirmReply {
        confirm_id: String,
        approved: bool,
    },
    /// Stop the session: no more input, nothing more sent.
    StopSession,
    /// Release every held key and button now.
    ReleaseInput,
    /// Show the Drive consent modal (text: [`drive_consent_text`]).
    RequestDriveConsent,
    /// Tell the session (and the brain) the new mode.
    ApplyMode(Mode),
    /// Store the Drive consent in the settings.
    PersistDriveAllowed(bool),
    /// Open the mic stream (push-to-talk held).
    StartMic,
    /// Open the mic for hands-free talk: it stays open until StopMic.
    StartHandsFree,
    /// Close the mic stream and send `input.audio.end`.
    StopMic,
    StartLive,
    StopLive,
    SendText(String),
    ShowWindow,
    HideWindow,
    /// A desktop notification (the window is hidden).
    Notify(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub mode: Mode,
    pub drive_consent: DriveConsent,
    pub confirm: Option<PendingConfirm>,
    pub error: Option<String>,
    /// A short note for the user, e.g. why live voice was refused.
    pub notice: Option<String>,
    pub connected: bool,
    pub voice_local: bool,
    pub ptt_held: bool,
    /// Hands-free talk (settings): the mic button and the toggle latch the
    /// mic open; each pause sends what was said. `ptt_held` is true while latched.
    pub hands_free: bool,
    /// The open mic is latched (hands-free), not held.
    pub latched: bool,
    pub live: bool,
    pub working: bool,
    pub window_visible: bool,
}

impl UiState {
    /// `mode` from the settings; Drive only with stored consent.
    pub fn new(mode: Mode, drive_allowed: bool) -> UiState {
        UiState {
            mode: if mode == Mode::Drive && !drive_allowed {
                Mode::DryRun
            } else {
                mode
            },
            drive_consent: if drive_allowed {
                DriveConsent::Granted
            } else {
                DriveConsent::None
            },
            confirm: None,
            error: None,
            notice: None,
            connected: false,
            voice_local: false,
            ptt_held: false,
            hands_free: false,
            latched: false,
            live: false,
            working: false,
            window_visible: true,
        }
    }

    pub fn phase(&self) -> Phase {
        if self.error.is_some() {
            Phase::Error
        } else if self.confirm.is_some() {
            Phase::Confirm
        } else if self.ptt_held || self.live {
            Phase::Listening
        } else if self.working {
            Phase::Working
        } else {
            Phase::Idle
        }
    }

    pub fn consent_modal_open(&self) -> bool {
        self.drive_consent == DriveConsent::Requested
    }

    pub fn reduce(&mut self, ev: UiEvent) -> Vec<UiCommand> {
        let mut out = Vec::new();
        match ev {
            UiEvent::BrainConnected { voice_local } => {
                self.connected = true;
                self.voice_local = voice_local;
                self.error = None;
                if voice_local && self.live {
                    self.live = false;
                    out.push(UiCommand::StopLive);
                }
            }
            UiEvent::BrainLost(why) => {
                self.connected = false;
                // No reply can reach a brain that is gone; just drop the dialog.
                self.confirm = None;
                self.halt(&mut out);
                self.error = Some(why);
            }
            UiEvent::BrainError(why) => {
                self.deny_pending(&mut out);
                self.halt(&mut out);
                self.error = Some(why);
            }
            UiEvent::TaskStarted => self.working = true,
            UiEvent::TaskDone => self.working = false,
            UiEvent::ConfirmRequested {
                confirm_id,
                summary,
                countdown_s,
            } => {
                // One dialog at a time: an older one is denied, not left open.
                self.deny_pending(&mut out);
                if !self.window_visible {
                    out.push(UiCommand::Notify(format!("Freefall asks: {summary}")));
                }
                self.confirm = Some(PendingConfirm {
                    confirm_id,
                    summary,
                    remaining_s: countdown(countdown_s),
                });
            }
            UiEvent::SessionStopped => {
                self.deny_pending(&mut out);
                self.halt(&mut out);
            }
            UiEvent::Stop => {
                self.deny_pending(&mut out);
                self.halt(&mut out);
                out.push(UiCommand::StopSession);
            }
            UiEvent::ToggleWindow => {
                self.window_visible = !self.window_visible;
                out.push(if self.window_visible {
                    UiCommand::ShowWindow
                } else {
                    UiCommand::HideWindow
                });
            }
            UiEvent::WindowClosed => {
                self.deny_pending(&mut out);
                if self.consent_modal_open() {
                    self.drive_consent = DriveConsent::None;
                }
                self.window_visible = false;
                out.push(UiCommand::HideWindow);
            }
            UiEvent::PttDown => {
                if !self.ptt_held && !self.live {
                    self.ptt_held = true;
                    self.notice = None;
                    out.push(UiCommand::StartMic);
                }
            }
            UiEvent::PttUp => self.ptt_up(&mut out),
            UiEvent::PttToggle => {
                if self.ptt_held {
                    self.ptt_up(&mut out);
                } else if self.hands_free {
                    if !self.live {
                        self.ptt_held = true;
                        self.latched = true;
                        self.notice = None;
                        out.push(UiCommand::StartHandsFree);
                    }
                } else {
                    out.extend(self.reduce(UiEvent::PttDown));
                }
            }
            UiEvent::StartLive => {
                if self.voice_local {
                    self.notice = Some(LIVE_REFUSED.into());
                } else if !self.live {
                    if self.ptt_held {
                        self.ptt_up(&mut out);
                    }
                    self.live = true;
                    self.notice = None;
                    out.push(UiCommand::StartLive);
                }
            }
            UiEvent::StopLive => {
                if self.live {
                    self.live = false;
                    out.push(UiCommand::StopLive);
                }
            }
            UiEvent::SetMode(m) => self.set_mode(m, &mut out),
            UiEvent::ConsentGranted => {
                if self.drive_consent == DriveConsent::Requested {
                    self.drive_consent = DriveConsent::Granted;
                    out.push(UiCommand::PersistDriveAllowed(true));
                    self.mode = Mode::Drive;
                    out.push(UiCommand::ApplyMode(Mode::Drive));
                }
            }
            UiEvent::ConsentDenied => {
                if self.drive_consent == DriveConsent::Requested {
                    self.drive_consent = DriveConsent::None;
                }
            }
            UiEvent::RevokeDrive => {
                self.drive_consent = DriveConsent::None;
                out.push(UiCommand::ReleaseInput);
                out.push(UiCommand::PersistDriveAllowed(false));
                if self.mode == Mode::Drive {
                    self.mode = Mode::DryRun;
                    out.push(UiCommand::ApplyMode(Mode::DryRun));
                }
            }
            UiEvent::ConfirmApprove(id) => self.answer(&id, true, &mut out),
            UiEvent::ConfirmDeny(id) => self.answer(&id, false, &mut out),
            UiEvent::ConfirmDialogClosed => self.deny_pending(&mut out),
            UiEvent::SubmitText(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    self.working = true;
                    out.push(UiCommand::SendText(text.to_string()));
                }
            }
            UiEvent::DismissError => self.error = None,
            UiEvent::Tick => {
                if let Some(c) = self.confirm.as_mut() {
                    c.remaining_s = c.remaining_s.saturating_sub(1);
                    if c.remaining_s == 0 {
                        self.deny_pending(&mut out);
                    }
                }
            }
        }
        out
    }

    fn set_mode(&mut self, m: Mode, out: &mut Vec<UiCommand>) {
        if m == self.mode {
            return;
        }
        if m == Mode::Drive && self.drive_consent != DriveConsent::Granted {
            self.drive_consent = DriveConsent::Requested;
            out.push(UiCommand::RequestDriveConsent);
            return;
        }
        if self.mode == Mode::Drive {
            out.push(UiCommand::ReleaseInput);
        }
        self.mode = m;
        out.push(UiCommand::ApplyMode(m));
    }

    fn ptt_up(&mut self, out: &mut Vec<UiCommand>) {
        if self.ptt_held {
            self.ptt_held = false;
            // Hands-free sent each utterance already; the rest may be silence.
            if !std::mem::take(&mut self.latched) {
                self.working = true;
            }
            out.push(UiCommand::StopMic);
        }
    }

    fn answer(&mut self, id: &str, approved: bool, out: &mut Vec<UiCommand>) {
        // A click on a dialog that already timed out or was replaced is ignored.
        if self.confirm.as_ref().is_some_and(|c| c.confirm_id == id) {
            self.confirm = None;
            out.push(UiCommand::SendConfirmReply {
                confirm_id: id.to_string(),
                approved,
            });
        }
    }

    fn deny_pending(&mut self, out: &mut Vec<UiCommand>) {
        if let Some(c) = self.confirm.take() {
            out.push(UiCommand::SendConfirmReply {
                confirm_id: c.confirm_id,
                approved: false,
            });
        }
    }

    /// Stop listening and acting: mic closed, live off, held input released.
    fn halt(&mut self, out: &mut Vec<UiCommand>) {
        if self.ptt_held {
            self.ptt_held = false;
            self.latched = false;
            out.push(UiCommand::StopMic);
        }
        if self.live {
            self.live = false;
            out.push(UiCommand::StopLive);
        }
        self.working = false;
        out.push(UiCommand::ReleaseInput);
    }
}

fn countdown(s: f64) -> u32 {
    if s.is_finite() && s >= 1.0 {
        (s.ceil() as u32).min(CONFIRM_SECONDS)
    } else {
        CONFIRM_SECONDS
    }
}

const LIVE_REFUSED: &str = "Live voice is off: your settings keep voice on this device, and live mode would stream \
                            your microphone to a cloud model. Use push-to-talk, or change speech-to-text in Settings.";

/// How to stop, shown before a session starts and in the consent modal.
pub fn stop_disclosure(wayland: bool) -> String {
    let keys = if wayland {
        "the stop shortcut you confirmed for Freefall"
    } else {
        "Esc twice"
    };
    format!(
        "To stop everything at once: press {keys}, click the red STOP button, choose \"STOP Freefall\" in the \
         tray menu, or run `freefall-linux --stop`. Stopping releases every held key and button and denies any \
         open confirmation."
    )
}

/// The Drive consent modal: what Drive does, and how to stop it.
pub fn drive_consent_text(wayland: bool) -> String {
    format!(
        "Drive mode lets Freefall move your real mouse pointer and type on your real keyboard in any app, just as \
         you would. It acts only on tasks you give it, and asks before risky steps. {}",
        stop_disclosure(wayland)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use UiCommand as C;
    use UiEvent as E;

    fn confirm(id: &str, s: f64) -> UiEvent {
        E::ConfirmRequested {
            confirm_id: id.into(),
            summary: format!("send mail {id}"),
            countdown_s: s,
        }
    }

    fn deny(id: &str) -> UiCommand {
        C::SendConfirmReply {
            confirm_id: id.into(),
            approved: false,
        }
    }

    #[test]
    fn starts_idle_in_dry_run_without_consent() {
        let s = UiState::new(Mode::Drive, false);
        assert_eq!(
            (s.mode, s.drive_consent, s.phase()),
            (Mode::DryRun, DriveConsent::None, Phase::Idle)
        );
        let s = UiState::new(Mode::Drive, true);
        assert_eq!((s.mode, s.drive_consent), (Mode::Drive, DriveConsent::Granted));
        assert_eq!(UiState::new(Mode::Guide, false).mode, Mode::Guide);
    }

    #[test]
    fn phases() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert_eq!(s.reduce(E::PttDown), [C::StartMic]);
        assert_eq!(s.phase(), Phase::Listening);
        assert_eq!(s.reduce(E::PttUp), [C::StopMic]);
        assert_eq!(s.phase(), Phase::Working);
        s.reduce(E::TaskDone);
        assert_eq!(s.phase(), Phase::Idle);
        s.reduce(E::TaskStarted);
        s.reduce(confirm("c1", 60.0));
        assert_eq!(s.phase(), Phase::Confirm);
        s.reduce(E::BrainError("model failed".into()));
        assert_eq!(s.phase(), Phase::Error);
        s.reduce(E::DismissError);
        assert_eq!(s.phase(), Phase::Idle);
    }

    #[test]
    fn countdown_ticks_to_auto_deny() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert!(s.reduce(confirm("c1", 60.0)).is_empty());
        for left in (1..60).rev() {
            assert!(s.reduce(E::Tick).is_empty());
            assert_eq!(s.confirm.as_ref().unwrap().remaining_s, left);
        }
        assert_eq!(s.reduce(E::Tick), [deny("c1")]);
        assert_eq!(s.confirm, None);
        assert!(s.reduce(E::Tick).is_empty());
        // A late click on the timed-out dialog does nothing.
        assert!(s.reduce(E::ConfirmApprove("c1".into())).is_empty());
    }

    #[test]
    fn countdown_is_capped_and_defaulted() {
        let mut s = UiState::new(Mode::DryRun, false);
        for (given, want) in [(600.0, 60), (2.5, 3), (0.0, 60), (f64::NAN, 60), (-1.0, 60)] {
            s.reduce(confirm("c", given));
            assert_eq!(s.confirm.as_ref().unwrap().remaining_s, want, "{given}");
        }
    }

    #[test]
    fn confirm_answers_and_denials() {
        let mut s = UiState::new(Mode::DryRun, false);
        s.reduce(confirm("c1", 60.0));
        assert!(s.reduce(E::ConfirmApprove("other".into())).is_empty());
        assert_eq!(
            s.reduce(E::ConfirmApprove("c1".into())),
            [C::SendConfirmReply {
                confirm_id: "c1".into(),
                approved: true
            }]
        );
        s.reduce(confirm("c2", 60.0));
        assert_eq!(s.reduce(E::ConfirmDeny("c2".into())), [deny("c2")]);
        s.reduce(confirm("c3", 60.0));
        assert_eq!(s.reduce(E::ConfirmDialogClosed), [deny("c3")]);
        // A new request denies the one still open.
        s.reduce(confirm("c4", 60.0));
        assert_eq!(s.reduce(confirm("c5", 60.0)), [deny("c4")]);
        assert_eq!(s.confirm.as_ref().unwrap().confirm_id, "c5");
        assert_eq!(s.reduce(E::Stop), [deny("c5"), C::ReleaseInput, C::StopSession]);
        s.reduce(confirm("c6", 60.0));
        assert_eq!(s.reduce(E::WindowClosed), [deny("c6"), C::HideWindow]);
        assert!(!s.window_visible);
        s.reduce(confirm("c7", 60.0));
        assert_eq!(s.reduce(E::SessionStopped), [deny("c7"), C::ReleaseInput]);
        s.reduce(confirm("c8", 60.0));
        assert_eq!(s.reduce(E::BrainError("x".into())), [deny("c8"), C::ReleaseInput]);
        s.reduce(confirm("c9", 60.0));
        assert_eq!(s.reduce(E::BrainLost("gone".into())), [C::ReleaseInput]);
        assert_eq!(s.confirm, None);
        assert!(!s.connected && s.error.as_deref() == Some("gone"));
    }

    #[test]
    fn hidden_window_gets_a_notification() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert_eq!(s.reduce(E::ToggleWindow), [C::HideWindow]);
        assert_eq!(
            s.reduce(confirm("c1", 60.0)),
            [C::Notify("Freefall asks: send mail c1".into())]
        );
        assert_eq!(s.reduce(E::ToggleWindow), [C::ShowWindow]);
        assert!(s.window_visible);
    }

    #[test]
    fn drive_consent_lifecycle() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert_eq!(s.reduce(E::SetMode(Mode::Drive)), [C::RequestDriveConsent]);
        assert_eq!(s.mode, Mode::DryRun);
        assert!(s.consent_modal_open());
        assert!(s.reduce(E::ConsentDenied).is_empty());
        assert_eq!((s.mode, s.drive_consent), (Mode::DryRun, DriveConsent::None));
        // A stray grant without an open modal does nothing.
        assert!(s.reduce(E::ConsentGranted).is_empty());
        assert_eq!(s.mode, Mode::DryRun);

        s.reduce(E::SetMode(Mode::Drive));
        assert_eq!(
            s.reduce(E::ConsentGranted),
            [C::PersistDriveAllowed(true), C::ApplyMode(Mode::Drive)]
        );
        assert_eq!((s.mode, s.drive_consent), (Mode::Drive, DriveConsent::Granted));
        // Leaving Drive releases held input; coming back needs no new modal.
        assert_eq!(
            s.reduce(E::SetMode(Mode::Guide)),
            [C::ReleaseInput, C::ApplyMode(Mode::Guide)]
        );
        assert_eq!(s.reduce(E::SetMode(Mode::Drive)), [C::ApplyMode(Mode::Drive)]);
        assert!(s.reduce(E::SetMode(Mode::Drive)).is_empty());

        assert_eq!(
            s.reduce(E::RevokeDrive),
            [
                C::ReleaseInput,
                C::PersistDriveAllowed(false),
                C::ApplyMode(Mode::DryRun)
            ]
        );
        assert_eq!((s.mode, s.drive_consent), (Mode::DryRun, DriveConsent::None));
        assert_eq!(s.reduce(E::SetMode(Mode::Drive)), [C::RequestDriveConsent]);
        // Closing the window with the modal open is a denial.
        assert_eq!(s.reduce(E::WindowClosed), [C::HideWindow]);
        assert_eq!(s.drive_consent, DriveConsent::None);
        assert_eq!(s.reduce(E::SetMode(Mode::Background)), [C::ApplyMode(Mode::Background)]);
    }

    #[test]
    fn hands_free_toggle_latches_the_mic() {
        let mut s = UiState::new(Mode::DryRun, false);
        s.hands_free = true;
        assert_eq!(s.reduce(E::PttToggle), [C::StartHandsFree]);
        assert!(s.ptt_held && s.latched);
        assert_eq!(s.phase(), Phase::Listening);
        assert!(s.reduce(E::PttDown).is_empty(), "a held key opens no second stream");
        assert_eq!(s.reduce(E::PttToggle), [C::StopMic]);
        assert!(!s.ptt_held && !s.latched && !s.working, "each pause was sent already");
        assert_eq!(s.reduce(E::PttToggle), [C::StartHandsFree]);
        assert_eq!(s.reduce(E::Stop), [C::StopMic, C::ReleaseInput, C::StopSession]);
        assert!(!s.ptt_held && !s.latched);
    }

    #[test]
    fn push_to_talk() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert!(s.reduce(E::PttUp).is_empty(), "no StopMic without a StartMic");
        assert_eq!(s.reduce(E::PttDown), [C::StartMic]);
        assert!(s.reduce(E::PttDown).is_empty(), "key repeat opens no second stream");
        assert_eq!(s.reduce(E::PttToggle), [C::StopMic]);
        assert_eq!(s.reduce(E::PttToggle), [C::StartMic]);
        assert_eq!(s.reduce(E::Stop), [C::StopMic, C::ReleaseInput, C::StopSession]);
        assert!(!s.ptt_held && !s.working);
        s.reduce(E::PttDown);
        assert_eq!(s.reduce(E::BrainLost("x".into())), [C::StopMic, C::ReleaseInput]);
    }

    #[test]
    fn live_is_refused_when_voice_stays_local() {
        let mut s = UiState::new(Mode::DryRun, false);
        s.reduce(E::BrainConnected { voice_local: true });
        assert!(s.reduce(E::StartLive).is_empty());
        assert!(!s.live && s.notice.as_deref().unwrap().contains("on this device"));

        let mut s = UiState::new(Mode::DryRun, false);
        s.reduce(E::BrainConnected { voice_local: false });
        s.reduce(E::PttDown);
        assert_eq!(s.reduce(E::StartLive), [C::StopMic, C::StartLive]);
        assert_eq!(s.phase(), Phase::Listening);
        assert!(s.reduce(E::PttDown).is_empty(), "no PTT stream while live");
        // A reconnect to a brain whose voice stays local ends live voice.
        assert_eq!(s.reduce(E::BrainConnected { voice_local: true }), [C::StopLive]);
        s.voice_local = false;
        s.reduce(E::StartLive);
        assert_eq!(s.reduce(E::StopLive), [C::StopLive]);
        assert!(s.reduce(E::StopLive).is_empty());
        s.reduce(E::StartLive);
        assert_eq!(s.reduce(E::Stop), [C::StopLive, C::ReleaseInput, C::StopSession]);
    }

    #[test]
    fn text_and_errors() {
        let mut s = UiState::new(Mode::DryRun, false);
        assert!(s.reduce(E::SubmitText("   ".into())).is_empty());
        assert_eq!(
            s.reduce(E::SubmitText(" open mail ".into())),
            [C::SendText("open mail".into())]
        );
        assert_eq!(s.phase(), Phase::Working);
        s.reduce(E::BrainError("boom".into()));
        assert_eq!(s.phase(), Phase::Error);
        s.reduce(E::BrainConnected { voice_local: false });
        assert_eq!(s.phase(), Phase::Idle, "a reconnect clears the error");
    }

    #[test]
    fn disclosure_texts() {
        let x11 = stop_disclosure(false);
        assert!(x11.contains("Esc twice") && x11.contains("STOP") && x11.contains("--stop"));
        assert!(stop_disclosure(true).contains("stop shortcut"));
        let d = drive_consent_text(false);
        assert!(d.contains("mouse") && d.contains("keyboard") && d.contains("Esc twice"));
    }
}
