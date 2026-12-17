"""Does the ranker learn from the user's own runs? Leave-one-task-out on Freefall data.

For each distinct task in freefall_test.jsonl: fine-tune the trained model on
the steps of all other tasks, then score the held-out task. A task the model
never saw tells whether it learned the procedure (press the digits of the task
in order), not the answer.

    python scripts/next_step/own_runs.py --init ~/.freefall/decider/run1/model.pt
"""

from __future__ import annotations

import argparse
import json
import random
import sys
from pathlib import Path

import torch

sys.path.insert(0, str(Path(__file__).parent))
from model import collate, load_base  # noqa: E402
from train import evaluate  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--data", default=str(Path.home() / ".freefall/decider/data/freefall_test.jsonl"))
    ap.add_argument("--init", default=str(Path.home() / ".freefall/decider/run1/model.pt"))
    ap.add_argument("--epochs", type=int, default=3)
    ap.add_argument("--out", default=str(Path.home() / ".freefall/decider/own_runs.json"))
    a = ap.parse_args()
    dev = "cuda" if torch.cuda.is_available() else "cpu"
    rows = [json.loads(line) for line in open(a.data, encoding="utf-8")]
    tasks = sorted({r["task"] for r in rows})
    rng = random.Random(5)
    report, hits_all, n_all = {}, 0, 0
    for held in tasks:
        tok, model = load_base(dev)
        model.load_state_dict(torch.load(a.init, map_location=dev))
        model.encoder.embeddings.tok_embeddings.weight.requires_grad_(False)
        opt = torch.optim.AdamW([p for p in model.parameters() if p.requires_grad], lr=2e-5)
        train = [r for r in rows if r["task"] != held]
        test = [r for r in rows if r["task"] == held]
        model.train()
        for _ in range(a.epochs):
            rng.shuffle(train)
            for i in range(0, len(train), 4):
                ids, att, mpos, mmask, labels, _ = collate(tok, train[i : i + 4], 1280, dev)
                with torch.autocast(device_type="cuda", dtype=torch.bfloat16, enabled=dev != "cpu"):
                    loss = torch.nn.functional.cross_entropy(
                        model(ids, att, mpos, mmask).float(), labels, ignore_index=-100
                    )
                loss.backward()
                opt.step()
                opt.zero_grad(set_to_none=True)
        r = evaluate(tok, model, test, 1280, dev)
        report[held] = r
        hits_all += r["top1"] * r["n"]
        n_all += r["n"]
        print(held, json.dumps(r), flush=True)
        del model
        torch.cuda.empty_cache()
    report["_all"] = {"n": n_all, "top1": hits_all / max(1, n_all)}
    print("all", report["_all"])
    Path(a.out).write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
