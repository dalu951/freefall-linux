"""Learned runs (macros.py): kept when they worked, played back next time."""

import asyncio
import json

import pytest

from freefall.act.executor import ExecResult
from freefall.decide.fake import FakeDecider
from freefall.elements import ElementStore, parse_table
from freefall.macros import Macros, filled, parts, portable, screen_state, task_key, template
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


# ---------------------------------------------------- answering a dialog
ASK = "Really? It cannot be undone."


class Asks:
    """An app whose first press opens a dialog; the second answers it."""

    def __init__(self, brain, dialog=ASK):
        self.brain, self.dialog, self.seq, self.ran = brain, dialog, 0, []
        self.store = brain.elements = ElementStore()
        brain.executor.execute = self.execute
        self.show("0")

    async def execute(self, cmd, frame):
        if cmd.verb not in ("done", "say"):
            self.ran.append(cmd.as_written)
            asyncio.get_running_loop().call_later(0.05, self.show, *[("0", self.dialog), ("19",)][len(self.ran) - 1])
        return ExecResult(cmd, posted_t=self.brain.clock.now())

    def show(self, text, dialog=None):
        f = self.brain.ring.push(
            Frame(b"\xff\xd8" + f"{text}{dialog}".encode(), 1280, 831, self.brain.clock.now(), display=DISPLAY)
        )
        rows = [label(text), dict(n=2, role="AXButton", title="=", x=4, y=60, w=80, h=14)]
        if dialog:
            rows = [dict(n=1, role="AXButton", title="OK", dialog=dialog, x=4, y=60, w=80, h=14)]
        self.store.put(parse_table(dict(table=f"t{f.seq}", frame_seq=f.seq, frame=[1280, 831], elements=rows)))


def ask_run(tmp_path, script, dialog=ASK, decider=None, **cfg):
    decider = decider or FakeDecider({"risk": 0, "step_done": 0.95})
    brain, provider, _, _ = make(script, decider, dry_run=False)
    for k, v in cfg.items():
        setattr(brain.cfg, k, v)
    brain.macros, brain.macro_scope = Macros(tmp_path / "macros.jsonl"), "s"
    app = Asks(brain, dialog)
    return asyncio.run(brain.run("add it up")), provider, app


def test_a_known_dialog_is_answered_without_the_model(tmp_path):
    result, _, app = ask_run(tmp_path, ['press "="\n', 'press "OK"\n', 'done "ok"\n'])
    assert result.status == "done" and app.ran == ['press "="', 'press "OK"']
    m = Macros(tmp_path / "macros.jsonl")
    assert list(m.answers("add it up", "s")) == [1] and ASK not in (tmp_path / "macros.jsonl").read_text()
    result, provider, app = ask_run(tmp_path, ['done "ok"\n'])
    assert result.status == "done" and app.ran == ['press "="', 'press "OK"']
    # Overlapped with the judge at most, never before the dialog was answered.
    assert all('press "OK" (ok)' in c["messages"][1].content for c in provider.calls)


def test_another_dialog_is_never_answered_by_a_learned_run(tmp_path, monkeypatch):
    monkeypatch.setattr("freefall.brain.loop.MACRO_DIALOG_WAIT_S", 0.2)
    ask_run(tmp_path, ['press "="\n', 'press "OK"\n', 'done "ok"\n'])
    _, provider, app = ask_run(tmp_path, ['say "what now"\ndone "no"\n'], dialog="Delete everything?")
    assert app.ran == ['press "="'] and provider.calls


def test_a_damaged_dialog_entry_drops_the_run(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    assert m.learn("a", "s", ['press "="', 'press "OK"'], asks={1: "h"})
    assert Macros(m.path).answers("a", "s") == {1: "h"}
    assert parts(['press "="', 'press "OK"', 'press "x"'], {1: "h"}) == [['press "="'], ['press "OK"'], ['press "x"']]
    row = json.loads(m.path.read_text())
    for bad in ({"7": "h"}, {"x": "h"}, {"1": 3}, [1]):
        m.path.write_text(json.dumps(row | {"asks": bad}) + "\n")
        assert Macros(m.path).get("a", "s") is None


def test_a_press_by_number_is_learned_by_name(tmp_path):
    result, _, _ = ask_run(tmp_path, ['press "="\n', "press #1\n", 'done "ok"\n'])
    assert result.status == "done"
    assert Macros(tmp_path / "macros.jsonl").get("add it up", "s") == ['press "="', 'press "OK"']


def test_the_predicted_result_after_a_dialog_ends_the_task_without_the_judge(tmp_path):
    decider = FakeDecider({"risk": 0, "step_done": 0.95})
    script = ['press "="\nexpect "19"\n', 'press "OK"\nexpect "19"\n', 'done "ok"\n']
    result, provider, app = ask_run(tmp_path, script, decider=decider)
    assert result.status == "done" and "19" in result.summary and app.ran == ['press "="', 'press "OK"']
    assert len(provider.calls) == 2 and not any("step_done" in c["questions"] for c in decider.calls)


def test_the_buttons_of_a_dialog_are_checked_once_and_ahead(tmp_path):
    decider = FakeDecider({"risk": 0, "step_done": 0.95})
    ask_run(tmp_path, ['press "="\n', 'press "OK"\n', 'done "ok"\n'], decider=decider, text_first=True)
    asked = [c["text"] for c in decider.calls if c["questions"] == ["risk"] and 'button "OK" in dialog' in c["text"]]
    assert len(asked) == 1


def test_a_risky_answer_asked_ahead_still_asks_the_user(tmp_path):
    from freefall.commands import parse_line
    from freefall.safety.gate import SafetyGate

    decider = FakeDecider({"risk": 3})
    gate = SafetyGate(decider)
    table = parse_table(TABLE | dict(elements=[dict(n=1, role="AXButton", title="OK", dialog=ASK, x=4, y=4, w=9, h=9)]))
    cmd = parse_line('press "OK"', width=1280, height=831, elements=table)

    async def go():
        gate.ask_ahead([cmd], None, "Task: a")
        same = await gate.assess(cmd, None, "Task: a")
        calls = len(decider.calls)
        other = await gate.assess(cmd, None, "Task: b")
        return same, calls, other, len(decider.calls)

    same, calls, other, after = asyncio.run(go())
    assert same.action == other.action == "confirm" and (calls, after) == (1, 2)


def test_a_learned_dialog_is_checked_before_it_opens(tmp_path):
    path, apps, risks = tmp_path / "macros.jsonl", [], []

    class Decider(FakeDecider):
        async def decide(self, questions, *, text="", **kw):
            if questions[0].name == "risk":
                risks.append((len(apps), len(apps[-1].ran), "in dialog" in text))
            return await super().decide(questions, text=text, **kw)

    for _ in range(2):
        decider = Decider({"risk": 0, "step_done": 0.95})
        brain, _, _, _ = make(['press "="\n', 'press "OK"\n', 'done "ok"\n'], decider, dry_run=False)
        brain.macros, brain.macro_scope = Macros(path), "s"  # as the server does for each task
        apps.append(Asks(brain))
        asyncio.run(brain.run("add it up"))
        assert apps[-1].ran == ['press "="', 'press "OK"']
    # Once per run: with the dialog open the first time, before any press the second.
    assert risks == [(1, 1, True), (2, 0, True)]
    assert ASK not in path.read_text()


def test_a_try_that_went_wrong_is_not_learned(tmp_path):
    brain, _, _, _ = make("", dry_run=False)

    def kept(names, turns, missed, answers=(), task="add 8 and 5"):
        lines = [f'press "{n}"' for n in names]
        brain.task, brain._turn_starts, brain._missed_in = task, turns, set(missed)
        brain.confirmed, brain._ask_of = lines, dict.fromkeys(answers, "h")
        return "".join(names[i] for i, _ in brain._without_detours(list(enumerate(lines))))

    twice = "8+5=C8+5="
    assert kept(twice, [0, 4], [0]) == "C8+5="
    assert kept("o" + twice, [0, 1, 5], [1]) == "oC8+5="  # what came before stays
    assert kept(twice, [0, 4], []) == twice  # the first one worked: both were meant
    assert kept("8+5=C8+", [0, 4], [0]) == "8+5=C8+"  # the second was not all of it
    assert kept(twice, [0, 4], [0], task="add them") == twice
    # Each try had its dialog (k): the wrong try goes with its answer.
    assert kept("8+5=kC8+5=k", [0, 4, 5, 10], [0, 1, 2], answers=[4, 10]) == "C8+5=k"
    assert kept("8+5=k", [0, 4], [0], answers=[4]) == "8+5=k"
    assert kept("8+5=xC8+5=", [0, 4, 5], [0]) == "8+5=xC8+5="  # x answered no dialog


# ---------------------------------------------------- the same task with other numbers
def keys(names):
    return [f'press "{n}"' for n in names]


def test_a_task_with_other_numbers_is_done_like_two_learned_ones(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("add 12 and 7", "s", keys("C12+7="))
    assert m.alike("add 33 and 22", "s") is None  # one could be chance
    m.learn("add 19 and 12", "s", keys("C19+12="))
    assert m.alike("Add 33 and 22.", "s") == keys("C33+22=")
    assert m.alike("add 5 and 5", "s") == keys("C5+5=")
    assert m.alike("add 33 and 22", "other") is None and m.alike("subtract 33 and 22", "s") is None
    assert m.get("add 33 and 22", "s") is None


def test_only_two_that_were_done_the_same_way_count(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("take 5 from 12", "s", keys("12-5="))
    m.learn("take 12 from 30", "s", keys("12-30="))  # the other way round
    assert m.alike("take 1 from 2", "s") is None
    m.learn("take 7 from 90", "s", keys("90-7="))
    assert m.alike("take 1 from 24", "s") == keys("24-1=")
    # Of two ways the one that also clears.
    m.learn("take 8 from 9", "s", keys("C9-8="))
    m.learn("take 6 from 77", "s", keys("C77-6="))
    assert m.alike("take 1 from 24", "s") == keys("C24-1=")


def test_a_first_run_without_the_c_counts_for_the_way_with_it(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("add 1 and 2", "s", ['press "1"', 'press "+"', 'press "2"', 'press "="'])
    m.learn("add 3 and 4", "s", ['press "C"', 'press "3"', 'press "+"', 'press "4"', 'press "="'])
    assert m.alike("add 5 and 6", "s") == ['press "C"', 'press "5"', 'press "+"', 'press "6"', 'press "="']


def test_a_dialog_or_a_spoken_answer_is_no_pattern(tmp_path):
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("pay 12", "s", [*keys("12"), 'press "OK"'], asks={2: "h"})
    m.learn("pay 30", "s", [*keys("30"), 'press "OK"'], asks={2: "h"})
    m.learn("say 12", "s", keys("12"), spoken=True)
    m.learn("say 30", "s", keys("30"), spoken=True)
    assert m.alike("pay 99", "s") is None and m.alike("say 99", "s") is None


@pytest.mark.parametrize(
    "task, lines",
    [
        ("add 5 and 5", keys("5+5=")),  # which 5 is which?
        ("add 8 and 5", keys("8+")),  # not all of it
        ("add 8 and 5", keys("8+5+1=")),  # one of its own
        ("wait for 5", [*keys("5"), "wait 300"]),
        ("open it", keys("5")),
    ],
)
def test_lines_that_do_not_follow_the_numbers_are_no_pattern(task, lines):
    assert template(task, lines) is None


def test_numbers_in_typed_text_are_filled_in():
    form = template("set width 640 and height 48", ['type "640x48"', "press enter"])
    assert filled(form, ["12", "7"]) == ['type "12x7"', "press enter"]


def sum_run(tmp_path, reply, shown="55"):
    """`add 33 and 22` after two learned sums; (result, lines that ran, step_done questions, model calls)."""
    m = Macros(tmp_path / "macros.jsonl")
    m.learn("add 12 and 7", "s", ['type "12+7"'])
    m.learn("add 19 and 12", "s", ['type "19+12"'])
    decider = FakeDecider({"risk": 0, "step_done": 0.95})
    brain, provider, _, _ = make([reply, "press ctrl+z\n", 'done "ok"\n'], decider, dry_run=False, text_first=True)
    brain.macros, brain.macro_scope = m, "s"
    brain.elements, ran, seq = ElementStore(), [], iter(range(1, 99))

    def show(text):
        t = next(seq)
        f = brain.ring.push(Frame(b"\xff\xd8" + f"{t}".encode(), 1280, 831, brain.clock.now(), display=DISPLAY))
        rows = [label(text), *(label(f"row {i}", i) for i in range(2, 5))]
        brain.elements.put(parse_table(dict(table=f"t{f.seq}", frame_seq=f.seq, frame=[1280, 831], elements=rows)))

    async def execute(cmd, frame):
        if cmd.verb != "done":
            ran.append(cmd.as_written)
            asyncio.get_running_loop().call_later(0.05, show, shown)
        return ExecResult(cmd, posted_t=brain.clock.now())

    brain.executor.execute = execute
    show("0")
    result = asyncio.run(brain.run("add 33 and 22"))
    return result, ran, sum("step_done" in c["questions"] for c in decider.calls), len(provider.calls)


def test_a_new_sum_is_typed_at_once_and_proven_by_what_the_model_expects(tmp_path):
    result, ran, judged, calls = sum_run(tmp_path, 'type "33+22"\nexpect "55"\n')
    assert result.status == "done" and "55" in result.summary and ran == ['type "33+22"']
    assert (judged, calls) == (0, 1)
    assert Macros(tmp_path / "macros.jsonl").get("add 33 and 22", "s") == ['type "33+22"']


@pytest.mark.parametrize(
    "reply, shown",
    [
        ('type "33-22"\nexpect "55"\n', "55"),  # the model would have done something else
        ('type "33+22"\nexpect "55"\n', "54"),
        ("", "55"),
    ],
)
def test_without_that_proof_the_judge_looks(tmp_path, reply, shown):
    _, ran, judged, _ = sum_run(tmp_path, reply, shown)
    assert ran[0] == 'type "33+22"' and 'type "33-22"' not in ran and judged
