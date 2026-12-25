"""Make the guesser's probabilities honest again, without training.

    python scripts/next_step/calibrate.py --ckpt NEW/model.pt --old ~/.freefall/decider/current.pt --out NEW/calibrated.pt

Divides all scores by one number (the temperature). That never changes which
candidate wins, only how sure the guesser says it is. Each test set is judged
with the temperature found on the other test sets. The number is written into
the weights of the last layer, so nothing has to know about it at runtime.
"""

from __future__ import annotations

import argparse
import json
import tempfile
import time
from pathlib import Path

import torch
from auto_train import DEC, gpu_free_mib, log
from model import collate, load_base
from train import read, save
from written_train import build

GRID = [round(0.5 + 0.05 * i, 2) for i in range(91)]


@torch.no_grad()
def scores(tok, model, rows, max_len, device, bs=8) -> list[tuple[torch.Tensor, int]]:
    model.eval()
    out = []
    for i in range(0, len(rows), bs):
        ids, att, mpos, mmask, labels, _ = collate(tok, rows[i : i + bs], max_len, device)
        with torch.autocast(device_type=device.split(":")[0], dtype=torch.bfloat16, enabled=device != "cpu"):
            s = model(ids, att, mpos, mmask).float().cpu()
        out += [(s[b][mmask[b].cpu()], int(labels[b])) for b in range(len(s))]
    return out


def loss(rows, t: float) -> float:
    kept = [float(-(s / t).log_softmax(-1)[label]) for s, label in rows if label >= 0]
    return sum(kept) / max(1, len(kept))


def fit(sets: list[list]) -> float:
    """The temperature with the smallest mean loss; every set counts the same."""
    return min(GRID, key=lambda t: sum(loss(rows, t) for rows in sets))


def sure(rows, t: float, p_min: float = 0.9) -> tuple[float, float, float]:
    """Share of steps with p >= p_min, how many of them are right, and wrong ones among all steps."""
    hits = [int(s.argmax()) == label for s, label in rows if float((s / t).softmax(-1).max()) >= p_min]
    n = max(1, len(rows))
    return len(hits) / n, sum(hits) / max(1, len(hits)), (len(hits) - sum(hits)) / n


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ckpt", type=Path, required=True)
    ap.add_argument("--old", type=Path, default=DEC / "current.pt")
    ap.add_argument("--data", type=Path, default=DEC / "data")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--max-len", type=int, default=1280)
    ap.add_argument("--min-free-mib", type=int, default=5000)
    ap.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
    a = ap.parse_args()
    while a.device != "cpu" and gpu_free_mib() < a.min_free_mib:
        time.sleep(60)
    with tempfile.TemporaryDirectory() as tmp:
        build(Path(tmp), a.data)
        tests = {f.stem.removesuffix("_test"): read(f) for f in sorted(Path(tmp).glob("*_test.jsonl"))}
    tok, model = load_base(a.device)
    report: dict = {}
    for which, ckpt in (("old", a.old), ("new", a.ckpt)):
        model.load_state_dict(torch.load(ckpt, map_location=a.device))
        got = {name: scores(tok, model, rows, a.max_len, a.device) for name, rows in tests.items()}
        report[which] = {"temperature": fit(list(got.values()))}
        for name, rows in got.items():
            t = fit([r for n, r in got.items() if n != name] or [rows])
            report[which][name] = {"n": len(rows), "t": t, "raw": sure(rows, 1.0), "calibrated": sure(rows, t)}
    for name in tests:
        for which in ("old", "new"):
            r = report[which][name]
            raw, cal = ("/".join(f"{x:.1%}" for x in r[k]) for k in ("raw", "calibrated"))
            log(f"{name} {which}: T {r['t']}, p>=0.9 share/right/wrong of all {raw} -> {cal}")
    t = report["new"]["temperature"]
    state = model.state_dict()  # the new checkpoint, loaded last
    for k in ("head.2.weight", "head.2.bias"):
        state[k] = state[k] / t
    save(state, a.out)
    a.out.with_suffix(".json").write_text(json.dumps(report, indent=2))
    log(f"temperature {t}, written to {a.out}")


if __name__ == "__main__":
    main()
