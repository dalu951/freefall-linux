"""Local-only JSONL log of timings and events. Nothing ever leaves the machine.

One file per session under `runs/`. Each line is a JSON object with `t`
(session seconds), `type` and fields. Frames are not stored, only their
sizes and timestamps. Typed text is stored, so treat runs/ as private.

A disk can take seconds for one write while something else keeps it busy, so
a thread of its own writes the lines and no action waits for the log.
"""

from __future__ import annotations

import asyncio
import json
import os
import queue
import sys
import threading
import time
import uuid
from codecs import BOM_UTF8
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

from .clock import SessionClock


CLOSE_WAIT_S = 5.0  # for a slow disk to take the last lines
# The event loop answers this often, and a longer silence is logged.
STALL_CHECK_S = 0.05
STALL_S = 0.3


class Telemetry:
    def __init__(self, runs_dir: str | Path, clock: SessionClock, session_id: str | None = None, enabled: bool = True):
        self.clock = clock
        self.session_id = session_id or time.strftime("%Y%m%d-%H%M%S-") + uuid.uuid4().hex[:6]
        self.enabled = enabled
        self.path: Path | None = None
        self._fh = None
        if enabled:
            d = Path(runs_dir)
            # Typed text lands here: a new runs dir and every log are owner-only.
            # An existing dir keeps the mode its owner gave it.
            d.mkdir(mode=0o700, parents=True, exist_ok=True)
            self.path = d / f"{self.session_id}.jsonl"
            fd = os.open(self.path, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
            self._fh = os.fdopen(fd, "a", encoding="utf-8")
            self._lines: queue.SimpleQueue[str | threading.Event | None] = queue.SimpleQueue()
            self._writer = threading.Thread(target=self._write, args=(self._fh,), name="run-log", daemon=True)
            self._writer.start()

    def event(self, type_: str, **fields: Any) -> None:
        if not self._fh:
            return
        rec = {"t": round(self.clock.now(), 4), "type": type_, **fields}
        self._lines.put(json.dumps(rec, default=str) + "\n")

    def _write(self, fh) -> None:
        failed = False
        with fh:
            while (item := self._lines.get()) is not None:
                if isinstance(item, threading.Event):
                    item.set()
                    continue
                try:
                    fh.write(item)
                    fh.flush()
                except OSError as exc:  # a full disk costs the log, not the run
                    if not failed:
                        print(f"note: run log not written: {exc}", file=sys.stderr)
                    failed = True

    def flush(self) -> None:
        """Wait until every event so far is in the file."""
        if self._fh:
            done = threading.Event()
            self._lines.put(done)
            done.wait(CLOSE_WAIT_S)

    def close(self) -> None:
        if self._fh:
            self._fh = None
            self._lines.put(None)
            self._writer.join(CLOSE_WAIT_S)

    @contextmanager
    def stalls(self, loop: asyncio.AbstractEventLoop) -> Iterator[None]:
        """Log each time `loop` (this thread's) stands still for over STALL_S:
        for how long and in which code. `whole`: the watching thread stood
        still too, so the computer or the interpreter was busy, not that code."""
        if not self._fh:
            yield
            return
        loop_thread, over = threading.get_ident(), threading.Event()
        beat = [time.monotonic()]

        def tick() -> None:
            nonlocal handle
            beat[0] = time.monotonic()
            handle = loop.call_later(STALL_CHECK_S, tick)

        def watch() -> None:
            stuck, where, own = 0.0, "", 0.0
            last = time.monotonic()
            while not over.wait(STALL_CHECK_S):
                now = time.monotonic()
                gap, last = now - last, now
                if beat[0] == stuck:
                    own = max(own, gap)
                    continue  # the same stall goes on
                if stuck:
                    self.event("stall", s=round(beat[0] - stuck, 2), where=where, whole=own > STALL_S)
                    stuck = 0.0
                if now - beat[0] > STALL_S:
                    stuck, own = beat[0], gap
                    where = _where(sys._current_frames().get(loop_thread))

        handle = loop.call_later(0, tick)
        watcher = threading.Thread(target=watch, name="stalls", daemon=True)
        watcher.start()
        try:
            yield
        finally:
            over.set()
            handle.cancel()


def _where(frame) -> str:
    """The innermost calls, as file:line function. No values."""
    out = []
    while frame is not None and len(out) < 6:
        code = frame.f_code
        out.append(f"{Path(code.co_filename).name}:{frame.f_lineno} {code.co_name}")
        frame = frame.f_back
    return " < ".join(out)


class RunRecordError(ValueError):
    def __init__(self, line: int, message: str, *, unterminated: bool = False) -> None:
        super().__init__(f"line {line}: {message}")
        self.unterminated = unterminated


def iter_run(path: str | Path) -> Iterator[dict[str, Any]]:
    """Read events in order, identifying a possibly interrupted final write."""
    path = Path(path)
    if path.exists() and not path.is_file():
        # A device such as /dev/zero, or a FIFO: reading it never ends, so it
        # is not a run log. Reported like any other unreadable record.
        raise RunRecordError(0, "not a regular file")
    with path.open("rb") as fh:
        for lineno, row in enumerate(fh, 1):
            # Windows PowerShell may prepend a BOM to the file, never to each record.
            if lineno == 1:
                row = row.removeprefix(BOM_UTF8)
            if not row.strip():
                continue
            unterminated = not row.endswith(b"\n")
            # Decode each record separately so a partial UTF-8 sequence at EOF
            # does not prevent earlier records from being read.
            try:
                line = row.decode("utf-8")
            except UnicodeDecodeError as exc:
                raise RunRecordError(
                    lineno,
                    "invalid UTF-8",
                    unterminated=unterminated and exc.reason == "unexpected end of data",
                ) from None
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                raise RunRecordError(lineno, "invalid JSON record", unterminated=unterminated) from None
            if not isinstance(record, dict) or not isinstance(record.get("type"), str):
                raise RunRecordError(lineno, "expected an event object with a string type")
            yield record


def read_run(path: str | Path) -> list[dict[str, Any]]:
    return list(iter_run(path))
