"""Opt-in local recording of planner turns as fine-tuning examples.

Off unless the user turns it on (`record_training = true` in their own config,
`FREEFALL_RECORD_TRAINING=1` or `freefall serve --record-training`); a config
file in a cloned repo cannot turn it on. Nothing leaves the machine.

Layout under `<data_dir>/training/<session>/` (owner-only, 0700/0600):

    examples.jsonl   one JSON object per line
    r1-t1-0.jpg      the screenshot(s) the model saw on run 1, turn 1

Two kinds of records:

    {"kind": "turn", "run": 1, "turn": 1, "task": ..., "system": ..., "user": ...,
     "images": ["r1-t1-0.jpg"], "response": "open \"Taschenrechner\"\n"}
    {"kind": "run", "run": 1, "task": ..., "status": "done", "verified_p": 0.93,
     "summary": ..., "turns": 2, "actions": ["open \"Taschenrechner\" (ok)", ...]}

A turn is a chat example as the model saw it (system prompt, user text with
the element table, screenshots) and what it answered. The run record says
how the task ended, so a training set can keep only verified runs, or turns
whose lines were not refused. `user` is the same text as the run log's: the
user's private memory and per-app notes are left out.

Screenshots show whatever was on screen, and typed text is in the answers:
treat the folder as private, like `runs/`.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any


class TrainingRecorder:
    def __init__(self, root: str | Path, session_id: str):
        self.dir = Path(root).expanduser() / session_id
        self.dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(self.dir, 0o700)
        fd = os.open(self.dir / "examples.jsonl", os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
        self._fh = os.fdopen(fd, "a", encoding="utf-8")
        self.run = 0
        self.task = ""

    def _write(self, rec: dict[str, Any]) -> None:
        if self._fh is None:
            return
        self._fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
        self._fh.flush()

    def _image(self, name: str, data: bytes) -> None:
        fd = os.open(self.dir / name, os.O_CREAT | os.O_TRUNC | os.O_WRONLY, 0o600)
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)

    def start(self, task: str) -> None:
        self.run += 1
        self.task = task

    def turn(self, turn: int, system: str, user: str, images: list[tuple[bytes, str]], response: str) -> None:
        """One planner turn. `images`: (encoded bytes, mime) in prompt order."""
        names = []
        for i, (data, mime) in enumerate(images):
            ext = "png" if mime.endswith("png") else "jpg"
            name = f"r{self.run}-t{turn}-{i}.{ext}"
            self._image(name, data)
            names.append(name)
        self._write(
            dict(
                kind="turn",
                run=self.run,
                turn=turn,
                task=self.task,
                system=system,
                user=user,
                images=names,
                response=response,
            )
        )

    def finish(self, status: str, summary: str, turns: int, verified_p: float | None, actions: list[str]) -> None:
        self._write(
            dict(
                kind="run",
                run=self.run,
                task=self.task,
                status=status,
                summary=summary,
                verified_p=verified_p,
                turns=turns,
                actions=actions[-40:],
            )
        )

    def close(self) -> None:
        if self._fh is not None:
            self._fh.close()
            self._fh = None


def recorder_for(cfg: Any, session_id: str) -> TrainingRecorder | None:
    """The session's recorder when the user turned recording on, else None."""
    if not getattr(cfg, "record_training", False):
        return None
    root = Path(getattr(cfg, "data_dir", "") or Path.home() / ".freefall") / "training"
    return TrainingRecorder(root, session_id)
