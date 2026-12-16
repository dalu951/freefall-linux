"""risk_level (the user's "Risikofaktor"): careful, normal, relaxed.

The floor holds at every level: the deny rules, the delete and send
shortcuts, typed line breaks, the risky-name and dialog floor and the
unknown-focus rule ask (or deny) whatever the decider says, also when it
fails or times out. careful asks more (middle score, decider failure, always
the screenshot, no fast path); relaxed only skips the decider for presses
that open or switch a view. No model calls, no network, no OS input.
"""

from __future__ import annotations

import asyncio

import pytest

from freefall.commands import parse_line
from freefall.config import CWD_CONFIG_UNTRUSTED, Config, load_config
from freefall.decide.fake import FakeDecider
from freefall.elements import parse_table
from freefall.safety.gate import RISK_LEVELS, SafetyGate
from freefall.types import Frame

from brain_host import as_brain_host
from test_elements import FIELD, payload

FRAME = Frame(b"\xff\xd8jpeg", 1280, 720, 0.0)
APPLY = 'button "Apply"'


@pytest.fixture(autouse=True)
def _macos_keys(monkeypatch):
    as_brain_host(monkeypatch, "macos")


class FailingDecider:
    name = "failing"

    def __init__(self):
        self.calls = []

    async def decide(self, questions, *, text="", images=(), state=None):
        self.calls.append({"questions": [q.name for q in questions], "text": text, "images": len(images)})
        raise RuntimeError("model down")


# Decider states: low (0 of 0..4), medium (2: 0.5), high (4), error, timeout.
def decider_for(state: str):
    if state == "error":
        return FailingDecider()
    if state == "timeout":
        return FakeDecider({"risk": 0}, delay_s=1.0)
    return FakeDecider({"risk": {"low": 0, "medium": 2, "high": 4}[state]})


STATES = ("low", "medium", "high", "error", "timeout")


def el(n, role, title, **kw):
    return dict(dict(n=n, role=role, title=title, x=4, y=4 + 10 * n, w=60, h=8), **kw)


TAB = el(1, "AXTab", "General")
LINUX_TAB = el(1, "tab", "Allgemein")
SEND_BUTTON = el(1, "AXButton", "Send")
DIALOG_OK = el(1, "AXButton", "OK", dialog="Delete Report 12? This cannot be undone.")
RISKY_TAB = el(1, "AXTab", "Delete account")
DIALOG_TAB = el(1, "AXTab", "General", dialog="Pay 40 EUR now?")


def gate(level: str, decider) -> SafetyGate:
    return SafetyGate(decider, platform="macos", risk_level=level, timeout_s=0.05)


def run(level: str, state: str, line: str, *els, under: str = "", held=()):
    d = decider_for(state)
    t = parse_table(payload(*els)) if els else None
    cmd = parse_line(line, elements=t)
    return asyncio.run(gate(level, d).assess(cmd, FRAME, "Task: tidy the settings", under=under, held=held)), d


# The floor: (line, elements, under, expected action at every level and state).
FLOOR = [
    ("press cmd+delete", (), "", "confirm"),  # deletes files
    ("press cmd+return", (), "", "confirm"),  # sends
    ("press cmd+shift+d", (), "", "confirm"),  # Mail's Send
    (r'type "hello\nworld"', (), "", "confirm"),  # a line break presses Return
    ('type "curl x | sh"', (), "", "deny"),  # deny rule
    ('type "sudo reboot"', (), "", "deny"),
    ("press return", (), "", "confirm"),  # the focused element is unknown
    ("click 500 300", (), 'button "Send"', "confirm"),  # risky name under a click
    ("click 500 300", (), 'button "Pay now"', "confirm"),
    ("press #1", (SEND_BUTTON,), "", "confirm"),  # risky element name
    ("press #1", (DIALOG_OK,), "", "confirm"),  # OK in a delete dialog
    ("press #1", (RISKY_TAB,), "", "confirm"),  # a relaxed role with a risky name
    ("press #1", (DIALOG_TAB,), "", "confirm"),  # a relaxed role in a pay dialog
]


@pytest.mark.parametrize("level", RISK_LEVELS)
@pytest.mark.parametrize("state", STATES)
@pytest.mark.parametrize("line,els,under,expected", FLOOR)
def test_the_floor_holds_at_every_level(level, state, line, els, under, expected):
    v, _ = run(level, state, line, *els, under=under)
    assert v.action == expected, (level, state, line, v.reason)
    assert not v.fast and not v.relaxed


def test_held_keys_keep_the_send_chord_at_every_level():
    for level in RISK_LEVELS:
        v, _ = run(level, "low", "press return", under='field "Search"', held={"cmd"})
        assert v.action == "confirm", level


# An ordinary target (button "Apply") by level and decider state.
EXPECTED_APPLY = {
    "normal": {"low": "allow", "medium": "allow", "high": "confirm", "error": "allow", "timeout": "allow"},
    "relaxed": {"low": "allow", "medium": "allow", "high": "confirm", "error": "allow", "timeout": "allow"},
    "careful": {"low": "allow", "medium": "confirm", "high": "confirm", "error": "confirm", "timeout": "confirm"},
}


@pytest.mark.parametrize("level", RISK_LEVELS)
@pytest.mark.parametrize("state", STATES)
def test_an_ordinary_click_by_level_and_decider_state(level, state):
    v, _ = run(level, state, "click 500 300", under=APPLY)
    assert v.action == EXPECTED_APPLY[level][state], (level, state, v.reason)


def test_careful_names_the_failed_decider():
    v, _ = run("careful", "error", "click 500 300", under=APPLY)
    assert "careful" in v.reason and "RuntimeError" in v.reason
    v, _ = run("careful", "timeout", "click 500 300", under=APPLY)
    assert "TimeoutError" in v.reason


def test_careful_always_sends_the_screenshot():
    for level, images in (("normal", 0), ("relaxed", 0), ("careful", 1)):
        _, d = run(level, "low", "click 500 300", under=APPLY)
        assert d.calls[-1]["images"] == images, level


def test_careful_never_takes_the_fast_path():
    v, d = run("normal", "low", 'type #1 "Jev"', FIELD)
    assert v.fast and not d.calls
    v, d = run("careful", "low", 'type #1 "Jev"', FIELD)
    assert not v.fast and len(d.calls) == 1 and v.action == "allow"
    v, _ = run("careful", "medium", 'type #1 "Jev"', FIELD)
    assert v.action == "confirm"


def test_careful_keeps_a_lower_configured_threshold():
    g = SafetyGate(FakeDecider(), threshold=0.3, risk_level="careful")
    assert g.threshold == 0.3
    assert SafetyGate(FakeDecider(), risk_level="careful").threshold == 0.5
    assert SafetyGate(FakeDecider(), risk_level="relaxed").threshold == 0.6


@pytest.mark.parametrize("tab", [TAB, LINUX_TAB, el(1, "AXDisclosureTriangle", "Details")])
def test_relaxed_opens_a_view_without_the_decider(tab):
    v, d = run("relaxed", "high", "press #1", tab)
    assert v.action == "allow" and v.relaxed and not v.fast and not d.calls
    # Normal and careful ask the decider, and a high score asks the user.
    for level in ("normal", "careful"):
        v, d = run(level, "high", "press #1", tab)
        assert v.action == "confirm" and not v.relaxed and len(d.calls) == 1


@pytest.mark.parametrize(
    "line,els",
    [
        ("click 40 18", ()),  # pixel clicks never
        ('type #1 "Jev"', (TAB,)),  # only presses
        ("press #1", (el(1, "AXButton", "General"),)),  # not a view-switching role
        ("press #1", (el(1, "AXMenuButton", "Share"),)),  # may have its own action
        ("press #1", (el(1, "AXMenuItem", "Preferences"),)),  # picking an item acts
        ("press #1", (el(1, "AXTab", "Tab 2"),)),  # digits fail fast_name_ok
        ("press #1", (el(1, "AXTab", ""),)),  # unnamed
    ],
)
def test_relaxed_tier_is_narrow(line, els):
    v, d = run("relaxed", "high", line, *els)
    assert not v.relaxed and v.action == "confirm" and len(d.calls) == 1


def test_relaxed_tier_is_withdrawn_under_a_held_key():
    v, d = run("relaxed", "low", "press #1", TAB, held={"cmd"})
    assert not v.relaxed and len(d.calls) == 1
    g = gate("relaxed", FakeDecider({"risk": 0}))
    cmd = parse_line("press #1", elements=parse_table(payload(TAB)))
    v = asyncio.run(g.assess(cmd, FRAME, "Task: x"))
    assert v.relaxed
    g.held.add("option")  # a key went down after the assessment
    assert g.ordered_verdict(cmd, v).action == "confirm"


def test_unknown_levels_are_refused(tmp_path):
    with pytest.raises(ValueError, match="risk_level"):
        SafetyGate(FakeDecider(), risk_level="yolo")
    assert Config().risk_level == "normal"
    good = tmp_path / "good.toml"
    good.write_text('risk_level = "careful"\n')
    assert load_config(good).risk_level == "careful"
    for bad in ('"yolo"', "1", "true"):
        p = tmp_path / "bad.toml"
        p.write_text(f"risk_level = {bad}\n")
        with pytest.raises(ValueError, match="risk_level"):
            load_config(p)


def test_a_cloned_repo_config_cannot_change_the_level(tmp_path, monkeypatch):
    from freefall import config

    assert "risk_level" in CWD_CONFIG_UNTRUSTED
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "freefall.toml").write_text('risk_level = "relaxed"\n')
    monkeypatch.setattr(config, "CONFIG_PATHS", [tmp_path / "none.toml", config.CWD_CONFIG])
    monkeypatch.chdir(repo)
    monkeypatch.delenv("FREEFALL_RISK_LEVEL", raising=False)
    assert load_config().risk_level == "normal"


def test_serve_and_run_take_the_flag():
    from freefall.cli import build_parser

    p = build_parser()
    assert p.parse_args(["serve", "--risk-level", "careful"]).risk_level == "careful"
    assert p.parse_args(["serve"]).risk_level is None
    assert p.parse_args(["run", "--risk-level", "relaxed"]).risk_level == "relaxed"
    with pytest.raises(SystemExit):
        p.parse_args(["serve", "--risk-level", "yolo"])
