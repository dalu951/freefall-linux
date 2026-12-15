"""Display enumeration and cursor position: Quartz on macOS, Win32 on Windows,
X11 (mss and Xlib) on Linux.

A Wayland session has no API that lets a plain process list the screens or
read the pointer: the freefall-linux client (clients/linux) captures there
through the desktop portal, so the brain refuses with that hint instead.
"""

from __future__ import annotations

import os
import sys

from ..types import DisplayGeometry


def _quartz():
    import Quartz  # noqa: N813

    return Quartz


def _list_displays_quartz() -> list[DisplayGeometry]:
    Q = _quartz()
    err, ids, count = Q.CGGetActiveDisplayList(16, None, None)
    if err:
        return []
    main = Q.CGMainDisplayID()
    out = []
    for did in list(ids)[:count]:
        b = Q.CGDisplayBounds(did)
        mode = Q.CGDisplayCopyDisplayMode(did)
        scale = 1.0
        if mode is not None and Q.CGDisplayModeGetWidth(mode):
            scale = Q.CGDisplayModeGetPixelWidth(mode) / Q.CGDisplayModeGetWidth(mode)
        out.append(
            DisplayGeometry(
                display_id=int(did),
                x=float(b.origin.x),
                y=float(b.origin.y),
                width_pt=float(b.size.width),
                height_pt=float(b.size.height),
                scale=float(scale),
                is_main=int(did) == int(main),
            )
        )
    out.sort(key=lambda d: (not d.is_main, d.x, d.y))
    return out


def _cursor_position_quartz() -> tuple[float, float]:
    Q = _quartz()
    p = Q.CGEventGetLocation(Q.CGEventCreate(None))
    return float(p.x), float(p.y)


WAYLAND_HINT = (
    "This is a Wayland session: the brain cannot read the screen or the pointer here by itself. "
    "Use the freefall-linux client (clients/linux, or the Freefall Linux AppImage), which captures "
    "through the desktop portal; it connects to this brain."
)


def is_linux() -> bool:
    return sys.platform.startswith("linux")


def linux_x11_only(env=None) -> None:
    """Raise with a clear hint unless this Linux session is X11."""
    env = os.environ if env is None else env
    kind = (env.get("XDG_SESSION_TYPE") or "").strip().lower()
    if kind == "wayland" or (kind != "x11" and env.get("WAYLAND_DISPLAY")):
        raise RuntimeError(WAYLAND_HINT)
    if not env.get("DISPLAY"):
        raise RuntimeError("no X11 display (DISPLAY is not set): run Freefall inside your desktop session")


def _list_displays_x11(monitors=None) -> list[DisplayGeometry]:
    """One entry per monitor mss reports (monitor 0 is the whole desktop).

    X11 has no points: coordinates are pixels, so scale is 1. The first monitor
    counts as the main one."""
    if monitors is None:
        import mss

        with mss.MSS() as sct:
            monitors = list(sct.monitors)
    out = [
        DisplayGeometry(
            display_id=i,
            x=float(m["left"]),
            y=float(m["top"]),
            width_pt=float(m["width"]),
            height_pt=float(m["height"]),
            scale=1.0,
            is_main=i == 1,
        )
        for i, m in enumerate(monitors)
        if i > 0
    ]
    out.sort(key=lambda d: (not d.is_main, d.x, d.y))
    return out


def _cursor_position_x11() -> tuple[float, float]:
    """XQueryPointer through libX11 (ctypes; no extra package)."""
    import ctypes
    import ctypes.util

    name = ctypes.util.find_library("X11")
    if not name:
        raise RuntimeError("libX11 not found: install libx11-6")
    x11 = ctypes.CDLL(name)
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XDefaultRootWindow.restype = ctypes.c_ulong
    x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    ulong, cint, cuint = ctypes.c_ulong, ctypes.c_int, ctypes.c_uint
    x11.XQueryPointer.argtypes = [
        ctypes.c_void_p,
        ulong,
        ctypes.POINTER(ulong),
        ctypes.POINTER(ulong),
        ctypes.POINTER(cint),
        ctypes.POINTER(cint),
        ctypes.POINTER(cint),
        ctypes.POINTER(cint),
        ctypes.POINTER(cuint),
    ]
    dpy = x11.XOpenDisplay(None)
    if not dpy:
        raise RuntimeError("cannot open the X11 display")
    try:
        root, child = ulong(), ulong()
        rx, ry, wx, wy = cint(), cint(), cint(), cint()
        mask = cuint()
        ok = x11.XQueryPointer(
            dpy,
            x11.XDefaultRootWindow(dpy),
            ctypes.byref(root),
            ctypes.byref(child),
            ctypes.byref(rx),
            ctypes.byref(ry),
            ctypes.byref(wx),
            ctypes.byref(wy),
            ctypes.byref(mask),
        )
        if not ok:
            raise RuntimeError("the pointer is on another X11 screen")
        return float(rx.value), float(ry.value)
    finally:
        x11.XCloseDisplay(dpy)


def list_displays() -> list[DisplayGeometry]:
    if sys.platform == "win32":
        from .displays_win import list_displays as _win_list

        return _win_list()
    if is_linux():
        linux_x11_only()
        return _list_displays_x11()
    return _list_displays_quartz()


def cursor_position() -> tuple[float, float]:
    if sys.platform == "win32":
        from .displays_win import cursor_position as _win_cursor

        return _win_cursor()
    if is_linux():
        linux_x11_only()
        return _cursor_position_x11()
    return _cursor_position_quartz()


def display_at(x: float, y: float, displays: list[DisplayGeometry] | None = None) -> DisplayGeometry | None:
    for d in displays or list_displays():
        if d.x <= x < d.x + d.width_pt and d.y <= y < d.y + d.height_pt:
            return d
    return None


def pick_display(index: int = 0) -> DisplayGeometry:
    """index 0 = display under the cursor; 1..N = sorted list (main first)."""
    displays = list_displays()
    if not displays:
        raise RuntimeError("no active display: the screen is asleep or locked, wake it and retry")
    if index > 0:
        return displays[min(index, len(displays)) - 1]
    x, y = cursor_position()
    return display_at(x, y, displays) or displays[0]
