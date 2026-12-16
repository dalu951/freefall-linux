"""Brain.prewarm: the first turn's unchanging start, sent before the task."""

import asyncio

from freefall.elements import ElementStore, parse_table

from test_brain import make

KEY = dict(n=1, role="button", title="7", x=10, y=10, w=40, h=30)


def store():
    s = ElementStore()
    s.put(parse_table(dict(table="t", frame_seq=1, frame=[1280, 831], elements=[KEY])))
    return s


def test_the_warm_up_is_exactly_the_start_of_the_first_turn():
    brain, provider, _, _ = make('done "ok"\n', text_first=True)
    provider.prefix_cache = True
    brain.elements = store()
    brain.hints.append("Mode: background.")
    assert asyncio.run(brain.prewarm()) is True
    asyncio.run(brain.run("rechne 3 plus 4"))
    warm, turn = provider.calls[0], provider.calls[1]
    assert warm["max_tokens"] == 1
    assert warm["messages"][0].content == turn["messages"][0].content
    head = warm["messages"][1].content
    assert head.startswith("Mode: background.\nElements (") and head.endswith('"7" @30,25\n')
    assert turn["messages"][1].content.startswith(head) and "Task: rechne 3 plus 4" not in head


def test_no_warm_up_outside_background_text_turns_or_without_a_table():
    brain, provider, _, _ = make('done "ok"\n')
    brain.elements = store()
    assert asyncio.run(brain.prewarm()) is False
    brain, provider, _, _ = make('done "ok"\n', text_first=True)
    assert asyncio.run(brain.prewarm()) is False
    assert provider.calls == []


def keypad(display=""):
    lines = [f'#{i} button "{k}" @{i * 10},5' for i, k in enumerate("C789456123", 1)]
    return lines + ([f'#11 field = "{display}" @50,1'] if display else ["#11 field @50,1"])


def test_later_turns_keep_the_first_table_and_add_what_changed():
    brain, _, _, _ = make('done "ok"\n', text_first=True)
    first, none = brain._element_diff(keypad())
    assert first == keypad() and none is None
    table, changes = brain._element_diff(keypad("12"))
    assert table == keypad() and changes == ['#11 field = "12" @50,1']
    table, changes = brain._element_diff(keypad()[:-1])
    assert changes == ["Gone: #11"]
    assert brain._element_diff(keypad())[1] == []


def test_a_mostly_new_table_becomes_the_new_base():
    brain, _, _, _ = make('done "ok"\n', text_first=True)
    brain._element_diff(keypad())
    other = [f'#{i} link "Page {i}" @1,{i}' for i in range(1, 12)]
    assert brain._element_diff(other) == (other, None)
    assert brain._element_diff(other)[1] == []


def test_the_changes_follow_the_task_and_the_table_stays_first():
    from freefall.brain.prompt import build_context
    from freefall.types import Frame

    text = build_context(
        task="rechne",
        frame=Frame(b"\xff\xd8jpeg", 1280, 800, 0.0),
        turn=2,
        max_turns=6,
        held="none",
        confirmed=[],
        feedback=[],
        hints=["Mode: background."],
        elements=keypad(),
        stable_first=True,
        element_changes=['#11 field = "12" @50,1'],
    )
    assert text.index('#10 button "3"') < text.index("Task: rechne") < text.index("Elements now differ")
    assert text.endswith("Reply with command lines only.") and '#11 field = "12"' in text
