"""Security regressions for the Linux Edition: the Python brain must fail
closed on Linux. It has no input backend and no input monitor there, so it
can never act on its own; acting goes through the freefall-linux client,
which keeps Dry-run as default and needs Drive consent.

Every check patches `sys.platform`, so these run on any OS.
"""

from __future__ import annotations

import importlib
import sys

import pytest

from freefall.act import backend as act_backend
from freefall.act import interrupt
from freefall.safety.killswitch import KillSwitch


@pytest.fixture
def on_linux(monkeypatch):
    monkeypatch.setattr(sys, "platform", "linux")


def test_the_brain_has_no_live_input_backend_on_linux(on_linux):
    with pytest.raises(RuntimeError, match="freefall-linux client"):
        act_backend.live_backend()


def test_the_input_monitor_reports_itself_off_on_linux(on_linux):
    # An off monitor means no Esc x2 and no takeover, so `run --live`
    # refuses to start (see cli: "refusing --live without the input monitor").
    mon = interrupt.UserInputMonitor(KillSwitch()).start()
    try:
        assert mon.error and "Linux" in mon.error
    finally:
        mon.stop()


def test_the_live_prompt_names_the_linux_machine_and_ctrl(monkeypatch):
    # The voice agent's key names must match the machine: a "cmd" chord on
    # Linux is the Super key and would open the launcher instead.
    from freefall.live import agent

    monkeypatch.setattr(sys, "platform", "linux")
    try:
        linux = importlib.reload(agent)
        assert "Linux computer" in linux.LIVE_PROMPT
        assert "press ctrl+a" in linux.LIVE_PROMPT
        assert "press cmd+a" not in linux.LIVE_PROMPT
    finally:
        monkeypatch.undo()
        importlib.reload(agent)
