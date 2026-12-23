//! The GTK4 control window (`freefall-linux --gui`, feature `gui`).
//!
//! All decisions live in [`crate::ui_state`]: this module only draws a
//! [`UiState`], turns widget signals, tray clicks and D-Bus control calls
//! into [`UiEvent`]s, and carries out the [`UiCommand`]s the reducer returns.
//! The session runs on a worker thread ([`worker`]); a 30 ms main-loop timer
//! polls its channel, so the window never blocks on the network.
//!
//! Fail closed as the reducer says: closing a dialog denies, Esc in the
//! window stops everything, Private mode without a picked app refuses tasks
//! (it never falls back to the full screen).

mod model;
mod settings_view;
mod worker;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use freefall_client_core::protocol::Mode;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4 as gtk;

use crate::settings::Settings;
use crate::tray::{MenuView, Notification, TrayEvent, TrayState, Urgency};
use crate::ui_state::{UiCommand, UiEvent, UiState};

use self::worker::{FromWorker, SessionConfig, ToWorker};

const APP_ID: &str = "ai.freefall.Linux";
const POLL: Duration = Duration::from_millis(30);

/// Flags of the GUI entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuiArgs {
    /// Build every window, run one main-loop iteration, quit (CI, xvfb).
    pub smoke: bool,
    /// Fake backends: nothing on this computer is captured or touched.
    pub demo: bool,
}

/// `--gui`, or no arguments at all, starts the window.
pub fn wants_gui<S: AsRef<str>>(args: &[S]) -> bool {
    args.is_empty() || args.iter().any(|a| a.as_ref() == "--gui")
}

pub fn parse_args<S: AsRef<str>>(args: &[S]) -> Result<GuiArgs, String> {
    let mut g = GuiArgs::default();
    for a in args {
        match a.as_ref() {
            "--gui" => {}
            "--smoke" => g.smoke = true,
            "--fake" => g.demo = true,
            other => return Err(format!("--gui takes only --smoke and --fake, not {other}")),
        }
    }
    Ok(g)
}

/// Background results other than the session's.
enum Bg {
    Apps(Result<Vec<String>, String>),
    Doctor(String),
    Speech(model::SpeechLine),
    SpeechDone,
    KeyStatus(String),
}

/// Where the brain may see.
#[derive(Debug, Clone, PartialEq)]
enum Scope {
    Full,
    /// Private mode; None until the user picks an app (tasks are refused).
    Private(Option<String>),
}

struct Main {
    window: gtk::ApplicationWindow,
    status: gtk::Label,
    dot: gtk::Label,
    badge: gtk::Label,
    error: gtk::Label,
    error_box: gtk::Box,
    notice: gtk::Label,
    mode: gtk::DropDown,
    scope: gtk::DropDown,
    apps: gtk::DropDown,
    apps_model: gtk::StringList,
    apps_row: gtk::Box,
    entry: gtk::Entry,
    ptt: gtk::Button,
    level: gtk::LevelBar,
    feed: gtk::ListBox,
    feed_scroll: gtk::ScrolledWindow,
    live_box: gtk::Box,
    spinner: gtk::Spinner,
    live: gtk::Label,
}

struct Confirm {
    window: gtk::Window,
    summary: gtk::Label,
    countdown: gtk::Label,
    cancel: gtk::Button,
    shown: RefCell<Option<String>>,
}

struct App {
    /// This app, for signal handlers built from `&App`.
    me: std::rc::Weak<App>,
    gtk_app: gtk::Application,
    state: RefCell<UiState>,
    settings: RefCell<Settings>,
    /// None in smoke runs: nothing is written.
    settings_path: Option<PathBuf>,
    demo: bool,
    wayland: bool,
    scope: RefCell<Scope>,
    to_worker: Sender<ToWorker>,
    bg_tx: Sender<Bg>,
    main: Main,
    consent: gtk::Window,
    confirm: Confirm,
    settings_win: RefCell<Option<settings_view::SettingsView>>,
    onboarding: RefCell<Option<settings_view::Onboarding>>,
    rendering: Cell<bool>,
    working_since: Cell<Option<std::time::Instant>>,
    feed_len: Cell<usize>,
    tray: RefCell<Option<crate::tray_dbus::Tray>>,
    last_tray: Cell<Option<(TrayState, MenuView)>>,
    ipc: RefCell<Option<crate::ipc::IpcServer>>,
    hold: RefCell<Option<gtk::gio::ApplicationHoldGuard>>,
}

/// Run the GUI until the user quits. Returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let g = match parse_args(args) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let flags = if g.smoke {
        // No D-Bus name: smoke runs under xvfb without a session bus.
        gtk::gio::ApplicationFlags::NON_UNIQUE
    } else {
        gtk::gio::ApplicationFlags::default()
    };
    let gtk_app = gtk::Application::builder().application_id(APP_ID).flags(flags).build();
    let worker: WorkerSlot = Rc::new(RefCell::new(None));
    let started = Rc::new(Cell::new(false));
    let smoke_ok = Rc::new(Cell::new(false));
    // The one strong reference to the running App. Every signal handler,
    // the poll loop, the tick and the tray hold weak ones, so without this
    // the App (and with it the tray and the worker link) was dropped as soon
    // as `activate` returned: no tray icon, a window stuck on "not connected".
    let running: Rc<RefCell<Option<Rc<App>>>> = Rc::new(RefCell::new(None));
    {
        let running = running.clone();
        gtk_app.connect_shutdown(move |_| {
            running.borrow_mut().take();
        });
    }
    {
        let worker = worker.clone();
        let smoke_ok = smoke_ok.clone();
        let running = running.clone();
        gtk_app.connect_activate(move |a| {
            if started.replace(true) {
                // A second launch: show the running window.
                if let Some(w) = a.windows().first() {
                    w.present();
                }
                return;
            }
            let app = start(a, &g, &worker);
            if g.smoke {
                match smoke(&app) {
                    Ok(()) => smoke_ok.set(true),
                    Err(e) => eprintln!("gui smoke: {e}"),
                }
                let a = a.clone();
                glib::idle_add_local_once(move || a.quit());
            }
            *running.borrow_mut() = Some(app);
        });
    }
    let code = gtk_app.run_with_args::<&str>(&[]);
    running.borrow_mut().take();
    if let Some((tx, handle)) = worker.borrow_mut().take() {
        let _ = tx.send(ToWorker::Shutdown);
        let _ = handle.join();
    }
    if g.smoke {
        if smoke_ok.get() {
            println!("gui smoke: ok");
            return 0;
        }
        eprintln!("gui smoke: the window was not built");
        return 1;
    }
    i32::from(code)
}

type WorkerSlot = Rc<RefCell<Option<(Sender<ToWorker>, std::thread::JoinHandle<()>)>>>;

fn start(gtk_app: &gtk::Application, g: &GuiArgs, worker_slot: &WorkerSlot) -> Rc<App> {
    let env = |k: &str| std::env::var(k).ok();
    let (settings_path, settings, load_note) = if g.smoke {
        (None, Settings::default(), None)
    } else {
        let path = crate::settings::settings_path(&env);
        let (s, note) = match &path {
            Some(p) => crate::settings::load(p),
            None => (Settings::default(), None),
        };
        (path, s, note)
    };
    let wayland = crate::display::detect(&env) == crate::display::DisplayServer::Wayland;
    let mut state = UiState::new(settings.start_mode(), settings.drive_allowed);
    state.hands_free = settings.hands_free;

    let (to_worker, worker_rx) = channel();
    let (from_worker_tx, from_worker) = channel();
    let (bg_tx, bg_rx) = channel();
    let cfg = SessionConfig {
        mode: state.mode,
        private: None,
        drive_consent: settings.drive_allowed,
        brain_url: settings.brain_url.clone(),
        auto_start_brain: settings.auto_start_brain,
        key_envs: key_envs(&settings),
        demo: g.demo,
        speak: settings.speak_replies,
        brain: crate::brain_proc::BrainOptions::from_settings(&settings),
        custom_key_env: custom_key_env(&settings),
        ptt_chord: settings.ptt_chord.clone(),
    };
    let handle = worker::spawn(cfg, worker_rx, from_worker_tx);
    *worker_slot.borrow_mut() = Some((to_worker.clone(), handle));

    let main = build_main(gtk_app);
    let consent = build_consent(&main.window, wayland);
    let confirm = build_confirm(&main.window);
    let app = Rc::new_cyclic(|me| App {
        me: me.clone(),
        gtk_app: gtk_app.clone(),
        state: RefCell::new(state),
        settings: RefCell::new(settings),
        settings_path,
        demo: g.demo,
        wayland,
        scope: RefCell::new(Scope::Full),
        to_worker,
        bg_tx,
        main,
        consent,
        confirm,
        settings_win: RefCell::new(None),
        onboarding: RefCell::new(None),
        rendering: Cell::new(false),
        working_since: Cell::new(None),
        feed_len: Cell::new(0),
        tray: RefCell::new(None),
        last_tray: Cell::new(None),
        ipc: RefCell::new(None),
        hold: RefCell::new(None),
    });
    connect_main(&app);
    connect_dialogs(&app);
    if let Some(note) = load_note {
        app.feed(&note);
    }

    let (tray_rx, ipc_rx) = if g.smoke {
        (None, None)
    } else {
        // Hidden to the tray, the app keeps running.
        *app.hold.borrow_mut() = Some(gtk_app.hold());
        (app.start_tray(), app.start_ipc())
    };
    poll_loop(&app, from_worker, bg_rx, tray_rx, ipc_rx);
    {
        let weak = Rc::downgrade(&app);
        glib::timeout_add_seconds_local(1, move || match weak.upgrade() {
            Some(app) => {
                app.dispatch(UiEvent::Tick);
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
    }

    app.render();
    app.main.window.present();
    if !g.smoke {
        if !app.settings.borrow().onboarding_done {
            app.show_onboarding();
        }
        let _ = app.to_worker.send(ToWorker::Connect);
    }
    app
}

/// Exercise every view once without a brain: the modals open from reducer
/// state exactly as in a real run.
fn smoke(app: &Rc<App>) -> Result<(), String> {
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    app.dispatch(UiEvent::SetMode(Mode::Drive));
    check(app.consent.is_visible(), "the Drive consent modal did not open")?;
    check(app.state.borrow().mode == Mode::DryRun, "Drive was set without consent")?;
    app.dispatch(UiEvent::ConsentDenied);
    check(!app.consent.is_visible(), "the consent modal stayed open")?;
    app.dispatch(UiEvent::ConfirmRequested {
        confirm_id: "smoke".into(),
        summary: "Smoke test".into(),
        countdown_s: 60.0,
    });
    app.dispatch(UiEvent::Tick);
    check(app.confirm.window.is_visible(), "the confirmation did not open")?;
    check(
        app.confirm.countdown.text().as_str() == "Denied automatically in 59 s",
        "the countdown did not tick",
    )?;
    check(
        app.confirm.cancel.has_focus() || !app.confirm.window.is_active(),
        "Cancel is not focused",
    )?;
    app.dispatch(UiEvent::ConfirmDialogClosed);
    check(!app.confirm.window.is_visible(), "the confirmation stayed open")?;
    app.set_scope(Scope::Private(None));
    check(
        !app.dispatch(UiEvent::SubmitText("hi".into())),
        "Private mode without an app accepted a task",
    )?;
    app.set_scope(Scope::Full);
    app.open_settings();
    app.show_onboarding();
    app.feed("smoke");
    Ok(())
}

fn custom_key_env(s: &Settings) -> Option<String> {
    s.custom_endpoint
        .as_ref()
        .map(|c| c.key_env.clone())
        .filter(|k| crate::secrets::valid_env_name(k))
}

fn key_envs(s: &Settings) -> Vec<String> {
    let mut v: Vec<String> = model::KNOWN_KEY_ENVS.iter().map(|s| s.to_string()).collect();
    if let Some(c) = s.custom_endpoint.as_ref() {
        if crate::secrets::valid_env_name(&c.key_env) && !v.contains(&c.key_env) {
            v.push(c.key_env.clone());
        }
    }
    v
}

fn label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l
}

/// The window's own look (style.css), for the whole display once.
fn load_css() {
    let css = gtk::CssProvider::new();
    css.load_from_string(include_str!("gui/style.css"));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
}

fn build_main(gtk_app: &gtk::Application) -> Main {
    load_css();
    let window = gtk::ApplicationWindow::builder()
        .application(gtk_app)
        .title("Freefall")
        .default_width(420)
        .default_height(640)
        .build();
    window.add_css_class("freefall");
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_top(14);
    root.set_margin_bottom(14);
    root.set_margin_start(14);
    root.set_margin_end(14);

    // Header: where Freefall stands, who sees the screen, settings.
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    pill.add_css_class("status-pill");
    let dot = gtk::Label::new(Some("●"));
    dot.add_css_class("dot");
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    pill.append(&dot);
    pill.append(&status);
    let badge = gtk::Label::new(None);
    badge.add_css_class("privacy-chip");
    badge.set_ellipsize(gtk::pango::EllipsizeMode::End);
    badge.set_hexpand(true);
    badge.set_halign(gtk::Align::Start);
    let settings_btn = gtk::Button::from_icon_name("emblem-system-symbolic");
    settings_btn.set_tooltip_text(Some("Settings"));
    settings_btn.set_widget_name("settings");
    settings_btn.add_css_class("flat-icon");
    head.append(&pill);
    head.append(&badge);
    head.append(&settings_btn);
    root.append(&head);

    let error_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    error_box.add_css_class("banner");
    error_box.add_css_class("error-banner");
    let error = label("");
    error.set_hexpand(true);
    let dismiss = gtk::Button::with_label("Dismiss");
    dismiss.set_widget_name("dismiss");
    dismiss.add_css_class("flat");
    dismiss.set_valign(gtk::Align::Center);
    error_box.append(&error);
    error_box.append(&dismiss);
    root.append(&error_box);
    let notice = label("");
    notice.add_css_class("banner");
    notice.add_css_class("notice-banner");
    root.append(&notice);

    // What Freefall did and said, newest last.
    let feed = gtk::ListBox::new();
    feed.set_selection_mode(gtk::SelectionMode::None);
    feed.add_css_class("feed");
    feed.set_placeholder(Some(&empty_state()));
    let feed_scroll = gtk::ScrolledWindow::builder()
        .child(&feed)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    feed_scroll.add_css_class("feed-area");
    root.append(&feed_scroll);

    // While a task runs: a spinner and how long it has taken.
    let live_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    live_box.add_css_class("live-status");
    let spinner = gtk::Spinner::new();
    let live = gtk::Label::new(None);
    live.set_xalign(0.0);
    live_box.append(&spinner);
    live_box.append(&live);
    live_box.set_visible(false);
    root.append(&live_box);

    // The composer: the task, the microphone and Stop in one card.
    let composer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    composer.add_css_class("composer");
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Tell Freefall what to do…"));
    entry.set_hexpand(true);
    let ptt = gtk::Button::from_icon_name("audio-input-microphone-symbolic");
    ptt.set_tooltip_text(Some("Hold to talk"));
    ptt.add_css_class("round");
    ptt.add_css_class("mic");
    ptt.set_valign(gtk::Align::Center);
    let stop = gtk::Button::with_label("■  Stop  ·  Esc");
    stop.set_tooltip_text(Some("Stop everything (Esc)"));
    stop.add_css_class("stop-pill");
    stop.set_widget_name("stop");
    stop.set_valign(gtk::Align::Center);
    composer.append(&entry);
    composer.append(&ptt);
    composer.append(&stop);
    root.append(&composer);
    let level = gtk::LevelBar::for_interval(0.0, 1.0);
    level.add_css_class("level");
    root.append(&level);

    // Mode and scope as small pickers under the composer.
    let pickers = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pickers.add_css_class("pickers");
    let mode = gtk::DropDown::from_strings(&model::MODES.map(crate::tray::mode_label));
    mode.set_tooltip_text(Some("Mode"));
    let scope = gtk::DropDown::from_strings(&["Full screen", "Private app"]);
    scope.set_tooltip_text(Some("What Freefall sees"));
    let mode_label = gtk::Label::new(Some("Mode"));
    mode_label.add_css_class("picker-label");
    let scope_label = gtk::Label::new(Some("Sees"));
    scope_label.add_css_class("picker-label");
    pickers.append(&mode_label);
    pickers.append(&mode);
    pickers.append(&scope_label);
    pickers.append(&scope);
    root.append(&pickers);

    let apps_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    apps_row.add_css_class("pickers");
    let apps_model = gtk::StringList::new(&[]);
    let apps = gtk::DropDown::new(Some(apps_model.clone()), gtk::Expression::NONE);
    apps.set_hexpand(true);
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Refresh the app list"));
    refresh.set_widget_name("refresh-apps");
    refresh.add_css_class("flat-icon");
    apps_row.append(&apps);
    apps_row.append(&refresh);
    root.append(&apps_row);

    window.set_child(Some(&root));
    Main {
        window,
        status,
        dot,
        badge,
        error,
        error_box,
        notice,
        mode,
        scope,
        apps,
        apps_model,
        apps_row,
        entry,
        ptt,
        level,
        feed,
        feed_scroll,
        live_box,
        spinner,
        live,
    }
}

/// What the feed shows before the first task.
fn empty_state() -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    b.add_css_class("empty-state");
    b.set_valign(gtk::Align::Center);
    let icon = gtk::Image::from_icon_name("input-keyboard-symbolic");
    icon.set_pixel_size(40);
    icon.set_opacity(0.5);
    let title = gtk::Label::new(Some("What should Freefall do?"));
    title.add_css_class("empty-title");
    let hint = gtk::Label::new(Some(
        "Type a task below, or hold the microphone and say it.\nEsc stops everything at once.",
    ));
    hint.add_css_class("empty-hint");
    hint.set_justify(gtk::Justification::Center);
    hint.set_wrap(true);
    b.append(&icon);
    b.append(&title);
    b.append(&hint);
    b
}

/// One feed line as a row: a task, a reply, a step, a result or a note.
fn feed_row(line: &str) -> gtk::Box {
    let (kind, icon, text) = if let Some(rest) = line.strip_prefix("Task ") {
        ("feed-task", "", rest)
    } else if let Some(rest) = line.strip_prefix("Freefall: ") {
        ("feed-said", "", rest)
    } else if let Some(rest) = line.strip_prefix("✓ ") {
        ("feed-ok", "✓", rest)
    } else if let Some(rest) = line.strip_prefix("✗ ") {
        ("feed-fail", "✗", rest)
    } else if let Some(rest) = line.strip_prefix("· ") {
        ("feed-step", "›", rest)
    } else {
        ("feed-note", "", line)
    };
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("feed-row");
    row.add_css_class(kind);
    if kind == "feed-task" {
        // "running: title" -> the title, and its state as a small tag.
        let (state, title) = text.split_once(": ").unwrap_or(("", text));
        let l = label(title);
        l.set_hexpand(true);
        l.set_selectable(true);
        row.append(&l);
        if !state.is_empty() {
            let tag = gtk::Label::new(Some(state));
            tag.add_css_class("task-state");
            tag.add_css_class(match state {
                "done" => "done",
                "failed" | "error" | "stopped" | "cancelled" => "failed",
                _ => "running",
            });
            tag.set_valign(gtk::Align::Center);
            row.append(&tag);
        }
        return row;
    }
    if !icon.is_empty() {
        let i = gtk::Label::new(Some(icon));
        i.add_css_class("feed-icon");
        i.set_valign(gtk::Align::Start);
        row.append(&i);
    }
    let l = label(text);
    l.set_hexpand(true);
    l.set_selectable(true);
    row.append(&l);
    row
}

fn modal(parent: &impl IsA<gtk::Window>, title: &str) -> (gtk::Window, gtk::Box) {
    let w = gtk::Window::builder()
        .title(title)
        .modal(true)
        .transient_for(parent)
        .default_width(360)
        .resizable(false)
        .build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
    b.set_margin_top(16);
    b.set_margin_bottom(16);
    b.set_margin_start(16);
    b.set_margin_end(16);
    w.set_child(Some(&b));
    (w, b)
}

fn button_row(cancel: &gtk::Button, ok: &gtk::Button) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    row.append(cancel);
    row.append(ok);
    row
}

fn build_consent(parent: &gtk::ApplicationWindow, wayland: bool) -> gtk::Window {
    let (w, b) = modal(parent, "Allow Drive mode?");
    b.append(&label(&crate::ui_state::drive_consent_text(wayland)));
    let cancel = gtk::Button::with_label("Cancel");
    cancel.set_widget_name("cancel");
    let ok = gtk::Button::with_label("Allow Drive");
    ok.set_widget_name("ok");
    ok.add_css_class("destructive-action");
    b.append(&button_row(&cancel, &ok));
    w.set_default_widget(Some(&cancel));
    w
}

fn build_confirm(parent: &gtk::ApplicationWindow) -> Confirm {
    let (window, b) = modal(parent, "Freefall asks");
    b.add_css_class("confirm-body");
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.set_pixel_size(28);
    icon.add_css_class("confirm-icon");
    let title = label("Allow this action?");
    title.add_css_class("confirm-title");
    top.append(&icon);
    top.append(&title);
    b.append(&top);
    b.append(&label(
        "Freefall paused before a step that sends, deletes, pays or signs in. Nothing happens unless you allow it.",
    ));
    let summary = label("");
    summary.add_css_class("confirm-card");
    let countdown = label("");
    countdown.add_css_class("dim-label");
    b.append(&summary);
    b.append(&countdown);
    let cancel = gtk::Button::with_label("Deny");
    cancel.add_css_class("pill-button");
    let ok = gtk::Button::with_label("Allow once");
    ok.add_css_class("pill-button");
    ok.add_css_class("suggested-action");
    ok.set_widget_name("ok");
    b.append(&button_row(&cancel, &ok));
    window.set_default_widget(Some(&cancel));
    Confirm {
        window,
        summary,
        countdown,
        cancel,
        shown: RefCell::new(None),
    }
}

/// The two buttons of a modal built by [`button_row`]: (cancel, ok).
fn modal_buttons(w: &gtk::Window) -> Option<(gtk::Button, gtk::Button)> {
    let row = w.child()?.last_child()?;
    let cancel = row.first_child()?.downcast::<gtk::Button>().ok()?;
    let ok = row.last_child()?.downcast::<gtk::Button>().ok()?;
    Some((cancel, ok))
}

fn on<F: Fn(&Rc<App>) + 'static>(app: &Rc<App>, f: F) -> impl Fn() + 'static {
    let weak = Rc::downgrade(app);
    move || {
        if let Some(app) = weak.upgrade() {
            f(&app);
        }
    }
}

fn connect_main(app: &Rc<App>) {
    let m = &app.main;
    let f = on(app, |a| a.dispatch_unit(UiEvent::Stop));
    find_button(&m.window, "stop").connect_clicked(move |_| f());
    let f = on(app, |a| a.open_settings());
    find_button(&m.window, "settings").connect_clicked(move |_| f());
    let f = on(app, |a| a.dispatch_unit(UiEvent::DismissError));
    find_button(&m.window, "dismiss").connect_clicked(move |_| f());
    let f = on(app, |a| a.refresh_apps());
    find_button(&m.window, "refresh-apps").connect_clicked(move |_| f());

    // Esc anywhere in the window stops everything.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let f = on(app, |a| a.dispatch_unit(UiEvent::Stop));
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            f();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    m.window.add_controller(keys);

    let weak = Rc::downgrade(app);
    m.window.connect_close_request(move |_| {
        if let Some(a) = weak.upgrade() {
            a.dispatch(UiEvent::WindowClosed);
        }
        glib::Propagation::Stop
    });

    let weak = Rc::downgrade(app);
    m.entry.connect_activate(move |e| {
        if let Some(a) = weak.upgrade() {
            let text = e.text().to_string();
            if a.dispatch(UiEvent::SubmitText(text)) {
                e.set_text("");
            }
        }
    });

    // The first letter of a task: the brain can prepare while you type.
    let weak = Rc::downgrade(app);
    let typing = Cell::new(false);
    m.entry.connect_changed(move |e| {
        let now = !e.text().is_empty();
        if now
            && !typing.replace(now)
            && let Some(a) = weak.upgrade()
        {
            a.send(ToWorker::Typing);
        }
        typing.set(now);
    });

    // Push-to-talk: the mic is open only while the button is held. With
    // hands-free talk (settings) a click opens it and the next one closes it.
    let press = gtk::GestureClick::new();
    press.set_propagation_phase(gtk::PropagationPhase::Capture);
    let f = on(app, |a| {
        let hands_free = a.state.borrow().hands_free;
        a.dispatch(if hands_free {
            UiEvent::PttToggle
        } else {
            UiEvent::PttDown
        });
    });
    press.connect_pressed(move |_, _, _, _| f());
    let f = on(app, |a| {
        if !a.state.borrow().latched {
            a.dispatch(UiEvent::PttUp);
        }
    });
    press.connect_released(move |_, _, _, _| f());
    let f = on(app, |a| {
        if !a.state.borrow().latched {
            a.dispatch(UiEvent::PttUp);
        }
    });
    press.connect_cancel(move |_, _| f());
    m.ptt.add_controller(press);

    let weak = Rc::downgrade(app);
    m.mode.connect_selected_notify(move |dd| {
        if let Some(a) = weak.upgrade().filter(|a| !a.rendering.get()) {
            a.dispatch(UiEvent::SetMode(model::mode_at(dd.selected())));
        }
    });
    let weak = Rc::downgrade(app);
    m.scope.connect_selected_notify(move |dd| {
        if let Some(a) = weak.upgrade().filter(|a| !a.rendering.get()) {
            let scope = if dd.selected() == 1 {
                Scope::Private(a.selected_app())
            } else {
                Scope::Full
            };
            a.set_scope(scope);
        }
    });
    let weak = Rc::downgrade(app);
    m.apps.connect_selected_notify(move |_| {
        if let Some(a) = weak.upgrade().filter(|a| !a.rendering.get()) {
            if matches!(*a.scope.borrow(), Scope::Private(_)) {
                let pick = a.selected_app();
                a.set_scope(Scope::Private(pick));
            }
        }
    });
}

fn find_button(root: &impl IsA<gtk::Widget>, name: &str) -> gtk::Button {
    fn walk(w: gtk::Widget, name: &str) -> Option<gtk::Button> {
        if w.widget_name() == name {
            if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                return Some(b);
            }
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            if let Some(b) = walk(c.clone(), name) {
                return Some(b);
            }
            child = c.next_sibling();
        }
        None
    }
    walk(root.clone().upcast(), name).unwrap_or_else(|| panic!("no button {name}"))
}

fn connect_dialogs(app: &Rc<App>) {
    if let Some((cancel, ok)) = modal_buttons(&app.consent) {
        let f = on(app, |a| a.dispatch_unit(UiEvent::ConsentDenied));
        cancel.connect_clicked(move |_| f());
        let f = on(app, |a| a.dispatch_unit(UiEvent::ConsentGranted));
        ok.connect_clicked(move |_| f());
    }
    let weak = Rc::downgrade(app);
    app.consent.connect_close_request(move |_| {
        if let Some(a) = weak.upgrade() {
            a.dispatch(UiEvent::ConsentDenied);
        }
        glib::Propagation::Stop
    });

    if let Some((cancel, ok)) = modal_buttons(&app.confirm.window) {
        let f = on(app, |a| {
            if let Some(id) = a.confirm.shown.borrow().clone() {
                a.dispatch(UiEvent::ConfirmDeny(id));
            }
        });
        cancel.connect_clicked(move |_| f());
        let f = on(app, |a| {
            if let Some(id) = a.confirm.shown.borrow().clone() {
                a.dispatch(UiEvent::ConfirmApprove(id));
            }
        });
        ok.connect_clicked(move |_| f());
    }
    let weak = Rc::downgrade(app);
    app.confirm.window.connect_close_request(move |_| {
        if let Some(a) = weak.upgrade() {
            a.dispatch(UiEvent::ConfirmDialogClosed);
        }
        glib::Propagation::Stop
    });
}

fn poll_loop(
    app: &Rc<App>,
    from_worker: Receiver<FromWorker>,
    bg: Receiver<Bg>,
    tray: Option<Receiver<TrayEvent>>,
    ipc: Option<Receiver<crate::ipc::IpcCommand>>,
) {
    let weak = Rc::downgrade(app);
    glib::timeout_add_local(POLL, move || {
        let Some(app) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        while let Ok(m) = from_worker.try_recv() {
            match m {
                FromWorker::Ui(ev) => app.dispatch_unit(ev),
                FromWorker::Activity(line) => app.feed(&line),
                FromWorker::Level(v) => app.main.level.set_value(f64::from(v)),
            }
        }
        while let Ok(m) = bg.try_recv() {
            app.on_bg(m);
        }
        if let Some(rx) = &tray {
            while let Ok(ev) = rx.try_recv() {
                app.on_tray(ev);
            }
        }
        if let Some(rx) = &ipc {
            while let Ok(cmd) = rx.try_recv() {
                use crate::ipc::IpcCommand as I;
                app.dispatch_unit(match cmd {
                    I::Stop => UiEvent::Stop,
                    I::Toggle => UiEvent::ToggleWindow,
                    I::PttStart => UiEvent::PttDown,
                    I::PttStop => UiEvent::PttUp,
                    I::PttToggle => UiEvent::PttToggle,
                });
            }
        }
        glib::ControlFlow::Continue
    });
}

impl App {
    fn dispatch_unit(&self, ev: UiEvent) {
        self.dispatch(ev);
    }

    /// Reduce, run the commands, redraw. False when the event was refused
    /// before the reducer (Private mode without an app).
    fn dispatch(&self, ev: UiEvent) -> bool {
        let starts_input = matches!(
            ev,
            UiEvent::SubmitText(_) | UiEvent::PttDown | UiEvent::PttToggle | UiEvent::StartLive
        );
        let releasing = matches!(ev, UiEvent::PttToggle) && self.state.borrow().ptt_held;
        if starts_input && !releasing && *self.scope.borrow() == Scope::Private(None) {
            self.state.borrow_mut().notice =
                Some("Private mode: pick an app first. Freefall never falls back to the full screen.".into());
            self.render();
            return false;
        }
        let cmds = self.state.borrow_mut().reduce(ev);
        for c in cmds {
            self.exec(c);
        }
        self.render();
        true
    }

    fn send(&self, cmd: ToWorker) {
        let _ = self.to_worker.send(cmd);
    }

    fn exec(&self, c: UiCommand) {
        match c {
            UiCommand::SendConfirmReply { confirm_id, approved } => self.send(ToWorker::Confirm {
                id: confirm_id,
                approved,
            }),
            UiCommand::StopSession => self.send(ToWorker::Stop),
            UiCommand::ReleaseInput => self.send(ToWorker::ReleaseInput),
            UiCommand::RequestDriveConsent => {
                if !self.state.borrow().window_visible {
                    // Asked from the tray: the modal needs its window.
                    let cmds = self.state.borrow_mut().reduce(UiEvent::ToggleWindow);
                    for c in cmds {
                        self.exec(c);
                    }
                }
            }
            UiCommand::ApplyMode(_) => self.reconfigure(),
            UiCommand::PersistDriveAllowed(allowed) => {
                self.settings.borrow_mut().drive_allowed = allowed;
                self.save_settings();
                self.reconfigure();
            }
            UiCommand::StartMic => self.send(ToWorker::StartMic),
            UiCommand::StartHandsFree => self.send(ToWorker::StartHandsFree),
            UiCommand::StopMic => self.send(ToWorker::StopMic),
            UiCommand::StartLive => self.send(ToWorker::StartLive),
            UiCommand::StopLive => self.send(ToWorker::StopLive),
            UiCommand::SendText(t) => self.send(ToWorker::SendText(t)),
            UiCommand::ShowWindow => self.main.window.present(),
            UiCommand::HideWindow => {
                self.main.window.set_visible(false);
                let tray_up = matches!(
                    self.tray.borrow().as_ref().map(|t| t.status()),
                    Some(crate::tray_dbus::TrayStatus::Registered)
                );
                if !tray_up && self.hold.borrow().is_some() {
                    self.notify(
                        "Freefall keeps running. Open it again from the app menu or with `freefall-linux --toggle`; \
                         `freefall-linux --stop` stops it.",
                    );
                }
            }
            UiCommand::Notify(text) => self.notify(&text),
        }
    }

    fn notify(&self, text: &str) {
        let n = Notification::new(crate::tray::APP_NAME, text, Urgency::Normal);
        match self.tray.borrow().as_ref() {
            Some(t) => t.notify(n),
            None => {
                if self.hold.borrow().is_some() {
                    let _ = crate::tray_dbus::notify(&n);
                }
            }
        }
    }

    fn session_config(&self) -> Option<SessionConfig> {
        let s = self.settings.borrow();
        let private = match &*self.scope.borrow() {
            Scope::Full => None,
            Scope::Private(Some(app)) => Some(app.clone()),
            Scope::Private(None) => return None,
        };
        Some(SessionConfig {
            mode: self.state.borrow().mode,
            private,
            drive_consent: s.drive_allowed,
            brain_url: s.brain_url.clone(),
            auto_start_brain: s.auto_start_brain,
            key_envs: key_envs(&s),
            demo: self.demo,
            speak: s.speak_replies,
            brain: crate::brain_proc::BrainOptions::from_settings(&s),
            custom_key_env: custom_key_env(&s),
            ptt_chord: s.ptt_chord.clone(),
        })
    }

    fn reconfigure(&self) {
        if let Some(cfg) = self.session_config() {
            self.send(ToWorker::Configure(Box::new(cfg)));
        }
    }

    fn save_settings(&self) {
        let Some(path) = &self.settings_path else { return };
        if let Err(e) = crate::settings::save(path, &self.settings.borrow()) {
            self.feed(&format!("Settings not saved: {e}"));
        }
    }

    fn set_scope(&self, scope: Scope) {
        if *self.scope.borrow() == scope {
            return;
        }
        let refresh = scope == Scope::Private(None) && self.main.apps_model.n_items() == 0;
        *self.scope.borrow_mut() = scope;
        self.state.borrow_mut().notice = None;
        self.reconfigure();
        self.render();
        if refresh {
            self.refresh_apps();
        }
    }

    fn selected_app(&self) -> Option<String> {
        self.main
            .apps
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .map(|o| o.string().to_string())
            .filter(|s| !s.is_empty())
    }

    /// The running apps, read on a thread (AT-SPI is only touched here, when
    /// the user asks for Private mode).
    fn refresh_apps(&self) {
        let tx = self.bg_tx.clone();
        let demo = self.demo;
        std::thread::spawn(move || {
            let _ = tx.send(Bg::Apps(if demo {
                Ok(vec!["Fake App".into()])
            } else {
                running_apps()
            }));
        });
    }

    fn on_bg(&self, m: Bg) {
        match m {
            Bg::Apps(Ok(names)) => {
                let keep = self.selected_app();
                self.rendering.set(true);
                let strs: Vec<&str> = names.iter().map(String::as_str).collect();
                self.main.apps_model.splice(0, self.main.apps_model.n_items(), &strs);
                if let Some(i) = keep.and_then(|k| names.iter().position(|n| *n == k)) {
                    self.main.apps.set_selected(i as u32);
                }
                self.rendering.set(false);
                if matches!(*self.scope.borrow(), Scope::Private(_)) {
                    self.set_scope(Scope::Private(self.selected_app()));
                }
            }
            Bg::Apps(Err(e)) => self.feed(&format!("App list: {e}")),
            Bg::Doctor(text) => {
                if let Some(o) = self.onboarding.borrow().as_ref() {
                    o.show_doctor(&text);
                }
                if let Some(v) = self.settings_win.borrow().as_ref() {
                    v.on_bg(Bg::Doctor(text));
                }
            }
            other => {
                if let Some(v) = self.settings_win.borrow().as_ref() {
                    v.on_bg(other);
                }
            }
        }
    }

    fn on_tray(&self, ev: TrayEvent) {
        match ev {
            TrayEvent::Stop => self.dispatch_unit(UiEvent::Stop),
            TrayEvent::ToggleWindow => self.dispatch_unit(UiEvent::ToggleWindow),
            TrayEvent::PushToTalk => self.dispatch_unit(UiEvent::PttToggle),
            TrayEvent::SetMode(m) => self.dispatch_unit(UiEvent::SetMode(m)),
            TrayEvent::Settings => self.open_settings(),
            TrayEvent::Quit => {
                self.dispatch(UiEvent::Stop);
                self.hold.borrow_mut().take();
                self.gtk_app.quit();
            }
        }
    }

    fn start_tray(&self) -> Option<Receiver<TrayEvent>> {
        let (tx, rx) = channel();
        let s = self.state.borrow();
        let view = MenuView {
            mode: s.mode,
            window_visible: s.window_visible,
        };
        let tray = crate::tray_dbus::Tray::spawn(tx, model::tray_state(s.phase()), view);
        *self.tray.borrow_mut() = Some(tray);
        Some(rx)
    }

    fn start_ipc(&self) -> Option<Receiver<crate::ipc::IpcCommand>> {
        let (tx, rx) = channel();
        match crate::ipc::serve(tx) {
            Ok(server) => {
                *self.ipc.borrow_mut() = Some(server);
                Some(rx)
            }
            Err(e) => {
                self.feed(&format!("Hotkey commands are not available: {e}"));
                None
            }
        }
    }

    fn feed(&self, line: &str) {
        self.main.feed.append(&feed_row(&crate::tray::redact(line)));
        let n = self.feed_len.get() + 1;
        if n > model::FEED_MAX {
            if let Some(first) = self.main.feed.row_at_index(0) {
                self.main.feed.remove(&first);
            }
        } else {
            self.feed_len.set(n);
        }
        let adj = self.main.feed_scroll.vadjustment();
        glib::idle_add_local_once(move || adj.set_value(adj.upper()));
    }

    fn open_settings(&self) {
        if self.settings_win.borrow().is_none() {
            let v = settings_view::SettingsView::build(self);
            *self.settings_win.borrow_mut() = Some(v);
        }
        if let Some(v) = self.settings_win.borrow().as_ref() {
            v.window.present();
        }
    }

    fn show_onboarding(&self) {
        if self.onboarding.borrow().is_none() {
            let o = settings_view::Onboarding::build(self);
            *self.onboarding.borrow_mut() = Some(o);
        }
        if let Some(o) = self.onboarding.borrow().as_ref() {
            o.window.present();
        }
    }

    /// Draw the state. Widget setters run with `rendering` set, so their
    /// change signals do not feed back into the reducer.
    fn render(&self) {
        self.rendering.set(true);
        let s = self.state.borrow();
        let m = &self.main;
        let phase = s.phase();
        m.status.set_text(&model::status_line(&s));
        let working = matches!(phase, crate::ui_state::Phase::Working);
        if working && self.working_since.get().is_none() {
            self.working_since.set(Some(std::time::Instant::now()));
        } else if !working {
            self.working_since.set(None);
        }
        m.live_box.set_visible(working);
        m.spinner.set_spinning(working);
        if let Some(t) = self.working_since.get() {
            m.live.set_text(&format!("Working · {} s", t.elapsed().as_secs()));
        }
        let [r, g, b] = model::tray_state(phase).rgb();
        m.dot
            .set_markup(&format!("<span foreground=\"#{r:02x}{g:02x}{b:02x}\">●</span>"));
        let private = match &*self.scope.borrow() {
            Scope::Private(Some(a)) => Some(a.clone()),
            Scope::Private(None) => Some("(pick an app)".into()),
            Scope::Full => None,
        };
        m.badge.set_text(&model::privacy_badge(
            self.demo,
            private.as_deref(),
            self.settings.borrow().provider.as_deref(),
        ));
        m.error.set_text(s.error.as_deref().unwrap_or(""));
        m.error_box.set_visible(s.error.is_some());
        m.notice.set_text(s.notice.as_deref().unwrap_or(""));
        m.notice.set_visible(s.notice.is_some());
        let mi = model::mode_index(s.mode);
        if m.mode.selected() != mi {
            m.mode.set_selected(mi);
        }
        let private_scope = matches!(*self.scope.borrow(), Scope::Private(_));
        m.scope.set_selected(u32::from(private_scope));
        m.apps_row.set_visible(private_scope);
        m.level.set_visible(s.ptt_held || s.live);
        m.ptt.set_tooltip_text(Some(match (s.hands_free, s.latched) {
            (true, true) => "Listening hands-free: click to stop",
            (true, false) => "Click to talk hands-free (pause to send)",
            _ => "Hold to talk",
        }));
        if s.ptt_held || s.live {
            m.ptt.add_css_class("suggested-action");
        } else {
            m.ptt.remove_css_class("suggested-action");
            m.level.set_value(0.0);
        }

        // Modals follow the state; closing them is an event, never a hide here.
        self.consent.set_visible(s.consent_modal_open());
        if s.consent_modal_open() {
            if let Some((cancel, _)) = modal_buttons(&self.consent) {
                cancel.grab_focus();
            }
        }
        match &s.confirm {
            Some(c) => {
                let new = self.confirm.shown.borrow().as_deref() != Some(c.confirm_id.as_str());
                self.confirm.summary.set_text(&crate::tray::redact(&c.summary));
                self.confirm
                    .countdown
                    .set_text(&format!("Denied automatically in {} s", c.remaining_s));
                if new {
                    *self.confirm.shown.borrow_mut() = Some(c.confirm_id.clone());
                    self.confirm.window.present();
                    self.confirm.cancel.grab_focus();
                }
            }
            None => {
                self.confirm.shown.borrow_mut().take();
                self.confirm.window.set_visible(false);
            }
        }

        let view = MenuView {
            mode: s.mode,
            window_visible: s.window_visible,
        };
        let ts = model::tray_state(phase);
        if self.last_tray.get() != Some((ts, view)) {
            self.last_tray.set(Some((ts, view)));
            if let Some(t) = self.tray.borrow().as_ref() {
                t.set_state(ts);
                t.set_view(view);
            }
        }
        if let Some(ipc) = self.ipc.borrow().as_ref() {
            ipc.set_status(model::phase_word(phase), s.mode.as_str());
        }
        drop(s);
        self.rendering.set(false);
    }
}

/// Names of the running apps a Private session can bind to.
fn running_apps() -> Result<Vec<String>, String> {
    use crate::display::DisplayServer;
    let env = |k: &str| std::env::var(k).ok();
    let probe = crate::proc::ProcProbe;
    let candidates = match crate::display::detect(&env) {
        DisplayServer::X11 => crate::x11::X11::connect()?.candidates(&probe),
        DisplayServer::Wayland => {
            use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
            let mut src = crate::atspi_dbus::DbusSource::connect()?;
            src.app_names()
                .into_iter()
                .filter_map(|(pid, name)| {
                    Some(crate::target::Candidate {
                        binding: TargetBinding {
                            pid,
                            start_time: probe.start_time(pid)?,
                        },
                        names: vec![name],
                    })
                })
                .collect()
        }
        DisplayServer::None => return Err("no graphical session".into()),
    };
    let mut names: Vec<String> = crate::target::merge(candidates)
        .into_iter()
        .filter_map(|c| c.names.into_iter().find(|n| !n.trim().is_empty()))
        .filter(|n| n != "freefall-linux")
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_flags() {
        assert!(wants_gui::<&str>(&[]));
        assert!(wants_gui(&["--gui"]));
        assert!(!wants_gui(&["--text", "hi"]));
        assert_eq!(
            parse_args(&["--gui", "--smoke", "--fake"]),
            Ok(GuiArgs {
                smoke: true,
                demo: true
            })
        );
        assert!(parse_args(&["--gui", "--mode", "drive"]).is_err());
    }

    #[test]
    fn key_envs_add_a_valid_custom_name_once() {
        let mut s = Settings::default();
        assert_eq!(key_envs(&s).len(), model::KNOWN_KEY_ENVS.len());
        s.custom_endpoint = Some(crate::settings::CustomEndpoint {
            base_url: "https://llm.example.invalid/v1".into(),
            key_env: "MY_LLM_KEY".into(),
        });
        assert_eq!(key_envs(&s).last().map(String::as_str), Some("MY_LLM_KEY"));
        s.custom_endpoint.as_mut().unwrap().key_env = "OPENAI_API_KEY".into();
        assert_eq!(key_envs(&s).len(), model::KNOWN_KEY_ENVS.len());
    }
}
