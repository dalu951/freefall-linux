"""Retrain the next-step guesser from the user's own use, when it is worth it.

Run hourly (systemd user timer, see README). Each run:
1. Counts the steps the own-use recorder wrote (data_dir/own_use). Fewer
   than --min-new new ones since the last training: stop.
2. Waits for a free GPU: at least --min-free-mib of free graphics memory and
   none of the --busy programs (video editing, image generation) running.
   If one starts while training, the training is stopped and tried later.
3. Builds the own-use steps, mixes them with the user's bench runs and a
   replay sample of the public data, fine-tunes the current model for one
   epoch and evaluates old and new model on the same test sets.
4. Promotes the new model (current.pt -> the new checkpoint) only if it is
   not worse on the user's real runs and on unseen apps. Keeps the two
   newest checkpoints, deletes older ones (1.2 GB each).

Nothing leaves the machine; a Drive copy happens only if sync_drive.sh exists.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
HOME = Path.home()
DEC = HOME / ".freefall" / "decider"
TESTS = ["freefall", "own_use", "deskforge", "bench"]
REPLAY = {"deskforge_train": 6000, "groundcua_train": 4000, "gui360_train": 4000, "osworld_train": 1000}


def log(msg: str) -> None:
    print(time.strftime("%Y-%m-%d %H:%M:%S"), msg, flush=True)


def steps_total(own: Path) -> int:
    return sum(1 for f in own.glob("*.jsonl") for _ in open(f, encoding="utf-8"))


def gpu_free_mib() -> int:
    try:
        out = subprocess.run(
            ["nvidia-smi", "--query-gpu=memory.free", "--format=csv,noheader,nounits"],
            capture_output=True,
            text=True,
            timeout=20,
        ).stdout
        return int(out.split()[0])
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        return 0


def busy(names: list[str]) -> str:
    """The first busy program running, by its command line, or ''."""
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            cmd = Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="ignore").lower()
        except OSError:
            continue
        for n in names:
            if n and n in cmd and "auto_train" not in cmd and "written_train" not in cmd:
                return n
    return ""


def running(lock: Path) -> bool:
    """Does the process that wrote the lock still run? A full disk once left
    an empty one, and signal 0 to "process 0" always succeeds."""
    try:
        pid = int(lock.read_text())
        if pid <= 0:
            return False
        os.kill(pid, 0)
        return True
    except (OSError, ValueError):
        return False


def sample_lines(path: Path, n: int, rng: random.Random) -> list[str]:
    if not path.exists():
        return []
    lines = path.read_text(encoding="utf-8").splitlines()
    return rng.sample(lines, min(n, len(lines)))


def build(work: Path, data: Path, own: Path) -> int:
    sys.path.insert(0, str(HERE))
    import build_data as bd

    rng = random.Random(int(time.time()))
    parts = bd.own_use(96, rng, own)
    work.mkdir(parents=True, exist_ok=True)
    for split, rows in parts.items():
        with open(work / f"own_use_{split}.jsonl", "w", encoding="utf-8") as fh:
            for r in rows:
                fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    # the user's own steps count three times, the bench twice, plus replay
    (work / "own_use_train.jsonl").write_text(
        (work / "own_use_train.jsonl").read_text(encoding="utf-8") * 3, encoding="utf-8"
    )
    if (data / "bench_train.jsonl").exists():
        (work / "benchx2_train.jsonl").write_text(
            (data / "bench_train.jsonl").read_text(encoding="utf-8") * 2, encoding="utf-8"
        )
    replay = []
    for name, n in REPLAY.items():
        replay += sample_lines(data / f"{name}.jsonl", n, rng)
    (work / "replay_train.jsonl").write_text("\n".join(replay) + "\n", encoding="utf-8")
    for t in TESTS:
        src = data / f"{t}_test.jsonl"
        if t != "own_use" and src.exists():
            shutil.copyfile(src, work / f"{t}_test.jsonl")
    return len(parts["train"])


def train(py: str, args: list[str], busy_names: list[str], out_log: Path) -> bool:
    """Runs train.py; stops it (and returns False) when a busy program starts."""
    with open(out_log, "a", encoding="utf-8") as fh:
        p = subprocess.Popen(
            ["nice", "-n", "15", py, str(HERE / "train.py"), *args], stdout=fh, stderr=subprocess.STDOUT
        )
        while p.poll() is None:
            time.sleep(20)
            b = busy(busy_names)
            if b:
                log(f"{b} started: stopping training, trying again later")
                p.terminate()
                try:
                    p.wait(60)
                except subprocess.TimeoutExpired:
                    p.kill()
                return False
    return p.returncode == 0


def better(new: dict, old: dict, own_test: bool) -> tuple[bool, str]:
    def top1(r, k):
        return r.get(k, {}).get("top1")

    def acc95(r, k):
        return (r.get(k, {}).get("p>=0.95") or {}).get("acc")

    why = []
    ok = True
    for k, slack in (("freefall", 0.01), ("deskforge", 0.03)):
        n, o = top1(new, k), top1(old, k)
        if n is not None and o is not None:
            why.append(f"{k} {o:.3f}->{n:.3f}")
            ok &= n >= o - slack
    n, o = acc95(new, "freefall"), acc95(old, "freefall")
    if n is not None and o is not None:
        why.append(f"freefall p>=0.95 acc {o:.3f}->{n:.3f}")
        ok &= n >= o - 0.02
    if own_test:
        n, o = top1(new, "own_use"), top1(old, "own_use")
        if n is not None and o is not None:
            why.append(f"own_use {o:.3f}->{n:.3f}")
            ok &= n >= o
    return ok, ", ".join(why)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir", default=str(HOME / ".freefall"))
    ap.add_argument("--data", default=str(DEC / "data"), help="the public and bench training sets")
    ap.add_argument("--python", default=sys.executable, help="python with torch and transformers")
    ap.add_argument("--min-new", type=int, default=300)
    ap.add_argument("--min-free-mib", type=int, default=7000)
    ap.add_argument("--busy", default="/opt/resolve/bin/resolve", help="programs that need the GPU; comma-separated")
    ap.add_argument("--force", action="store_true", help="train even with few new steps")
    a = ap.parse_args()

    own = Path(a.data_dir).expanduser() / "own_use"
    auto = DEC / "auto"
    auto.mkdir(parents=True, exist_ok=True)
    lock = auto / "lock"
    try:
        fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        os.write(fd, str(os.getpid()).encode())
        os.close(fd)
    except FileExistsError:
        if running(lock):
            log("another run is active")
            return 0
        lock.write_text(str(os.getpid()))
    try:
        state_f = auto / "state.json"
        state = json.loads(state_f.read_text()) if state_f.exists() else {"trained_at_steps": 0}
        total = steps_total(own) if own.is_dir() else 0
        new = total - state.get("trained_at_steps", 0)
        if new < a.min_new and not a.force:
            log(f"{new} new own steps (of {a.min_new}): nothing to do")
            return 0
        busy_names = [b.strip().lower() for b in a.busy.split(",")]
        b = busy(busy_names)
        free = gpu_free_mib()
        if b or free < a.min_free_mib:
            log(f"GPU not free ({b or f'{free} MiB free'}): later")
            return 0
        current = DEC / "current.pt"
        base = current.resolve() if current.exists() else DEC / "run3" / "model.pt"
        stamp = time.strftime("%Y%m%d-%H%M")
        work, out = auto / f"data-{stamp}", DEC / f"auto-{stamp}"
        n_train = build(work, Path(a.data).expanduser(), own)
        own_test = (work / "own_use_test.jsonl").exists() and (work / "own_use_test.jsonl").stat().st_size > 0
        log(f"{new} new steps, {n_train} own train steps; base {base}")
        train_log = auto / f"train-{stamp}.log"
        common = ["--data", str(work), "--bs", "2", "--accum", "4", "--max-len", "1280"]
        if not train(
            a.python, [*common, "--out", str(out / "base"), "--eval-only", "--init", str(base)], busy_names, train_log
        ):
            return 0
        if not train(
            a.python,
            [*common, "--out", str(out), "--init", str(base), "--epochs", "1", "--lr", "1e-5"],
            busy_names,
            train_log,
        ):
            shutil.rmtree(out, ignore_errors=True)
            return 0
        old_r = json.loads((out / "base" / "report.json").read_text())
        new_r = json.loads((out / "report.json").read_text())
        ok, why = better(new_r, old_r, own_test)
        state["trained_at_steps"] = total
        state.setdefault("history", []).append({"at": stamp, "promoted": ok, "why": why, "steps": total})
        state_f.write_text(json.dumps(state, indent=2))
        if not ok:
            log(f"kept the old model ({why})")
            (out / "model.pt").unlink(missing_ok=True)
            return 0
        tmp = DEC / "current.pt.tmp"
        tmp.unlink(missing_ok=True)
        tmp.symlink_to(out / "model.pt")
        os.replace(tmp, current)
        log(f"promoted {out} ({why}); the brain uses it after its next restart")
        keep = {out, base.parent}
        for old in sorted(DEC.glob("auto-*"))[:-2]:
            if old not in keep:
                shutil.rmtree(old, ignore_errors=True)
        for old in sorted(auto.glob("data-*"))[:-1]:
            shutil.rmtree(old, ignore_errors=True)
        sync = DEC / "sync_drive.sh"
        if sync.exists():
            subprocess.run([str(sync)], capture_output=True, timeout=3600)
        return 0
    finally:
        lock.unlink(missing_ok=True)


if __name__ == "__main__":
    sys.exit(main())
