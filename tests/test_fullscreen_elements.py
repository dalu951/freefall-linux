"""Full screen on Wayland: the Linux client lists the active app's elements
with no position (AT-SPI extents are window-relative there). They are
pressed by name and never taken as what lies under a pixel."""

from __future__ import annotations

from freefall.elements import parse_table
from freefall.live.resolve import match_ax


def table(*els):
    return parse_table({"table": "t1", "frame_seq": 1, "frame": [1280, 720], "elements": list(els)})


NOPOS = {"n": 1, "role": "button", "title": "Neuer Tab", "x": 0, "y": 0, "w": 0, "h": 0}
PLACED = {"n": 2, "role": "button", "title": "Senden", "x": 100, "y": 100, "w": 40, "h": 20}
OFF = {"n": 3, "role": "button", "title": "Weg", "x": 5000, "y": 10, "w": 40, "h": 20}
FLAT = {"n": 4, "role": "button", "title": "Flach", "x": 10, "y": 10, "w": 0, "h": 20}


def test_positionless_elements_are_kept_and_listed_without_a_point():
    t = table(NOPOS, PLACED, OFF, FLAT)
    assert set(t.elements) == {1, 2}, "off-frame and half-sized elements still drop"
    assert t.lines() == ['#1 button "Neuer Tab"', '#2 button "Senden" @120,110']


def test_live_mode_never_clicks_a_positionless_element():
    t = table(NOPOS)
    assert match_ax("Neuer Tab", list(t.elements.values())) is None
