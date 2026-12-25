"""The made-up examples for the next-step guesser fit their format."""

import json
import random
import sys
from pathlib import Path

HERE = Path(__file__).parent.parent / "scripts" / "next_step"
sys.path.insert(0, str(HERE))
import build_data as bd  # noqa: E402

GOOD = {
    "app": "Files",
    "screens": {
        "a": [["New Folder", "push button"], *[[f"f{i}", "cell"] for i in range(6)]],
        "b": [["Name", "entry"], *[[f"b{i}", "button"] for i in range(6)]],
    },
    "tasks": [
        {
            "task": "make a folder",
            "steps": [
                ["a", 'press "New Folder" [button]'],
                ["b", 'type into "Name" [field]'],
                ["b", "press return"],
                ["a", "done"],
            ],
        }
    ],
}


def test_every_written_file_is_fine():
    files = sorted((HERE / "written").glob("*.json"))
    assert len(files) == 48
    for f in files:
        assert bd.written_problems(json.loads(f.read_text(encoding="utf-8"))) == [], f.name


def test_a_step_that_is_not_on_its_screen_is_found():
    assert bd.written_problems(GOOD) == []
    bad = json.loads(json.dumps(GOOD))
    bad["tasks"][0]["steps"][1][0] = "a"
    assert "is not on screen 'a'" in bd.written_problems(bad)[0]
    bad["tasks"][0]["steps"] = [["a", "done"], ["a", "done"]]
    assert any("exactly one done" in p for p in bd.written_problems(bad))


def test_examples_carry_the_right_label_and_keep_apps_apart():
    parts = bd.written(96, random.Random(1))
    assert parts["train"] and parts["test"]
    apps = [{r["group"].split("|")[0].rpartition("_")[0] for r in parts[s]} for s in ("train", "test")]
    assert not apps[0] & apps[1]
    sums = bd.sums(96, random.Random(1), 50)["train"]
    steps = [r["cands"][r["label"]] for r in sums if r["group"] == sums[0]["group"]]
    assert steps[-2:] == ['press "=" [button]', "done"]


def test_an_empty_lock_does_not_stop_the_hourly_training(tmp_path):
    import os

    import auto_train

    lock = tmp_path / "lock"
    for text, active in (("", False), ("0", False), (str(os.getpid()), True)):
        lock.write_text(text)
        assert auto_train.running(lock) is active
