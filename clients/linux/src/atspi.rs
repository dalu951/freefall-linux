//! AT-SPI accessibles to the core's normalized nodes, and the walk over one
//! application's tree.
//!
//! The walk is pure over [`Source`]: the real source talks D-Bus
//! (`atspi_dbus`, Linux only), tests use a scripted one. Rules it keeps:
//!
//! - Only the application whose D-Bus connection pid is the bound target
//!   (and whose /proc start time matches) is walked. Other applications'
//!   trees are never read: for them only the pid of the connection is asked.
//! - Password text is never read: no Text call is made on it, and nothing
//!   under it is walked or listed.
//! - Hidden subtrees (no SHOWING state) are skipped, and the walk is capped.

use std::collections::HashMap;

use freefall_client_core::privacy::{AxNode, ProcessProbe, TargetBinding};

/// AT-SPI role name (Accessible.GetRoleName) to a normalized role. The second
/// value is true for protected text, which is never listed. GTK 4 has names of
/// its own ("checkbox", "text box", "grid cell"): without them its checkboxes,
/// radio buttons, tabs and search fields were not listed at all.
pub fn role(name: &str) -> (&'static str, bool) {
    match name {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" => ("button", false),
        "text" | "text box" | "search box" | "entry" | "editbar" => ("field", false),
        "terminal" => ("terminal", false), // not a text field for the focus floor: Return runs a command
        "link" => ("link", false),
        "page tab" | "tab" => ("tab", false),
        "menu item" | "check menu item" | "radio menu item" | "menu item checkbox" | "menu item radio" => {
            ("menuitem", false)
        }
        "table cell" | "grid cell" => ("cell", false),
        "list item" | "table row" | "tree item" | "row" | "option" => ("row", false),
        "check box" | "checkbox" | "switch" => ("checkbox", false),
        "radio button" | "radio" => ("radio", false),
        "combo box" => ("combobox", false),
        "slider" | "spin button" => ("slider", false),
        "label" | "static" | "paragraph" | "heading" | "caption" => ("text", false),
        "image" | "icon" => ("image", false),
        "frame" | "window" | "dialog" => ("window", false),
        // A browser's page (and each frame's): its value is the page URL
        // (Document DocURL), which the brain's purchase pre-authorization
        // reads as the trusted domain. ARIA role="document" is "document
        // frame", so page content cannot make one.
        "document web" => ("document", false),
        _ => ("group", false),
    }
}

/// ATSPI_ROLE_PASSWORD_TEXT in AtspiRole (the numeric role, checked as well
/// as the name so a translated role name can not hide a password field).
pub const ROLE_PASSWORD_TEXT: u32 = 40;

/// ATSPI_ROLE_DOCUMENT_WEB: the URL is read only for this numeric role.
pub const ROLE_DOCUMENT_WEB: u32 = 95;

/// AtspiRole values of a dialog, an alert and a file chooser: containers
/// whose title and text are the context of the buttons in them (checked as
/// well as the role names, which can be translated).
pub const ROLE_ALERT: u32 = 2;
pub const ROLE_DIALOG: u32 = 16;
pub const ROLE_FILE_CHOOSER: u32 = 19;

/// A dialog, alert or file chooser, by numeric role or role name. Web
/// dialogs (role="dialog", role="alertdialog") map to these in browsers.
pub fn is_dialog(role: u32, role_name: &str) -> bool {
    matches!(role, ROLE_ALERT | ROLE_DIALOG | ROLE_FILE_CHOOSER) || is_dialog_name(role_name)
}

fn is_dialog_name(role_name: &str) -> bool {
    matches!(role_name, "dialog" | "alert" | "alert dialog" | "file chooser")
}

/// AtspiStateType bits used here.
pub mod state {
    pub const ACTIVE: u32 = 1;
    pub const CHECKED: u32 = 4;
    pub const ENABLED: u32 = 8;
    pub const MODAL: u32 = 16;
    pub const PRESSED: u32 = 20;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
    pub const INDETERMINATE: u32 = 32;
}

/// "on", "off" or "mixed" for what can be switched. Without it nobody knows
/// what a press would do: "turn on notifications" could turn them off.
/// "selected" for the tab in front.
pub fn switched(role_name: &str, states: &[u32]) -> Option<&'static str> {
    if matches!(role_name, "tab" | "page tab") {
        return has_state(states, state::SELECTED).then_some("selected");
    }
    if !matches!(
        role_name,
        "check box"
            | "checkbox"
            | "switch"
            | "radio button"
            | "radio"
            | "toggle button"
            | "check menu item"
            | "radio menu item"
            | "menu item checkbox"
            | "menu item radio"
    ) {
        return None;
    }
    Some(if has_state(states, state::INDETERMINATE) {
        "mixed"
    } else if has_state(states, state::CHECKED) || has_state(states, state::PRESSED) {
        "on"
    } else {
        "off"
    })
}

/// Whether `bit` is set in an AT-SPI state set (`au`, 32 states per word).
pub fn has_state(states: &[u32], bit: u32) -> bool {
    states
        .get((bit / 32) as usize)
        .is_some_and(|w| w & (1 << (bit % 32)) != 0)
}

#[derive(Debug, Clone, Default)]
pub struct Accessible {
    pub role_name: String,
    pub name: String,
    pub description: String,
    /// Text interface contents, or on/off (`switched`); never read for
    /// protected text.
    pub text: Option<String>,
    /// STATE_ENABLED / STATE_SENSITIVE.
    pub enabled: bool,
    /// Component.GetExtents mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    /// A dialog, alert or file chooser by its numeric role (`is_dialog`);
    /// the role name is checked in `to_ax` too.
    pub dialog: bool,
    pub children: Vec<Accessible>,
}

/// Every accessible of one application shares its process, so the backend
/// passes the application's binding (D-Bus connection pid plus /proc start
/// time); the tree of any other application is never walked.
pub fn to_ax(a: &Accessible, app: TargetBinding) -> AxNode {
    let (role, secure) = role(&a.role_name);
    AxNode {
        role: role.to_string(),
        title: some(&a.name),
        label: some(&a.description),
        placeholder: None,
        id: None,
        value: if secure { None } else { a.text.clone() },
        enabled: a.enabled,
        secure,
        owner: Some(app),
        rect: a.rect,
        dialog: !secure && (a.dialog || is_dialog_name(&a.role_name)),
        children: if secure {
            Vec::new()
        } else {
            a.children.iter().map(|c| to_ax(c, app)).collect()
        },
    }
}

fn some(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

// ------------------------------------------------------------------ the walk

/// An accessible object: D-Bus unique name of its application plus object path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjRef {
    pub bus: String,
    pub path: String,
}

/// What one Accessible call batch returns for a node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeInfo {
    pub role: u32,
    pub role_name: String,
    pub name: String,
    pub description: String,
    pub states: Vec<u32>,
    pub interfaces: Vec<String>,
    /// Component.GetExtents in screen coordinates, when it has Component.
    pub extents: Option<[i32; 4]>,
}

impl NodeInfo {
    pub fn secure(&self) -> bool {
        self.role == ROLE_PASSWORD_TEXT || role(&self.role_name).1
    }
    pub fn has(&self, iface: &str) -> bool {
        self.interfaces
            .iter()
            .any(|i| i == iface || i.rsplit('.').next() == Some(iface))
    }
}

/// The D-Bus side of AT-SPI. The walk calls `text` only for nodes that are
/// not password text.
pub trait Source {
    /// Applications registered with the AT-SPI registry (their root objects).
    fn apps(&mut self) -> Result<Vec<ObjRef>, String>;
    /// Unix pid of the D-Bus connection that owns `bus`.
    fn pid(&mut self, bus: &str) -> Option<u32>;
    fn info(&mut self, obj: &ObjRef) -> Result<NodeInfo, String>;
    fn children(&mut self, obj: &ObjRef) -> Result<Vec<ObjRef>, String>;
    /// `info` of several objects, in order. A source that can have many
    /// calls under way at once answers a whole row of siblings in about the
    /// time of one.
    fn infos(&mut self, objs: &[ObjRef]) -> Vec<Result<NodeInfo, String>> {
        objs.iter().map(|o| self.info(o)).collect()
    }
    /// `children` of several objects, in order.
    fn childrens(&mut self, objs: &[ObjRef]) -> Vec<Result<Vec<ObjRef>, String>> {
        objs.iter().map(|o| self.children(o)).collect()
    }
    /// A walk of `app` starts: read what can be had in one go. `info` and
    /// `children` may answer from it until `walked`.
    fn walking(&mut self, _app: &ObjRef) {}
    /// The walk is over: from here on every answer is a fresh one.
    fn walked(&mut self) {}
    /// The state set alone (`NodeInfo::states`).
    fn states(&mut self, obj: &ObjRef) -> Result<Vec<u32>, String> {
        self.info(obj).map(|i| i.states)
    }
    /// Text interface contents, at most `max` characters.
    fn text(&mut self, obj: &ObjRef, max: i32) -> Option<String>;
    /// The page URL of a browser document (Document attribute DocURL, or
    /// URI), set by the browser itself, never by page content.
    fn doc_url(&mut self, _obj: &ObjRef) -> Option<String> {
        None
    }
    /// Application name (the root accessible's Name), for `--private`.
    fn app_name(&mut self, app: &ObjRef) -> Option<String> {
        self.info(app).ok().map(|i| i.name)
    }
    /// Action.DoAction on the first action named in `preferred`. An element
    /// with none of them is refused: action 0 could be anything.
    fn do_action(&mut self, obj: &ObjRef, preferred: &[&str]) -> Result<(), String>;
    /// How long after `do_action` a button of this application runs its
    /// action. Zero: before the call returns.
    fn press_delay(&mut self, _obj: &ObjRef) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// How long after a press of `obj` a second one is sure to count.
    fn repeat_gap(&mut self, _obj: &ObjRef) -> std::time::Duration {
        SAME_PRESS_GAP
    }
    fn grab_focus(&mut self, obj: &ObjRef) -> Result<(), String>;
    /// EditableText.InsertText at the caret (the end when there is none).
    fn insert_text(&mut self, obj: &ObjRef, text: &str) -> Result<(), String>;
}

/// GTK4 ignores a button's second "click" action while the first one's press
/// animation runs (GtkButton's 250 ms activate timeout): "1000" typed at
/// 0.2 s per key came out as "100". A second press of the same object waits
/// this long after the first, also with other buttons pressed in between
/// ("19+12" came out as 9+12 or 19+2). Also for toolkits nobody measured.
pub const SAME_PRESS_GAP: std::time::Duration = std::time::Duration::from_millis(300);
pub const MAX_NODES: usize = 3000;
pub const MAX_DEPTH: usize = 48;
/// Siblings read in one batch.
const ROW: usize = 64;
pub const MAX_TEXT: i32 = 500;
/// Actions tried in order for `press #N`.
pub const PRESS_ACTIONS: [&str; 6] = ["click", "press", "activate", "toggle", "jump", "open"];

/// Index of the first `preferred` action of an element with `count`
/// actions, matched on each action's untranslated name (Action.GetName).
/// GetActions and GetLocalizedName give the desktop language's name
/// ("Klicken" in German, "clicar" in Portuguese), which never matches the
/// English list. `untranslated(i)` is None when GetName fails; that index
/// then falls back to its name from GetActions, `localized[i]`.
pub fn press_action_index(
    count: usize,
    localized: &[String],
    mut untranslated: impl FnMut(i32) -> Option<String>,
    preferred: &[&str],
) -> Option<i32> {
    let names: Vec<String> = (0..count)
        .map(|i| {
            untranslated(i as i32)
                .or_else(|| localized.get(i).cloned())
                .unwrap_or_default()
                .to_lowercase()
        })
        .collect();
    preferred
        .iter()
        .find_map(|p| names.iter().position(|n| n == p))
        .map(|i| i as i32)
}

/// One listed element and the object it came from (for acting on it).
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub rect: [i64; 4],
    pub obj: ObjRef,
}

/// Screen extents to pixels of a frame that shows `region` at `frame` size.
pub fn to_frame(e: [i32; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let sx = frame[0] as f64 / region[2];
    let sy = frame[1] as f64 / region[3];
    [
        ((e[0] as f64 - region[0]) * sx).round() as i64,
        ((e[1] as f64 - region[1]) * sy).round() as i64,
        (e[2] as f64 * sx).round() as i64,
        (e[3] as f64 * sy).round() as i64,
    ]
}

/// The bound target's application roots: only connections whose pid is the
/// target and whose process start time still matches.
pub fn target_apps(
    src: &mut dyn Source,
    target: TargetBinding,
    probe: &dyn ProcessProbe,
) -> Result<Vec<ObjRef>, String> {
    let mut out = Vec::new();
    for app in src.apps()? {
        if src.pid(&app.bus) == Some(target.pid) && probe.start_time(target.pid) == Some(target.start_time) {
            out.push(app);
        }
    }
    Ok(out)
}

/// A top-level window of the target.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnWindow {
    pub obj: ObjRef,
    pub title: String,
    /// The app's own name.
    pub app: String,
    pub active: bool,
    /// A dialog, or one that blocks the app's other windows.
    pub dialog: bool,
}

/// The target's top-level windows (children of its app roots) that can be
/// worked in. Popup menus are none: they have no title and are no dialogs.
pub fn own_windows(src: &mut dyn Source, target: TargetBinding, probe: &dyn ProcessProbe) -> Vec<OwnWindow> {
    let mut all = Vec::new();
    for app in target_apps(src, target, probe).unwrap_or_default() {
        let kids = src.children(&app).unwrap_or_default();
        let name = src.app_name(&app).unwrap_or_default();
        for (obj, info) in kids.iter().zip(src.infos(&kids)) {
            let Ok(i) = info else { continue };
            let dialog = is_dialog(i.role, &i.role_name) || has_state(&i.states, state::MODAL);
            if dialog || !i.name.trim().is_empty() {
                let window = OwnWindow {
                    obj: obj.clone(),
                    title: i.name,
                    app: name.clone(),
                    active: has_state(&i.states, state::ACTIVE),
                    dialog,
                };
                all.push((window, has_state(&i.states, state::SHOWING)));
            }
        }
    }
    let any = all.iter().any(|(_, showing)| *showing);
    all.into_iter().filter(|(_, s)| *s || !any).map(|(w, _)| w).collect()
}

/// A window that opens this soon after an action was opened by it.
const OPENED_BY_US: std::time::Duration = std::time::Duration::from_secs(3);

/// Which of the target's windows is worked in, when a frame shows one window
/// only (Wayland). Shared by the capture, which chooses, and the elements,
/// which leave the app's other windows out: their positions are relative to
/// their own window and mean nothing on this one's picture.
#[derive(Debug, Default)]
pub struct Front {
    /// Worked in so far, the current one last.
    stack: Vec<ObjRef>,
    known: Vec<ObjRef>,
    pub others: Vec<ObjRef>,
    /// The last press or typing.
    pub acted: Option<std::time::Instant>,
}

pub type SharedFront = std::rc::Rc<std::cell::RefCell<Front>>;

impl Front {
    /// The window to work in. It stays the same while the user turns to
    /// another window of the app. A dialog that opens takes over, and so does
    /// any window our own action opened; when it closes, the one before is
    /// back.
    pub fn choose(&mut self, windows: &[OwnWindow]) -> Option<OwnWindow> {
        let ours = self.acted.is_some_and(|t| t.elapsed() < OPENED_BY_US);
        let opened = windows
            .iter()
            .rev()
            .find(|w| !self.stack.is_empty() && !self.known.contains(&w.obj) && (w.dialog || ours));
        self.stack.retain(|o| windows.iter().any(|w| w.obj == *o));
        let front = opened
            .or_else(|| self.stack.last().and_then(|o| windows.iter().find(|w| w.obj == *o)))
            .or_else(|| windows.iter().find(|w| w.active))
            .or_else(|| windows.iter().find(|w| w.dialog))
            .or_else(|| windows.first())
            .cloned();
        self.known = windows.iter().map(|w| w.obj.clone()).collect();
        if let Some(w) = &front {
            self.show(windows, w);
        }
        front
    }

    /// `missing` is not on screen yet: try it again at the next look, and work
    /// in `front` until then.
    pub fn instead(&mut self, windows: &[OwnWindow], missing: &ObjRef, front: &OwnWindow) {
        self.stack.retain(|o| o != missing);
        self.show(windows, front);
        self.known.retain(|o| o != missing);
    }

    /// Work in `front`.
    fn show(&mut self, windows: &[OwnWindow], front: &OwnWindow) {
        self.stack.retain(|o| *o != front.obj);
        self.stack.push(front.obj.clone());
        self.others = windows
            .iter()
            .filter(|w| w.obj != front.obj)
            .map(|w| w.obj.clone())
            .collect();
    }
}

/// The app with the active top-level window (state ACTIVE on a child of
/// its root), bound to its pid and start time. None when no app says so.
pub fn active_app(src: &mut dyn Source, probe: &dyn ProcessProbe) -> Option<TargetBinding> {
    for app in src.apps().ok()? {
        let active = src
            .children(&app)
            .unwrap_or_default()
            .iter()
            .any(|w| src.states(w).map(|s| has_state(&s, state::ACTIVE)).unwrap_or(false));
        if active {
            let pid = src.pid(&app.bus)?;
            return Some(TargetBinding {
                pid,
                start_time: probe.start_time(pid)?,
            });
        }
    }
    None
}

struct Walk<'a> {
    src: &'a mut dyn Source,
    target: TargetBinding,
    probe: &'a dyn ProcessProbe,
    /// Every bus name met so far, and whether it is the target's.
    buses: HashMap<String, bool>,
    region: [f64; 4],
    frame: [u32; 2],
    nodes: usize,
    listed: Vec<Listed>,
    /// Windows of the target that are not walked.
    leave_out: &'a [ObjRef],
}

impl Walk<'_> {
    /// A child can live on another connection (an embedded plug, a
    /// misbehaving toolkit): it is walked only when that connection's pid
    /// is the target too.
    fn owned_by_target(&mut self, bus: &str) -> bool {
        if let Some(ok) = self.buses.get(bus) {
            return *ok;
        }
        let ok = self.src.pid(bus) == Some(self.target.pid)
            && self.probe.start_time(self.target.pid) == Some(self.target.start_time);
        self.buses.insert(bus.to_string(), ok);
        ok
    }

    /// Siblings in order: their infos in one batch, then the children lists
    /// of those that are walked further in another, then each subtree.
    fn row(&mut self, objs: &[ObjRef], depth: usize) -> Vec<Accessible> {
        let mut out = Vec::new();
        if depth > MAX_DEPTH {
            return out;
        }
        // Rows of a long list in parts, so the node cap also bounds the calls.
        for part in objs.chunks(ROW) {
            let part = &part[..part.len().min(MAX_NODES.saturating_sub(self.nodes))];
            if part.is_empty() {
                break;
            }
            self.nodes += part.len();
            // The application root has no SHOWING state; below it, hidden
            // subtrees (other tabs, closed menus) are skipped.
            let shown: Vec<(ObjRef, NodeInfo)> = part
                .iter()
                .cloned()
                .zip(self.src.infos(part))
                .filter_map(|(o, i)| i.ok().map(|i| (o, i)))
                .filter(|(_, i)| depth == 0 || has_state(&i.states, state::SHOWING))
                .filter(|(o, _)| depth != 1 || !self.leave_out.contains(o))
                .collect();
            // Nothing under password text is asked for.
            let open: Vec<ObjRef> = shown
                .iter()
                .filter(|(_, i)| !i.secure())
                .map(|(o, _)| o.clone())
                .collect();
            let mut kids = self.src.childrens(&open).into_iter();
            for (obj, info) in shown {
                let children = if info.secure() {
                    Vec::new()
                } else {
                    kids.next().and_then(Result::ok).unwrap_or_default()
                };
                out.push(self.node(&obj, info, children, depth));
            }
        }
        out
    }

    fn node(&mut self, obj: &ObjRef, info: NodeInfo, children: Vec<ObjRef>, depth: usize) -> Accessible {
        let secure = info.secure();
        let rect = info
            .extents
            .map(|e| to_frame(e, self.region, self.frame))
            .unwrap_or([0, 0, 0, 0]);
        let role_name = if secure {
            "password text".to_string()
        } else {
            info.role_name.clone()
        };
        let (norm, _) = role(&role_name);
        // Password text: no Text call, no children, never listed.
        let text = if !secure && matches!(norm, "field" | "terminal") && info.has("Text") {
            self.src.text(obj, MAX_TEXT)
        } else if norm == "document" && info.role == ROLE_DOCUMENT_WEB && info.has("Document") {
            self.src
                .doc_url(obj)
                .map(|u| u.chars().take(MAX_TEXT as usize).collect())
        } else {
            switched(&role_name, &info.states).map(str::to_string)
        };
        let enabled = has_state(&info.states, state::ENABLED) || has_state(&info.states, state::SENSITIVE);
        let mut a = Accessible {
            role_name,
            name: info.name.clone(),
            description: info.description.clone(),
            text,
            enabled,
            rect,
            // GTK gives a window of its own that blocks the app no dialog role.
            dialog: !secure && (is_dialog(info.role, &info.role_name) || has_state(&info.states, state::MODAL)),
            children: Vec::new(),
        };
        if secure {
            return a;
        }
        self.listed.push(Listed {
            role: norm.to_string(),
            title: some(&a.name),
            label: some(&a.description),
            rect,
            obj: obj.clone(),
        });
        let own: Vec<ObjRef> = children
            .into_iter()
            .filter(|c| c.bus == obj.bus || self.owned_by_target(&c.bus))
            .collect();
        a.children = self.row(&own, depth + 1);
        a
    }
}

/// Walk the target's applications into nodes (rects in frame pixels), and
/// the objects behind every listable node.
pub fn read_tree(
    src: &mut dyn Source,
    target: TargetBinding,
    probe: &dyn ProcessProbe,
    region: [f64; 4],
    frame: [u32; 2],
    leave_out: &[ObjRef],
) -> Result<(Vec<AxNode>, Vec<Listed>), String> {
    let apps = target_apps(src, target, probe)?;
    let buses = apps.iter().map(|a| (a.bus.clone(), true)).collect();
    let mut w = Walk {
        src,
        target,
        probe,
        buses,
        region,
        frame,
        nodes: 0,
        listed: Vec::new(),
        leave_out,
    };
    let mut roots = Vec::new();
    for app in &apps {
        w.src.walking(app);
        for a in w.row(std::slice::from_ref(app), 0) {
            roots.push(to_ax(&a, target));
        }
        w.src.walked();
    }
    Ok((roots, w.listed))
}

/// The listed object an element of the table refers to (same role, title,
/// label and rect as the last walk saw).
pub fn find<'a>(
    listed: &'a [Listed],
    role: &str,
    title: Option<&String>,
    label: Option<&String>,
    rect: [i64; 4],
) -> Option<&'a Listed> {
    listed
        .iter()
        .find(|l| l.role == role && l.title.as_ref() == title && l.label.as_ref() == label && l.rect == rect)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use freefall_client_core::privacy::element_table;
    use std::collections::HashMap;

    #[test]
    fn a_press_is_found_whatever_the_desktop_language() {
        // #1142: GTK under LANG=de_DE names a button's action "Klicken" in
        // GetActions; GetName(0) still says "click".
        let localized = vec!["Klicken".to_string()];
        let untranslated = |i: i32| (i == 0).then(|| "click".to_string());
        assert_eq!(press_action_index(1, &localized, untranslated, &PRESS_ACTIONS), Some(0));

        // A check box under pt_BR: "alternar" is "toggle", and the
        // preferred order still holds across indexes.
        let localized = vec!["alternar".to_string(), "clicar".to_string()];
        let names = ["toggle", "click"];
        let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
        assert_eq!(press_action_index(2, &localized, untranslated, &PRESS_ACTIONS), Some(1));
    }

    #[test]
    fn an_unknown_action_is_never_pressed_in_any_language() {
        // "Löschen" is "delete": no press-like name, so nothing is chosen,
        // even though it is action 0.
        let localized = vec!["Löschen".to_string()];
        let untranslated = |_: i32| Some("delete".to_string());
        assert_eq!(press_action_index(1, &localized, untranslated, &PRESS_ACTIONS), None);
        assert_eq!(press_action_index(0, &[], |_: i32| None, &PRESS_ACTIONS), None);
    }

    #[test]
    fn a_failed_get_name_falls_back_to_the_listed_name() {
        // An English desktop's listed names are the untranslated ones.
        let localized = vec!["expand".to_string(), "Press".to_string()];
        assert_eq!(
            press_action_index(2, &localized, |_: i32| None, &PRESS_ACTIONS),
            Some(1)
        );
    }

    fn window(path: &str, active: bool, dialog: bool) -> OwnWindow {
        OwnWindow {
            obj: obj(":1.5", path),
            title: path.into(),
            app: "app".into(),
            active,
            dialog,
        }
    }

    #[test]
    fn a_dialog_takes_over_and_gives_back() {
        let (main, ask) = (window("/main", true, false), window("/ask", false, true));
        let mut f = Front::default();
        assert_eq!(f.choose(std::slice::from_ref(&main)).unwrap(), main);
        assert_eq!(f.choose(&[main.clone(), ask.clone()]).unwrap(), ask);
        assert_eq!(f.others, std::slice::from_ref(&main.obj));
        assert_eq!(f.choose(&[main.clone(), ask.clone()]).unwrap(), ask);
        assert_eq!(f.choose(std::slice::from_ref(&main)).unwrap(), main);
        assert!(f.others.is_empty());
        assert_eq!(f.choose(&[]), None);
    }

    #[test]
    fn the_users_other_window_is_left_alone() {
        let (ours, theirs) = (window("/a", true, false), window("/b", false, false));
        let mut f = Front::default();
        f.choose(std::slice::from_ref(&ours));
        // The user opens a second window and turns to it: we stay.
        let now = [window("/a", false, false), window("/b", true, false)];
        assert_eq!(f.choose(&now).unwrap().obj, ours.obj);
        // One that our own press opened is worked in.
        let mut f = Front::default();
        f.choose(std::slice::from_ref(&ours));
        f.acted = Some(std::time::Instant::now());
        assert_eq!(f.choose(&now).unwrap().obj, theirs.obj);
    }

    #[test]
    fn a_dialog_the_compositor_does_not_show_yet_is_tried_again() {
        let (main, ask) = (window("/main", true, false), window("/ask", false, true));
        let both = [main.clone(), ask.clone()];
        let mut f = Front::default();
        f.choose(std::slice::from_ref(&main));
        assert_eq!(f.choose(&both).unwrap(), ask);
        f.instead(&both, &ask.obj, &main);
        assert_eq!(f.others, std::slice::from_ref(&ask.obj));
        assert_eq!(f.choose(&both).unwrap(), ask);
    }

    #[test]
    fn the_other_windows_elements_are_left_out() {
        let mut bus = FakeBus::fixture();
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7)]));
        let mut names = |leave_out: &[ObjRef]| {
            let (_, listed) = read_tree(
                &mut bus,
                target,
                &probe,
                [100.0, 100.0, 400.0, 300.0],
                [400, 300],
                leave_out,
            )
            .unwrap();
            listed.iter().any(|l| l.title.as_deref() == Some("Go"))
        };
        assert!(names(&[]));
        assert!(!names(&[obj(":1.5", "/w")]));
    }

    #[test]
    fn a_switch_says_whether_it_is_on() {
        let set = |bits: &[u32]| {
            let mut words = vec![0u32; 2];
            bits.iter().for_each(|b| words[(b / 32) as usize] |= 1 << (b % 32));
            words
        };
        assert_eq!(switched("check box", &set(&[state::CHECKED])), Some("on"));
        assert_eq!(switched("switch", &set(&[state::SHOWING])), Some("off"));
        assert_eq!(switched("toggle button", &set(&[state::PRESSED])), Some("on"));
        assert_eq!(switched("check box", &set(&[state::INDETERMINATE])), Some("mixed"));
        assert_eq!(switched("push button", &set(&[state::PRESSED])), None);
        assert_eq!(switched("tab", &set(&[state::SELECTED])), Some("selected"));
        assert_eq!(switched("tab", &set(&[state::SHOWING])), None);
        for (gtk4, ours) in [
            ("checkbox", "checkbox"),
            ("radio", "radio"),
            ("tab", "tab"),
            ("search box", "field"),
        ] {
            assert_eq!(role(gtk4), (ours, false));
        }
        assert_eq!(role("switch"), ("checkbox", false));
    }

    #[test]
    fn a_terminal_is_not_a_text_field() {
        // The brain treats "field" as a text field that keeps focus; Return
        // in a terminal runs a command, so it gets its own role.
        assert_eq!(role("terminal"), ("terminal", false));
        assert_eq!(role("entry"), ("field", false));
        assert_eq!(role("text box"), ("field", false));
    }

    #[test]
    fn protected_text_is_never_listed() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            rect,
            ..Default::default()
        };
        let mut pw = acc("password text", "Password", [0, 30, 100, 20]);
        pw.text = Some("secret".into());
        let mut win = acc("frame", "Login", [0, 0, 300, 200]);
        win.children = vec![
            acc("entry", "User", [0, 0, 100, 20]),
            pw,
            acc("push button", "Log in", [0, 60, 80, 20]),
        ];
        let node = to_ax(&win, app);
        assert!(node.children[1].secure && node.children[1].value.is_none());
        let (table, _) = element_table(&[node], app, [300, 200]);
        let names: Vec<_> = table.iter().map(|e| e.title.clone().unwrap()).collect();
        assert_eq!(names, ["User", "Log in"]);
        assert_eq!(role("spin button"), ("slider", false));
        assert_eq!(role("unknown thing"), ("group", false));
    }

    #[test]
    fn a_button_in_a_dialog_or_alert_carries_its_text() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            rect,
            ..Default::default()
        };
        for (role_name, numeric) in [
            ("dialog", false),
            ("alert", false),
            ("file chooser", false),
            ("Dialogfenster", true),
        ] {
            let mut d = acc(role_name, "Delete report?", [0, 0, 300, 200]);
            d.dialog = numeric; // a translated role name: the walk sets it from the numeric role
            d.children = vec![
                acc("label", "This cannot be undone.", [10, 10, 200, 20]),
                acc("push button", "OK", [10, 100, 80, 20]),
            ];
            let mut win = acc("frame", "Reports", [0, 0, 300, 200]);
            win.children = vec![acc("push button", "New", [200, 150, 80, 20]), d];
            let (table, _) = element_table(&[to_ax(&win, app)], app, [300, 200]);
            let by = |t: &str| {
                table
                    .iter()
                    .find(|e| e.title.as_deref() == Some(t))
                    .unwrap()
                    .dialog
                    .clone()
            };
            assert_eq!(
                by("OK").as_deref(),
                Some("Delete report? This cannot be undone."),
                "{role_name}"
            );
            assert_eq!(by("New"), None, "{role_name}: outside the dialog");
        }
        assert!(is_dialog(ROLE_DIALOG, "Dialog") && is_dialog(ROLE_ALERT, "") && is_dialog(ROLE_FILE_CHOOSER, ""));
        assert!(!is_dialog(23, "frame") && !is_dialog(39, "panel"));
    }

    /// A scripted AT-SPI bus: two applications, one of them the target.
    #[derive(Default)]
    pub struct FakeBus {
        pub pids: HashMap<String, u32>,
        pub nodes: HashMap<ObjRef, (NodeInfo, Vec<ObjRef>, Option<String>)>,
        pub text_reads: Vec<ObjRef>,
        pub info_reads: Vec<ObjRef>,
        pub acted: Vec<(String, ObjRef)>,
        pub press_delay: std::time::Duration,
        pub repeat_gap: Option<std::time::Duration>,
    }

    pub fn obj(bus: &str, path: &str) -> ObjRef {
        ObjRef {
            bus: bus.into(),
            path: path.into(),
        }
    }

    pub fn showing() -> Vec<u32> {
        vec![
            (1 << state::ENABLED) | (1 << state::SENSITIVE) | (1 << state::SHOWING) | (1 << state::VISIBLE),
            0,
        ]
    }

    impl FakeBus {
        #[allow(clippy::too_many_arguments)]
        pub fn add(
            &mut self,
            o: ObjRef,
            role_name: &str,
            role: u32,
            name: &str,
            ext: [i32; 4],
            kids: Vec<ObjRef>,
            text: Option<&str>,
        ) {
            let mut interfaces = vec![
                "org.a11y.atspi.Accessible".to_string(),
                "org.a11y.atspi.Component".to_string(),
            ];
            if text.is_some() {
                interfaces.push("org.a11y.atspi.Text".into());
                interfaces.push("org.a11y.atspi.EditableText".into());
            }
            let info = NodeInfo {
                role,
                role_name: role_name.into(),
                name: name.into(),
                description: String::new(),
                states: if role_name == "application" {
                    vec![0, 0]
                } else {
                    showing()
                },
                interfaces,
                extents: Some(ext),
            };
            self.nodes.insert(o, (info, kids, text.map(str::to_string)));
        }

        /// Target app `:1.5` (pid 10): window > [Name entry, password, Go button, hidden panel > secret button,
        /// a plug embedded from the other app, a plug on the target's second connection `:1.7`].
        /// Other app `:1.9` (pid 20): one button.
        pub fn fixture() -> FakeBus {
            let mut b = FakeBus::default();
            b.pids.insert(":1.5".into(), 10);
            b.pids.insert(":1.7".into(), 10);
            b.pids.insert(":1.9".into(), 20);
            let root = "/org/a11y/atspi/accessible/root";
            b.add(
                obj(":1.5", root),
                "application",
                75,
                "gtk_fixture",
                [0, 0, 0, 0],
                vec![obj(":1.5", "/w")],
                None,
            );
            b.add(
                obj(":1.5", "/w"),
                "frame",
                23,
                "Freefall Fixture",
                [100, 100, 400, 300],
                vec![
                    obj(":1.5", "/name"),
                    obj(":1.5", "/pw"),
                    obj(":1.5", "/go"),
                    obj(":1.5", "/hidden"),
                    obj(":1.9", "/b"),
                    obj(":1.7", "/plug"),
                ],
                None,
            );
            b.add(
                obj(":1.7", "/plug"),
                "push button",
                43,
                "Plug",
                [110, 210, 80, 30],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/name"),
                "text",
                61,
                "Name",
                [110, 110, 200, 24],
                vec![],
                Some("Ada"),
            );
            b.add(
                obj(":1.5", "/pw"),
                "password text",
                ROLE_PASSWORD_TEXT,
                "Password",
                [110, 140, 200, 24],
                vec![obj(":1.5", "/pw/inner")],
                Some("hunter2"),
            );
            b.add(
                obj(":1.5", "/pw/inner"),
                "label",
                29,
                "inner",
                [110, 140, 10, 10],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/go"),
                "push button",
                43,
                "Go",
                [110, 170, 80, 30],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/hidden"),
                "panel",
                39,
                "Hidden",
                [0, 0, 10, 10],
                vec![obj(":1.5", "/secret")],
                None,
            );
            b.nodes.get_mut(&obj(":1.5", "/hidden")).unwrap().0.states = vec![1 << state::ENABLED, 0];
            b.add(
                obj(":1.5", "/secret"),
                "push button",
                43,
                "Secret",
                [0, 0, 10, 10],
                vec![],
                None,
            );
            b.add(
                obj(":1.9", root),
                "application",
                75,
                "other",
                [0, 0, 0, 0],
                vec![obj(":1.9", "/b")],
                None,
            );
            b.add(
                obj(":1.9", "/b"),
                "push button",
                43,
                "Other app",
                [0, 0, 50, 20],
                vec![],
                None,
            );
            b
        }
    }

    impl Source for FakeBus {
        fn apps(&mut self) -> Result<Vec<ObjRef>, String> {
            let root = "/org/a11y/atspi/accessible/root";
            let mut apps: Vec<ObjRef> = self
                .pids
                .keys()
                .map(|b| obj(b, root))
                .filter(|o| self.nodes.contains_key(o))
                .collect();
            apps.sort_by(|a, b| a.bus.cmp(&b.bus));
            Ok(apps)
        }
        fn pid(&mut self, bus: &str) -> Option<u32> {
            self.pids.get(bus).copied()
        }
        fn info(&mut self, o: &ObjRef) -> Result<NodeInfo, String> {
            self.info_reads.push(o.clone());
            self.nodes.get(o).map(|n| n.0.clone()).ok_or("gone".into())
        }
        fn children(&mut self, o: &ObjRef) -> Result<Vec<ObjRef>, String> {
            self.nodes.get(o).map(|n| n.1.clone()).ok_or("gone".into())
        }
        fn text(&mut self, o: &ObjRef, _max: i32) -> Option<String> {
            self.text_reads.push(o.clone());
            self.nodes.get(o).and_then(|n| n.2.clone())
        }
        fn do_action(&mut self, o: &ObjRef, _preferred: &[&str]) -> Result<(), String> {
            self.acted.push(("press".into(), o.clone()));
            Ok(())
        }
        fn press_delay(&mut self, _o: &ObjRef) -> std::time::Duration {
            self.press_delay
        }
        fn repeat_gap(&mut self, _o: &ObjRef) -> std::time::Duration {
            self.repeat_gap.unwrap_or(SAME_PRESS_GAP)
        }
        fn grab_focus(&mut self, o: &ObjRef) -> Result<(), String> {
            self.acted.push(("focus".into(), o.clone()));
            Ok(())
        }
        fn insert_text(&mut self, o: &ObjRef, text: &str) -> Result<(), String> {
            self.acted.push((format!("insert {text}"), o.clone()));
            Ok(())
        }
        fn doc_url(&mut self, o: &ObjRef) -> Option<String> {
            let n = self.nodes.get(o)?;
            n.0.has("Document").then(|| n.2.clone()).flatten()
        }
    }

    pub struct Alive(pub HashMap<u32, u64>);
    impl ProcessProbe for Alive {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
    }

    #[test]
    fn the_active_app_is_the_one_whose_window_is_active() {
        let mut bus = FakeBus::fixture();
        let probe = Alive(HashMap::from([(10, 7), (20, 9)]));
        assert_eq!(active_app(&mut bus, &probe), None, "no window is active");
        let w = obj(":1.5", "/w");
        bus.nodes.get_mut(&w).unwrap().0.states[0] |= 1 << state::ACTIVE;
        assert_eq!(
            active_app(&mut bus, &probe),
            Some(TargetBinding { pid: 10, start_time: 7 })
        );
        let gone = Alive(HashMap::from([(20, 9)]));
        assert_eq!(
            active_app(&mut bus, &gone),
            None,
            "an app whose process is gone binds nothing"
        );
    }

    #[test]
    fn walks_only_the_target_and_never_reads_password_text() {
        let mut bus = FakeBus::fixture();
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7), (20, 9)]));
        // Frame shows global [100,100,400,300] at 800x600 (scale 2).
        let (roots, listed) =
            read_tree(&mut bus, target, &probe, [100.0, 100.0, 400.0, 300.0], [800, 600], &[]).unwrap();
        assert!(
            bus.info_reads.iter().all(|o| o.bus != ":1.9"),
            "the other app's objects are never read, even embedded"
        );
        assert!(
            bus.info_reads.contains(&obj(":1.7", "/plug")),
            "the target's own second connection is read"
        );
        assert_eq!(
            bus.text_reads,
            vec![obj(":1.5", "/name")],
            "password text is never read"
        );
        assert!(
            !bus.info_reads.contains(&obj(":1.5", "/pw/inner")),
            "nothing under a password field is walked"
        );
        assert!(
            !bus.info_reads.contains(&obj(":1.5", "/secret")),
            "hidden subtrees are skipped"
        );
        let (table, _) = freefall_client_core::privacy::element_table(&roots, target, [800, 600]);
        let rows: Vec<_> = table
            .iter()
            .map(|e| {
                (
                    e.role.as_str(),
                    e.title.clone().unwrap(),
                    e.value.clone(),
                    [e.x, e.y, e.w, e.h],
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("field", "Name".to_string(), Some("Ada".to_string()), [20, 20, 400, 48]),
                ("button", "Go".to_string(), None, [20, 140, 160, 60]),
                ("button", "Plug".to_string(), None, [20, 220, 160, 60]),
            ]
        );
        let go = find(&listed, "button", Some(&"Go".to_string()), None, [20, 140, 160, 60]).unwrap();
        assert_eq!(go.obj, obj(":1.5", "/go"));
        assert!(find(&listed, "field", Some(&"Password".to_string()), None, [20, 80, 400, 48]).is_none());

        // A reused pid (other start time) reads nothing at all.
        let mut bus = FakeBus::fixture();
        let reused = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let (roots, listed) = read_tree(&mut bus, reused, &probe, [0.0, 0.0, 10.0, 10.0], [10, 10], &[]).unwrap();
        assert!(roots.is_empty() && listed.is_empty() && bus.info_reads.is_empty());
    }

    #[test]
    fn the_walk_marks_a_dialog_by_its_numeric_role() {
        // A translated role name: the numeric role still makes it a dialog.
        let mut bus = FakeBus::fixture();
        bus.add(
            obj(":1.5", "/dlg"),
            "Dialogfenster",
            ROLE_DIALOG,
            "Delete report?",
            [150, 150, 200, 100],
            vec![obj(":1.5", "/dlg/msg"), obj(":1.5", "/dlg/ok")],
            None,
        );
        bus.add(
            obj(":1.5", "/dlg/msg"),
            "label",
            29,
            "This cannot be undone.",
            [160, 160, 150, 20],
            vec![],
            None,
        );
        bus.add(
            obj(":1.5", "/dlg/ok"),
            "push button",
            43,
            "OK",
            [160, 200, 60, 20],
            vec![],
            None,
        );
        bus.nodes
            .get_mut(&obj(":1.5", "/w"))
            .unwrap()
            .1
            .push(obj(":1.5", "/dlg"));
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7)]));
        let (roots, _) = read_tree(&mut bus, target, &probe, [100.0, 100.0, 400.0, 300.0], [400, 300], &[]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let dialog = |t: &str| {
            table
                .iter()
                .find(|e| e.title.as_deref() == Some(t))
                .unwrap()
                .dialog
                .clone()
        };
        assert_eq!(dialog("OK").as_deref(), Some("Delete report? This cannot be undone."));
        assert_eq!(dialog("Go"), None);
    }

    #[test]
    fn states_and_mapping() {
        assert!(has_state(&showing(), state::SHOWING));
        assert!(!has_state(&[0, 0], state::ENABLED));
        assert!(!has_state(&[], state::ENABLED));
        assert!(has_state(&[0, 1], 32));
        assert_eq!(
            to_frame([150, 150, 10, 10], [100.0, 100.0, 200.0, 200.0], [400, 400]),
            [100, 100, 20, 20]
        );
        let info = NodeInfo {
            role: ROLE_PASSWORD_TEXT,
            role_name: "Passworttext".into(),
            ..Default::default()
        };
        assert!(info.secure(), "the numeric role wins over a translated name");
    }

    #[test]
    fn only_a_document_web_node_carries_its_url() {
        let mut bus = FakeBus::default();
        bus.pids.insert(":1.5".into(), 10);
        let root = "/org/a11y/atspi/accessible/root";
        let doc = |path: &str| obj(":1.5", path);
        bus.add(
            obj(":1.5", root),
            "application",
            75,
            "Firefox",
            [0, 0, 0, 0],
            vec![doc("/page"), doc("/aria"), doc("/renamed")],
            None,
        );
        // The browser's page; an ARIA role="document" region ("document
        // frame"); a node named "document web" with another numeric role.
        bus.add(
            doc("/page"),
            "document web",
            ROLE_DOCUMENT_WEB,
            "Shop",
            [0, 0, 400, 300],
            vec![],
            Some("https://www.example.com/buy"),
        );
        bus.add(
            doc("/aria"),
            "document frame",
            82,
            "Fake",
            [0, 0, 40, 30],
            vec![],
            Some("https://evil.example/"),
        );
        bus.add(
            doc("/renamed"),
            "document web",
            1,
            "Fake",
            [0, 0, 40, 30],
            vec![],
            Some("https://evil.example/"),
        );
        for p in ["/page", "/aria", "/renamed"] {
            let n = bus.nodes.get_mut(&doc(p)).unwrap();
            n.0.interfaces = vec!["org.a11y.atspi.Accessible".into(), "org.a11y.atspi.Document".into()];
        }
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7)]));
        let (roots, _) = read_tree(&mut bus, target, &probe, [0.0, 0.0, 400.0, 300.0], [400, 300], &[]).unwrap();
        let kids = &roots[0].children;
        assert_eq!(kids[0].role, "document");
        assert_eq!(kids[0].value.as_deref(), Some("https://www.example.com/buy"));
        assert_eq!((kids[1].role.as_str(), kids[1].value.as_deref()), ("group", None));
        assert_eq!((kids[2].role.as_str(), kids[2].value.as_deref()), ("document", None));
        assert!(bus.text_reads.is_empty(), "a document's text is never read");
    }
}
