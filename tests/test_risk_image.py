"""risk_image: the decider gets the screenshot only when the target is unknown.

A named element from the client's accessibility table (`button "Apply"`) is
enough to judge a click on it, so the risk question goes out as text, which
skips the image prefill on a vision model. Space and Return press whatever has
focus, and a pixel click on nothing known says nothing about its target: those
keep the screenshot. The risky-name floor still asks whatever the score.
"""

from __future__ import annotations

import asyncio

import pytest

from freefall.commands import parse_line
from freefall.config import Config, load_config
from freefall.decide.fake import FakeDecider
from freefall.safety.gate import SafetyGate
from freefall.types import Frame

FRAME = Frame(b"\xff\xd8jpeg", 1280, 720, 0.0)
APPLY = 'button "Apply"'


def images_sent(line: str, under: str = "", risk_image: str = "auto", score: float = 0.0) -> tuple[int, str]:
    decider = FakeDecider({"risk": score})
    gate = SafetyGate(decider, risk_image=risk_image)
    verdict = asyncio.run(gate.assess(parse_line(line), FRAME, "Task: apply the settings", under=under))
    return decider.calls[-1]["images"], verdict.action


def test_a_named_target_is_judged_from_text_alone():
    assert images_sent("click 500 300", under=APPLY) == (0, "allow")


def test_an_unknown_target_keeps_the_screenshot():
    assert images_sent("click 500 300") == (1, "allow")


@pytest.mark.parametrize("line", ["press return", "press space", "hold space"])
def test_keys_that_press_the_focus_keep_the_screenshot(line):
    assert images_sent(line, under=APPLY)[0] == 1


def test_always_sends_the_screenshot():
    assert images_sent("click 500 300", under=APPLY, risk_image="always")[0] == 1


def test_the_risky_name_floor_still_asks_without_the_image():
    images, action = images_sent("click 500 300", under='button "Delete selected"', score=0.0)
    assert (images, action) == (0, "confirm")


def test_a_high_score_from_text_still_asks():
    assert images_sent("click 500 300", under=APPLY, score=4.0) == (0, "confirm")


def test_unknown_values_are_refused():
    with pytest.raises(ValueError, match="risk_image"):
        SafetyGate(FakeDecider(), risk_image="never")


def test_config_default_and_check(tmp_path):
    assert Config().risk_image == "auto"
    good = tmp_path / "good.toml"
    good.write_text('risk_image = "always"\n')
    assert load_config(good).risk_image == "always"
    bad = tmp_path / "bad.toml"
    bad.write_text('risk_image = "never"\n')
    with pytest.raises((ValueError, SystemExit), match="risk_image"):
        load_config(bad)
