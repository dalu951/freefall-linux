"""Untrained Laya as next-step predictor, for comparison with the trained ranker.

Each step becomes one typed `choice` question whose options are the candidate
commands; Laya answers with a probability per option.

    PYTHONPATH=~/.freefall/decider/laya_lib python scripts/next_step/eval_laya.py --n 300
"""

from __future__ import annotations

import argparse
import glob
import json
import random
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from model import LAYA_REVISION, context_text  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--data", default=str(Path.home() / ".freefall/decider/data"))
    ap.add_argument("--n", type=int, default=300, help="steps per test set (random sample)")
    ap.add_argument("--model", default="multilingual", choices=["multilingual", "english"])
    ap.add_argument("--out", default=str(Path.home() / ".freefall/decider/laya_zero_shot.json"))
    a = ap.parse_args()
    import laya
    import torch

    dev = "cuda" if torch.cuda.is_available() else "cpu"
    agent = laya.load(
        "convaiinnovations/laya",
        revision=LAYA_REVISION,
        device=dev,
        vegaml=False,
        subfolder="multilingual" if a.model == "multilingual" else None,
    )
    rng = random.Random(3)
    report = {}
    for f in sorted(glob.glob(f"{a.data}/*_test.jsonl")):
        rows = [json.loads(line) for line in open(f, encoding="utf-8")]
        rows = rng.sample(rows, min(a.n, len(rows)))
        hits, conf, t0 = [], [], time.perf_counter()
        for ex in rows:
            q = {
                "next": {
                    "type": "choice",
                    "instructions": "Which command should the computer assistant run next?",
                    "criteria": {f"c{i}": c for i, c in enumerate(ex["cands"])},
                }
            }
            try:
                r = agent.predict(context_text(ex), q)["answers"]["next"]
                pick = r.get("choice")
                p = (r.get("probabilities") or {}).get(pick, 0.0)
            except Exception as exc:  # too many options for its context, etc.
                pick, p = None, 0.0
                print("error:", exc, file=sys.stderr)
            hits.append(pick == f"c{ex['label']}")
            conf.append(float(p))
        name = Path(f).stem.removesuffix("_test")
        out = {
            "n": len(rows),
            "top1": sum(hits) / max(1, len(rows)),
            "ms_per_step": round((time.perf_counter() - t0) * 1000 / max(1, len(rows)), 1),
        }
        for t in (0.5, 0.8, 0.9):
            sel = [h for h, c in zip(hits, conf) if c >= t]
            out[f"p>={t}"] = {"coverage": len(sel) / max(1, len(rows)), "acc": (sum(sel) / len(sel)) if sel else None}
        report[name] = out
        print(name, json.dumps(out), flush=True)
    Path(a.out).write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
