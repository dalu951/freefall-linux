"""Laya composite decider, offline: Laya is a stand-in."""

import asyncio

import pytest

from freefall.cli import _key_vendor
from freefall.decide import base as dq
from freefall.decide import get_decider
from freefall.decide.fake import FakeDecider
from freefall.decide.laya import PROMPT, LayaDecider
from freefall.decide.local import LocalDecider


class Agent:
    def __init__(self, p=0.9, fail=False):
        self.p, self.fail, self.calls = p, fail, []

    def predict(self, state, questions):
        self.calls.append((state, questions))
        if self.fail:
            raise RuntimeError("cuda error")
        return {
            "answers": {
                "addressed": {"choice": "assistant", "probabilities": {"assistant": self.p, "other": 1 - self.p}}
            }
        }


def run(decider, questions, text="öffne Firefox"):
    return asyncio.run(decider.decide(questions, text=text))


def test_spec_wraps_an_inner_decider():
    d = get_decider("laya:fake")
    assert isinstance(d, LayaDecider) and isinstance(d.inner, FakeDecider) and d.name == "laya+fake"
    assert isinstance(get_decider("laya").inner, LocalDecider)
    with pytest.raises(ValueError):
        get_decider("laya:laya:local")
    assert _key_vendor("laya:local") is None and _key_vendor("laya") is None
    assert _key_vendor("laya:structured:openai:gpt-x") == "openai"


def test_only_addressed_goes_to_laya():
    agent, inner = Agent(0.8), FakeDecider({"risk": 3.0, "intent_complete": 0.2})
    d = LayaDecider(inner, loader=lambda: agent)
    qs = [dq.addressed_to_agent(), dq.Question("intent_complete", "predicate", "done?"), dq.risk()]
    out = run(d, qs)
    assert [a.name for a in out] == ["addressed_to_agent", "intent_complete", "risk"]
    assert out[0].probability == pytest.approx(0.8) and out[0].backend == "laya"
    assert out[2].score == 3.0 and out[2].backend == "fake"
    assert inner.calls[0]["questions"] == ["intent_complete", "risk"]
    assert agent.calls == [({"utterance": "öffne Firefox"}, PROMPT)]


def test_risk_never_goes_to_laya():
    agent, inner = Agent(), FakeDecider({"risk": 4.0})
    d = LayaDecider(inner, loader=lambda: agent)
    for qs in ([dq.risk()], [dq.risk(), dq.step_done()], [dq.target(["a", "b"]), dq.needs_replan()]):
        run(d, qs, text="Proposed action: click Send")
    assert agent.calls == []
    assert all("addressed_to_agent" not in c["questions"] for c in inner.calls)


def test_a_missing_laya_falls_back_once_and_for_good(capsys):
    loads = []

    def loader():
        loads.append(1)
        raise ModuleNotFoundError("No module named 'laya'")

    inner = FakeDecider({"addressed_to_agent": 0.3})
    d = LayaDecider(inner, loader=loader)
    for _ in range(2):
        out = run(d, [dq.addressed_to_agent()])
        assert out[0].probability == 0.3 and out[0].backend == "fake"
    assert len(loads) == 1 and "Laya decider unavailable" in capsys.readouterr().err


def test_a_failing_prediction_falls_back_for_that_question():
    inner = FakeDecider({"addressed_to_agent": 0.1})
    d = LayaDecider(inner, loader=lambda: Agent(fail=True))
    out = run(d, [dq.addressed_to_agent(), dq.risk()])
    assert [a.backend for a in out] == ["fake", "fake"]
    assert inner.calls[0]["questions"] == ["addressed_to_agent", "risk"]
    bad = LayaDecider(inner, loader=lambda: Agent(p=1.5))
    assert run(bad, [dq.addressed_to_agent()])[0].backend == "fake"
