"""Learned runs: the action lines of a task that worked, played back the next
time the same task comes, without waiting for the model.

Only lines that mean the same on another day are kept: presses by an
element's name (press "7"), keys (press ctrl+s), typing, opening an app and
waiting. A line with an element id (#N) or a screen position (X Y) can point
at something else next time, so a run with one is not kept. Played-back lines
go through the safety gate like the model's own, and the model still looks
at the result and finishes the task (done) itself.
"""

from __future__ import annotations

import json
import os
import re
from pathlib import Path

FILE = "macros.jsonl"
# Lines a macro may hold (the whole line).
PORTABLE = re.compile(
    r'press "[^"\n]{1,80}"'  # an element by its name
    r"|press [a-z0-9+\-_]{1,40}"  # keys, e.g. ctrl+s, enter
    r'|type "[^"\n]{0,500}"'  # typing into the focused field
    r'|open "[^"\n]{1,120}"'  # an app or folder
    r"|wait \d{1,5}",
    re.I,
)
MAX_LINES = 60
MAX_MACROS = 500


def task_key(task: str, scope: str) -> str:
    """The task as typed or said, ignoring case, spacing and end punctuation,
    in one app and mode."""
    words = " ".join(task.lower().split()).strip(" .!?")
    return f"{scope}\n{words}"


def portable(lines: list[str]) -> bool:
    return 0 < len(lines) <= MAX_LINES and all(PORTABLE.fullmatch(line.strip()) for line in lines)


class Macros:
    def __init__(self, path: Path):
        self.path = path
        self.items: dict[str, list[str]] = {}
        try:
            with path.open(encoding="utf-8") as f:
                for line in f:
                    try:
                        row = json.loads(line)
                        if isinstance(row.get("key"), str) and portable(row.get("lines") or []):
                            self.items[row["key"]] = list(row["lines"])
                    except (ValueError, AttributeError, TypeError):
                        continue
        except OSError:
            pass

    @classmethod
    def in_data_dir(cls, data_dir: str) -> Macros:
        return cls(Path(data_dir).expanduser() / FILE)

    def get(self, task: str, scope: str) -> list[str] | None:
        return self.items.get(task_key(task, scope))

    def learn(self, task: str, scope: str, lines: list[str]) -> bool:
        """Keep a run that worked; False when its lines are not portable."""
        lines = [line.strip() for line in lines if line.strip()]
        if not portable(lines):
            return False
        key = task_key(task, scope)
        if self.items.get(key) == lines:
            return True
        self.items[key] = lines
        rows = list(self.items.items())[-MAX_MACROS:]
        self.path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self.path.with_suffix(".tmp")
        with tmp.open("w", encoding="utf-8") as f:
            for k, v in rows:
                f.write(json.dumps({"key": k, "lines": v}, ensure_ascii=False) + "\n")
        os.chmod(tmp, 0o600)
        tmp.replace(self.path)
        return True
