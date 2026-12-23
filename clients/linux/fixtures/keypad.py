#!/usr/bin/env python3
"""A small keypad for clients/linux/scripts/speed.py: a real GTK window whose
result label is written to a file, so a run can be checked, not just timed.

    keypad.py STATUS_FILE [--toolkit gtk4|gtk3|qt6] [--late-ms N]
"""

import argparse

ap = argparse.ArgumentParser()
ap.add_argument("status")
ap.add_argument("--toolkit", choices=["gtk4", "gtk3", "qt6"], default="gtk4")
ap.add_argument("--late-ms", type=int, default=0, help="= shows its result this much later (a slow app)")
args = ap.parse_args()
QT = args.toolkit == "qt6"
if QT:
    from PyQt6 import QtCore, QtWidgets
else:
    import gi

    gi.require_version("Gtk", f"{args.toolkit[-1]}.0")
    from gi.repository import GLib, Gtk
NAME = "freefall-keypad"
KEYS = "789+456-123*C0="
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
    label.setText(text) if QT else label.set_label(text)
    with open(args.status, "w") as f:
        f.write(text)


def press(label, key: str) -> None:
    global entry
    if key == "C":
        entry = ""
    elif key == "=":
        entry = total(entry)
        if args.late_ms:
            after = QtCore.QTimer.singleShot if QT else GLib.timeout_add
            after(args.late_ms, lambda: show(label, entry))
            return
    else:
        entry += key
    show(label, entry or "0")


def fill(window) -> None:
    box, grid = Gtk.Box(orientation=Gtk.Orientation.VERTICAL), Gtk.Grid()
    label = Gtk.Label(label="0")
    if args.toolkit == "gtk4":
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


def qt_window():
    window = QtWidgets.QWidget(windowTitle="Keypad")
    grid = QtWidgets.QGridLayout(window)
    label = QtWidgets.QLabel("0")
    grid.addWidget(label, 0, 0, 1, 4)
    for i, key in enumerate(KEYS):
        button = QtWidgets.QPushButton(key)
        button.clicked.connect(lambda _on, k=key: press(label, k))
        grid.addWidget(button, 1 + i // 4, i % 4)
    window.resize(400, 500)
    show(label, "0")
    return window


if QT:
    app = QtWidgets.QApplication([NAME])
    window = qt_window()
    window.show()
    app.exec()
elif args.toolkit == "gtk4":
    GLib.set_prgname(NAME)
    app = Gtk.Application(application_id="ai.freefall.keypad")

    def activate(app):
        window = Gtk.ApplicationWindow(application=app, title="Keypad", default_width=400, default_height=500)
        fill(window)
        window.present()

    app.connect("activate", activate)
    app.run(None)
else:
    GLib.set_prgname(NAME)
    window = Gtk.Window(title="Keypad", default_width=400, default_height=500)
    window.connect("destroy", Gtk.main_quit)
    fill(window)
    window.show_all()
    Gtk.main()
