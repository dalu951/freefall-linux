"""Opt-in training examples: off by default, owner-only files, one record per
planner turn and one per run, without the user's private memory."""

import asyncio
import json
import os
import stat

from freefall.config import Config
from freefall.training import TrainingRecorder, recorder_for

from test_brain import make


def test_recording_is_off_unless_the_user_turns_it_on(tmp_path):
    cfg = Config()
    cfg.data_dir = str(tmp_path)
    assert recorder_for(cfg, "s1") is None
    assert not (tmp_path / "training").exists()
    cfg.record_training = True
    rec = recorder_for(cfg, "s1")
    assert rec is not None and rec.dir == tmp_path / "training" / "s1"
    rec.close()


def test_a_run_writes_turns_and_its_outcome(tmp_path):
    rec = TrainingRecorder(tmp_path, "s1")
    brain, provider, backend, _ = make(["click 10 10\n", 'done "clicked"\n'])
    brain.training = rec
    brain.hints = ["secret memory"]
    brain.private_hints = ["secret memory"]
    result = asyncio.run(brain.run("click the thing"))
    rec.close()
    rows = [json.loads(line) for line in (rec.dir / "examples.jsonl").read_text().splitlines()]
    turns = [r for r in rows if r["kind"] == "turn"]
    runs = [r for r in rows if r["kind"] == "run"]
    assert [t["turn"] for t in turns] == [1, 2]
    assert turns[0]["response"] == "click 10 10\n" and turns[0]["task"] == "click the thing"
    assert turns[0]["system"] and "click the thing" in turns[0]["user"]
    assert all("secret memory" not in t["user"] for t in turns)
    assert runs == [
        dict(
            kind="run",
            run=1,
            task="click the thing",
            status=result.status,
            summary=result.summary,
            verified_p=result.verified_p,
            turns=2,
            actions=runs[0]["actions"],
        )
    ]
    for name in turns[0]["images"]:
        assert (rec.dir / name).is_file()
        assert stat.S_IMODE(os.stat(rec.dir / name).st_mode) == 0o600
    assert stat.S_IMODE(os.stat(rec.dir).st_mode) == 0o700
    assert stat.S_IMODE(os.stat(rec.dir / "examples.jsonl").st_mode) == 0o600


def test_a_cloned_repo_config_cannot_turn_recording_on():
    from freefall.config import CWD_CONFIG_UNTRUSTED

    assert "record_training" in CWD_CONFIG_UNTRUSTED
