import asyncio
import json

import httpx
import pytest

from freefall.providers import _http
from freefall.providers.base import Message, ProviderError
from freefall.providers.openai_compatible import OpenAICompatibleProvider


def collect(monkeypatch, body: str) -> list[str]:
    async def stream():
        transport = httpx.MockTransport(lambda _: httpx.Response(200, text=body))
        async with httpx.AsyncClient(transport=transport) as client:
            monkeypatch.setattr(_http, "client", lambda base_url: client)
            provider = OpenAICompatibleProvider("test", None, "https://example.invalid")
            return [s async for s in provider.stream([Message("user", "hello")])]

    return asyncio.run(stream())


def test_comments_alone_are_not_stream_data(monkeypatch):
    with pytest.raises(ProviderError, match="sent no stream events"):
        collect(monkeypatch, ": keepalive\n\n")


def test_stream_can_finish_without_text(monkeypatch):
    assert collect(monkeypatch, "data: [DONE]\n\n") == []
    assert collect(monkeypatch, ': keepalive\n\ndata: {"usage": {"prompt_tokens": 7}}\n\n') == []


def test_multiline_event_keeps_nested_data_and_ignores_comments(monkeypatch):
    body = (
        "event: message\r\n"
        'data: {"choices": [\r\n'
        ": keepalive\r\n"
        'data: {"delta": {"content": "hello"}}\r\n'
        "data:]}\r\n\r\n"
        "data: [DONE]\r\n\r\n"
        'data: {"choices": [{"delta": {"content": "ignored"}}]}\r\n\r\n'
    )
    assert collect(monkeypatch, body) == ["hello"]


def test_blank_line_discards_incomplete_event_and_eof_keeps_last_event(monkeypatch):
    body = 'data: {"choices":\n\ndata: {"choices":\ndata: [{"delta": {"content": "last"}}]}'
    assert collect(monkeypatch, body) == ["last"]


def test_single_line_events_without_blank_separators(monkeypatch):
    body = (
        'data: {"choices": [{"delta": {"content": "one"}}]}\n'
        'data: {"choices": [{"delta": {"content": "two"}}]}\n'
        "data: [DONE]\n"
    )
    assert collect(monkeypatch, body) == ["one", "two"]


def test_bad_line_does_not_hide_next_complete_object(monkeypatch):
    body = 'data: not-json\ndata: {"choices": [{"delta": {"content": "ok"}}]}\n\n'
    assert collect(monkeypatch, body) == ["ok"]


def test_the_servers_own_times_are_kept(monkeypatch):
    # llama.cpp and NInfer send them with the last chunk; anything odd is left out.
    chunk = {
        "choices": [],
        "usage": {"prompt_tokens": 9, "completion_tokens": 2},
        "timings": {"cache_n": 7, "prompt_n": 2, "prompt_ms": 1.5, "predicted_ms": "x", "other": 1},
    }
    provider = OpenAICompatibleProvider("test", None, "https://example.invalid")

    async def run(body):
        transport = httpx.MockTransport(lambda _: httpx.Response(200, text=body))
        async with httpx.AsyncClient(transport=transport) as client:
            monkeypatch.setattr(_http, "client", lambda base_url: client)
            async for _ in provider.stream([Message("user", "hello")]):
                pass
        return provider.timing.server

    assert asyncio.run(run(f"data: {json.dumps(chunk)}\n\n")) == {"cache_n": 7, "prompt_n": 2, "prompt_ms": 1.5}
    assert asyncio.run(run('data: {"timings": 3}\n\n')) is None
    # A gateway that puts them inside usage, in seconds.
    usage = {
        "prompt_tokens_details": {"cached_tokens": 192},
        "timings": {"decode_s": 1.5908, "prefill_s": 0.031, "queue_s": 0.0001, "ttft_s": 0.03},
    }
    assert asyncio.run(run(f"data: {json.dumps({'choices': [], 'usage': usage})}\n\n")) == {
        "prompt_ms": 31.0,
        "predicted_ms": 1590.8,
        "queue_ms": 0.1,
        "cache_n": 192,
    }
