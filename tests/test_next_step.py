"""Shadow next-step guesser: parsing, logging, report. No model download: a fake guesser."""

import json
import time
from types import SimpleNamespace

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


def test_the_guesser_runs_in_its_own_process_and_ends_with_its_stdin(tmp_path):
    from freefall.config import Config

    cfg = Config(next_step_shadow=str(tmp_path / "missing.pt"), data_dir=str(tmp_path))
    sh = ns.shared(cfg)
    assert sh is ns.shared(cfg)
    t0 = time.monotonic()
    sh.observe("trage Anna ein", "formular-test", 1, USER, RESPONSE)
    assert time.monotonic() - t0 < 0.5  # neither the start nor the load is waited for
    while sh.child is None and time.monotonic() - t0 < 10:
        time.sleep(0.01)
    assert sh.child.poll() is None
    while not sh._turns.empty() and time.monotonic() - t0 < 10:
        time.sleep(0.01)
    time.sleep(0.1)
    sh.child.stdin.close()
    assert sh.child.wait(60) == 0


def test_the_process_scores_each_line_it_reads(tmp_path, monkeypatch):
    log = tmp_path / "s.jsonl"
    shadow = ns.Shadow
    guesser = FakeGuesser('press "Speichern" [button]')
    monkeypatch.setattr(ns, "Shadow", lambda ckpt, path, device: shadow(ckpt, path, device, guesser=guesser))
    monkeypatch.setattr(ns.os, "nice", lambda n: None, raising=False)
    monkeypatch.setattr(ns.signal, "signal", lambda *a: None)
    turn = dict(task="trage Anna ein", app="formular-test", turn=2, user=USER, response=RESPONSE)
    lines = [json.dumps(turn).encode() + b"\n"] * 2
    monkeypatch.setattr(ns.sys, "stdin", SimpleNamespace(buffer=lines))
    ns._serve("unused", str(log), "cpu")
    assert len(log.read_text().splitlines()) == 6
