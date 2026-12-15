"""Choose the OS input backend: dry-run records events, live posts them."""

from __future__ import annotations

import sys

from .quartz import DryRunBackend


LINUX_LIVE = (
    "This brain cannot press keys or move the mouse on Linux by itself. Use the freefall-linux client "
    "(clients/linux, or the Freefall Linux AppImage): it drives input through the desktop portal on "
    "Wayland or XTest on X11, after you agree to Drive mode."
)


def live_backend():
    if sys.platform.startswith("linux"):
        raise RuntimeError(LINUX_LIVE)
    if sys.platform == "win32":
        from .windows import WindowsBackend

        return WindowsBackend()
    from .quartz import QuartzBackend

    return QuartzBackend()


def make_input_backend(live: bool):
    return live_backend() if live else DryRunBackend()
