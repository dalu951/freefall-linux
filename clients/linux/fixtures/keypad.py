#!/usr/bin/env python3
"""A small keypad for clients/linux/scripts/speed.py: a real GTK window whose
result label is written to a file, so a run can be checked, not just timed.

    keypad.py STATUS_FILE [--gtk 3|4] [--late-ms N]
"""

import argparse

import gi

ap = argparse.ArgumentParser()
ap.add_argument("status")
ap.add_argument("--gtk", choices=["3", "4"], default="4")
ap.add_argument("--late-ms", type=int, default=0, help="= shows its result this much later (a slow app)")
args = ap.parse_args()
gi.require_version("Gtk", f"{args.gtk}.0")
from gi.repository import GLib, Gtk  # noqa: E402

NAME = "freefall-keypad"
KEYS = "789+456-123*C0="
GLib.set_prgname(NAME)
entry = ""


def total(text: str) -> str:
    """Left to right, as a simple desk calculator does."""
    value, op, digits = 0, "+", ""
    for c in text + "=":
        if c.isdigit():
            digits += c
            continue
        n = int(digits or "0")
        value = {"+": value + n, "-": value - n, "*": value * n}[op]
        op, digits = c, ""
    return str(value)


def show(label, text: str) -> None:
    label.set_label(text)
    with open(args.status, "w") as f:
        f.write(text)


def press(label, key: str) -> None:
    global entry
    if key == "C":
        entry = ""
    elif key == "=":
        entry = total(entry)
        if args.late_ms:
            GLib.timeout_add(args.late_ms, lambda: show(label, entry))
            return
    else:
        entry += key
    show(label, entry or "0")


def fill(window) -> None:
    box, grid = Gtk.Box(orientation=Gtk.Orientation.VERTICAL), Gtk.Grid()
    label = Gtk.Label(label="0")
    if args.gtk == "4":
        window.set_child(box)
        box.append(label)
        box.append(grid)
    else:
        window.add(box)
        box.add(label)
        box.add(grid)
    for i, key in enumerate(KEYS):
        button = Gtk.Button(label=key)
        button.connect("clicked", lambda _b, k=key: press(label, k))
        grid.attach(button, i % 4, i // 4, 1, 1)
    show(label, "0")


if args.gtk == "4":
    app = Gtk.Application(application_id="ai.freefall.keypad")

    def activate(app):
        window = Gtk.ApplicationWindow(application=app, title="Keypad", default_width=400, default_height=500)
        fill(window)
        window.present()

    app.connect("activate", activate)
    app.run(None)
else:
    window = Gtk.Window(title="Keypad", default_width=400, default_height=500)
    window.connect("destroy", Gtk.main_quit)
    fill(window)
    window.show_all()
    Gtk.main()
