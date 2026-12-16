//! The tray on the session bus (Linux only): an `org.kde.StatusNotifierItem`
//! at `/StatusNotifierItem` registered with the StatusNotifierWatcher (KDE,
//! COSMIC, Waybar, GNOME with the AppIndicator extension), its
//! `com.canonical.dbusmenu` at `/MenuBar`, and `org.freedesktop.Notifications`.
//!
//! Everything runs on its own thread; [`Tray`] only sends it commands, and
//! dropping it takes the item off the bus. Clicks reach the app as
//! [`TrayEvent`]s; the tray itself never acts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Serialize;
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedValue, StructureBuilder, Type, Value};

use crate::tray::{self, MenuNode, MenuView, Notification, Pixmap, Prop, TrayEvent, TrayState};

pub const ITEM_PATH: &str = "/StatusNotifierItem";
pub const MENU_PATH: &str = "/MenuBar";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the tray looks for a (re)started watcher, e.g. after the panel
/// crashed: the item must come back without restarting Freefall.
const WATCHER_POLL: Duration = Duration::from_secs(5);

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("tray: {err}")
}

/// Where the tray stands on the bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayStatus {
    Starting,
    /// Served and registered with the watcher.
    Registered,
    /// Served, but no StatusNotifierWatcher is running (plain GNOME): no icon
    /// until one appears. Notifications still work.
    NoWatcher,
    Failed(String),
}

#[derive(Debug)]
struct Model {
    state: TrayState,
    view: MenuView,
    revision: u32,
}

type Shared = Arc<Mutex<Model>>;

fn lock(m: &Shared) -> MutexGuard<'_, Model> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

type DbusPixmaps = Vec<(i32, i32, Vec<u8>)>;

fn dbus_pixmaps(p: Vec<Pixmap>) -> DbusPixmaps {
    p.into_iter().map(|p| (p.width, p.height, p.data)).collect()
}

struct Item {
    model: Shared,
    events: Sender<TrayEvent>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "freefall"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        tray::APP_NAME
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        lock(&self.model).state.sni_status()
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> DbusPixmaps {
        dbus_pixmaps(tray::pixmaps(lock(&self.model).state))
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> DbusPixmaps {
        dbus_pixmaps(tray::pixmaps(lock(&self.model).state))
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, DbusPixmaps, String, String) {
        let m = lock(&self.model);
        let (title, text) = tray::tooltip(m.state, m.view.mode);
        (String::new(), Vec::new(), title, text)
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }

    /// Primary click: show or hide the window.
    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.events.send(TrayEvent::ToggleWindow);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    /// The host draws the menu from `/MenuBar`.
    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}
}

/// One dbusmenu layout node, `(ia{sv}av)`.
#[derive(Debug, Serialize, Type)]
struct Layout {
    id: i32,
    props: HashMap<String, OwnedValue>,
    children: Vec<OwnedValue>,
}

fn prop_value(p: Prop) -> OwnedValue {
    match p {
        Prop::Str(s) => OwnedValue::from(zbus::zvariant::Str::from(s)),
        Prop::Bool(b) => OwnedValue::from(b),
        Prop::Int(i) => OwnedValue::from(i),
    }
}

fn props_of(node: &MenuNode, names: &[String]) -> HashMap<String, OwnedValue> {
    node.props()
        .into_iter()
        .filter(|(k, _)| names.is_empty() || names.iter().any(|n| n == k))
        .map(|(k, v)| (k.to_string(), prop_value(v)))
        .collect()
}

/// `depth` -1 means the whole subtree.
fn layout_of(node: &MenuNode, depth: i32, names: &[String]) -> Layout {
    let children = if depth == 0 {
        Vec::new()
    } else {
        node.children
            .iter()
            .map(|c| layout_value(&layout_of(c, depth - 1, names)))
            .collect()
    };
    Layout {
        id: node.id,
        props: props_of(node, names),
        children,
    }
}

fn layout_value(l: &Layout) -> OwnedValue {
    let props: HashMap<String, Value<'_>> = l
        .props
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(v.clone())))
        .collect();
    let children: Vec<Value<'_>> = l.children.iter().map(|c| Value::from(c.clone())).collect();
    let s = StructureBuilder::new()
        .add_field(l.id)
        .add_field(props)
        .add_field(children)
        .build();
    match s {
        Ok(s) => OwnedValue::try_from(Value::from(s)).unwrap_or_else(|_| OwnedValue::from(0i32)),
        Err(_) => OwnedValue::from(0i32),
    }
}

struct Menu {
    model: Shared,
    events: Sender<TrayEvent>,
}

impl Menu {
    fn tree(&self) -> (u32, MenuNode) {
        let m = lock(&self.model);
        (m.revision, tray::menu(m.view))
    }

    fn clicked(&self, id: i32, event: &str) -> bool {
        if self.tree().1.find(id).is_none() {
            return false;
        }
        if event == "clicked"
            && let Some(ev) = tray::event_for(id)
        {
            let _ = self.events.send(ev);
        }
        true
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(out_args("revision", "layout"))]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let (revision, tree) = self.tree();
        let node = tree
            .find(parent_id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no menu item {parent_id}")))?;
        Ok((revision, layout_of(node, recursion_depth, &property_names)))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let (_, tree) = self.tree();
        let all: Vec<i32> = if ids.is_empty() { all_ids(&tree) } else { ids };
        all.into_iter()
            .filter_map(|id| tree.find(id).map(|n| (id, props_of(n, &property_names))))
            .collect()
    }

    fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let (_, tree) = self.tree();
        tree.find(id)
            .and_then(|n| n.props().into_iter().find(|(k, _)| *k == name))
            .map(|(_, v)| prop_value(v))
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no property {name} on {id}")))
    }

    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) -> zbus::fdo::Result<()> {
        if self.clicked(id, &event_id) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(format!("no menu item {id}")))
        }
    }

    /// Answers the ids that were not found.
    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        events
            .into_iter()
            .filter(|(id, ev, _, _)| !self.clicked(*id, ev))
            .map(|(id, ..)| id)
            .collect()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    #[zbus(out_args("updates_needed", "id_errors"))]
    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let (_, tree) = self.tree();
        (
            Vec::new(),
            ids.into_iter().filter(|id| tree.find(*id).is_none()).collect(),
        )
    }
}

fn all_ids(n: &MenuNode) -> Vec<i32> {
    let mut out = vec![n.id];
    for c in &n.children {
        out.extend(all_ids(c));
    }
    out
}

enum Cmd {
    State(TrayState),
    View(MenuView),
    Notify(Notification),
    Shutdown,
}

/// The running tray. Dropping it unregisters the item and stops the thread.
pub struct Tray {
    cmds: Sender<Cmd>,
    status: Arc<Mutex<TrayStatus>>,
    thread: Option<JoinHandle<()>>,
}

static SERIAL: AtomicU32 = AtomicU32::new(0);

impl Tray {
    /// Start serving on the session bus on a thread of its own; returns at
    /// once. Clicks arrive on `events`; check [`Tray::status`] for errors.
    pub fn spawn(events: Sender<TrayEvent>, state: TrayState, view: MenuView) -> Tray {
        let (cmds, rx) = channel();
        let status = Arc::new(Mutex::new(TrayStatus::Starting));
        let model = Arc::new(Mutex::new(Model {
            state,
            view,
            revision: 1,
        }));
        let st = status.clone();
        let thread = std::thread::Builder::new()
            .name("freefall-tray".into())
            .spawn(move || {
                if let Err(err) = serve(model, events, rx, &st) {
                    set(&st, TrayStatus::Failed(err));
                }
            })
            .map_err(|err| set(&status, TrayStatus::Failed(e(err))))
            .ok();
        Tray { cmds, status, thread }
    }

    pub fn status(&self) -> TrayStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or(TrayStatus::Starting)
    }

    /// New agent state: icon, status and tooltip follow.
    pub fn set_state(&self, state: TrayState) {
        let _ = self.cmds.send(Cmd::State(state));
    }

    /// New mode or window visibility: the menu follows.
    pub fn set_view(&self, view: MenuView) {
        let _ = self.cmds.send(Cmd::View(view));
    }

    /// Show a desktop notification from the tray's connection (no wait).
    pub fn notify(&self, n: Notification) {
        let _ = self.cmds.send(Cmd::Notify(n));
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let _ = self.cmds.send(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn set(status: &Arc<Mutex<TrayStatus>>, s: TrayStatus) {
    if let Ok(mut g) = status.lock() {
        *g = s;
    }
}

fn serve(
    model: Shared,
    events: Sender<TrayEvent>,
    rx: Receiver<Cmd>,
    status: &Arc<Mutex<TrayStatus>>,
) -> Result<(), String> {
    let name = format!(
        "org.kde.StatusNotifierItem-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed) + 1
    );
    let conn = zbus::blocking::connection::Builder::session()
        .map_err(e)?
        .method_timeout(CALL_TIMEOUT)
        .serve_at(
            ITEM_PATH,
            Item {
                model: model.clone(),
                events: events.clone(),
            },
        )
        .map_err(e)?
        .serve_at(
            MENU_PATH,
            Menu {
                model: model.clone(),
                events,
            },
        )
        .map_err(e)?
        .name(name.as_str())
        .map_err(e)?
        .build()
        .map_err(e)?;

    let mut registered = register(&conn, &name);
    set(
        status,
        if registered {
            TrayStatus::Registered
        } else {
            TrayStatus::NoWatcher
        },
    );
    loop {
        match rx.recv_timeout(WATCHER_POLL) {
            Ok(Cmd::State(state)) => {
                let changed = {
                    let mut m = lock(&model);
                    let old = m.state;
                    m.state = state;
                    old != state
                };
                if changed {
                    emit(&conn, ITEM_PATH, ITEM_IFACE, "NewIcon", &());
                    emit(&conn, ITEM_PATH, ITEM_IFACE, "NewAttentionIcon", &());
                    emit(&conn, ITEM_PATH, ITEM_IFACE, "NewStatus", &(state.sni_status(),));
                    emit(&conn, ITEM_PATH, ITEM_IFACE, "NewToolTip", &());
                }
            }
            Ok(Cmd::View(view)) => {
                let revision = {
                    let mut m = lock(&model);
                    if m.view == view {
                        None
                    } else {
                        m.view = view;
                        m.revision = m.revision.wrapping_add(1);
                        Some(m.revision)
                    }
                };
                if let Some(rev) = revision {
                    emit(&conn, MENU_PATH, MENU_IFACE, "LayoutUpdated", &(rev, tray::ID_ROOT));
                    emit(&conn, ITEM_PATH, ITEM_IFACE, "NewToolTip", &());
                }
            }
            Ok(Cmd::Notify(n)) => {
                let _ = notify_on(&conn, &n);
            }
            Ok(Cmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let now = watcher_present(&conn) && (registered || register(&conn, &name));
                if now != registered {
                    registered = now;
                    set(
                        status,
                        if now {
                            TrayStatus::Registered
                        } else {
                            TrayStatus::NoWatcher
                        },
                    );
                }
            }
        }
    }
    let server = conn.object_server();
    let _ = server.remove::<Item, _>(ITEM_PATH);
    let _ = server.remove::<Menu, _>(MENU_PATH);
    let _ = conn.release_name(name.as_str());
    Ok(())
}

fn emit<B: Serialize + zbus::zvariant::DynamicType>(conn: &Connection, path: &str, iface: &str, name: &str, body: &B) {
    let _ = conn.emit_signal(None::<&str>, path, iface, name, body);
}

fn watcher_present(conn: &Connection) -> bool {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(WATCHER,),
    )
    .and_then(|m| m.body().deserialize::<bool>())
    .unwrap_or(false)
}

fn register(conn: &Connection, name: &str) -> bool {
    conn.call_method(
        Some(WATCHER),
        WATCHER_PATH,
        Some(WATCHER),
        "RegisterStatusNotifierItem",
        &(name,),
    )
    .is_ok()
}

fn notify_on(conn: &Connection, n: &Notification) -> Result<u32, String> {
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::from(n.urgency.byte()));
    hints.insert("desktop-entry", Value::from("ai.freefall.Linux"));
    let body = (
        tray::APP_NAME,
        0u32,
        "",
        n.summary(),
        n.body(),
        Vec::<&str>::new(),
        hints,
        -1i32,
    );
    conn.call_method(
        Some(NOTIFICATIONS),
        NOTIFICATIONS_PATH,
        Some(NOTIFICATIONS),
        "Notify",
        &body,
    )
    .map_err(e)?
    .body()
    .deserialize::<u32>()
    .map_err(e)
}

/// Show a desktop notification without a tray (own short-lived connection).
/// Returns the notification id.
pub fn notify(n: &Notification) -> Result<u32, String> {
    let conn = zbus::blocking::connection::Builder::session()
        .map_err(e)?
        .method_timeout(CALL_TIMEOUT)
        .build()
        .map_err(e)?;
    notify_on(&conn, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_signature_and_depth() {
        assert_eq!(Layout::SIGNATURE.to_string(), "(ia{sv}av)");
        let tree = tray::menu(MenuView::default());
        let full = layout_of(&tree, -1, &[]);
        assert_eq!(full.id, 0);
        assert_eq!(full.children.len(), tree.children.len());
        let top = layout_of(&tree, 0, &[]);
        assert!(top.children.is_empty());
        let only_labels = layout_of(tree.find(tray::ID_STOP).unwrap(), -1, &["label".into()]);
        assert_eq!(only_labels.props.len(), 1);
        assert!(only_labels.props.contains_key("label"));
    }

    #[test]
    fn pixmap_signature() {
        assert_eq!(DbusPixmaps::SIGNATURE.to_string(), "a(iiay)");
    }
}
