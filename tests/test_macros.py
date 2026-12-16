"""Learned runs (macros.py): kept when they worked, played back next time."""

import asyncio
import json

from freefall.macros import Macros, portable, task_key

from test_brain import make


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
