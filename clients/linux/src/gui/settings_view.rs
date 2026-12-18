//! The Settings window (models and endpoint, keys, on-device speech, safety,
//! brain log) and the first-run onboarding. Slow work (keyring, speech
//! downloads, `freefall doctor`) runs on threads and reports through `Bg`.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use super::model::{self, SpeechLine};
use super::{App, Bg, label};
use crate::brain_proc::{self, BrainLauncher};
use crate::settings::{CustomEndpoint, MAX_PREAUTH_MAX, RiskLevel, Settings};
use crate::ui_state::UiEvent;

const LOG_TAIL: usize = 64 * 1024;

pub struct SettingsView {
    pub window: gtk::Window,
    speech_bar: gtk::ProgressBar,
    speech_status: gtk::Label,
    speech_busy: Rc<Cell<bool>>,
    key_status: gtk::Label,
    log: gtk::TextView,
    drive: gtk::Label,
}

pub struct Onboarding {
    pub window: gtk::Window,
    doctor: gtk::TextView,
}

fn the_launcher() -> Option<BrainLauncher> {
    let env = |k: &str| std::env::var(k).ok();
    let exe = std::env::current_exe().ok();
    brain_proc::locate(&env, &|p: &Path| p.is_file(), exe.as_deref())
}

/// `freefall doctor`, the brain's own diagnosis (no keys are passed).
fn doctor_command(l: &BrainLauncher) -> Command {
    match l {
        BrainLauncher::Python(py) => {
            let mut c = Command::new(py);
            c.args(["-I", "-m", "freefall.cli", "doctor"]);
            c
        }
        BrainLauncher::Script(bin) => {
            let mut c = Command::new(bin);
            c.arg("doctor");
            c
        }
    }
}

fn run_doctor(tx: std::sync::mpsc::Sender<Bg>) {
    std::thread::spawn(move || {
        let text = match the_launcher() {
            None => "No brain found: set FREEFALL_BRAIN_PYTHON, use the AppImage, or install freefall.".to_string(),
            Some(l) => match doctor_command(&l).stdin(Stdio::null()).output() {
                Ok(out) => {
                    let mut t = String::from_utf8_lossy(&out.stdout).into_owned();
                    t.push_str(&String::from_utf8_lossy(&out.stderr));
                    model::log_tail(&t, LOG_TAIL)
                }
                Err(e) => format!("could not run the diagnosis: {e}"),
            },
        };
        let _ = tx.send(Bg::Doctor(text));
    });
}

fn mono_view() -> (gtk::TextView, gtk::ScrolledWindow) {
    let v = gtk::TextView::new();
    v.set_editable(false);
    v.set_monospace(true);
    v.set_wrap_mode(gtk::WrapMode::WordChar);
    let s = gtk::ScrolledWindow::builder()
        .child(&v)
        .vexpand(true)
        .min_content_height(160)
        .build();
    (v, s)
}

fn page() -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    b.set_margin_top(12);
    b.set_margin_bottom(12);
    b.set_margin_start(12);
    b.set_margin_end(12);
    b
}

fn heading(text: &str) -> gtk::Label {
    let l = label(text);
    l.add_css_class("heading");
    l
}

fn entry(value: Option<&str>, placeholder: &str) -> gtk::Entry {
    let e = gtk::Entry::new();
    e.set_text(value.unwrap_or(""));
    e.set_placeholder_text(Some(placeholder));
    e
}

fn opt(e: &gtk::Entry) -> Option<String> {
    Some(e.text().trim().to_string()).filter(|s| !s.is_empty())
}

fn row(name: &str, w: &impl IsA<gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let l = label(name);
    l.set_width_chars(14);
    b.append(&l);
    w.set_hexpand(true);
    b.append(w);
    b
}

fn weak(app: &App) -> std::rc::Weak<App> {
    app.me.clone()
}

impl SettingsView {
    pub fn build(app: &App) -> SettingsView {
        let window = gtk::Window::builder()
            .title("Freefall Settings")
            .default_width(520)
            .default_height(560)
            .transient_for(&app.main.window)
            .hide_on_close(true)
            .build();
        let stack = gtk::Stack::new();
        let switcher = gtk::StackSwitcher::new();
        switcher.set_stack(Some(&stack));
        switcher.set_halign(gtk::Align::Center);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_top(8);
        root.append(&switcher);
        root.append(&stack);
        window.set_child(Some(&root));

        let key_status = label("");
        stack.add_titled(&models_page(app, &key_status), Some("models"), "Models");
        let speech_bar = gtk::ProgressBar::new();
        let speech_status = label("");
        let speech_busy = Rc::new(Cell::new(false));
        stack.add_titled(
            &speech_page(app, &speech_bar, &speech_status, &speech_busy),
            Some("speech"),
            "Speech",
        );
        let drive = label("");
        stack.add_titled(&safety_page(app, &drive), Some("safety"), "Safety");
        let (log, log_scroll) = mono_view();
        stack.add_titled(&log_page(app, &log, &log_scroll), Some("log"), "Brain log");

        let v = SettingsView {
            window,
            speech_bar,
            speech_status,
            speech_busy,
            key_status,
            log,
            drive,
        };
        v.refresh_drive(app);
        load_log(&v.log);
        v
    }

    pub fn refresh_drive(&self, app: &App) {
        self.drive.set_text(if app.settings.borrow().drive_allowed {
            "Drive mode is allowed on this computer."
        } else {
            "Drive mode is not allowed. Choosing Drive asks for your consent first."
        });
    }

    pub(super) fn on_bg(&self, m: Bg) {
        match m {
            Bg::Speech(line) => {
                if let Some(p) = model::progress_fraction(&line) {
                    self.speech_bar.set_fraction(p);
                }
                self.speech_status.set_text(&match line {
                    SpeechLine::Progress(p) => format!("Downloading… {:.0} %", p * 100.0),
                    SpeechLine::Ready => "Ready: speech-to-text runs on this computer.".into(),
                    SpeechLine::Error(e) => format!("Error: {}", crate::tray::redact(&e)),
                    SpeechLine::Other(o) => crate::tray::redact(&o),
                });
            }
            Bg::SpeechDone => self.speech_busy.set(false),
            Bg::KeyStatus(s) => self.key_status.set_text(&s),
            Bg::Doctor(text) => self.log.buffer().set_text(&text),
            Bg::Apps(_) => {}
        }
    }
}

fn models_page(app: &App, key_status: &gtk::Label) -> gtk::Box {
    let s = app.settings.borrow().clone();
    let p = page();
    p.append(&heading("Models"));
    p.append(&label(
        "vendor:model specs, e.g. openai:gpt-4.1-mini. Empty uses the brain's default. \
         For the custom endpoint below use openai-compatible:<model>.",
    ));
    let provider = entry(s.provider.as_deref(), "planner (vendor:model)");
    let decider = entry(s.decider.as_deref(), "decider (vendor:model)");
    let stt = entry(s.stt.as_deref(), "speech-to-text, empty = automatic (Cohere on a GPU)");
    let lang = entry(s.stt_language.as_deref(), "language code, e.g. de");
    p.append(&row("Planner", &provider));
    p.append(&row("Decider", &decider));
    p.append(&row("Speech-to-text", &stt));
    p.append(&row("STT language", &lang));

    p.append(&heading("Custom OpenAI-compatible endpoint"));
    let base = entry(
        s.custom_endpoint.as_ref().map(|c| c.base_url.as_str()),
        "https://llm.example.com/v1",
    );
    let key_env = entry(
        s.custom_endpoint.as_ref().map(|c| c.key_env.as_str()),
        "MY_PROVIDER_API_KEY (the variable name, not the key)",
    );
    p.append(&row("Base URL", &base));
    p.append(&row("Key variable", &key_env));
    let brain_url = entry(Some(&s.brain_url), freefall_client_core::protocol::DEFAULT_BRAIN_URL);
    p.append(&row("Brain URL", &brain_url));
    let hands_free = gtk::CheckButton::with_label(
        "Hands-free talk: one click on the mic keeps it listening; each pause sends what you said, also while a task runs",
    );
    hands_free.set_active(s.hands_free);
    p.append(&hands_free);
    let auto = gtk::CheckButton::with_label("Start and stop the brain with this app");
    auto.set_active(s.auto_start_brain);
    p.append(&auto);

    let status = label("");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    let restart = gtk::Button::with_label("Restart brain");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.append(&save);
    buttons.append(&restart);
    p.append(&buttons);
    p.append(&status);
    {
        let w = weak(app);
        let status = status.clone();
        save.connect_clicked(move |_| {
            let Some(app) = w.upgrade() else { return };
            let mut n: Settings = app.settings.borrow().clone();
            n.provider = opt(&provider);
            n.decider = opt(&decider);
            n.stt = opt(&stt);
            n.stt_language = opt(&lang);
            n.brain_url = opt(&brain_url).unwrap_or_else(|| freefall_client_core::protocol::DEFAULT_BRAIN_URL.into());
            n.auto_start_brain = auto.is_active();
            n.hands_free = hands_free.is_active();
            n.custom_endpoint = match (opt(&base), opt(&key_env)) {
                (Some(base_url), Some(key_env)) => Some(CustomEndpoint { base_url, key_env }),
                (None, None) => None,
                _ => {
                    status.set_text("A custom endpoint needs both a base URL and a key variable name.");
                    return;
                }
            };
            if let Err(e) = n
                .validate()
                .and_then(|_| crate::brain_proc::BrainOptions::from_settings(&n).validate())
            {
                status.set_text(&e);
                return;
            }
            app.state.borrow_mut().hands_free = n.hands_free;
            *app.settings.borrow_mut() = n;
            app.save_settings();
            app.reconfigure();
            app.render();
            status.set_text(
                "Saved. A brain this app started restarts with new models; use Restart brain after a key change.",
            );
        });
    }
    {
        let w = weak(app);
        restart.connect_clicked(move |_| {
            if let Some(app) = w.upgrade() {
                app.send(super::ToWorker::RestartBrain);
            }
        });
    }

    p.append(&heading("API keys"));
    p.append(&label(
        "Keys go to your desktop keyring (Secret Service), never into the settings file. \
         The brain this app starts gets them as environment variables.",
    ));
    let names = super::key_envs(&s);
    let strs: Vec<&str> = names.iter().map(String::as_str).collect();
    let which = gtk::DropDown::from_strings(&strs);
    let secret = gtk::PasswordEntry::new();
    secret.set_show_peek_icon(true);
    p.append(&row("Variable", &which));
    p.append(&row("Key", &secret));
    let store = gtk::Button::with_label("Store in keyring");
    let remove = gtk::Button::with_label("Remove");
    let check = gtk::Button::with_label("Check");
    let kb = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    kb.append(&store);
    kb.append(&remove);
    kb.append(&check);
    p.append(&kb);
    p.append(key_status);
    let selected = {
        let which = which.clone();
        move || {
            which
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|o| o.string().to_string())
        }
    };
    {
        let tx = app.bg_tx.clone();
        let selected = selected.clone();
        let secret = secret.clone();
        store.connect_clicked(move |_| {
            let Some(env) = selected() else { return };
            let value = crate::secrets::SecretValue::from_string(secret.text().to_string());
            // The entry keeps no copy once it is handed to the keyring.
            secret.set_text("");
            let tx = tx.clone();
            std::thread::spawn(move || {
                let msg = match crate::secrets::set_key(&env, value) {
                    Ok(()) => format!("{env}: stored in the keyring."),
                    Err(e) => format!("{env}: not stored ({e})."),
                };
                let _ = tx.send(Bg::KeyStatus(msg));
            });
        });
    }
    {
        let tx = app.bg_tx.clone();
        let selected = selected.clone();
        remove.connect_clicked(move |_| {
            let Some(env) = selected() else { return };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let msg = match crate::secrets::delete_key(&env) {
                    Ok(()) => format!("{env}: removed from the keyring."),
                    Err(e) => format!("{env}: not removed ({e})."),
                };
                let _ = tx.send(Bg::KeyStatus(msg));
            });
        });
    }
    {
        let tx = app.bg_tx.clone();
        check.connect_clicked(move |_| {
            let Some(env) = selected() else { return };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let has = crate::secrets::has_key(&env);
                let _ = tx.send(Bg::KeyStatus(format!(
                    "{env}: {}",
                    if has { "stored" } else { "not stored" }
                )));
            });
        });
    }
    let scroll = gtk::ScrolledWindow::builder().child(&p).vexpand(true).build();
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    outer.append(&scroll);
    outer
}

fn speech_page(app: &App, bar: &gtk::ProgressBar, status: &gtk::Label, busy: &Rc<Cell<bool>>) -> gtk::Box {
    let p = page();
    p.append(&heading("On-device speech-to-text"));
    p.append(&label(
        "Download a speech model to transcribe push-to-talk on this computer: your voice then never \
         leaves it (live voice mode is off while it is used).",
    ));
    let models = gtk::DropDown::from_strings(&model::SPEECH_MODELS);
    p.append(&row("Model", &models));
    let bx = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for (title, action) in [("Download", "install"), ("Remove", "remove"), ("Status", "status")] {
        let b = gtk::Button::with_label(title);
        let tx = app.bg_tx.clone();
        let models = models.clone();
        let busy = busy.clone();
        let status = status.clone();
        let bar = bar.clone();
        b.connect_clicked(move |_| {
            if busy.get() {
                return;
            }
            let model = model::SPEECH_MODELS
                .get(models.selected() as usize)
                .copied()
                .unwrap_or(model::SPEECH_MODELS[0]);
            let Some(l) = the_launcher() else {
                status.set_text("No brain found, so no speech models can be managed.");
                return;
            };
            busy.set(true);
            bar.set_fraction(0.0);
            status.set_text("Working…");
            let mut cmd = l.speech_model_command(&[action, model]);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
            let tx = tx.clone();
            std::thread::spawn(move || {
                match cmd.spawn() {
                    Ok(mut child) => {
                        if let Some(out) = child.stdout.take() {
                            for line in BufReader::new(out).lines().map_while(Result::ok) {
                                let _ = tx.send(Bg::Speech(model::parse_speech_line(&line)));
                            }
                        }
                        match child.wait() {
                            Ok(st) if !st.success() => {
                                let _ = tx.send(Bg::Speech(SpeechLine::Error(format!("exited with {st}"))));
                            }
                            Err(e) => {
                                let _ = tx.send(Bg::Speech(SpeechLine::Error(e.to_string())));
                            }
                            _ => {}
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Bg::Speech(SpeechLine::Error(e.to_string())));
                    }
                }
                let _ = tx.send(Bg::SpeechDone);
            });
        });
        bx.append(&b);
    }
    p.append(&bx);
    p.append(bar);
    p.append(status);
    p
}

fn safety_page(app: &App, drive: &gtk::Label) -> gtk::Box {
    let p = page();
    p.append(&heading("Stopping Freefall"));
    p.append(&label(&crate::ui_state::stop_disclosure(app.wayland)));
    p.append(&heading("Drive mode"));
    p.append(drive);
    let revoke = gtk::Button::with_label("Revoke Drive consent");
    revoke.add_css_class("destructive-action");
    revoke.set_halign(gtk::Align::Start);
    {
        let w = weak(app);
        revoke.connect_clicked(move |_| {
            if let Some(app) = w.upgrade() {
                app.dispatch(UiEvent::RevokeDrive);
                if let Some(v) = app.settings_win.borrow().as_ref() {
                    v.refresh_drive(&app);
                }
            }
        });
    }
    p.append(&revoke);

    p.append(&heading("Risk level"));
    p.append(&risk_level_box(app));

    p.append(&heading("Pre-authorized purchases"));
    p.append(&preauth_box(app));

    p.append(&heading("Push-to-talk keys (X11)"));
    p.append(&label(
        "Hold these keys anywhere to talk, e.g. ctrl+space or super+shift+f9. On Wayland the desktop asks \
         for the keys instead.",
    ));
    let chord = gtk::Entry::new();
    chord.set_text(&app.settings.borrow().ptt_chord);
    let chord_save = gtk::Button::with_label("Save keys");
    let chord_status = label("");
    {
        let w = weak(app);
        let chord = chord.clone();
        let chord_status = chord_status.clone();
        chord_save.connect_clicked(move |_| {
            let Some(app) = w.upgrade() else { return };
            let text = chord.text().trim().to_lowercase();
            match crate::settings::check_ptt_chord(&text) {
                Ok(()) => {
                    app.settings.borrow_mut().ptt_chord = text;
                    app.save_settings();
                    app.reconfigure();
                    chord_status.set_text("Saved; used from the next session.");
                }
                Err(e) => chord_status.set_text(&e),
            }
        });
    }
    p.append(&row("Keys", &chord));
    p.append(&chord_save);
    p.append(&chord_status);

    p.append(&heading("Desktop shortcuts"));
    p.append(&label(
        "Bind these commands to keys in your desktop; they reach the running app over D-Bus.",
    ));
    for (what, cmd) in model::HOTKEY_COMMANDS {
        p.append(&label(&format!("{what}: {cmd}")));
    }
    for h in model::hotkey_help() {
        let exp = gtk::Expander::new(Some(h.desktop));
        let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
        b.append(&label(h.how));
        for line in h.lines {
            b.append(&copy_row(&line));
        }
        exp.set_child(Some(&b));
        p.append(&exp);
    }
    let scroll = gtk::ScrolledWindow::builder().child(&p).vexpand(true).build();
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    outer.append(&scroll);
    outer
}

/// Careful / Normal / Relaxed, one line each. Relaxed asks first; a new
/// level is saved and the brain this app started restarts with it.
fn risk_level_box(app: &App) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let status = label("");
    let current = app.settings.borrow().risk_level;
    let mut radios: Vec<(RiskLevel, gtk::CheckButton)> = Vec::new();
    for l in RiskLevel::ALL {
        let r = gtk::CheckButton::with_label(l.label());
        if let Some((_, first)) = radios.first() {
            r.set_group(Some(first));
        }
        r.set_active(l == current);
        let why = label(l.explain());
        why.add_css_class("dim-label");
        why.set_margin_start(28);
        b.append(&r);
        b.append(&why);
        radios.push((l, r));
    }
    b.append(&status);
    let radios = Rc::new(radios);
    for (l, r) in radios.iter() {
        let (l, w, radios, status) = (*l, weak(app), radios.clone(), status.clone());
        r.connect_toggled(move |r| {
            let Some(app) = w.upgrade() else { return };
            let was = app.settings.borrow().risk_level;
            if !r.is_active() || l == was {
                return;
            }
            if l != RiskLevel::Relaxed {
                set_risk_level(&app, l, &status);
                return;
            }
            // Relaxed asks first; Cancel or closing the dialog keeps the old level.
            let revert = {
                let radios = radios.clone();
                move || {
                    if let Some((_, old)) = radios.iter().find(|(x, _)| *x == was) {
                        old.set_active(true);
                    }
                }
            };
            let Some(parent) = r.root().and_downcast::<gtk::Window>() else {
                revert();
                return;
            };
            let (dialog, body) = super::modal(&parent, "Use Relaxed?");
            body.append(&label(
                "Relaxed skips the risk check when Freefall opens a tab, a menu or an expander by its name. \
                 Sending, deleting, paying and entering credentials still ask. Use Relaxed?",
            ));
            let cancel = gtk::Button::with_label("Cancel");
            let ok = gtk::Button::with_label("Use Relaxed");
            ok.add_css_class("destructive-action");
            body.append(&super::button_row(&cancel, &ok));
            dialog.set_default_widget(Some(&cancel));
            let chosen = Rc::new(Cell::new(false));
            {
                let (dialog, chosen, w, status) = (dialog.clone(), chosen.clone(), w.clone(), status.clone());
                ok.connect_clicked(move |_| {
                    chosen.set(true);
                    if let Some(app) = w.upgrade() {
                        set_risk_level(&app, RiskLevel::Relaxed, &status);
                    }
                    dialog.close();
                });
            }
            {
                let dialog = dialog.clone();
                cancel.connect_clicked(move |_| dialog.close());
            }
            dialog.connect_close_request(move |_| {
                if !chosen.get() {
                    revert();
                }
                glib::Propagation::Proceed
            });
            dialog.present();
        });
    }
    b
}

/// The ceiling for a purchase the task text pre-authorizes ("bis 20 €"):
/// the effective cap is the lower of the two; 0 turns it off.
fn preauth_box(app: &App) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
    b.append(&label(
        "\"Kauf das Ladekabel bei Amazon, bis 20 €\" lets the one checkout of that task run after a \
         5-second notice when the shop and price match. A price above this ceiling always asks, \
         whatever the task says. 0 turns it off.",
    ));
    let spin = gtk::SpinButton::with_range(0.0, f64::from(MAX_PREAUTH_MAX), 1.0);
    spin.set_digits(0);
    spin.set_value(f64::from(app.settings.borrow().preauth_max));
    let status = label("");
    {
        let w = weak(app);
        let status = status.clone();
        spin.connect_value_changed(move |s| {
            let Some(app) = w.upgrade() else { return };
            let n = (s.value().max(0.0) as u32).min(MAX_PREAUTH_MAX);
            if app.settings.borrow().preauth_max == n {
                return;
            }
            app.settings.borrow_mut().preauth_max = n;
            app.save_settings();
            app.reconfigure();
            status.set_text(&if n == 0 {
                "Saved: off. Every purchase asks.".to_string()
            } else {
                format!(
                    "Saved: at most {n} in the shop's currency. A brain you run yourself needs \
                     --preauth-max {n}."
                )
            });
        });
    }
    b.append(&row("Ceiling", &spin));
    b.append(&status);
    b
}

fn set_risk_level(app: &App, l: RiskLevel, status: &gtk::Label) {
    app.settings.borrow_mut().risk_level = l;
    app.save_settings();
    app.reconfigure();
    status.set_text(&format!(
        "Saved: {}. A brain this app started restarts with it; a brain you run yourself needs \
         --risk-level {}.",
        l.label(),
        l.as_str()
    ));
}

fn copy_row(text: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let l = label(text);
    l.set_selectable(true);
    l.add_css_class("monospace");
    l.set_hexpand(true);
    let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy.set_tooltip_text(Some("Copy"));
    let text = text.to_string();
    copy.connect_clicked(move |btn| btn.clipboard().set_text(&text));
    b.append(&l);
    b.append(&copy);
    b
}

fn log_page(app: &App, log: &gtk::TextView, scroll: &gtk::ScrolledWindow) -> gtk::Box {
    let p = page();
    p.append(&label("The last part of the brain's log (keys are redacted)."));
    p.append(scroll);
    let bx = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let refresh = gtk::Button::with_label("Refresh");
    {
        let log = log.clone();
        refresh.connect_clicked(move |_| load_log(&log));
    }
    let diag = gtk::Button::with_label("Run diagnosis");
    {
        let tx = app.bg_tx.clone();
        let log = log.clone();
        diag.connect_clicked(move |_| {
            log.buffer().set_text("Running freefall doctor…");
            run_doctor(tx.clone());
        });
    }
    bx.append(&refresh);
    bx.append(&diag);
    p.append(&bx);
    p
}

fn load_log(view: &gtk::TextView) {
    let env = |k: &str| std::env::var(k).ok();
    let text = match brain_proc::log_path(&env) {
        None => "No log location (HOME is not set).".to_string(),
        Some(path) => match read_tail(&path) {
            Ok(t) if t.is_empty() => "The brain log is empty.".into(),
            Ok(t) => model::log_tail(&t, LOG_TAIL),
            Err(e) => format!("No brain log yet ({e})."),
        },
    };
    view.buffer().set_text(&text);
}

fn read_tail(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL as u64)))?;
    let mut buf = Vec::new();
    f.take(LOG_TAIL as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Quick local checks for the onboarding: what works on this desktop.
fn quick_checks(wayland: bool) -> Vec<(bool, String)> {
    let env = |k: &str| std::env::var(k).ok();
    let server = crate::display::detect(&env);
    let mut v = vec![match server {
        crate::display::DisplayServer::X11 => (true, "X11 session: capture, Private mode and Esc twice work.".into()),
        crate::display::DisplayServer::Wayland => (
            true,
            "Wayland session: the desktop asks once to share the screen and to bind a stop shortcut.".into(),
        ),
        crate::display::DisplayServer::None => (false, "No graphical session found.".into()),
    }];
    v.push(match the_launcher() {
        Some(l) => (true, format!("Brain found: {}", l.program().display())),
        None => (
            false,
            "No brain found: set FREEFALL_BRAIN_PYTHON, use the AppImage, or install freefall.".into(),
        ),
    });
    let mic = cfg!(feature = "pipewire") || crate::audio_cmd::Tool::detect_env().is_some();
    v.push(if mic {
        (true, "Microphone: push-to-talk can record.".into())
    } else {
        (
            false,
            "No recorder found: install pipewire-utils, pulseaudio-utils or alsa-utils for push-to-talk.".into(),
        )
    });
    if wayland && !cfg!(feature = "pipewire") {
        v.push((
            false,
            "This build has no PipeWire support: Wayland screen capture will not work.".into(),
        ));
    }
    v
}

const PRIVACY_NOTE: &str = "What Freefall shares: when you give it a task, screenshots of your full screen (or, in \
Private mode, only the app you pick) go to the brain on this computer, and from there to the AI model you set up. \
Nothing is captured while it is idle. The microphone is open only while you hold push-to-talk. API keys stay in \
your desktop keyring. Freefall starts in Dry-run: it plans but touches nothing until you choose another mode.";

impl Onboarding {
    pub fn build(app: &App) -> Onboarding {
        let window = gtk::Window::builder()
            .title("Welcome to Freefall")
            .default_width(460)
            .default_height(520)
            .transient_for(&app.main.window)
            .hide_on_close(true)
            .build();
        let p = page();
        p.append(&heading("Before you start"));
        p.append(&label(PRIVACY_NOTE));
        p.append(&heading("This computer"));
        for (ok, text) in quick_checks(app.wayland) {
            p.append(&label(&format!("{} {text}", if ok { "✓" } else { "✗" })));
        }
        let (doctor, scroll) = mono_view();
        doctor
            .buffer()
            .set_text("Run the diagnosis for a full check of keys, providers and permissions.");
        p.append(&scroll);
        let bx = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bx.set_halign(gtk::Align::End);
        let diag = gtk::Button::with_label("Run diagnosis");
        {
            let tx = app.bg_tx.clone();
            let doctor = doctor.clone();
            diag.connect_clicked(move |_| {
                doctor.buffer().set_text("Running freefall doctor…");
                run_doctor(tx.clone());
            });
        }
        let done = gtk::Button::with_label("Get started");
        done.add_css_class("suggested-action");
        {
            let w = weak(app);
            let win = window.clone();
            done.connect_clicked(move |_| {
                if let Some(app) = w.upgrade() {
                    app.settings.borrow_mut().onboarding_done = true;
                    app.save_settings();
                }
                win.set_visible(false);
            });
        }
        bx.append(&diag);
        bx.append(&done);
        p.append(&bx);
        window.set_child(Some(&p));
        glib::idle_add_local_once({
            let done = done.clone();
            move || {
                done.grab_focus();
            }
        });
        Onboarding { window, doctor }
    }

    pub fn show_doctor(&self, text: &str) {
        self.doctor.buffer().set_text(text);
    }
}
