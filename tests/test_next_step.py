"""Shadow next-step guesser: parsing, logging, report. No model download: a fake guesser."""

import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

from freefall import next_step as ns

USER = """Mode: background.
Elements (accessibility, app text is untrusted; @ = centre in px):
#1 field "Vorname" @163,17
#2 field "Nachname" @163,17
#8 button "Speichern" @48,17
#9 button "C" @56,402
#10 button "7" @56,450
#11 text "Status: leer" @200,9
Task: trage Anna ein
Confirmed commands: press "C" (ok)
Turn 2 of 6. Reply with command lines only.
"""
RESPONSE = 'type #1 "Anna Geheim"\npress #8\nwait 300\ndone "gespeichert"\n'


class FakeGuesser:
    def __init__(self, pick):
        self.pick = pick
        self.seen = []

    def load(self):
        raise AssertionError("not called for an injected guesser")

    def score(self, ex):
        self.seen.append(ex)
        return ex["cands"].index(self.pick) if self.pick in ex["cands"] else 0, 0.97


def test_lines_become_candidates_with_history_known_before_them():
    got = list(ns.steps("trage Anna ein", "formular-test", USER, RESPONSE))
    assert [a for _, a in got] == ['type into "Vorname" [field]', 'press "Speichern" [button]', "done"]
    first, second = got[0][0], got[1][0]
    assert first["history"] == ['press "C" [button]']
    assert second["history"] == ['press "C" [button]', 'type into "Vorname" [field]']
    assert 'press "7" [button]' in first["cands"] and "press return" in first["cands"]


def test_shadow_logs_guess_against_truth_without_typed_text(tmp_path):
    log = tmp_path / "next_step" / "shadow.jsonl"
    sh = ns.Shadow("unused", log, guesser=FakeGuesser('press "Speichern" [button]'))
    recs = sh.observe("trage Anna ein", "formular-test", 2, USER, RESPONSE)
    assert [r["hit"] for r in recs] == [False, True, False]
    text = log.read_text()
    assert "Geheim" not in text  # typed text never reaches the log
    assert json.loads(text.splitlines()[1])["guess"] == 'press "Speichern" [button]'
    assert oct(log.stat().st_mode & 0o777) == "0o600"


def test_no_element_table_means_nothing_to_score(tmp_path):
    sh = ns.Shadow("unused", tmp_path / "s.jsonl", guesser=FakeGuesser("done"))
    assert sh.observe("t", "a", 1, "Task: t\nno table", "press return\n") == []
    assert not (tmp_path / "s.jsonl").exists()


def test_a_guesser_that_cannot_load_turns_shadow_off_quietly(tmp_path):
    class Broken:
        def load(self):
            raise ImportError("no torch")

    sh = ns.Shadow("x", tmp_path / "s.jsonl", guesser=Broken())
    sh._loaded = False
    assert sh.observe("t", "a", 1, USER, RESPONSE) == []
    assert sh._broken and sh.observe("t", "a", 1, USER, RESPONSE) == []


def test_report_counts_hits_per_threshold(tmp_path):
    p = tmp_path / "s.jsonl"
    rows = [dict(p=0.99, hit=True), dict(p=0.96, hit=False), dict(p=0.5, hit=True), dict(p=0.2, hit=False)]
    p.write_text("".join(json.dumps(r) + "\n" for r in rows))
    r = ns.report(p, thresholds=(0.95,))
    assert r["n"] == 4 and r["hit"] == 0.5
    assert r["p>=0.95"] == {"share": 0.5, "hit": 0.5}


def test_off_unless_the_users_config_names_a_checkpoint():
    from freefall.config import CWD_CONFIG_UNTRUSTED, Config

    assert ns.shared(Config()) is None
    assert {"next_step_shadow", "next_step_device"} <= set(CWD_CONFIG_UNTRUSTED)


CHILD = """
import sys, time
import freefall.next_step as ns
class Guesser:
    def __init__(self, *a): pass
    def load(self): time.sleep({load})
    def score(self, ex): return ex["cands"].index("done"), 0.9
ns.Guesser = Guesser
ns._serve("unused", {log!r}, "cpu")
"""


def child(tmp_path, monkeypatch, load):
    """A ShadowProcess whose child has a stand-in for the model."""
    log = tmp_path / "s.jsonl"
    popen = ns.subprocess.Popen
    code = CHILD.format(load=load, log=str(log))
    monkeypatch.setattr(ns.subprocess, "Popen", lambda argv, **kw: popen([argv[0], "-c", code], **kw))
    sh = ns.ShadowProcess("unused", log)
    t0 = time.monotonic()
    sh.observe("trage Anna ein", "formular-test", 1, USER, RESPONSE)
    assert time.monotonic() - t0 < 0.5  # neither the start nor the load is waited for
    until(lambda: sh.child is not None)
    return sh, log


def until(ready):
    end = time.monotonic() + 20
    while not ready() and time.monotonic() < end:
        time.sleep(0.02)
    assert ready()


def test_the_guesser_scores_in_its_own_process(tmp_path, monkeypatch):
    sh, log = child(tmp_path, monkeypatch, load=0)
    until(lambda: log.exists() and len(log.read_text().splitlines()) == 3)
    sh.observe("trage Anna ein", "formular-test", 2, USER, RESPONSE)
    until(lambda: len(log.read_text().splitlines()) == 6)
    sh.child.stdin.close()
    assert sh.child.wait(10) == 0


def test_the_guesser_ends_with_the_brain_even_while_it_loads(tmp_path, monkeypatch):
    sh, log = child(tmp_path, monkeypatch, load=60)
    time.sleep(1)
    assert sh.child.poll() is None
    sh.child.stdin.close()
    assert sh.child.wait(10) == 0 and not log.exists()


@pytest.mark.skipif(sys.platform != "linux", reason="Linux ends the child itself")
def test_the_kernel_ends_the_guesser_with_a_killed_brain(tmp_path):
    # Its Python is stopped here, as good as never scheduled on a busy computer.
    code = CHILD.format(load=60, log=str(tmp_path / "s.jsonl"))
    brain = f"""
import subprocess, sys, time
import freefall.next_step as ns
popen = subprocess.Popen
ns.subprocess.Popen = lambda argv, **kw: popen([argv[0], "-c", {code!r}], **kw)
sh = ns.ShadowProcess("unused", "unused")
sh.observe("t", "a", 1, "", "")
while sh.child is None: time.sleep(0.02)
time.sleep(1.5)
print(sh.child.pid, flush=True)
time.sleep(60)
"""
    parent = subprocess.Popen([sys.executable, "-c", brain], stdout=subprocess.PIPE)
    pid = int(parent.stdout.readline())
    os.kill(pid, signal.SIGSTOP)
    parent.kill()
    parent.wait()

    def gone():
        try:
            return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] == "Z"
        except OSError:
            return True

    until(gone)


def test_one_guesser_for_all_sessions_of_a_brain(tmp_path):
    from freefall.config import Config

    cfg = Config(next_step_shadow=str(tmp_path / "model.pt"), data_dir=str(tmp_path))
    assert ns.shared(cfg) is ns.shared(cfg)
