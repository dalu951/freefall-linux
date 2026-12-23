"""A second request when the model server is stuck (providers/hedge.py)."""

import asyncio

import pytest

from freefall.providers.base import Message, ProviderError
from freefall.providers.hedge import hedged

ASK = [Message("system", "rules"), Message("user", "task")]


class Server:
    """Answers each request with the next script: (seconds before the text, chunks or an error)."""

    def __init__(self, *script):
        self.script, self.seen, self.open, self.timing = list(script), [], [], None

    async def stream(self, messages, *, images=(), max_tokens=0):
        n = len(self.seen)
        self.seen.append(messages)
        self.open.append(n)
        self.timing = n
        try:
            delay, out = self.script[n]
            await asyncio.sleep(delay)
            if isinstance(out, Exception):
                raise out
            for chunk in out:
                yield chunk
        finally:
            self.open.remove(n)


def ask(server, take=None):
    second = []

    async def go():
        out = []
        stream = hedged(server, ASK, max_tokens=9, after_s=0.05, on_second=lambda: second.append(1))
        async for chunk in stream:
            out.append(chunk)
            if take and len(out) == take:
                await stream.aclose()
                break
        assert not server.open  # nothing is left running on the server
        return "".join(out)

    return asyncio.run(go()), len(second)


def test_a_server_that_answers_is_asked_once():
    server = Server((0, ["a", "b"]))
    assert ask(server) == ("ab", 0) and server.seen == [ASK]


def test_a_stuck_request_is_overtaken_by_a_second_with_another_start():
    server = Server((9, ["old"]), (0, ["n", "ew"]))
    assert ask(server) == ("new", 1) and server.timing == 1
    assert server.seen[1][1:] == ASK[1:] and server.seen[1][0].content.endswith("rules") and server.seen[1] != ASK


def test_a_slow_first_answer_still_counts():
    server = Server((0.1, ["first"]), (9, ["second"]))
    assert ask(server) == ("first", 1) and server.timing == 0


@pytest.mark.parametrize("lost", [ProviderError("busy"), []])
def test_a_request_that_brings_nothing_leaves_it_to_the_other(lost):
    assert ask(Server((0.1, lost), (0.2, ["b"]))) == ("b", 1)
    assert ask(Server((0.2, ["a"]), (0, lost))) == ("a", 1)


def test_errors_and_silence_are_passed_on():
    with pytest.raises(ProviderError, match="first"):
        ask(Server((0.1, ProviderError("first")), (0, ProviderError("second"))))
    with pytest.raises(ProviderError, match="first"):
        ask(Server((0, ProviderError("first"))))
    assert ask(Server((0, []))) == ("", 0)


def test_a_reader_that_stops_early_closes_the_request():
    assert ask(Server((0, ["a", "b", "c"])), take=1) == ("a", 0)
