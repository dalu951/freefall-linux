"""Learned runs (macros.py): kept when they worked, played back next time."""

import asyncio
import json

import pytest

from freefall.act.executor import ExecResult
from freefall.decide.fake import FakeDecider
from freefall.elements import ElementStore, parse_table
from freefall.macros import Macros, parts, portable, screen_state, task_key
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
TABLE = dict(table="t", frame_seq=1, frame=[1280, 831])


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


def test_the_same_result_already_on_screen_is_judged_without_waiting(tmp_path):
    m = twice(tmp_path)
    shown = frozenset(screen_state(parse_table(TABLE | {"elements": [label("19")]})))
    assert m.stands("add it up", "s", shown, shown)
    assert not m.finished("add it up", "s", shown, shown)  # it proves nothing by itself
    assert not m.stands("add it up", "s", shown, shown | {"more"})
    assert not m.stands("add it up", "s", frozenset({"x"}), frozenset({"x"}))
    assert not m.stands("another task", "s", shown, shown) and not m.stands("add it up", "s", None, None)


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


# ------------------------------------------------- runs that open an app first
def button(name, n=1):
    return dict(n=n, role="AXButton", title=name, x=4, y=4 + 20 * n, w=30, h=14)


def play_open(macros, script, app, wait=0.0, after_open=None):
    """`add it up` with an `open` line first. app: the elements of the opened
    app, shown `wait` seconds after the open; pressing 7 shows its result."""
    brain, provider, backend, _ = make(script, FakeDecider({"risk": 0, "step_done": 0.9}), dry_run=False)
    brain.macros, brain.macro_scope = macros, "s"
    screen = Screen(brain, backend, ["desk"], [])
    ran = []

    def show(els):
        b = brain
        f = b.ring.push(Frame(b"\xff\xd8" + repr(els).encode(), 1280, 831, b.clock.now(), display=DISPLAY))
        data = dict(table=f"t{f.seq}", frame_seq=f.seq, frame=[1280, 831], elements=els)
        screen.store.put(parse_table(data))

    async def execute(cmd, frame):
        if cmd.verb != "done":
            ran.append(cmd.as_written)
        posted = brain.clock.now()
        if cmd.verb == "open":
            if after_open is not None:
                after_open(brain)
            show([button("Loading")])
            asyncio.get_running_loop().call_later(wait, show, app)
        elif cmd.verb == "el_press":
            show([*app, label("7", 9)])
        return ExecResult(cmd, posted_t=posted)

    brain.executor.execute = execute
    result = asyncio.run(brain.run("add it up"))
    return result, len(provider.calls), ran


OPEN_RUN = ['open "Calc"\n', 'press "7"\ndone "ok"\n']
STEPS = ['open "Calc"', 'press "7"']


def test_lines_after_an_open_are_a_part_of_their_own():
    assert parts(STEPS) == [STEPS[:1], STEPS[1:]]
    assert parts(['press "a"', *STEPS, "press enter"]) == [['press "a"', STEPS[0]], [STEPS[1], "press enter"]]
    assert parts(STEPS[:1]) == [STEPS[:1]]


def test_a_run_that_opens_an_app_plays_back_whole(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    assert play_open(m, OPEN_RUN, [button("7")])[1] == 2
    # Played back: the model only judges the end, and later not even that.
    _, calls, ran = play_open(m, DONE, [button("7")], wait=0.3)  # the app takes a moment
    assert (calls, ran) == (1, STEPS)
    result, calls, ran = play_open(m, DONE, [button("7")], wait=0.3)
    assert (result.status, calls, ran) == ("done", 0, STEPS)


def test_the_model_takes_over_when_the_opened_app_looks_different(tmp_path, monkeypatch):
    monkeypatch.setattr("freefall.brain.loop.MACRO_OPEN_WAIT_S", 0.2)
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("add it up", "s", STEPS)
    _, calls, ran = play_open(m, DONE, [button("8")])
    assert calls == 1 and ran == STEPS[:1]


def test_an_interrupt_ends_the_playback(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("add it up", "s", STEPS)
    _, calls, ran = play_open(m, DONE, [button("7")], after_open=lambda b: b.interrupt("user input"))
    assert calls == 1 and ran == STEPS[:1]


def test_a_result_the_model_predicted_is_trusted_after_one_run(tmp_path):
    m = Macros(tmp_path / "m.jsonl")
    before, now = frozenset({"0"}), frozenset({"19"})
    m.learn("add", "s", ['press "="'], now - before)
    assert not m.finished("add", "s", before, now)
    m.learn("sum", "s", ['press "="'], now - before, proven=True)
    assert m.finished("sum", "s", before, now) and not m.finished("sum", "s", before, frozenset({"20"}))
