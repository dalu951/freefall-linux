"""Learned runs: the action lines of a task that worked, played back the next
time the same task comes, without waiting for the model.

Only lines that mean the same on another day are kept: presses by an
element's name (press "7"), keys (press ctrl+s), typing, opening an app and
waiting. A line with an element id (#N) or a screen position (X Y) can point
at something else next time, so a run with one is not kept. Played-back lines
go through the safety gate like the model's own, and the model still looks
at the result and finishes the task (done) itself.

Once the model has judged the same result good twice, a playback that shows it
again finishes without the model. The result is what appeared on screen during
the run (texts and field values that were not there before), kept as hashes, so
no app content is stored. Anything missing, extra, or there before the playback
started, and the model looks as before.

A line that answered a dialog keeps a hash of the dialog's text. It plays back
only while exactly that dialog is open: an OK is never given to another question.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
from collections.abc import Iterable
from pathlib import Path

from .commands import element_name, element_role
from .elements import STATE_TEXT_ROLES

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
# Runs with this result the model must have judged done before a playback may
# finish on its own.
TRUSTED_AFTER = 2
MAX_RESULT = 200


def task_key(task: str, scope: str) -> str:
    """The task as typed or said, ignoring case, spacing and end punctuation,
    in one app and mode."""
    words = " ".join(task.lower().split()).strip(" .!?")
    return f"{scope}\n{words}"


def portable(lines: list[str]) -> bool:
    return 0 < len(lines) <= MAX_LINES and all(PORTABLE.fullmatch(line.strip()) for line in lines)


def ask_key(dialog: str) -> str:
    return hashlib.sha256(dialog.encode()).hexdigest()[:24]


def parts(lines: list[str], asks: dict[int, str] | None = None) -> list[list[str]]:
    """The lines to play back together. A new part starts after an `open`:
    what follows is meant for the app it opens, and an element's name can only
    be found once that app is on screen. So it does where a dialog opened or
    closed. asks: the dialog each line answered (`ask_key`), by line."""
    asks = asks or {}
    out: list[list[str]] = [[]]
    for i, line in enumerate(lines):
        if out[-1] and asks.get(i) != asks.get(i - 1):
            out.append([])
        out[-1].append(line)
        if line.lower().startswith("open ") and i + 1 < len(lines):
            out.append([])
    return out


def screen_state(table) -> frozenset[str] | None:
    """What an element table says (not what it offers to press): each text and
    each field value, hashed. None (unknown) for no table or one cut at its
    limit, where a missing entry means nothing."""
    if table is None or table.truncated:
        return None
    out = set()
    for el in table.elements.values():
        role, name, value = element_role(el), element_name(el) or "", el.get("value") or ""
        if value or (name and role in STATE_TEXT_ROLES):
            out.add(hashlib.sha256(f"{role}\n{name}\n{value}".encode()).hexdigest()[:24])
    return frozenset(out)


def _hashes(v) -> frozenset[str]:
    ok = isinstance(v, list) and len(v) <= MAX_RESULT and all(isinstance(h, str) for h in v)
    return frozenset(v) if ok else frozenset()


def _asks(v, lines: list[str]) -> dict[int, str] | None:
    """The stored dialogs by line; None when damaged."""
    if v is None:
        return {}
    if not isinstance(v, dict) or not all(isinstance(h, str) for h in v.values()):
        return None
    try:
        out = {int(i): h for i, h in v.items()}
    except ValueError:
        return None
    return out if all(0 <= i < len(lines) for i in out) else None


_QUESTIONS: dict[Path, dict[str, list[str]]] = {}


class Macros:
    def __init__(self, path: Path):
        self.path = path
        self.items: dict[str, list[str]] = {}
        # Per task: what appeared in the last run, and how many runs in a row
        # the model judged done with exactly that.
        self.results: dict[str, tuple[frozenset[str], int]] = {}
        # Tasks whose run also told the user something. The steps alone are not
        # all of it: the model must still speak.
        self.spoken: set[str] = set()
        self.asks: dict[str, dict[int, str]] = {}  # the dialog each line answered (`ask_key`)
        # What the risk check was asked about those lines, in its words. They
        # quote the dialog, so they stay in memory and are never written; the
        # next task opens the file anew, so they are kept by its path.
        self.questions = _QUESTIONS.setdefault(path, {})
        try:
            with path.open(encoding="utf-8") as f:
                for line in f:
                    try:
                        row = json.loads(line)
                        if isinstance(row.get("key"), str) and portable(row.get("lines") or []):
                            asks = _asks(row.get("asks"), row["lines"])
                            if asks is None:
                                continue  # the steps alone would answer any dialog
                            self.items[row["key"]] = list(row["lines"])
                            if asks:
                                self.asks[row["key"]] = asks
                            if row.get("spoken") is True:
                                self.spoken.add(row["key"])
                            elif (result := _hashes(row.get("result"))) and type(row.get("seen")) is int:
                                self.results[row["key"]] = (result, row["seen"])
                    except (ValueError, AttributeError, TypeError):
                        continue
        except OSError:
            pass

    @classmethod
    def in_data_dir(cls, data_dir: str) -> Macros:
        return cls(Path(data_dir).expanduser() / FILE)

    def get(self, task: str, scope: str) -> list[str] | None:
        return self.items.get(task_key(task, scope))

    def answers(self, task: str, scope: str) -> dict[int, str]:
        return self.asks.get(task_key(task, scope), {})

    def speaks(self, task: str, scope: str) -> bool:
        return task_key(task, scope) in self.spoken

    def finished(self, task: str, scope: str, before: frozenset[str] | None, now: frozenset[str] | None) -> bool:
        """A playback shows the result the model judged done TRUSTED_AFTER
        times: exactly that appeared since it started. Anything else that is
        new (an error message, say) is for the model to look at."""
        result, seen = self.results.get(task_key(task, scope), (frozenset(), 0))
        if not result or seen < TRUSTED_AFTER or before is None or now is None:
            return False
        return now - before == result

    def stands(self, task: str, scope: str, before: frozenset[str] | None, now: frozenset[str] | None) -> bool:
        """The screen says what it said before the playback, and the learned
        result is part of it. One good run is enough here: this only ends a
        wait, the judge still looks."""
        result, _ = self.results.get(task_key(task, scope), (frozenset(), 0))
        return bool(result) and now is not None and now == before and result <= now

    def learn(
        self,
        task: str,
        scope: str,
        lines: list[str],
        result: Iterable[str] = (),
        spoken: bool = False,
        proven: bool = False,
        asks: dict[int, str] | None = None,
    ) -> bool:
        """Keep a run the model judged done; False when its lines are not
        portable. result: what appeared on screen during it (`screen_state`);
        spoken: it also told the user something; proven: the result is what the
        model had predicted, which counts like TRUSTED_AFTER judged runs;
        asks: the dialog each line answered (`ask_key`), by line."""
        asks = asks or {}
        lines = [line.strip() for line in lines if line.strip()]
        if not portable(lines):
            return False
        key = task_key(task, scope)
        result = frozenset(result)
        same = self.items.get(key) == lines and self.asks.get(key, {}) == asks
        spoken = spoken or (same and key in self.spoken)
        if spoken or len(result) > MAX_RESULT:
            result = frozenset()
        old, seen = self.results.get(key, (frozenset(), 0))
        new = (result, TRUSTED_AFTER if proven else min(seen + 1, TRUSTED_AFTER) if same and result == old else 1)
        # Nothing new appeared (the result was still there from the last run):
        # that says nothing against what is known.
        if same and spoken == (key in self.spoken) and (not result or new == (old, seen)):
            return True
        self.items[key] = lines
        self.results.pop(key, None)
        self.spoken.discard(key)
        self.asks.pop(key, None)
        if asks:
            self.asks[key] = asks
        if spoken:
            self.spoken.add(key)
        if result:
            self.results[key] = new
        rows = list(self.items.items())[-MAX_MACROS:]
        self.path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self.path.with_suffix(".tmp")
        with tmp.open("w", encoding="utf-8") as f:
            for k, v in rows:
                row = {"key": k, "lines": v}
                if k in self.spoken:
                    row["spoken"] = True
                if k in self.asks:
                    row["asks"] = self.asks[k]
                if k in self.results:
                    row["result"], row["seen"] = sorted(self.results[k][0]), self.results[k][1]
                f.write(json.dumps(row, ensure_ascii=False) + "\n")
        os.chmod(tmp, 0o600)
        tmp.replace(self.path)
        return True
