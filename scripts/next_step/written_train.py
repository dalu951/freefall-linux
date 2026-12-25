"""Fine-tune the current guesser with the made-up tasks (written.md) and compare it with the old one.

    python scripts/next_step/written_train.py --hours 5

Waits until none of the --busy programs run and enough graphics memory is
free, and stops for them while it trains. The new checkpoint goes to a folder
of its own; `current.pt` stays as it is. Started again with the same --out,
a run that was cut short goes on from its last save.
"""

from __future__ import annotations

import argparse
import json
import random
import shutil
import sys
import time
from pathlib import Path

import build_data as bd
from auto_train import DEC, REPLAY, busy, gpu_free_mib, log, sample_lines, train

TESTS = {"freefall": 0, "bench": 0, "osworld": 0, "groundcua": 600, "deskforge": 600, "gui360": 600}  # 0: all


def build(work: Path, data: Path) -> None:
    rng = random.Random(7)
    work.mkdir(parents=True, exist_ok=True)
    for name, times in (("written", 3), ("sums", 1)):
        for split, rows in getattr(bd, name)(96, rng).items():
            lines = [json.dumps(r, ensure_ascii=False) for r in rows] * (times if split == "train" else 1)
            (work / f"{name}_{split}.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")
    replay = sample_lines(data / "bench_train.jsonl", 10**6, rng)
    for name, n in REPLAY.items():
        replay += sample_lines(data / f"{name}.jsonl", n, rng)
    (work / "replay_train.jsonl").write_text("\n".join(replay) + "\n", encoding="utf-8")
    for name, n in TESTS.items():
        if rows := sample_lines(data / f"{name}_test.jsonl", n or 10**6, rng):
            (work / f"{name}_test.jsonl").write_text("\n".join(rows) + "\n", encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--data", type=Path, default=DEC / "data")
    ap.add_argument("--init", type=Path, default=DEC / "current.pt")
    ap.add_argument("--out", type=Path, default=DEC / time.strftime("written-%Y%m%d-%H%M"))
    ap.add_argument("--hours", type=float, default=5, help="give up waiting and training after this long")
    ap.add_argument("--min-free-mib", type=int, default=5000)
    ap.add_argument("--busy", default="/opt/resolve/bin/resolve", help="programs that need the GPU; comma-separated")
    a = ap.parse_args()
    end = time.monotonic() + a.hours * 3600
    names = [b.strip().lower() for b in a.busy.split(",")]
    work = a.out / "data"
    build(work, a.data)
    common = ["--data", str(work), "--bs", "2", "--accum", "4", "--init", str(a.init.resolve())]
    jobs = [
        (a.out / "old", [*common, "--eval-only"]),
        (a.out / "new", [*common, "--epochs", "1", "--lr", "1e-5"]),
    ]
    failed = 0
    for out, args in jobs:
        while not (out / "report.json").exists():
            if time.monotonic() > end:
                log("out of time")
                return 1
            if busy(names) or gpu_free_mib() < a.min_free_mib:
                time.sleep(60)
                continue
            log(f"start {out.name}")
            if not train(sys.executable, [*args, "--out", str(out)], names, a.out / "train.log"):
                failed += not busy(names)
                if failed >= 3:
                    log("training failed three times, see train.log")
                    return 1
                time.sleep(60)
    old, new = (json.loads((out / "report.json").read_text()) for out, _ in jobs)
    for name in sorted(k for k in new if isinstance(new[k], dict)):
        o, n = old[name], new[name]
        sure = [f"{r['p>=0.9']['coverage']:.0%}/{r['p>=0.9']['acc'] or 0:.0%}" for r in (o, n)]
        log(f"{name}: {n['n']} steps, right {o['top1']:.1%} -> {n['top1']:.1%}, p>=0.9 {sure[0]} -> {sure[1]}")
        for k, v in n["by_kind"].items():
            log(f"  {k}: {v['n']} steps, right {o['by_kind'][k]['top1']:.1%} -> {v['top1']:.1%}")
    shutil.rmtree(work)
    return 0


if __name__ == "__main__":
    sys.exit(main())
