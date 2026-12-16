"""Experimental: Laya answers `addressed_to_agent` on this computer, every
other question goes to an inner decider.

Spec: `laya:<inner decider spec>`, e.g. `laya:structured:openai-compatible:qwen3`
or `laya:local`; `laya` alone means `laya:local`.

Laya (convaiinnovations/laya, Apache-2.0) is a zero-shot typed-question
classifier: one forward pass, about 20 ms on a GPU, 0.4 s on a CPU, against
250 ms or more for a remote decider, and voice asks once per partial. In a
small German and English benchmark it told commands from other talk better
than the offline heuristic (AUC 0.96, 82 % vs 64 %), but it missed most
irreversible actions when asked about risk, and it cannot see screenshots.
So only `addressed_to_agent` goes to Laya; risk, target, step_done,
needs_replan and intent_complete always go to the inner decider. If Laya is
not installed, cannot load or fails, the inner decider answers instead.

Needs the `laya` extra (torch, transformers, laya). The checkpoint is fetched
into the Hugging Face cache on first use, pinned to one revision, no token.
"""

from __future__ import annotations

import asyncio
import sys
import threading
from time import perf_counter
from typing import Any, Sequence

from ..types import Frame
from .base import Answer, Decider, Question

REPO = "convaiinnovations/laya"  # the English ModernBERT checkpoint (repo root)
REVISION = "ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5"
QUESTION = "addressed_to_agent"
# The benchmark's best prompt: a JSON state and two described options.
PROMPT = {
    "addressed": {
        "type": "choice",
        "instructions": "Who is `utterance` spoken to?",
        "criteria": {
            "assistant": "a command or request to the computer assistant: open, click, type, search, write, play, scroll",
            "other": "another person, a phone call, radio or TV, small talk, thinking aloud",
        },
    }
}
POSITIVE = "assistant"


def load_agent() -> Any:
    import laya
    import torch

    return laya.load(REPO, revision=REVISION, device="cuda" if torch.cuda.is_available() else "cpu")


class LayaDecider:
    def __init__(self, inner: Decider, loader=load_agent):
        self.inner = inner
        self.name = f"laya+{inner.name}"
        self._loader = loader
        self._agent: Any = None
        self._broken = False  # a failed load is not retried on every question
        self._lock = threading.Lock()

    def _probability(self, text: str) -> float:
        with self._lock:
            if self._agent is None:
                if self._broken:
                    raise RuntimeError("Laya is unavailable")
                try:
                    self._agent = self._loader()
                except Exception as exc:
                    self._broken = True
                    print(f"note: Laya decider unavailable, using {self.inner.name}: {exc}", file=sys.stderr)
                    raise
            result = self._agent.predict({"utterance": text}, PROMPT)
        answer = result["answers"]["addressed"]
        probs = answer.get("probabilities") or {}
        p = probs.get(POSITIVE, 1.0 if answer.get("choice") == POSITIVE else 0.0)
        if not 0.0 <= float(p) <= 1.0:
            raise ValueError("Laya probability out of range")
        return float(p)

    async def decide(
        self, questions: list[Question], *, text: str = "", images: Sequence[Frame] = (), state: dict | None = None
    ) -> list[Answer]:
        mine: dict[str, Answer] = {}
        for q in questions:
            if q.name != QUESTION or q.kind != "predicate":
                continue
            start = perf_counter()
            try:
                p = await asyncio.to_thread(self._probability, text)
            except Exception:
                continue  # the inner decider answers it
            mine[q.name] = Answer(
                q.name, q.kind, probability=p, latency_ms=(perf_counter() - start) * 1000, backend="laya"
            )
        rest = [q for q in questions if q.name not in mine]
        theirs = await self.inner.decide(rest, text=text, images=images, state=state) if rest else []
        by_name = {a.name: a for a in theirs}
        return [mine.get(q.name) or by_name[q.name] for q in questions if q.name in mine or q.name in by_name]


def create(spec_rest: str, config) -> LayaDecider:
    from . import get_decider

    inner = spec_rest or "local"
    if inner.split(":", 1)[0].strip().lower() == "laya":
        raise ValueError("laya: the inner decider cannot be laya again")
    return LayaDecider(get_decider(inner, config))
