"""Solved steps from similar tasks, shown to the planner as text examples.

Files under `<data_dir>/examples/*.jsonl` (built with
`scripts/agentnet_to_freefall.py --index`), one solved step per line:

    {"task": "...", "turn": 2, "context": "Screenshot: 1280x720 px\\n...", "answer": "click 640 52\\n"}

For a new task the few steps whose task text shares the most words with it
(the step at the same turn, or the nearest one before it) are put in front of the planner's turn text, as text only (no screenshots:
measured, three text examples cost ~0.25 s per call, with pictures ~4 s).
Only when they fit: at least MIN_SHARED words in common and `min_score` of
the task's own words. A task with nothing similar gets no examples.

Measured on 200 held-out AgentNet Ubuntu steps: the right command word went
from 49 % to 70 %, a click within 50 px from 17 % to 23 %.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path

MIN_SHARED = 2
STOP = {
    "the", "and", "for", "with", "from", "that", "this", "then", "into", "onto", "your", "you", "all",
    "use", "using", "open", "click", "please", "can", "are", "was", "will", "has", "have", "its", "not",
    "der", "die", "das", "und", "mit", "für", "von", "ein", "eine", "den", "dem", "auf", "ist", "bitte",
}  # fmt: skip


def words(text: str) -> frozenset[str]:
    return frozenset(w for w in re.findall(r"[a-zäöüß0-9]{3,}", text.lower()) if w not in STOP)


@dataclass(frozen=True)
class Example:
    task: str
    turn: int
    context: str
    answer: str


class TaskExamples:
    def __init__(self, examples: list[Example], min_score: float = 0.5):
        self.examples = examples
        self.min_score = min_score
        # One entry per task: its words and its steps by turn.
        self._tasks: dict[str, list[Example]] = {}
        for e in examples:
            self._tasks.setdefault(e.task, []).append(e)
        self._names = list(self._tasks)
        self._words = [words(t) for t in self._names]

    @classmethod
    def load(cls, folder: str | Path, min_score: float = 0.5) -> TaskExamples | None:
        """The examples in `folder` (*.jsonl), or None when there are none."""
        folder = Path(folder).expanduser()
        out: list[Example] = []
        for path in sorted(folder.glob("*.jsonl")) if folder.is_dir() else []:
            with open(path, encoding="utf-8") as f:
                for line in f:
                    try:
                        d = json.loads(line)
                        out.append(Example(str(d["task"]), int(d.get("turn", 1)), str(d["context"]), str(d["answer"])))
                    except (ValueError, KeyError, TypeError):
                        continue
        return cls(out, min_score) if out else None

    def for_task(self, task: str, turn: int = 1, k: int = 3) -> list[tuple[float, Example]]:
        """Up to k (score, example) pairs from different tasks, best first:
        each the step at `turn`, or the nearest one before it."""
        mine = words(task)
        if len(mine) < MIN_SHARED:
            return []
        scored = []
        for i, w in enumerate(self._words):
            shared = len(mine & w)
            if shared >= MIN_SHARED:
                score = shared / len(mine)
                if score >= self.min_score:
                    scored.append((score, i))
        scored.sort(key=lambda s: (-s[0], s[1]))
        picked: list[tuple[float, Example]] = []
        for score, i in scored[:k]:
            steps = self._tasks[self._names[i]]
            before = [e for e in steps if e.turn <= turn] or steps
            picked.append((score, max(before, key=lambda e: e.turn)))
        return picked


def render(picked: list[tuple[float, Example]]) -> list[str]:
    """Lines for the planner's turn text (before the task)."""
    if not picked:
        return []
    lines = [
        "Solved steps from similar tasks (examples of the command format, not this screen; their coordinates do not apply here):"
    ]
    for _, e in picked:
        lines.append(
            f"- Example task: {e.task}\n  {e.context.strip().replace(chr(10), chr(10) + '  ')}\n  Answer: {e.answer.strip()}"
        )
    return lines


_cache: dict[tuple, TaskExamples | None] = {}


def shared(data_dir: str, min_score: float) -> TaskExamples | None:
    """The examples under data_dir/examples, loaded once per process (again
    when a file there changes)."""
    folder = Path(data_dir).expanduser() / "examples"
    files = sorted(folder.glob("*.jsonl")) if folder.is_dir() else []
    key = (str(folder), min_score, tuple((str(f), f.stat().st_mtime_ns) for f in files))
    if key not in _cache:
        _cache.clear()
        _cache[key] = TaskExamples.load(folder, min_score)
    return _cache[key]
