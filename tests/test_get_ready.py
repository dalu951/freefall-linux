"""What the first request needs is loaded when the brain starts."""

import asyncio

import httpx

from freefall.config import Config
from freefall.providers import _http
from freefall.server import get_ready


def test_the_certificates_are_read_once_and_before_the_first_request(monkeypatch):
    read = []
    real = httpx.create_ssl_context
    monkeypatch.setattr(httpx, "create_ssl_context", lambda **kw: read.append(kw) or real(**kw))
    monkeypatch.setattr(_http, "_ssl_contexts", {})
    get_ready(Config(provider="openai-compatible:m", decider="nothing:x"))  # a wrong name is reported later
    assert len(read) == 2

    async def clients():
        for url in ("https://a.invalid", "https://b.invalid", "http://127.0.0.1:1"):
            _http.client(url)
        await _http.aclose_all()

    asyncio.run(clients())
    assert len(read) == 2


def test_tls_still_checks_certificates():
    import ssl

    for trust_env in (True, False):
        context = _http.ssl_context(trust_env)
        assert context.verify_mode == ssl.CERT_REQUIRED and context.check_hostname
