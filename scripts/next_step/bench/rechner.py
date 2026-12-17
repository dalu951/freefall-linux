"""A tiny GTK4 calculator for Freefall's hidden test display (broadway :7).
Buttons titled like GNOME Calculator's keys, a display field and a history."""

import sys
import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib  # noqa: E402


class App(Gtk.Application):
    def __init__(self):
        super().__init__(application_id="org.freefall.TestRechner")
        GLib.set_prgname("rechner-test")
        GLib.set_application_name("Rechner-Test")

    def do_activate(self):
        w = Gtk.ApplicationWindow(application=self, title="Rechner-Test", default_width=320, default_height=420)
        box = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL, spacing=6, margin_top=8, margin_start=8, margin_end=8, margin_bottom=8
        )
        self.history = Gtk.Label(label="", xalign=1)
        self.display = Gtk.Entry(xalign=1)
        box.append(self.history)
        box.append(self.display)
        grid = Gtk.Grid(row_spacing=4, column_spacing=4)
        keys = [
            ["C", "(", ")", "÷"],
            ["7", "8", "9", "×"],
            ["4", "5", "6", "−"],
            ["1", "2", "3", "+"],
            ["0", ",", "%", "="],
        ]
        for r, row in enumerate(keys):
            for c, k in enumerate(row):
                b = Gtk.Button(label=k, hexpand=True)
                b.connect("clicked", self.on_key, k)
                grid.attach(b, c, r, 1, 1)
        box.append(grid)
        w.set_child(box)
        w.present()

    def on_key(self, _b, k):
        t = self.display.get_text()
        if k == "C":
            self.display.set_text("")
        elif k == "=":
            expr = t.replace("×", "*").replace("÷", "/").replace("−", "-").replace(",", ".")
            try:
                v = eval(expr, {"__builtins__": {}}, {})
                v = int(v) if float(v).is_integer() else round(v, 9)
                res = str(v).replace(".", ",")
            except Exception:
                res = "Fehler"
            self.history.set_text(f"{t} = {res}")
            self.display.set_text(res)
        else:
            self.display.set_text(t + k)


App().run(sys.argv[:1])
