"""An app that reacts after the next turn was asked for (brain/loop.py)."""

import asyncio

import pytest

from freefall.act.executor import ExecResult
from freefall.decide.fake import FakeDecider
from freefall.elements import ElementStore, parse_table
from freefall.types import Frame

from test_brain import DISPLAY, make

PLAN_S = 0.3
SUM = "press ctrl+a\n"
DONE = 'done "ok"\n'


class Judge(FakeDecider):
    """Done only when the text it is given shows the result."""

    sure = 0.95

    async def decide(self, questions, *, text="", images=(), state=None):
        self.answers["step_done"] = self.sure if '"19"' in text else 0.05
        return await super().decide(questions, text=text, images=images, state=state)


def asked(decider) -> bool:
    return any("step_done" in call["questions"] for call in decider.calls)


def run(script, after, table_late=0.0, sure=0.95, task="add it up", dialog=None, **cfg):
    """after: (seconds after the key, text shown). Returns (result, provider, decider, keys that ran)."""
    brain, provider, _, decider = make(script, Judge({"risk": 0}), dry_run=False, max_turns=2)
    for k, v in cfg.items():
        setattr(brain.cfg, k, v)
    provider.first_token_s, decider.sure = PLAN_S, sure
    decider.delay_s = 0.1
    store = brain.elements = ElementStore()
    ran = []

    def show(text):
        f = brain.ring.push(Frame(b"\xff\xd8" + text.encode(), 1280, 831, brain.clock.now(), display=DISPLAY))
        els = [dict(n=1, role="AXStaticText", value=text, x=4, y=4, w=80, h=14)]
        if dialog and ran:
            els.append(dict(n=2, role="AXButton", title="OK", dialog=dialog, x=4, y=40, w=80, h=14))
        table = parse_table(dict(table=f"t{f.seq}", frame_seq=f.seq, frame=[1280, 831], elements=els))
        if table_late and ran:
            asyncio.get_running_loop().call_later(table_late, store.put, table)
        else:
            store.put(table)

    async def execute(cmd, frame):
        posted = brain.clock.now()
        if cmd.verb != "done":
            ran.append(cmd.as_written)
            for delay, text in after:
                asyncio.get_running_loop().call_later(delay, show, text)
        return ExecResult(cmd, posted_t=posted)

    brain.executor.execute = execute
    show("0")
    return asyncio.run(brain.run(task)), provider, decider, ran


def test_a_late_result_ends_the_task_without_acting_on_the_old_screen():
    # The model would press again on the screen without the result.
    script = [SUM, "press ctrl+b\n", "press ctrl+b\n"]
    result, provider, _, ran = run(script, [(0.02, "12+7"), (0.2, "19")])
    assert result.status == "done" and ran == ["press ctrl+a"]
    assert len(provider.calls) == 3  # the second was dropped, the third overtaken by the judge


@pytest.mark.parametrize("texts", [["10:41", "10:42"], ["a 0:07 / 3:15", "a 0:08 / 3:15"]])
def test_a_clock_is_no_reaction(texts):
    _, provider, _, _ = run([SUM, DONE], [(0.02, texts[0]), (0.2, texts[1])])
    assert len(provider.calls) == 2


def test_an_app_that_never_rests_plans_a_turn_again_only_once():
    after = [(0.02 + 0.07 * i, f"step {i}") for i in range(30)]
    result, provider, _, ran = run([SUM, DONE], after)
    assert len(provider.calls) == 3 and ran == ["press ctrl+a"] and result.turns == 2


def test_the_judge_reads_the_table_that_follows_its_frame():
    result, _, decider, _ = run([SUM, DONE], [(0.02, "19")], table_late=0.05)
    asked = [c["text"] for c in decider.calls if c["questions"] == ["step_done"]]
    assert result.status == "done" and len(asked) == 1 and '"19"' in asked[0]


EXPECT = SUM + 'expect "19"\n'


def test_the_predicted_result_on_screen_ends_the_task_without_asking():
    result, provider, decider, ran = run([EXPECT, DONE], [(0.02, "19")])
    assert result.status == "done" and "19" in result.summary and ran == ["press ctrl+a"]
    assert len(provider.calls) == 1 and not asked(decider)


def test_the_predicted_result_may_come_late():
    result, _, _, ran = run([EXPECT, "press ctrl+b\n", "press ctrl+b\n"], [(0.02, "12+7"), (0.2, "19")])
    assert result.status == "done" and ran == ["press ctrl+a"]


@pytest.mark.parametrize(
    "plan",
    [
        SUM + 'expect "1"\n',  # not what the app shows
        SUM + 'expect "0"\n',  # was there before
        'expect "19"\n' + SUM,  # not about the last line
        'type "19"\nexpect "19"\n',  # only what was typed
    ],
)
def test_other_predictions_leave_it_to_the_judge(plan):
    _, _, decider, _ = run([plan, DONE], [(0.02, "19")])
    assert asked(decider)


def test_naming_the_result_with_nothing_left_to_do_counts_as_done():
    # The judge, unsure at first, is asked again about the claim.
    result, provider, decider, ran = run([SUM, 'expect "19"\n'], [(0.02, "19")], sure=0.6)
    assert result.status == "done" and "19" in result.summary and ran == ["press ctrl+a"]
    assert len(provider.calls) == 2 and asked(decider)


def test_a_claim_the_screen_does_not_show_is_none():
    result, _, _, _ = run([SUM, 'expect "20"\n'], [(0.02, "19")], sure=0.6)
    assert result.status != "done"


def test_a_text_first_turn_starts_with_solved_examples_that_parse():
    from freefall.brain.prompt import TEXT_FIRST_EXAMPLES
    from freefall.commands import LineParser, Rejected

    brain, *_ = make([DONE])
    assert [m.role for m in brain._opening("p")] == ["system"]
    brain.cfg.text_first = True
    assert [m.role for m in brain._opening("p")] == ["system"] + ["user", "assistant"] * len(TEXT_FIRST_EXAMPLES)
    for asked, answer in TEXT_FIRST_EXAMPLES:
        rows = [line.split(" ", 2) for line in asked.splitlines() if line.startswith("#")]
        table = {int(n[1:]): dict(role=r, title=t.split('"')[1], x=0, y=0, w=9, h=9) for n, r, t in rows}
        parser = LineParser(width=100, height=100, elements=table)
        parsed = parser.feed(answer) + parser.flush()
        assert parsed and not parser.prose and not any(isinstance(p, Rejected) for p in parsed), parsed


def test_a_claim_is_judged_by_the_whole_task():
    # "The app shows 19" is true, also after the wrong sum.
    _, _, decider, _ = run([SUM, 'expect "19"\n'], [(0.02, "19")], sure=0.3)
    asked = [c["text"] for c in decider.calls if c["questions"] == ["step_done"]]
    assert asked and all("everything the task asks for" in text for text in asked)


def test_a_clear_no_is_not_overruled_by_a_claim():
    result, _, _, _ = run([SUM, 'expect "19"\n'], [(0.02, "19")], sure=0.02)
    assert result.status != "done"


def test_a_missing_prediction_leaves_the_end_to_the_planner():
    # The judge would say yes at once.
    result, provider, _, ran = run([SUM + 'expect "20"\n', "press ctrl+b\n"], [(0.02, "19")])
    assert ran == ["press ctrl+a", "press ctrl+b"] and len(provider.calls) == 2


def test_an_open_dialog_leaves_the_end_to_the_planner():
    _, provider, _, ran = run([SUM, "press ctrl+b\n"], [(0.02, "19")], dialog="Really?")
    assert ran[:2] == ["press ctrl+a", "press ctrl+b"]
    assert '(open dialog: "Really?")' in str(provider.calls[1]["messages"][-1])


def test_a_prediction_about_other_numbers_proves_nothing():
    # The model typed a sum of its own and predicted that one rightly.
    plan = 'type "8+5"\nexpect "19"\n'
    result, _, decider, _ = run([plan, DONE], [(0.02, "19")], task="add 33 and 22")
    assert asked(decider)
    result, _, decider, _ = run(['type "12+7"\nexpect "19"\n', DONE], [(0.02, "19")], task="add 12 and 7")
    assert result.status == "done" and not asked(decider)


def test_a_silent_reply_is_asked_for_once_more_without_a_screenshot():
    result, provider, _, ran = run(["", EXPECT], [(0.02, "19")], text_first=True)
    assert result.status == "done" and ran == ["press ctrl+a"] and len(provider.calls) == 2
    result, provider, _, _ = run(["", ""], [], text_first=True)
    assert result.status == "error" and len(provider.calls) == 2


def test_a_copied_example_is_not_run_and_asked_again():
    result, provider, _, ran = run(['type #2 "Bonn"\npress "Next"\n', EXPECT], [(0.02, "19")], text_first=True)
    assert result.status == "done" and ran == ["press ctrl+a"] and len(provider.calls) == 2


def test_an_example_line_that_fits_the_task_is_no_copy():
    from freefall.brain.loop import _copied

    assert _copied('type #2 "Bonn"', "add 1 and 2", None) and _copied('press "Blue up"', "add 1 and 2", None)
    assert not _copied('type #2 "Bonn"', "write Bonn into the second field", None)
    assert not _copied('type #2 "Berlin"', "add 1 and 2", None) and not _copied("press", "add 1 and 2", None)
