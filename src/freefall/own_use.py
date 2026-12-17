"""Experimental, Linux: learn the next step from the user's own use of the PC.

A small background recorder listens to accessibility (AT-SPI) events and
writes one line per user step to `<data_dir>/own_use/YYYY-MM-DD.jsonl`:
which app and window, what was done (`press "Speichern" [button]`,
`type into "Suche" [field]`) and the actionable elements the window showed
just before. scripts/next_step/ turns these into training steps for the
next-step guesser (next_step.py).

Limits, by design:
- Typed text is never read or stored, only that something was typed into
  which field. Password fields are skipped entirely, element values are never
  read.
- Apps on the exclude list (browsers, mail, messengers, password managers,
  banking, terminals by default) are never read, not even their elements.
- Everything stays in owner-only files (0700/0600) on this machine.
- While a Freefall run drives the desktop (`<data_dir>/agent-active`),
  nothing is recorded, so the agent's steps are not taken for the user's.
- Pause and resume from the tray icon (click), `python -m freefall.own_use
  pause|resume`, or by creating `<data_dir>/own_use/paused`.

Keyboard shortcuts are not seen: AT-SPI on Wayland has no global key events.

Run: `python3 -m freefall.own_use run` (needs python3-gi with Atspi 2.0, as
on GNOME, COSMIC and KDE desktops). Settings: `~/.config/freefall/own-use.toml`
with `exclude = ["app name", ...]` (added to the defaults) and `include`
(removed from them).
"""

from __future__ import annotations

import json
import os
import re
import sys
import time
import tomllib
from pathlib import Path
from typing import Any

DEFAULT_EXCLUDE = {
    # browsers: pages, accounts, banking
    "firefox",
    "firefox-esr",
    "librewolf",
    "chromium",
    "chromium-browser",
    "google-chrome",
    "chrome",
    "brave",
    "brave-browser",
    "vivaldi",
    "opera",
    "microsoft-edge",
    "epiphany",
    "web",
    "falkon",
    # mail, chat
    "thunderbird",
    "evolution",
    "geary",
    "betterbird",
    "signal",
    "telegram",
    "telegramdesktop",
    "discord",
    "slack",
    "element",
    "whatsapp",
    "teams",
    # passwords, keys, banking
    "keepassxc",
    "bitwarden",
    "1password",
    "seahorse",
    "secrets",
    "kwalletmanager",
    "hibiscus",
    "moneyplex",
    "gnucash",
    "kmymoney",
    # terminals (typed commands, output)
    "gnome-terminal-server",
    "kgx",
    "konsole",
    "cosmic-term",
    "alacritty",
    "kitty",
    "wezterm",
    "xterm",
    "tilix",
    "terminator",
    "ptyxis",
    # Freefall itself and the assistants
    "freefall-linux",
    "claude-desktop",
    "codex",
}
ACTION_ROLES = {
    "push button",
    "button",
    "toggle button",
    "menu item",
    "check menu item",
    "radio menu item",
    "check box",
    "radio button",
    "page tab",
    "link",
    "list item",
    "tree item",
    "table cell",
    "combo box",
    "spin button",
    "slider",
    "menu",
}
TYPE_ROLES = {"text", "entry", "editbar", "document text", "terminal", "spin button", "combo box"}
ROLE = {
    "push button": "button",
    "toggle button": "toggle",
    "page tab": "tab",
    "entry": "field",
    "text": "field",
    "editbar": "field",
    "document text": "document",
    "table cell": "cell",
    "check menu item": "menu item",
    "radio menu item": "menu item",
}
MAX_CANDS = 96
MAX_NODES = 1500
MAX_NAME = 48
SNAPSHOT_DELAY_MS = 350
AGENT_MARKER_MAX_AGE_S = 3600


def clean(name: str) -> str:
    return re.sub(r"\s+", " ", str(name or "")).strip().replace('"', "'")[:MAX_NAME]


def role_word(role: str) -> str:
    return ROLE.get(role, role)


def app_key(name: str) -> str:
    return re.sub(r"[^a-z0-9+-]", "", (name or "").lower().replace(" ", "-"))


def excluded_apps(settings_path: Path | None = None) -> set[str]:
    path = settings_path or Path.home() / ".config" / "freefall" / "own-use.toml"
    ex = set(DEFAULT_EXCLUDE)
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return ex
    ex |= {app_key(a) for a in data.get("exclude", [])}
    ex -= {app_key(a) for a in data.get("include", [])}
    return ex


def step_text(verb: str, name: str, role: str) -> str:
    return f'{verb} "{name}" [{role}]'


class Store:
    """Owner-only daily JSONL files under data_dir/own_use."""

    def __init__(self, data_dir: str | Path):
        self.dir = Path(data_dir).expanduser() / "own_use"
        self.dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(self.dir, 0o700)
        self.agent_marker = Path(data_dir).expanduser() / "agent-active"

    @property
    def pause_file(self) -> Path:
        return self.dir / "paused"

    def paused(self) -> bool:
        return self.pause_file.exists()

    def set_paused(self, on: bool) -> None:
        if on:
            self.pause_file.touch(mode=0o600)
        else:
            self.pause_file.unlink(missing_ok=True)

    def agent_active(self, now: float | None = None) -> bool:
        try:
            age = (now or time.time()) - self.agent_marker.stat().st_mtime
        except OSError:
            return False
        return age < AGENT_MARKER_MAX_AGE_S

    def write(self, rec: dict[str, Any]) -> None:
        path = self.dir / time.strftime("%Y-%m-%d.jsonl", time.localtime(rec.get("t", time.time())))
        fd = os.open(path, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
        with os.fdopen(fd, "a", encoding="utf-8") as fh:
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")


class Recorder:
    """Turns AT-SPI events into steps. The AT-SPI calls sit behind small
    accessor functions so the logic is testable with fake accessibles."""

    def __init__(self, store: Store, exclude: set[str], atspi: Any = None):
        self.store = store
        self.exclude = exclude
        self.atspi = atspi
        self.snapshots: dict[str, list[list[str]]] = {}  # window key -> [[name, role], ...]
        self.last_typed: tuple[str, float] | None = None  # (step, time) to merge keystrokes
        self.last_step: tuple[str, float] | None = None

    # ------------------------------------------------------------ accessors
    def _role(self, acc) -> str:
        return acc.get_role_name() or ""

    def _name(self, acc) -> str:
        return acc.get_name() or ""

    def _app(self, acc) -> str:
        app = acc.get_application()
        return app.get_name() if app is not None else ""

    def _states(self, acc) -> set[str]:
        ss = acc.get_state_set()
        names = set()
        for st in ("editable", "showing", "visible", "focused", "checked", "selected", "expanded", "sensitive"):
            if ss.contains(getattr(self.atspi.StateType, st.upper())):
                names.add(st)
        return names

    def _window(self, acc):
        node, depth = acc, 0
        while node is not None and depth < 60:
            if self._role(node) in ("frame", "dialog", "window", "alert", "file chooser"):
                return node
            node = node.get_parent()
            depth += 1
        return None

    def _children(self, acc) -> list:
        n = acc.get_child_count()
        return [acc.get_child_at_index(i) for i in range(min(n, 400))]

    # --------------------------------------------------------------- logic
    def allowed(self, app: str, role: str) -> bool:
        return bool(app) and app_key(app) not in self.exclude and role != "password text"

    def snapshot(self, window) -> list[list[str]]:
        """Actionable, visible, named elements of a window, in tree order."""
        out: list[list[str]] = []
        seen = set()
        stack, nodes = [window], 0
        while stack and nodes < MAX_NODES and len(out) < MAX_CANDS:
            node = stack.pop()
            nodes += 1
            try:
                role = self._role(node)
                st = self._states(node)
                if "showing" not in st and node is not window:
                    continue
                if role == "password text":
                    continue
                name = clean(self._name(node))
                if name and (role in ACTION_ROLES or (role in TYPE_ROLES and "editable" in st)):
                    key = (name.lower(), role)
                    if key not in seen:
                        seen.add(key)
                        out.append([name, role_word(role)])
                stack.extend(reversed(self._children(node)))
            except Exception:
                continue
        return out

    def window_key(self, app: str, window) -> str:
        try:
            title = clean(self._name(window)) if window is not None else ""
        except Exception:
            title = ""
        return f"{app}|{title}"

    def step_for(self, event_type: str, acc) -> tuple[str, str, str] | None:
        """(verb, name, role) of the user step an event stands for, or None."""
        role = self._role(acc)
        st = self._states(acc)
        name = clean(self._name(acc))
        if not name:
            return None
        if event_type.startswith("object:text-changed:insert"):
            if event_type.endswith(":system") or "editable" not in st or role not in TYPE_ROLES:
                return None
            return "type into", name, role_word(role)
        if event_type == "object:state-changed:focused":
            if "focused" not in st or role not in ACTION_ROLES or role in TYPE_ROLES and "editable" in st:
                return None
            return "press", name, role_word(role)
        if event_type in (
            "object:state-changed:checked",
            "object:state-changed:selected",
            "object:state-changed:expanded",
            "object:state-changed:pressed",
        ):
            if role not in ACTION_ROLES:
                return None
            return "press", name, role_word(role)
        return None

    def on_event(self, event_type: str, acc, now: float | None = None) -> dict | None:
        now = now or time.time()
        if self.store.paused() or self.store.agent_active(now):
            return None
        try:
            app = self._app(acc)
            role = self._role(acc)
            if not self.allowed(app, role):
                return None
            if event_type == "window:activate":
                self.refresh(app, acc)
                return None
            step = self.step_for(event_type, acc)
            if step is None:
                return None
            window = self._window(acc)
        except Exception:
            return None
        text = step_text(*step)
        if step[0] == "type into":
            if self.last_typed and self.last_typed[0] == text and now - self.last_typed[1] < 30:
                self.last_typed = (text, now)
                return None  # one step per field, not per key
            self.last_typed = (text, now)
        if self.last_step and self.last_step[0] == text and now - self.last_step[1] < 0.8:
            return None  # focused and checked from one click
        self.last_step = (text, now)
        wkey = self.window_key(app, window)
        cands = self.snapshots.get(wkey)
        if cands is None and window is not None:
            cands = self.snapshot(window)
        cands = list(cands or [])
        if [step[1], step[2]] not in cands:
            cands.append([step[1], step[2]])
        rec = dict(t=round(now, 3), app=app, window=wkey.split("|", 1)[1], step=text, cands=cands)
        self.store.write(rec)
        if window is not None:
            self.schedule_refresh(wkey, window)
        return rec

    def refresh(self, app: str, acc) -> None:
        window = self._window(acc) or acc
        self.snapshots[self.window_key(app, window)] = self.snapshot(window)

    def schedule_refresh(self, wkey: str, window) -> None:
        """After the screen settled, the window's elements are the next step's 'before'."""
        try:
            from gi.repository import GLib
        except ImportError:  # tests, or no main loop: the next step snapshots itself
            return

        def later():
            try:
                self.snapshots[wkey] = self.snapshot(window)
            except Exception:
                self.snapshots.pop(wkey, None)
            return False

        GLib.timeout_add(SNAPSHOT_DELAY_MS, later)


# ------------------------------------------------------------------ tray
TRAY_XML = """
<node>
  <interface name="org.kde.StatusNotifierItem">
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <method name="Activate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
    <method name="SecondaryActivate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
    <signal name="NewIcon"/>
    <signal name="NewTitle"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus"><arg type="s"/></signal>
  </interface>
</node>
"""


class Tray:
    """A tray icon (StatusNotifierItem): red dot while recording, pause sign
    while paused; a click toggles. Silently absent without a tray host."""

    def __init__(self, store: Store):
        from gi.repository import Gio

        self.store = store
        self.Gio = Gio
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.name = f"org.kde.StatusNotifierItem-{os.getpid()}-1"
        node = Gio.DBusNodeInfo.new_for_xml(TRAY_XML)
        self.bus.register_object("/StatusNotifierItem", node.interfaces[0], self._call, self._prop, None)
        Gio.bus_own_name_on_connection(self.bus, self.name, Gio.BusNameOwnerFlags.NONE, None, None)
        try:
            self.bus.call_sync(
                "org.kde.StatusNotifierWatcher",
                "/StatusNotifierWatcher",
                "org.kde.StatusNotifierWatcher",
                "RegisterStatusNotifierItem",
                self._v("(s)", (self.name,)),
                None,
                Gio.DBusCallFlags.NONE,
                2000,
                None,
            )
        except Exception as exc:
            print(f"note: no tray host ({exc}); pause with: python3 -m freefall.own_use pause", file=sys.stderr)

    def _v(self, sig, val):
        from gi.repository import GLib

        return GLib.Variant(sig, val)

    def _label(self) -> str:
        return (
            "Freefall lernt: pausiert (klicken zum Fortsetzen)"
            if self.store.paused()
            else "Freefall lernt aus deiner Bedienung (klicken zum Pausieren)"
        )

    def _prop(self, conn, sender, path, iface, prop):
        paused = self.store.paused()
        vals = {
            "Category": ("s", "ApplicationStatus"),
            "Id": ("s", "freefall-own-use"),
            "Title": ("s", self._label()),
            "Status": ("s", "Active"),
            "IconName": ("s", "media-playback-pause" if paused else "media-record"),
            "ToolTip": ("(sa(iiay)ss)", ("", [], "Freefall", self._label())),
            "ItemIsMenu": ("b", False),
        }
        sig, val = vals[prop]
        return self._v(sig, val)

    def _call(self, conn, sender, path, iface, method, params, invocation):
        if method in ("Activate", "SecondaryActivate"):
            self.store.set_paused(not self.store.paused())
            self.changed()
        invocation.return_value(None)

    def changed(self) -> None:
        for sig in ("NewIcon", "NewTitle", "NewToolTip"):
            self.bus.emit_signal(None, "/StatusNotifierItem", "org.kde.StatusNotifierItem", sig, None)


EVENTS = [
    "window:activate",
    "object:state-changed:focused",
    "object:state-changed:checked",
    "object:state-changed:selected",
    "object:state-changed:expanded",
    "object:state-changed:pressed",
    "object:text-changed:insert",
]


def run(data_dir: str) -> None:
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi

    store = Store(data_dir)
    rec = Recorder(store, excluded_apps(), Atspi)
    tray = None
    try:
        tray = Tray(store)
    except Exception as exc:
        print(f"note: tray icon off: {exc}", file=sys.stderr)
    last_paused = [store.paused()]

    def cb(event):
        rec.on_event(event.type, event.source)
        if tray is not None and store.paused() != last_paused[0]:
            last_paused[0] = store.paused()
            tray.changed()

    listener = Atspi.EventListener.new(cb)
    for t in EVENTS:
        listener.register(t)
    if tray is not None:
        from gi.repository import GLib

        def poll():  # paused from the command line: update the icon
            if store.paused() != last_paused[0]:
                last_paused[0] = store.paused()
                tray.changed()
            return True

        GLib.timeout_add_seconds(2, poll)
    print(f"own-use recorder: writing to {store.dir} ({len(rec.exclude)} apps excluded)", file=sys.stderr)
    Atspi.event_main()


def main(argv: list[str]) -> int:
    data_dir = os.environ.get("FREEFALL_DATA_DIR") or str(Path.home() / ".freefall")
    cmd = argv[0] if argv else "status"
    store = Store(data_dir)
    if cmd == "run":
        run(data_dir)
    elif cmd in ("pause", "resume"):
        store.set_paused(cmd == "pause")
        print("paused" if store.paused() else "recording")
    elif cmd == "status":
        n = sum(1 for f in store.dir.glob("*.jsonl") for _ in open(f, encoding="utf-8"))
        print(f"{'paused' if store.paused() else 'recording'}; {n} steps in {store.dir}")
    else:
        print("usage: python3 -m freefall.own_use run|pause|resume|status", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
