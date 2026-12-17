"""Two more tiny GTK4 test apps for the hidden display (Xvfb), so recorded runs
are not only calculator steps. Usage: apps.py formular | aufgaben"""

import sys
import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib  # noqa: E402

WHICH = sys.argv[1]


class Formular(Gtk.Application):
    def __init__(self):
        super().__init__(application_id="org.freefall.TestFormular")
        GLib.set_prgname("formular-test")
        GLib.set_application_name("Formular-Test")

    def do_activate(self):
        w = Gtk.ApplicationWindow(application=self, title="Formular-Test", default_width=420, default_height=460)
        g = Gtk.Grid(row_spacing=6, column_spacing=8, margin_top=10, margin_start=10, margin_end=10, margin_bottom=10)
        self.f = {}
        for r, name in enumerate(["Vorname", "Nachname", "E-Mail", "Stadt", "Telefon"]):
            g.attach(Gtk.Label(label=name, xalign=0), 0, r, 1, 1)
            e = Gtk.Entry(hexpand=True)
            e.update_property([Gtk.AccessibleProperty.LABEL], [name])
            g.attach(e, 1, r, 1, 1)
            self.f[name] = e
        self.news = Gtk.CheckButton(label="Newsletter abonnieren")
        g.attach(self.news, 0, 5, 2, 1)
        self.agb = Gtk.CheckButton(label="AGB akzeptieren")
        g.attach(self.agb, 0, 6, 2, 1)
        g.attach(Gtk.Label(label="Sprache", xalign=0), 0, 7, 1, 1)
        self.lang = Gtk.DropDown.new_from_strings(["Deutsch", "English", "Français"])
        self.lang.update_property([Gtk.AccessibleProperty.LABEL], ["Sprache"])
        g.attach(self.lang, 1, 7, 1, 1)
        box = Gtk.Box(spacing=6)
        for k in ["Speichern", "Zurücksetzen", "Abbrechen"]:
            b = Gtk.Button(label=k)
            b.connect("clicked", self.on, k)
            box.append(b)
        g.attach(box, 0, 8, 2, 1)
        self.status = Gtk.Label(label="Status: leer", xalign=0)
        g.attach(self.status, 0, 9, 2, 1)
        w.set_child(g)
        w.present()

    def on(self, _b, k):
        if k == "Speichern":
            vals = "; ".join(f"{n}={e.get_text()}" for n, e in self.f.items() if e.get_text())
            self.status.set_text(
                f"Status: gespeichert {vals}; Newsletter={'ja' if self.news.get_active() else 'nein'}; "
                f"AGB={'ja' if self.agb.get_active() else 'nein'}; Sprache={['Deutsch', 'English', 'Français'][self.lang.get_selected()]}"
            )
        elif k == "Zurücksetzen":
            for e in self.f.values():
                e.set_text("")
            self.news.set_active(False)
            self.agb.set_active(False)
            self.status.set_text("Status: leer")
        else:
            self.status.set_text("Status: abgebrochen")


class Aufgaben(Gtk.Application):
    def __init__(self):
        super().__init__(application_id="org.freefall.TestAufgaben")
        GLib.set_prgname("aufgaben-test")
        GLib.set_application_name("Aufgaben-Test")

    def do_activate(self):
        w = Gtk.ApplicationWindow(application=self, title="Aufgaben-Test", default_width=420, default_height=460)
        v = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL,
            spacing=6,
            margin_top=10,
            margin_start=10,
            margin_end=10,
            margin_bottom=10,
        )
        top = Gtk.Box(spacing=6)
        self.entry = Gtk.Entry(hexpand=True, placeholder_text="Neue Aufgabe")
        self.entry.update_property([Gtk.AccessibleProperty.LABEL], ["Neue Aufgabe"])
        add = Gtk.Button(label="Hinzufügen")
        add.connect("clicked", self.add)
        top.append(self.entry)
        top.append(add)
        v.append(top)
        self.list = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        v.append(self.list)
        bot = Gtk.Box(spacing=6)
        for k, fn in [("Erledigte löschen", self.clear_done), ("Alle löschen", self.clear_all)]:
            b = Gtk.Button(label=k)
            b.connect("clicked", fn)
            bot.append(b)
        v.append(bot)
        self.status = Gtk.Label(label="Aufgaben: keine", xalign=0)
        v.append(self.status)
        for t in ["Milch kaufen", "Steuer machen", "Auto waschen"]:
            self._row(t)
        self._upd()
        w.set_child(v)
        w.present()

    def _row(self, text):
        cb = Gtk.CheckButton(label=text)
        cb.connect("toggled", lambda *_: self._upd())
        self.list.append(cb)

    def add(self, *_):
        t = self.entry.get_text().strip()
        if t:
            self._row(t)
            self.entry.set_text("")
            self._upd()

    def _rows(self):
        out, c = [], self.list.get_first_child()
        while c:
            out.append(c)
            c = c.get_next_sibling()
        return out

    def clear_done(self, *_):
        for c in self._rows():
            if c.get_active():
                self.list.remove(c)
        self._upd()

    def clear_all(self, *_):
        for c in self._rows():
            self.list.remove(c)
        self._upd()

    def _upd(self):
        rows = self._rows()
        self.status.set_text(
            "Aufgaben: " + (", ".join(("[x] " if c.get_active() else "[ ] ") + c.get_label() for c in rows) or "keine")
        )


(Formular if WHICH == "formular" else Aufgaben)().run(sys.argv[:1])
