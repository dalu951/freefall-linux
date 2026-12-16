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
