"""Solved steps from similar tasks as text examples (task_examples.py)."""

import json

from freefall.brain.prompt import build_context
from freefall.config import CWD_CONFIG_UNTRUSTED
from freefall.task_examples import Example, TaskExamples, render, shared

from freefall.types import Frame


def frame():
    return Frame(b"\xff\xd8jpeg", 1280, 800, 0.0)


def ex(task, turn, answer):
    return Example(task, turn, "Screenshot: 1280x720 px\nConfirmed commands: none", answer)


INDEX = TaskExamples(
    [
        ex("Open the terminal and create a folder named test on the desktop", 1, "click 26 362\n"),
        ex("Open the terminal and create a folder named test on the desktop", 2, 'type "mkdir test"\n'),
        ex("Change the GIMP canvas size to 800 pixels", 1, "click 40 12\n"),
    ],
    min_score=0.4,
)


def test_a_similar_task_gets_the_step_at_its_turn():
    picked = INDEX.for_task("create a folder named photos on the desktop in the terminal", turn=2)
    assert [e.answer for _, e in picked] == ['type "mkdir test"\n']
    # Past the last recorded step: the last one before it.
    assert INDEX.for_task("create a folder named photos on the desktop in the terminal", turn=9)[0][1].turn == 2


def test_a_task_with_nothing_similar_gets_no_examples():
    assert INDEX.for_task("rechne 12 plus 7") == []
    assert INDEX.for_task("terminal") == []  # one shared word is not enough
    assert render([]) == []


def test_examples_lead_the_turn_text_and_say_they_are_not_this_screen():
    lines = render(INDEX.for_task("create a folder named photos on the desktop in the terminal"))
    text = build_context(
        task="x", frame=frame(), turn=1, max_turns=6, held="none", confirmed=[], feedback=[], examples=lines
    )
    assert text.startswith("Solved steps from similar tasks")
    assert "not this screen" in text and text.index("Answer: click 26 362") < text.index("Task: x")


def test_the_examples_folder_is_read_and_a_repo_config_cannot_turn_them_on(tmp_path):
    folder = tmp_path / "examples"
    folder.mkdir()
    rows = [{"task": "Open the terminal and list the files", "turn": 1, "context": "c", "answer": "click 1 2\n"}]
    (folder / "a.jsonl").write_text("\n".join(json.dumps(r) for r in rows) + "\nnot json\n")
    got = shared(str(tmp_path), 0.4)
    assert got is not None and len(got.examples) == 1
    assert shared(str(tmp_path / "none"), 0.4) is None
    assert {"task_examples", "task_examples_min"} <= CWD_CONFIG_UNTRUSTED


def test_the_brain_sends_examples_only_for_a_task_that_matches():
    import asyncio

    from test_brain import make

    brain, provider, _, _ = make('done "ok"\n')
    brain.task_examples = INDEX
    asyncio.run(brain.run("create a folder named photos on the desktop in the terminal"))
    assert "Solved steps from similar tasks" in provider.calls[0]["messages"][1].content
    brain, provider, _, _ = make('done "ok"\n')
    brain.task_examples = INDEX
    asyncio.run(brain.run("rechne 12 plus 7"))
    assert "Solved steps" not in provider.calls[0]["messages"][1].content


def test_a_german_task_is_translated_once_and_then_matches():
    import asyncio

    from test_brain import make

    brain, provider, _, _ = make('done "ok"\n')
    brain.task_examples = INDEX
    turn_stream = provider.stream
    asked = []

    async def stream(messages, **kw):
        if messages[0].content.startswith("Translate"):
            asked.append(messages[1].content)
            yield "Create a folder named photos on the desktop in the terminal\n"
            return
        async for chunk in turn_stream(messages, **kw):
            yield chunk

    brain.provider.stream = stream
    asyncio.run(brain.run("Erstelle im Terminal einen Ordner namens Fotos auf dem Desktop"))
    assert asked == ["Erstelle im Terminal einen Ordner namens Fotos auf dem Desktop"]
    assert "Solved steps from similar tasks" in provider.calls[0]["messages"][1].content
