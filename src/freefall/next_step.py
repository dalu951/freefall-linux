"""Experimental: a small local model that guesses the planner's next command.

Shadow mode only. After every planner turn the guesser is asked, line by
line, what the next command would be, from what was known before that line:
the task, the app's element table and the commands confirmed so far. Its
guess is compared with what the planner really wrote and appended to
`<data_dir>/next_step/shadow.jsonl`. Nothing is executed from a guess; the
log only measures how often pre-acting would have been right.

Off unless the user's own config names a checkpoint
(`next_step_shadow = "~/.freefall/decider/run3/model.pt"`); a config file in
a cloned repo cannot turn it on. Runs on the CPU by default so it never
takes graphics memory from other programs (`next_step_device = "cuda"`
to change that), and in a process of its own: loading the model holds up
Python for seconds, and with it the next key of a task. Needs the `laya` extra (torch, transformers) and the Laya
checkpoint (convaiinnovations/laya, Apache-2.0, pinned revision) whose
multilingual encoder the model was trained from; scripts/next_step/ trains it.

One record per planner line:
  {"t", "task", "turn", "actual", "guess", "p", "hit", "ms", "n_cands"}
`actual` and `guess` are normalised candidates such as `press "7" [button]`.
Typed text is never logged: a `type` line becomes `type into "<field>"`.
"""

from __future__ import annotations

import ctypes
import json
import os
import queue
import re
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

LAYA_REPO = "convaiinnovations/laya"
LAYA_REVISION = "ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5"
PR_SET_PDEATHSIG = 1  # linux/prctl.h
MARK = "<start_of_turn>"
MAX_LEN = 1280
MAX_NAME = 48
HISTORY = 3
COMMON_KEYS = [
    "return",
    "escape",
    "tab",
    "backspace",
    "delete",
    "up",
    "down",
    "left",
    "right",
    "ctrl+s",
    "ctrl+c",
    "ctrl+v",
    "ctrl+x",
    "ctrl+z",
    "ctrl+a",
    "ctrl+f",
    "ctrl+n",
    "ctrl+o",
    "ctrl+p",
    "ctrl+l",
    "ctrl+t",
    "ctrl+w",
    "ctrl+b",
    "ctrl+i",
    "ctrl+u",
    "alt+tab",
    "f2",
    "home",
    "end",
    "pagedown",
]
DONE = "done"
TYPEABLE = {"field", "combo box", "document", "cell", "spin button", "password text", "terminal"}
EL_RE = re.compile(r'^#(\d+) (.+?)(?: "(.*?)")?(?: = "(.*?)")?(?: \(disabled\))? @')
ROLE = {
    "push button": "button",
    "toggle button": "toggle",
    "page tab": "tab",
    "menuitem": "menu item",
    "listitem": "list item",
    "edit": "field",
    "entry": "field",
    "text box": "field",
    "combobox": "combo box",
    "checkbox": "check box",
    "radiobutton": "radio button",
    "table cell": "cell",
    "hyperlink": "link",
}


# ------------------------------------------------------------------ parsing
def clean(name: str) -> str:
    return re.sub(r"\s+", " ", str(name or "")).strip().replace('"', "'")[:MAX_NAME]


def role_word(role: str) -> str:
    r = (role or "").lower().replace("-", " ").replace("_", " ")
    return ROLE.get(r, r) or "element"


def cand(verb: str, name: str, role: str) -> str:
    return f'{verb} "{name}" [{role}]'


def parse_elements(user: str) -> dict[str, tuple[str, str]]:
    """#N -> (name, role) from the element table of a planner turn text."""
    els = {}
    for line in user.splitlines():
        m = EL_RE.match(line)
        if m:
            els[m[1]] = (clean(m[3] or ""), role_word(m[2]))
    return els


def normalise(cmd: str, els: dict[str, tuple[str, str]]) -> str | None:
    """A planner line as a candidate, or None when it is not one (move, wait, say…)."""
    cmd = cmd.strip()
    m = re.match(r"(press|focus|type) #(\d+)", cmd)
    if m and m[2] in els and els[m[2]][0]:
        name, role = els[m[2]]
        return cand("type into" if (role in TYPEABLE or m[1] != "press") else "press", name, role)
    m = re.match(r'press "(.*)"$', cmd)
    if m:
        for name, role in els.values():
            if name == clean(m[1]):
                return cand("type into" if role in TYPEABLE else "press", name, role)
        return None
    if cmd.startswith("done"):
        return DONE
    m = re.match(r"press ([a-z0-9+]+)$", cmd)
    if m:
        return cmd
    return None


def confirmed_from(user: str) -> list[str]:
    m = re.search(r"Confirmed commands: (.*)", user)
    if not m or m[1].strip() == "none":
        return []
    return re.findall(r'(press "[^"]*"|press #\d+|type #\d+ "[^"]*"|focus #\d+|done "[^"]*"|press [a-z0-9+]+)', m[1])


def candidates(els: dict[str, tuple[str, str]]) -> list[str]:
    out: dict[str, str] = {}
    for name, role in els.values():
        if name:
            out.setdefault(name.lower() + "|" + role, cand("type into" if role in TYPEABLE else "press", name, role))
    return list(dict.fromkeys(list(out.values()) + [f"press {k}" for k in COMMON_KEYS] + [DONE]))


def steps(task: str, app: str, user: str, response: str):
    """(example, actual) per scoreable planner line, history as known before it."""
    els = parse_elements(user)
    if not els:
        return
    cands = candidates(els)
    hist = [normalise(h, els) or h for h in confirmed_from(user)]
    for line in response.splitlines():
        actual = normalise(line, els)
        if actual:
            if actual not in cands and actual.startswith("press ") and '"' not in actual:
                cands = cands + [actual]
            if actual in cands:
                yield {"task": task, "app": app, "history": hist[-HISTORY:], "cands": cands}, actual
        if line.strip():
            hist.append(actual or line.strip())


# ------------------------------------------------------------------ model
class Guesser:
    """The trained ranker; load() is slow (seconds), score() ~10 ms GPU, ~0.1 s CPU."""

    def __init__(self, checkpoint: str, device: str = "cpu"):
        self.checkpoint = os.path.expanduser(checkpoint)
        self.device = device
        self.tok = self.model = None

    def load(self) -> None:
        import torch
        from huggingface_hub import snapshot_download
        from safetensors import safe_open  # noqa: F401  (checks the extra is installed)
        from torch import nn
        from transformers import AutoTokenizer, ModernBertConfig, ModernBertModel

        d = (
            Path(
                snapshot_download(
                    LAYA_REPO,
                    revision=LAYA_REVISION,
                    allow_patterns=["multilingual/encoder/*", "multilingual/tokenizer/*"],
                )
            )
            / "multilingual"
        )
        self.tok = AutoTokenizer.from_pretrained(d / "tokenizer")

        class Blank(ModernBertModel):
            def init_weights(self):
                """No random start values: the checkpoint replaces every weight."""

        enc = Blank(ModernBertConfig(**json.loads((d / "encoder" / "config.json").read_text())))
        h = enc.config.hidden_size

        class Ranker(nn.Module):
            def __init__(self):
                super().__init__()
                self.encoder = enc
                self.head = nn.Sequential(nn.Linear(2 * h, h), nn.GELU(), nn.Linear(h, 1))

        m = Ranker()
        state = torch.load(self.checkpoint, map_location="cpu", weights_only=True, mmap=True)
        m.load_state_dict(state)
        self.model = m.to(self.device).eval()
        if self.device == "cpu":
            torch.set_num_threads(max(1, min(4, (os.cpu_count() or 2) // 2)))

    def score(self, ex: dict) -> tuple[int, float]:
        """Index of the best candidate and its probability."""
        import torch

        tok = self.tok
        mark = tok.convert_tokens_to_ids(MARK)
        hist = " ; ".join(ex["history"]) or "none"
        ids = (
            [tok.bos_token_id]
            + tok(f"task: {ex['task']} | app: {ex['app'] or '?'} | last: {hist}", add_special_tokens=False)[
                "input_ids"
            ][: MAX_LEN // 3]
            + [tok.eos_token_id]
        )
        pos = []
        for c in ex["cands"]:
            cid = tok(c, add_special_tokens=False)["input_ids"][:24]
            if len(ids) + len(cid) + 2 > MAX_LEN:
                break
            pos.append(len(ids))
            ids += [mark] + cid
        ids.append(tok.eos_token_id)
        with torch.inference_mode():
            x = torch.tensor([ids], device=self.device)
            hs = self.model.encoder(input_ids=x, attention_mask=torch.ones_like(x)).last_hidden_state
            p = torch.tensor([pos], device=self.device)
            marks = hs[0, p[0]]
            cls = hs[0, :1].expand(len(pos), -1)
            s = self.model.head(torch.cat([marks, cls], -1)).squeeze(-1).float().softmax(-1)
        i = int(s.argmax())
        return i, float(s[i])


class Shadow:
    """Scores planner turns in a background thread and logs guess against truth."""

    def __init__(self, checkpoint: str, log_path: str | Path, device: str = "cpu", guesser: Any = None):
        self.guesser = guesser or Guesser(checkpoint, device)
        self.log_path = Path(log_path).expanduser()
        self._lock = threading.Lock()
        self._loaded = guesser is not None
        self._broken = False

    def _ready(self) -> bool:
        if self._loaded:
            return True
        if self._broken:
            return False
        try:
            self.guesser.load()
            self._loaded = True
        except Exception as exc:
            self._broken = True
            print(f"note: next-step shadow off: {type(exc).__name__}: {str(exc)[:200]}", file=sys.stderr)
        return self._loaded

    def observe(self, task: str, app: str, turn: int, user: str, response: str) -> list[dict]:
        """Blocking: call from a worker thread. Returns the records it logged."""
        with self._lock:
            if not self._ready():
                return []
            recs = []
            for ex, actual in steps(task, app, user, response):
                t0 = time.perf_counter()
                try:
                    i, p = self.guesser.score(ex)
                except Exception as exc:
                    print(f"note: next-step guess failed: {exc}", file=sys.stderr)
                    continue
                guess = ex["cands"][i] if 0 <= i < len(ex["cands"]) else ""
                recs.append(
                    dict(
                        t=round(time.time(), 3),
                        task=task,
                        turn=turn,
                        actual=actual,
                        guess=guess,
                        p=round(p, 4),
                        hit=guess == actual,
                        ms=round((time.perf_counter() - t0) * 1000, 1),
                        n_cands=len(ex["cands"]),
                    )
                )
            if recs:
                self.log_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                fd = os.open(self.log_path, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
                with os.fdopen(fd, "a", encoding="utf-8") as fh:
                    for r in recs:
                        fh.write(json.dumps(r, ensure_ascii=False) + "\n")
            return recs


class ShadowProcess:
    """A Shadow in a process of its own, at the lowest priority. It starts
    with the first turn and ends with this process, which holds its stdin."""

    WAITING = 200  # turns kept while the model loads; more are dropped

    def __init__(self, checkpoint: str, log_path: str | Path, device: str = "cpu"):
        self.args = ["--observe", os.path.expanduser(checkpoint), str(log_path), device]
        self._turns: queue.Queue[dict] = queue.Queue(self.WAITING)
        self._feeder: threading.Thread | None = None
        self.child: subprocess.Popen | None = None

    def observe(self, task: str, app: str, turn: int, user: str, response: str) -> None:
        """Hand the turn over; never waits for the guesser."""
        if self._feeder is None:
            self._feeder = threading.Thread(target=self._feed, name="next-step", daemon=True)
            self._feeder.start()
        try:
            self._turns.put_nowait(dict(task=task, app=app, turn=turn, user=user, response=response))
        except queue.Full:
            pass  # still loading: the log only measures, a few turns less do not matter

    def _feed(self) -> None:
        try:
            # -P: no module from the working folder.
            self.child = subprocess.Popen(
                [sys.executable, "-P", "-m", "freefall.next_step", *self.args],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                # One thread loads fastest on a busy computer; `load` sets how many score.
                env={**os.environ, "OMP_NUM_THREADS": "1"},
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            while True:
                self.child.stdin.write(json.dumps(self._turns.get()).encode() + b"\n")
                self.child.stdin.flush()
        except OSError as exc:
            print(f"note: next-step shadow off: {exc}", file=sys.stderr)


def _serve(checkpoint: str, log_path: str, device: str) -> None:
    """The process of a ShadowProcess: one turn per line of stdin."""
    if sys.platform == "linux":
        # The kernel ends this process with the thread that started it (`_feed`,
        # which lasts as long as the brain). On a busy computer the thread below
        # took up to 16 s to notice, at this priority and while Python imports.
        ctypes.CDLL(None).prctl(PR_SET_PDEATHSIG, signal.SIGKILL)
    signal.signal(signal.SIGINT, signal.SIG_IGN)  # Ctrl+C is for the parent; stdin ends with it
    if hasattr(os, "nice"):
        os.nice(19)
    turns: queue.SimpleQueue[bytes] = queue.SimpleQueue()

    def read() -> None:
        for line in sys.stdin.buffer:
            turns.put(line)
        os._exit(0)  # the parent is gone: end at once, also in the middle of loading

    threading.Thread(target=read, name="stdin", daemon=True).start()
    shadow = Shadow(checkpoint, log_path, device)
    while True:
        shadow.observe(**json.loads(turns.get()))


_shared: dict[tuple, ShadowProcess] = {}


def shared(cfg: Any) -> ShadowProcess | None:
    """The process's shadow guesser when the user's config names a checkpoint."""
    ckpt = getattr(cfg, "next_step_shadow", "") or ""
    if not ckpt.strip():
        return None
    data_dir = getattr(cfg, "data_dir", "") or str(Path.home() / ".freefall")
    key = (ckpt, getattr(cfg, "next_step_device", "cpu"), data_dir)
    if key not in _shared:
        _shared[key] = ShadowProcess(ckpt, Path(data_dir).expanduser() / "next_step" / "shadow.jsonl", key[1])
    return _shared[key]


def report(path: str | Path, thresholds=(0.5, 0.8, 0.9, 0.95)) -> dict:
    """Hit rate overall and among guesses at or above each probability."""
    rows = [json.loads(line) for line in open(Path(path).expanduser(), encoding="utf-8") if line.strip()]
    out: dict[str, Any] = {"n": len(rows), "hit": sum(r["hit"] for r in rows) / max(1, len(rows))}
    for t in thresholds:
        sel = [r for r in rows if r["p"] >= t]
        out[f"p>={t}"] = {
            "share": len(sel) / max(1, len(rows)),
            "hit": (sum(r["hit"] for r in sel) / len(sel)) if sel else None,
        }
    return out


if __name__ == "__main__":  # python -m freefall.next_step [shadow.jsonl]
    if sys.argv[1:2] == ["--observe"]:
        _serve(*sys.argv[2:5])
        sys.exit()
    p = sys.argv[1] if len(sys.argv) > 1 else str(Path.home() / ".freefall" / "next_step" / "shadow.jsonl")
    print(json.dumps(report(p), indent=2))
