//! The AT-SPI bus over zbus (Linux only): the registry's applications, the
//! pid behind each connection, and per-object Accessible, Component, Text,
//! Action and EditableText calls. The walk rules live in `atspi`.
//!
//! Never run on real Linux by its author: cross-checked from macOS; the Xvfb
//! end-to-end test exercises it against at-spi2-core and a GTK app.

use std::collections::HashMap;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use zbus::blocking::Connection;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type, Value};

use crate::atspi::{MAX_NODES, NodeInfo, ObjRef, SAME_PRESS_GAP, Source, press_action_index};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE: &str = "org.a11y.atspi.EditableText";
const ACTION: &str = "org.a11y.atspi.Action";
const APPLICATION: &str = "org.a11y.atspi.Application";
const CACHE: &str = "org.a11y.atspi.Cache";
const CACHE_PATH: &str = "/org/a11y/atspi/cache";
const DOCUMENT: &str = "org.a11y.atspi.Document";
/// ATSPI_COORD_TYPE_SCREEN.
const COORD_SCREEN: u32 = 0;
/// ATSPI_COORD_TYPE_WINDOW: relative to the element's own top-level window.
/// On Wayland, screen coordinates are not known to apps (GTK 4 returns
/// parent-relative values), so Private mode over a window capture uses these.
const COORD_WINDOW: u32 = 1;
/// A busy application must not stall the client.
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);

/// A button's action after `DoAction`: GTK 4 shows it pressed for 250 ms
/// first (gtk_widget_activate), Qt for 100 ms (animateClick). GTK 3 runs it
/// before it answers.
const GTK4_PRESS: Duration = Duration::from_millis(260);
const QT_PRESS: Duration = Duration::from_millis(110);

fn press_delay_of(toolkit: &str, version: &str) -> Duration {
    match toolkit.to_lowercase().as_str() {
        "qt" => QT_PRESS,
        _ if is_gtk4(toolkit, version) => GTK4_PRESS,
        _ => Duration::ZERO,
    }
}

fn repeat_gap_of(toolkit: &str, version: &str) -> Duration {
    match toolkit.to_lowercase().as_str() {
        // The click has run before the press returns.
        "gtk" if version.starts_with("3.") => Duration::ZERO,
        // A press during the last one's animation starts it again: one click.
        "qt" => QT_PRESS + Duration::from_millis(40),
        _ => SAME_PRESS_GAP,
    }
}

fn is_gtk4(toolkit: &str, version: &str) -> bool {
    toolkit.eq_ignore_ascii_case("gtk") && version.starts_with("4.")
}

/// Objects read at the same time: enough to hide the round trips, and far
/// below what the accessibility bus lets one connection have open.
const AT_ONCE: usize = 16;

/// Run futures side by side; their outputs in order.
async fn all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut running: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    std::future::poll_fn(move |cx| {
        let mut waiting = false;
        for (f, o) in running.iter_mut().zip(out.iter_mut()) {
            if o.is_none() {
                match f.as_mut().poll(cx) {
                    Poll::Ready(v) => *o = Some(v),
                    Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(out.iter_mut().filter_map(Option::take).collect())
        }
    })
    .await
}

fn e<E: std::fmt::Display>(err: E) -> String {
    format!("at-spi: {err}")
}

/// An object as D-Bus sends it: connection and path.
type Address = (String, OwnedObjectPath);

/// One entry of `Cache.GetItems`: object, application, parent, index in the
/// parent, number of children, interfaces, name, role, description, states.
type Item = (
    Address,
    Address,
    Address,
    i32,
    i32,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);

/// What one walk read ahead: a node, and its children when all are known.
type Ahead = HashMap<ObjRef, (NodeInfo, Option<Vec<ObjRef>>)>;

pub struct DbusSource {
    conn: Connection,
    coords: u32,
    /// Filled by `walking`, emptied by `walked`.
    ahead: Ahead,
    /// Each application's toolkit name and version, asked once.
    toolkits: HashMap<String, (String, String)>,
}

/// Each parent's children in order, for the parents whose every child is
/// listed. GTK 4 lists an object only once something asked for it, so a
/// parent can say it has more than the list shows: that one is asked itself.
fn known_children(items: &[Item]) -> HashMap<String, Vec<ObjRef>> {
    let mut rows: HashMap<&str, Vec<(i32, &Address)>> = HashMap::new();
    for i in items {
        rows.entry(i.2.1.as_str()).or_default().push((i.3, &i.0));
    }
    let mut out = HashMap::new();
    for i in items {
        let mut row = rows.remove(i.0.1.as_str()).unwrap_or_default();
        row.sort_by_key(|(index, _)| *index);
        let whole = usize::try_from(i.4) == Ok(row.len()) && row.iter().zip(0..).all(|((index, _), n)| *index == n);
        if whole {
            let kids = row.into_iter().map(|(_, (bus, path))| ObjRef {
                bus: bus.clone(),
                path: path.as_str().to_string(),
            });
            out.insert(i.0.1.as_str().to_string(), kids.collect());
        }
    }
    out
}

impl DbusSource {
    /// Connect to the accessibility bus (its address comes from the session
    /// bus), turning toolkit accessibility on for apps that wait for it.
    /// Called only for Private mode (an element table of the bound target);
    /// full-screen sessions never connect, so they never switch it on.
    pub fn connect() -> Result<DbusSource, String> {
        let session = Connection::session().map_err(e)?;
        // org.a11y.Status.IsEnabled = true: GTK4 and Qt only expose their
        // trees once an assistive technology is announced. Best effort.
        let _ = session.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.a11y.Status", "IsEnabled", Value::from(true)),
        );
        let address: String = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .map_err(e)?
            .body()
            .deserialize()
            .map_err(e)?;
        let conn = zbus::blocking::connection::Builder::address(address.as_str())
            .map_err(e)?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .map_err(e)?;
        Ok(DbusSource {
            conn,
            coords: COORD_SCREEN,
            ahead: HashMap::new(),
            toolkits: HashMap::new(),
        })
    }

    /// Element positions relative to their own window (a window capture is
    /// the frame), instead of the screen.
    pub fn window_coordinates(mut self) -> Self {
        self.coords = COORD_WINDOW;
        self
    }

    fn call<B, R>(&self, dest: &str, path: &str, iface: &str, method: &str, body: &B) -> Result<R, String>
    where
        B: Serialize + DynamicType,
        R: DeserializeOwned + Type,
    {
        self.conn
            .call_method(Some(dest), path, Some(iface), method, body)
            .map_err(e)?
            .body()
            .deserialize::<R>()
            .map_err(e)
    }

    /// `call` as a future, to have several under way at once.
    async fn ask<B, R>(&self, o: &ObjRef, iface: &str, method: &str, body: &B) -> Result<R, String>
    where
        B: Serialize + DynamicType,
        R: DeserializeOwned + Type,
    {
        self.conn
            .inner()
            .call_method(Some(o.bus.as_str()), o.path.as_str(), Some(iface), method, body)
            .await
            .map_err(e)?
            .body()
            .deserialize::<R>()
            .map_err(e)
    }

    async fn ask_text(&self, o: &ObjRef, name: &str) -> String {
        let v: Result<OwnedValue, String> = self
            .ask(o, "org.freedesktop.DBus.Properties", "Get", &(ACCESSIBLE, name))
            .await;
        v.ok().and_then(|v| String::try_from(v).ok()).unwrap_or_default()
    }

    /// Run one read per object, `AT_ONCE` objects at a time.
    fn batch<'a, T, F>(&self, objs: &'a [ObjRef], read: impl Fn(&'a ObjRef) -> F) -> Vec<T>
    where
        F: Future<Output = T>,
    {
        objs.chunks(AT_ONCE)
            .flat_map(|part| zbus::block_on(all(part.iter().map(&read).collect())))
            .collect()
    }

    async fn read_info(&self, o: &ObjRef) -> Result<NodeInfo, String> {
        // One read of a node is seven calls. The application answers them in
        // order, so sending all at once costs one round trip, not seven.
        let (mut role, mut role_name, mut states) = (Err(String::new()), Err(String::new()), Err(String::new()));
        let (mut name, mut description) = (String::new(), String::new());
        let (mut interfaces, mut extents) = (Err(String::new()), None);
        {
            let calls: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = vec![
                Box::pin(async { role = self.ask(o, ACCESSIBLE, "GetRole", &()).await }),
                Box::pin(async { role_name = self.ask(o, ACCESSIBLE, "GetRoleName", &()).await }),
                Box::pin(async { states = self.ask(o, ACCESSIBLE, "GetState", &()).await }),
                Box::pin(async { name = self.ask_text(o, "Name").await }),
                Box::pin(async { description = self.ask_text(o, "Description").await }),
                Box::pin(async { interfaces = self.ask(o, ACCESSIBLE, "GetInterfaces", &()).await }),
                // An object without Component answers with an error: no extents.
                Box::pin(async { extents = self.ask(o, COMPONENT, "GetExtents", &(self.coords,)).await.ok() }),
            ];
            all(calls).await;
        }
        let interfaces: Vec<String> = interfaces?;
        let component = interfaces.iter().any(|i| i == COMPONENT);
        Ok(NodeInfo {
            role: role?,
            role_name: role_name?,
            name,
            description,
            states: states?,
            extents: extents
                .filter(|_| component)
                .map(|(x, y, w, h): (i32, i32, i32, i32)| [x, y, w, h]),
            interfaces,
        })
    }

    async fn read_children(&self, o: &ObjRef) -> Result<Vec<ObjRef>, String> {
        let kids: Vec<(String, OwnedObjectPath)> = self.ask(o, ACCESSIBLE, "GetChildren", &()).await?;
        Ok(kids
            .into_iter()
            .map(|(bus, path)| ObjRef {
                bus,
                path: path.as_str().to_string(),
            })
            .collect())
    }

    /// Toolkit name and version of the application behind `bus`.
    fn toolkit(&mut self, bus: &str) -> (String, String) {
        if let Some(known) = self.toolkits.get(bus) {
            return known.clone();
        }
        // GTK 4 has its root object at a path of its own.
        let Some(app) = self.apps().unwrap_or_default().into_iter().find(|a| a.bus == bus) else {
            return Default::default();
        };
        let text = |name| {
            self.prop::<String>(&app.bus, &app.path, APPLICATION, name)
                .unwrap_or_default()
        };
        let found = (text("ToolkitName"), text("Version"));
        self.toolkits.insert(bus.to_string(), found.clone());
        found
    }

    /// The whole application in three rounds instead of one per row.
    fn read_ahead(&self, app: &ObjRef) -> Result<Ahead, String> {
        let mut items: Vec<Item> = self.call(&app.bus, CACHE_PATH, CACHE, "GetItems", &())?;
        items.retain(|i| i.0.0 == app.bus);
        if items.len() > MAX_NODES {
            return Err("at-spi: too many objects to read ahead".into());
        }
        let objs: Vec<ObjRef> = items
            .iter()
            .map(|i| ObjRef {
                bus: i.0.0.clone(),
                path: i.0.1.as_str().to_string(),
            })
            .collect();
        // Not in the list: the role's name and the place on screen.
        let more = self.batch(&objs, |o| async move {
            let (mut role_name, mut extents) = (Err(String::new()), None);
            let calls: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = vec![
                Box::pin(async { role_name = self.ask::<_, String>(o, ACCESSIBLE, "GetRoleName", &()).await }),
                Box::pin(async { extents = self.ask(o, COMPONENT, "GetExtents", &(self.coords,)).await.ok() }),
            ];
            all(calls).await;
            (role_name, extents)
        });
        let mut kids = known_children(&items);
        let mut out = HashMap::new();
        for ((o, i), (role_name, extents)) in objs.into_iter().zip(items).zip(more) {
            // Gone meanwhile: the walk asks it again and leaves it out.
            let Ok(role_name) = role_name else { continue };
            let component = i.5.iter().any(|name| name == COMPONENT);
            let info = NodeInfo {
                role: i.7,
                role_name,
                name: i.6,
                description: i.8,
                states: i.9,
                extents: extents
                    .filter(|_| component)
                    .map(|(x, y, w, h): (i32, i32, i32, i32)| [x, y, w, h]),
                interfaces: i.5,
            };
            let children = kids.remove(&o.path);
            out.insert(o, (info, children));
        }
        Ok(out)
    }

    fn prop<T>(&self, dest: &str, path: &str, iface: &str, name: &str) -> Result<T, String>
    where
        T: TryFrom<OwnedValue>,
        T::Error: std::fmt::Display,
    {
        let v: OwnedValue = self.call(dest, path, "org.freedesktop.DBus.Properties", "Get", &(iface, name))?;
        T::try_from(v).map_err(e)
    }

    /// Choose a tab through its tab list; None when `o` is no tab in one.
    fn select_tab(&mut self, o: &ObjRef) -> Option<bool> {
        let role: String = self.call(&o.bus, &o.path, ACCESSIBLE, "GetRoleName", &()).ok()?;
        if role != "tab" && role != "page tab" {
            return None;
        }
        let index: i32 = self.call(&o.bus, &o.path, ACCESSIBLE, "GetIndexInParent", &()).ok()?;
        let (bus, path): (String, OwnedObjectPath) = self.prop_parent(o)?;
        self.call(
            &bus,
            path.as_str(),
            "org.a11y.atspi.Selection",
            "SelectChild",
            &(index,),
        )
        .ok()
    }

    fn prop_parent(&self, o: &ObjRef) -> Option<(String, OwnedObjectPath)> {
        let v: OwnedValue = self
            .call(
                &o.bus,
                &o.path,
                "org.freedesktop.DBus.Properties",
                "Get",
                &(ACCESSIBLE, "Parent"),
            )
            .ok()?;
        v.try_into().ok()
    }

    /// Application names for `--private`, with each application's pid.
    pub fn app_names(&mut self) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        for app in self.apps().unwrap_or_default() {
            if let (Some(pid), Some(name)) = (
                self.pid(&app.bus),
                self.prop::<String>(&app.bus, &app.path, ACCESSIBLE, "Name").ok(),
            ) {
                out.push((pid, name));
            }
        }
        out
    }
}

impl Source for DbusSource {
    fn apps(&mut self) -> Result<Vec<ObjRef>, String> {
        let kids: Vec<(String, OwnedObjectPath)> = self.call(REGISTRY, ROOT, ACCESSIBLE, "GetChildren", &())?;
        Ok(kids
            .into_iter()
            .map(|(bus, path)| ObjRef {
                bus,
                path: path.as_str().to_string(),
            })
            .collect())
    }

    fn pid(&mut self, bus: &str) -> Option<u32> {
        self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            &(bus,),
        )
        .ok()
    }

    fn info(&mut self, o: &ObjRef) -> Result<NodeInfo, String> {
        self.infos(std::slice::from_ref(o)).pop().ok_or("at-spi: no answer")?
    }

    fn children(&mut self, o: &ObjRef) -> Result<Vec<ObjRef>, String> {
        self.childrens(std::slice::from_ref(o))
            .pop()
            .ok_or("at-spi: no answer")?
    }

    fn infos(&mut self, objs: &[ObjRef]) -> Vec<Result<NodeInfo, String>> {
        let this = &*self;
        this.batch(objs, |o| async move {
            match this.ahead.get(o) {
                Some((info, _)) => Ok(info.clone()),
                None => this.read_info(o).await,
            }
        })
    }

    fn childrens(&mut self, objs: &[ObjRef]) -> Vec<Result<Vec<ObjRef>, String>> {
        let this = &*self;
        this.batch(objs, |o| async move {
            match this.ahead.get(o) {
                Some((_, Some(children))) => Ok(children.clone()),
                _ => this.read_children(o).await,
            }
        })
    }

    fn walking(&mut self, app: &ObjRef) {
        // GTK 4 answers `Cache.GetItems` from its live tree. Others keep a
        // cache of their own that can be behind or leave objects out.
        let (toolkit, version) = self.toolkit(&app.bus);
        self.ahead = if is_gtk4(&toolkit, &version) {
            self.read_ahead(app).unwrap_or_default() // the walk asks each object itself
        } else {
            HashMap::new()
        };
    }

    fn walked(&mut self) {
        self.ahead = HashMap::new();
    }

    fn states(&mut self, o: &ObjRef) -> Result<Vec<u32>, String> {
        self.call(&o.bus, &o.path, ACCESSIBLE, "GetState", &())
    }

    fn text(&mut self, o: &ObjRef, max: i32) -> Option<String> {
        self.call(&o.bus, &o.path, TEXT, "GetText", &(0i32, max)).ok()
    }

    fn doc_url(&mut self, o: &ObjRef) -> Option<String> {
        // Firefox names it DocURL, Chromium URI.
        ["DocURL", "URI"].iter().find_map(|k| {
            self.call::<_, String>(&o.bus, &o.path, DOCUMENT, "GetAttributeValue", &(*k,))
                .ok()
                .filter(|u| !u.trim().is_empty())
        })
    }

    fn do_action(&mut self, o: &ObjRef, preferred: &[&str]) -> Result<(), String> {
        let actions: Vec<(String, String, String)> = self.call(&o.bus, &o.path, ACTION, "GetActions", &())?;
        if actions.is_empty() {
            // GTK 4 gives check boxes, radio buttons and tabs no action. A
            // tab can still be chosen in the list it belongs to.
            return match self.select_tab(o) {
                Some(true) => Ok(()),
                _ => Err("no_press: the app offers no way to press this element".into()),
            };
        }
        // GetActions lists the names in the desktop's language; GetName(i)
        // is the untranslated one that `preferred` holds (#1142).
        let localized: Vec<String> = actions.iter().map(|a| a.0.clone()).collect();
        let untranslated = |i: i32| -> Option<String> { self.call(&o.bus, &o.path, ACTION, "GetName", &(i,)).ok() };
        // Only a known press-like action: the first action of an unknown
        // element could do anything (delete, expand, open a menu).
        let index = press_action_index(actions.len(), &localized, untranslated, preferred)
            .ok_or("bad_command: the element has no press action (click, press, activate, toggle, jump or open)")?;
        let ok: bool = self.call(&o.bus, &o.path, ACTION, "DoAction", &(index,))?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: the action was refused".into())
        }
    }

    fn press_delay(&mut self, o: &ObjRef) -> Duration {
        let (toolkit, version) = self.toolkit(&o.bus);
        press_delay_of(&toolkit, &version)
    }

    fn repeat_gap(&mut self, o: &ObjRef) -> Duration {
        let (toolkit, version) = self.toolkit(&o.bus);
        repeat_gap_of(&toolkit, &version)
    }

    fn grab_focus(&mut self, o: &ObjRef) -> Result<(), String> {
        let ok: bool = self.call(&o.bus, &o.path, COMPONENT, "GrabFocus", &())?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: focus was refused".into())
        }
    }

    fn insert_text(&mut self, o: &ObjRef, text: &str) -> Result<(), String> {
        let caret: i32 = self.prop(&o.bus, &o.path, TEXT, "CaretOffset").unwrap_or(-1);
        let position = if caret >= 0 {
            caret
        } else {
            self.prop(&o.bus, &o.path, TEXT, "CharacterCount").unwrap_or(0)
        };
        let length = text.chars().count() as i32;
        let ok: bool = self.call(&o.bus, &o.path, EDITABLE, "InsertText", &(position, text, length))?;
        if ok {
            Ok(())
        } else {
            Err("bad_command: the field refused the text".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, parent: &str, index: i32, children: i32) -> Item {
        let o = |p: &str| (":1.5".to_string(), OwnedObjectPath::try_from(p).unwrap());
        (
            o(path),
            o("/app"),
            o(parent),
            index,
            children,
            vec![],
            String::new(),
            0,
            String::new(),
            vec![],
        )
    }

    #[test]
    fn children_are_known_only_when_every_one_is_listed() {
        let items = [
            item("/app", "/desktop", 0, 1),
            item("/w", "/app", 0, 2),
            item("/b", "/w", 1, 0),
            item("/a", "/w", 0, 3),   // two of its children were never asked for
            item("/a/x", "/a", 2, 1), // its child has another index than 0
            item("/a/x/y", "/a/x", 1, 0),
        ];
        let known = known_children(&items);
        let paths = |p: &str| {
            known
                .get(p)
                .map(|k| k.iter().map(|o| o.path.as_str()).collect::<Vec<_>>())
        };
        assert_eq!(paths("/w"), Some(vec!["/a", "/b"]));
        assert_eq!(paths("/b"), Some(vec![]));
        assert_eq!((paths("/a"), paths("/a/x")), (None, None));
    }

    #[test]
    fn only_measured_toolkits_repeat_a_press_sooner() {
        assert_eq!(repeat_gap_of("gtk", "3.24.41"), Duration::ZERO);
        assert!(repeat_gap_of("Qt", "6.4.2") > QT_PRESS);
        for (toolkit, version) in [("GTK", "4.14.5"), ("gtk", ""), ("Chromium", "140"), ("", "")] {
            assert_eq!(repeat_gap_of(toolkit, version), SAME_PRESS_GAP);
        }
    }

    #[test]
    fn only_toolkits_that_press_late_are_waited_for() {
        assert_eq!(press_delay_of("GTK", "4.14.5"), GTK4_PRESS);
        assert_eq!(press_delay_of("Qt", "6.4.2"), QT_PRESS);
        assert_eq!(press_delay_of("gtk", "3.24.41"), Duration::ZERO);
        assert_eq!(press_delay_of("", ""), Duration::ZERO);
    }
}
