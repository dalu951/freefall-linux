"""Replies of Muse Glimmer as a local server passed them on: its message markup
around our commands, or lost so that a command sticks to a sentence."""

import pytest

from freefall.commands import LineParser, Rejected, parse_all, without_markup

KEYS = ["C", "1", "2", "+", "7", "="]
PRESSES = [f'press "{k}"' for k in KEYS]
TABLE = {i: dict(role="button", title=k, x=0, y=30 * i, w=20, h=20) for i, k in enumerate(KEYS, 1)}
CHAIN = "Display is cluttered, so I'll clear it and enter 12+7." + "<|eom|>".join(
    f"<|start|>assistant to={p}" for p in PRESSES
)


def raws(parsed):
    assert not any(isinstance(p, Rejected) for p in parsed), parsed
    return [(p.source or p.raw).strip() for p in parsed]


@pytest.mark.parametrize(
    "text",
    [
        CHAIN,
        CHAIN + "<|eot|>",
        "Ich l\u00f6sche zuerst das Display.<|start|>assistant to=" + "\n".join(PRESSES),
        "Ergebnis verf\u00e4lscht \u2014 ich rechne neu ein." + "\n".join(PRESSES),
        '<|start|>assistant to=self<|message|>First I clear.\npress "9"\nthen<|eom|>' + CHAIN,
        "<|start|>assistant to=user<|message|>" + "\n".join(PRESSES) + "<|eot|>",
    ],
)
@pytest.mark.parametrize("step", [1, 3, 10_000])
def test_every_command_is_read_once(text, step):
    parser = LineParser(width=500, height=600, elements=TABLE)
    out = []
    for i in range(0, len(text), step):
        out += parser.feed(text[i : i + step])
    assert raws(out + parser.flush()) == PRESSES


def test_a_command_is_ready_when_its_message_ends():
    parser = LineParser(width=500, height=600, elements=TABLE)
    assert parser.feed('I clear it.<|start|>assistant to=press "C"') == []
    assert raws(parser.feed("<|eom|>")) == ['press "C"']


@pytest.mark.parametrize("command", ["inspect 0 0 408 508", 'done "33 + 22 = 55"'])
def test_single_messages(command):
    assert raws(parse_all(f"Ich pr\u00fcfe das.<|start|>assistant to={command}", width=500, height=600)) == [command]


@pytest.mark.parametrize(
    "text",
    [
        'I will not.press the button "Delete"',
        'Do not use "x.press "Delete"',
        "Look at v1.press",
        'The next step is press "Delete"',
    ],
)
def test_prose_about_commands_stays_prose(text):
    assert parse_all(text) == []


def test_a_command_with_such_text_inside_stays_whole():
    (p,) = parse_all('say "Done.press 1"')
    assert p.verb == "say" and p.raw == 'say "Done.press 1"'


@pytest.mark.parametrize(
    "reply",
    [
        "0.97",
        "<|start|>assistant to=user<|message|>0.97<|eot|>",
        "<|start|>assistant to=self<|message|>It shows 19.<|eom|><|start|>assistant to=user<|message|>0.97",
        "0.97<|eot|>",
    ],
)
def test_an_answer_without_its_markup(reply):
    assert without_markup(reply) == "0.97"


LIST = "press " + " ".join(f'"{k}"' for k in KEYS)


@pytest.mark.parametrize(
    "text", [LIST, LIST + "\n", "Rechne 12 + 7 aus." + LIST, f"Ich rechne.<|start|>assistant to={LIST}<|eot|>"]
)
@pytest.mark.parametrize("step", [1, 4, 10_000])
def test_several_presses_in_one_line(text, step):
    parser = LineParser(width=500, height=600, elements=TABLE)
    out = []
    for i in range(0, len(text), step):
        out += parser.feed(text[i : i + step])
    assert raws(out + parser.flush()) == PRESSES


@pytest.mark.parametrize("before", ["", "Rechne 12 + 7 aus."])
def test_the_first_of_several_presses_does_not_wait_for_the_line(before):
    parser = LineParser(width=500, height=600, elements=TABLE)
    assert parser.feed(before + 'press "C"') == []
    assert raws(parser.feed(' "1')) == ['press "C"']
    assert raws(parser.feed('" "2" "')) == ['press "1"', 'press "2"']
