"""A second try for a request the server seems stuck on.

A local model server now and then sat on one prompt for 7 to 40 s that it
usually reads in a quarter of a second, while it answered other prompts. So
when no text came for a while, the same request goes out once more with a
slightly different start (a stuck cache entry is not met again). Whichever
answers first is used, the other one is closed.
"""

from __future__ import annotations

import asyncio
import copy
from collections.abc import AsyncIterator, Callable, Sequence

from .base import Message


async def _close(stream, pending: asyncio.Future) -> None:
    pending.cancel()
    await asyncio.gather(pending, return_exceptions=True)
    try:
        await stream.aclose()
    except Exception:
        pass  # it lost: how it ends does not matter


async def hedged(
    provider, messages: Sequence[Message], *, max_tokens: int, after_s: float, on_second: Callable[[], None]
) -> AsyncIterator[str]:
    """`provider.stream(messages)` without images, asked twice if it is silent for `after_s`."""
    # Each with the provider it runs on: a stream's times are kept there.
    asked = {}

    def ask(who, what) -> None:
        stream = who.stream(what, max_tokens=max_tokens)
        asked[asyncio.ensure_future(anext(stream))] = (who, stream)

    winner = None
    try:
        ask(provider, list(messages))
        first = next(iter(asked))
        done, _ = await asyncio.wait({first}, timeout=after_s)
        if not done:
            on_second()
            start = messages[0]
            again = Message(start.role, f"(second request)\n{start.content}")
            ask(copy.copy(provider), [again, *messages[1:]])
        while winner is None:
            # One that failed or ended without a word leaves it to the other.
            good = [t for t in asked if t.done() and t.exception() is None]
            waiting = [t for t in asked if not t.done()]
            if good:
                winner = good[0]
            elif waiting:
                await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
            else:
                winner = first
        who, stream = asked.pop(winner)
        if who is not provider:
            provider.timing = who.timing
        for task, (_, other) in list(asked.items()):
            del asked[task]
            await _close(other, task)
        try:
            chunk = winner.result()
        except StopAsyncIteration:
            return
        asked[winner] = (who, stream)  # closed below if the reader stops early
        yield chunk
        async for chunk in stream:
            yield chunk
    finally:
        for task, (_, stream) in asked.items():
            await _close(stream, task)
