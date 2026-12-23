"""Learned runs (macros.py): kept when they worked, played back next time."""

import asyncio
import json

import pytest

from freefall.decide.fake import FakeDecider
from freefall.elements import ElementStore, parse_table
from freefall.macros import Macros, portable, screen_state, task_key
from freefall.types import Frame

from test_brain import DISPLAY, make


def test_only_lines_that_mean_the_same_next_time_are_kept(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    assert m.learn("Rechne 12 plus 7!", "background:calc", ['press "C"', 'press "1"', "press ctrl+a", 'type "x"'])
    assert not m.learn("klick", "s", ["click 10 20"])
    assert not m.learn("drück", "s", ["press #3"])
    assert not portable([])
    again = Macros(tmp_path / "macros.jsonl")
    assert again.get("rechne  12 plus 7", "background:calc") == ['press "C"', 'press "1"', "press ctrl+a", 'type "x"']
    assert again.get("rechne 12 plus 7", "background:other") is None
    assert (tmp_path / "macros.jsonl").stat().st_mode & 0o777 == 0o600


def test_a_hand_edited_file_with_unsafe_lines_is_ignored(tmp_path):
    rows = [
        {"key": task_key("a", "s"), "lines": ["click 1 2"]},
        {"key": task_key("b", "s"), "lines": ['press "OK"']},
    ]
    (tmp_path / "macros.jsonl").write_text("\n".join(json.dumps(r) for r in rows) + "\nnot json\n")
    m = Macros(tmp_path / "macros.jsonl")
    assert m.get("a", "s") is None and m.get("b", "s") == ['press "OK"']


def test_a_learned_task_plays_back_without_the_model_then_the_model_finishes(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("say hi", "s", ["press ctrl+a"])
    brain, provider, backend, _ = make('done "ok"\n', dry_run=False)
    brain.macros, brain.macro_scope = m, "s"
    asyncio.run(brain.run("Say hi"))
    # Turn 1 came from the macro: the model's first call is the second turn.
    assert len(provider.calls) == 1 and "press ctrl+a (ok" in provider.calls[0]["messages"][1].content


def test_a_run_that_worked_is_learned(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    brain, _, _, _ = make('press ctrl+a\ndone "ok"\n', dry_run=False)
    brain.macros, brain.macro_scope = m, "s"
    result = asyncio.run(brain.run("select all"))
    assert result.status == "done"
    assert Macros(tmp_path / "macros.jsonl").get("select all", "s") == ["press ctrl+a"]


# ---------------------------------------------------- finishing without the model
def label(value, n=1):
    return dict(n=n, role="AXStaticText", value=value, x=4, y=4 + 20 * n, w=80, h=14)


class Screen:
    """One app window whose texts change when a key arrives."""

    def __init__(self, brain, backend, before, after):
        self.brain, self.after, self.seq = brain, after, 0
        self.store = brain.elements = ElementStore()
        self.show(before)
        post = backend.post

        def posted(event):
            post(event)
            if event.kind == "key_down" and event.key == "a":
                self.show(self.after)

        backend.post = posted

    def show(self, texts):
        b = self.brain
        f = b.ring.push(Frame(b"\xff\xd8" + repr(texts).encode(), 1280, 831, b.clock.now(), display=DISPLAY))
        els = [label(t, n) for n, t in enumerate(texts, 1)]
        self.store.put(parse_table(dict(table=f"t{f.seq}", frame_seq=f.seq, frame=[1280, 831], elements=els)))


def play(macros, script, before, after, p=0.9):
    """One run of the same task; (result, number of model calls)."""
    brain, provider, backend, _ = make(script, FakeDecider({"risk": 0, "step_done": p}), dry_run=False)
    brain.macros, brain.macro_scope = macros, "s"
    Screen(brain, backend, before, after)
    result = asyncio.run(brain.run("add it up"))
    assert result.status == "done"
    return result, len(provider.calls)


FIRST = 'press ctrl+a\ndone "ok"\n'
DONE = 'done "ok"\n'


def twice(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    assert play(m, FIRST, ["0"], ["19"])[1] == 1
    assert play(m, DONE, ["0"], ["19"])[1] == 1  # played back, judged by the model
    return Macros(tmp_path / "macros.jsonl")  # as after a restart


def test_a_result_judged_good_twice_finishes_the_next_playback_without_the_model(tmp_path):
    m = twice(tmp_path)
    result, calls = play(m, DONE, ["0"], ["19"])
    assert calls == 0 and "learned steps" in result.summary
    assert play(m, DONE, ["0"], ["19"])[1] == 0
    # Only hashes of what the screen said are kept.
    row = json.loads((tmp_path / "macros.jsonl").read_text())
    assert row["seen"] == 2 and all(len(h) == 24 for h in row["result"])


@pytest.mark.parametrize(
    "before, after",
    [
        (["0"], ["18"]),  # another result
        (["0"], ["19", "Could not save"]),  # the result, and something new next to it
        (["19"], ["19", "x"]),  # the result was there before anything ran
        ([], ["7"]),
    ],
)
def test_any_other_screen_goes_back_to_the_model(tmp_path, before, after):
    m = twice(tmp_path)
    assert play(m, DONE, before, after)[1] == 1


def test_a_different_result_starts_counting_again(tmp_path):
    m = twice(tmp_path)
    assert play(m, DONE, ["0"], ["18"])[1] == 1
    assert play(m, DONE, ["0"], ["19"])[1] == 1
    assert play(m, DONE, ["0"], ["19"])[1] == 1
    assert play(m, DONE, ["0"], ["19"])[1] == 0


def test_a_spoken_answer_is_never_skipped(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    play(m, 'press ctrl+a\nsay "It is 19"\ndone "ok"\n', ["0"], ["19"])
    for _ in range(3):
        m = Macros(tmp_path / "macros.jsonl")
        result, calls = play(m, 'say "It is 19"\ndone "ok"\n', ["0"], ["19"])
        # Nor by step_done, which only judges the screen.
        assert calls == 1 and result.summary == "ok"
    assert not m.results


def test_an_unreadable_or_cut_table_says_nothing():
    els = [label("a"), dict(n=2, role="AXButton", title="Send", x=4, y=60, w=30, h=16)]
    data = dict(table="t", frame_seq=1, frame=[128, 96], elements=els)
    assert len(screen_state(parse_table(data))) == 1  # a button's name is an offer, not a result
    assert screen_state(None) is None
    assert screen_state(parse_table(data | {"truncated": True})) is None


def test_a_damaged_result_is_dropped_but_the_steps_stay(tmp_path):
    row = {"key": task_key("a", "s"), "lines": ['press "OK"'], "result": [1], "seen": 9}
    (tmp_path / "macros.jsonl").write_text(json.dumps(row) + "\n")
    m = Macros(tmp_path / "macros.jsonl")
    assert m.get("a", "s") and not m.finished("a", "s", frozenset(), frozenset())
