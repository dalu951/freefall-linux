//! The tray icon's rules, OS-neutral: icon pixmaps per state, the menu
//! model and its ids, the StatusNotifierItem status, and notification text.
//! The D-Bus side is [`crate::tray_dbus`] (Linux only).
//!
//! The tray never acts itself: every click becomes a [`TrayEvent`] the app
//! decides on (Drive still needs the consent dialog elsewhere).

use freefall_client_core::protocol::Mode;

/// What the agent is doing, as the tray shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrayState {
    #[default]
    Idle,
    Listening,
    Working,
    /// An action waits for the user's confirmation.
    Confirm,
    Error,
}

impl TrayState {
    pub const ALL: [TrayState; 5] = [
        TrayState::Idle,
        TrayState::Listening,
        TrayState::Working,
        TrayState::Confirm,
        TrayState::Error,
    ];

    /// The StatusNotifierItem `Status`. Never `Passive`: some hosts hide
    /// passive items, and the STOP entry must stay reachable.
    pub fn sni_status(self) -> &'static str {
        match self {
            TrayState::Confirm | TrayState::Error => "NeedsAttention",
            _ => "Active",
        }
    }

    /// Fill colour (R, G, B) of the icon.
    pub fn rgb(self) -> [u8; 3] {
        match self {
            TrayState::Idle => [0x8a, 0x8a, 0x8a],
            TrayState::Listening => [0x2e, 0x86, 0xde],
            TrayState::Working => [0x2e, 0xa0, 0x43],
            TrayState::Confirm => [0xf5, 0xa6, 0x23],
            TrayState::Error => [0xd9, 0x30, 0x25],
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            TrayState::Idle => "Idle",
            TrayState::Listening => "Listening",
            TrayState::Working => "Working",
            TrayState::Confirm => "Waiting for your confirmation",
            TrayState::Error => "Error",
        }
    }
}

pub fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "Dry-run",
        Mode::Background => "Background",
        Mode::Guide => "Guide",
        Mode::Drive => "Drive",
    }
}

/// Icon sizes handed to the host; it picks the closest.
pub const ICON_SIZES: [i32; 3] = [22, 32, 48];

/// One SNI `IconPixmap` entry: ARGB32, one pixel = 4 bytes A, R, G, B in
/// network byte order, straight (not premultiplied) alpha, rows top down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pixmap {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

impl Pixmap {
    /// The A, R, G, B bytes at (x, y).
    pub fn argb(&self, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.data[i], self.data[i + 1], self.data[i + 2], self.data[i + 3]]
    }
}

/// A filled, anti-aliased circle in the state's colour with a darker rim,
/// so it reads on light and dark panels alike.
pub fn pixmap(state: TrayState, size: i32) -> Pixmap {
    let size = size.max(1);
    let [r, g, b] = state.rgb();
    let rim = [r / 2, g / 2, b / 2];
    let c = size as f32 / 2.0;
    let radius = c - 1.0;
    let rim_width = (size as f32 / 12.0).max(1.0);
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let coverage = (radius - d + 0.5).clamp(0.0, 1.0);
            let [pr, pg, pb] = if d > radius - rim_width { rim } else { [r, g, b] };
            data.extend_from_slice(&[(coverage * 255.0).round() as u8, pr, pg, pb]);
        }
    }
    Pixmap {
        width: size,
        height: size,
        data,
    }
}

/// Every size for one state.
pub fn pixmaps(state: TrayState) -> Vec<Pixmap> {
    ICON_SIZES.iter().map(|&s| pixmap(state, s)).collect()
}

/// What a tray click asks the app to do. The app decides; the tray only reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Stop,
    ToggleWindow,
    PushToTalk,
    /// The user picked a mode. Drive still needs consent elsewhere.
    SetMode(Mode),
    Settings,
    Quit,
}

/// dbusmenu ids. 0 is the root by the spec.
pub const ID_ROOT: i32 = 0;
pub const ID_STOP: i32 = 1;
pub const ID_WINDOW: i32 = 2;
pub const ID_PTT: i32 = 3;
pub const ID_MODE: i32 = 4;
pub const ID_MODE_DRY_RUN: i32 = 5;
pub const ID_MODE_BACKGROUND: i32 = 6;
pub const ID_MODE_GUIDE: i32 = 7;
pub const ID_MODE_DRIVE: i32 = 8;
pub const ID_SETTINGS: i32 = 9;
pub const ID_QUIT: i32 = 10;
const ID_SEP_1: i32 = 11;
const ID_SEP_2: i32 = 12;
const ID_SEP_3: i32 = 13;

const MODES: [(i32, Mode); 4] = [
    (ID_MODE_DRY_RUN, Mode::DryRun),
    (ID_MODE_BACKGROUND, Mode::Background),
    (ID_MODE_GUIDE, Mode::Guide),
    (ID_MODE_DRIVE, Mode::Drive),
];

/// The event a clicked menu id stands for.
pub fn event_for(id: i32) -> Option<TrayEvent> {
    Some(match id {
        ID_STOP => TrayEvent::Stop,
        ID_WINDOW => TrayEvent::ToggleWindow,
        ID_PTT => TrayEvent::PushToTalk,
        ID_SETTINGS => TrayEvent::Settings,
        ID_QUIT => TrayEvent::Quit,
        _ => {
            return MODES
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, m)| TrayEvent::SetMode(*m));
        }
    })
}

/// What the menu depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MenuView {
    pub mode: Mode,
    pub window_visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuKind {
    Item,
    Separator,
    /// One radio entry; `true` when selected.
    Radio(bool),
    Submenu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuNode {
    pub id: i32,
    pub kind: MenuKind,
    pub label: String,
    pub enabled: bool,
    pub children: Vec<MenuNode>,
}

impl MenuNode {
    fn item(id: i32, label: &str) -> MenuNode {
        MenuNode {
            id,
            kind: MenuKind::Item,
            label: label.into(),
            enabled: true,
            children: Vec::new(),
        }
    }

    fn separator(id: i32) -> MenuNode {
        MenuNode {
            kind: MenuKind::Separator,
            ..MenuNode::item(id, "")
        }
    }

    /// The node with `id` in this tree.
    pub fn find(&self, id: i32) -> Option<&MenuNode> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
    }

    /// The dbusmenu properties of this node (label mnemonics escaped).
    pub fn props(&self) -> Vec<(&'static str, Prop)> {
        let mut p = Vec::new();
        match &self.kind {
            MenuKind::Separator => {
                p.push(("type", Prop::Str("separator".into())));
                return p;
            }
            MenuKind::Radio(on) => {
                p.push(("toggle-type", Prop::Str("radio".into())));
                p.push(("toggle-state", Prop::Int(i32::from(*on))));
            }
            MenuKind::Submenu => p.push(("children-display", Prop::Str("submenu".into()))),
            MenuKind::Item => {}
        }
        if self.id != ID_ROOT {
            p.push(("label", Prop::Str(self.label.replace('_', "__"))));
        }
        p.push(("enabled", Prop::Bool(self.enabled)));
        p.push(("visible", Prop::Bool(true)));
        p
    }
}

/// A dbusmenu property value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prop {
    Str(String),
    Bool(bool),
    Int(i32),
}

/// The whole menu: STOP first, so it is always one click away.
pub fn menu(view: MenuView) -> MenuNode {
    let modes = MODES
        .iter()
        .map(|&(id, m)| MenuNode {
            kind: MenuKind::Radio(view.mode == m),
            ..MenuNode::item(
                id,
                if m == Mode::Drive {
                    "Drive (asks for consent)"
                } else {
                    mode_label(m)
                },
            )
        })
        .collect();
    let children = vec![
        MenuNode::item(ID_STOP, "STOP Freefall"),
        MenuNode::separator(ID_SEP_1),
        MenuNode::item(
            ID_WINDOW,
            if view.window_visible {
                "Hide window"
            } else {
                "Show window"
            },
        ),
        MenuNode::item(ID_PTT, "Push-to-talk"),
        MenuNode {
            kind: MenuKind::Submenu,
            children: modes,
            ..MenuNode::item(ID_MODE, "Mode")
        },
        MenuNode::separator(ID_SEP_2),
        MenuNode::item(ID_SETTINGS, "Settings"),
        MenuNode::separator(ID_SEP_3),
        MenuNode::item(ID_QUIT, "Quit"),
    ];
    MenuNode {
        kind: MenuKind::Submenu,
        children,
        ..MenuNode::item(ID_ROOT, "")
    }
}

/// Tooltip title and text.
pub fn tooltip(state: TrayState, mode: Mode) -> (String, String) {
    (
        "Freefall".into(),
        format!("{} · Mode: {}", state.describe(), mode_label(mode)),
    )
}

pub const APP_NAME: &str = "Freefall";
/// Longest notification body; desktop bubbles cut anyway.
pub const MAX_BODY: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

impl Urgency {
    /// The `urgency` hint byte of the notification spec.
    pub fn byte(self) -> u8 {
        match self {
            Urgency::Low => 0,
            Urgency::Normal => 1,
            Urgency::Critical => 2,
        }
    }
}

/// A desktop notification. Built only through [`Notification::new`], so the
/// text is always redacted and bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    summary: String,
    body: String,
    pub urgency: Urgency,
}

impl Notification {
    pub fn new(summary: &str, body: &str, urgency: Urgency) -> Notification {
        Notification {
            summary: truncate(&redact(summary), 80),
            body: truncate(&redact(body), MAX_BODY),
            urgency,
        }
    }

    pub fn summary(&self) -> &str {
        &self.summary
    }

    pub fn body(&self) -> &str {
        &self.body
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Words that look like a key or token are replaced, so a stray secret in
/// an error text never lands in the notification history.
pub fn redact(text: &str) -> String {
    text.split(' ')
        .map(|w| if looks_secret(w) { "[redacted]" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

fn looks_secret(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
    const PREFIXES: [&str; 6] = ["sk-", "sk_", "ghp_", "gho_", "xox", "AIza"];
    if w.len() >= 12 && PREFIXES.iter().any(|p| w.starts_with(p)) {
        return true;
    }
    let token_chars = w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let digits = w.chars().any(|c| c.is_ascii_digit());
    let letters = w.chars().any(|c| c.is_ascii_alphabetic());
    w.len() >= 24 && token_chars && digits && letters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmap_sizes_and_byte_order() {
        for state in TrayState::ALL {
            let all = pixmaps(state);
            assert_eq!(all.iter().map(|p| p.width).collect::<Vec<_>>(), ICON_SIZES);
            for p in &all {
                assert_eq!(p.width, p.height);
                assert_eq!(p.data.len(), (p.width * p.height * 4) as usize);
                // Centre: opaque, the state colour, A first then R, G, B.
                let [a, r, g, b] = p.argb(p.width / 2, p.height / 2);
                assert_eq!(a, 0xff);
                assert_eq!([r, g, b], state.rgb());
                // Corners are outside the circle: fully transparent.
                assert_eq!(p.argb(0, 0)[0], 0);
                assert_eq!(p.argb(p.width - 1, p.height - 1)[0], 0);
            }
        }
        let p = pixmap(TrayState::Error, 22);
        assert_eq!(&p.data[(11 * 22 + 11) * 4..][..4], &[0xff, 0xd9, 0x30, 0x25]);
    }

    #[test]
    fn states_have_distinct_icons() {
        let mut seen: Vec<Pixmap> = TrayState::ALL.iter().map(|s| pixmap(*s, 22)).collect();
        seen.dedup();
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn status_mapping() {
        assert_eq!(TrayState::Idle.sni_status(), "Active");
        assert_eq!(TrayState::Listening.sni_status(), "Active");
        assert_eq!(TrayState::Working.sni_status(), "Active");
        assert_eq!(TrayState::Confirm.sni_status(), "NeedsAttention");
        assert_eq!(TrayState::Error.sni_status(), "NeedsAttention");
    }

    #[test]
    fn menu_layout_and_ids() {
        let m = menu(MenuView::default());
        assert_eq!(m.id, ID_ROOT);
        assert_eq!(m.children[0].id, ID_STOP);
        assert_eq!(m.children[0].label, "STOP Freefall");
        assert!(m.children[0].enabled);
        assert_eq!(m.find(ID_WINDOW).unwrap().label, "Show window");
        let shown = menu(MenuView {
            window_visible: true,
            ..MenuView::default()
        });
        assert_eq!(shown.find(ID_WINDOW).unwrap().label, "Hide window");

        let mode = m.find(ID_MODE).unwrap();
        assert_eq!(mode.kind, MenuKind::Submenu);
        assert_eq!(mode.children.len(), 4);
        assert_eq!(m.find(ID_MODE_DRY_RUN).unwrap().kind, MenuKind::Radio(true));
        assert_eq!(m.find(ID_MODE_DRIVE).unwrap().kind, MenuKind::Radio(false));
        let drive = menu(MenuView {
            mode: Mode::Drive,
            window_visible: false,
        });
        assert_eq!(drive.find(ID_MODE_DRIVE).unwrap().kind, MenuKind::Radio(true));
        assert_eq!(drive.find(ID_MODE_DRY_RUN).unwrap().kind, MenuKind::Radio(false));
        assert_eq!(m.children.last().unwrap().id, ID_QUIT);

        // Ids are unique.
        fn ids(n: &MenuNode, out: &mut Vec<i32>) {
            out.push(n.id);
            n.children.iter().for_each(|c| ids(c, out));
        }
        let mut all = Vec::new();
        ids(&m, &mut all);
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n);
    }

    #[test]
    fn ids_map_to_events() {
        assert_eq!(event_for(ID_STOP), Some(TrayEvent::Stop));
        assert_eq!(event_for(ID_WINDOW), Some(TrayEvent::ToggleWindow));
        assert_eq!(event_for(ID_PTT), Some(TrayEvent::PushToTalk));
        assert_eq!(event_for(ID_SETTINGS), Some(TrayEvent::Settings));
        assert_eq!(event_for(ID_QUIT), Some(TrayEvent::Quit));
        assert_eq!(event_for(ID_MODE_DRY_RUN), Some(TrayEvent::SetMode(Mode::DryRun)));
        assert_eq!(
            event_for(ID_MODE_BACKGROUND),
            Some(TrayEvent::SetMode(Mode::Background))
        );
        assert_eq!(event_for(ID_MODE_GUIDE), Some(TrayEvent::SetMode(Mode::Guide)));
        assert_eq!(event_for(ID_MODE_DRIVE), Some(TrayEvent::SetMode(Mode::Drive)));
        // Root, submenu and separators do nothing.
        for id in [ID_ROOT, ID_MODE, ID_SEP_1, ID_SEP_2, ID_SEP_3, 99, -1] {
            assert_eq!(event_for(id), None);
        }
    }

    #[test]
    fn dbusmenu_props() {
        let m = menu(MenuView::default());
        let sep = m.find(ID_SEP_1).unwrap().props();
        assert_eq!(sep, vec![("type", Prop::Str("separator".into()))]);
        let radio = m.find(ID_MODE_DRY_RUN).unwrap().props();
        assert!(radio.contains(&("toggle-type", Prop::Str("radio".into()))));
        assert!(radio.contains(&("toggle-state", Prop::Int(1))));
        let sub = m.find(ID_MODE).unwrap().props();
        assert!(sub.contains(&("children-display", Prop::Str("submenu".into()))));
        assert!(!m.props().iter().any(|(k, _)| *k == "label"));
        let mut odd = MenuNode::item(42, "a_b");
        odd.enabled = false;
        assert!(odd.props().contains(&("label", Prop::Str("a__b".into()))));
        assert!(odd.props().contains(&("enabled", Prop::Bool(false))));
    }

    #[test]
    fn tooltip_text() {
        let (title, text) = tooltip(TrayState::Confirm, Mode::Guide);
        assert_eq!(title, "Freefall");
        assert_eq!(text, "Waiting for your confirmation · Mode: Guide");
    }

    #[test]
    fn notifications_are_redacted_and_bounded() {
        let n = Notification::new(
            "Provider error",
            "key sk-abcdef1234567890XYZ rejected, token ghp_0123456789abcdef and abcdefghij0123456789KLMNOP.",
            Urgency::Critical,
        );
        assert_eq!(n.summary(), "Provider error");
        assert_eq!(n.body(), "key [redacted] rejected, token [redacted] and [redacted]");
        assert_eq!(n.urgency.byte(), 2);
        // Plain prose stays.
        let plain = Notification::new(
            "Stopped",
            "Freefall stopped. Press Esc twice any time.",
            Urgency::Normal,
        );
        assert_eq!(plain.body(), "Freefall stopped. Press Esc twice any time.");
        let long = Notification::new("x", &"word ".repeat(100), Urgency::Low);
        assert_eq!(long.body().chars().count(), MAX_BODY);
        assert!(long.body().ends_with('…'));
    }
}
