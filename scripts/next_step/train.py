"""Train and evaluate the next-step decider.

    python scripts/next_step/train.py --data ~/.freefall/decider/data --out ~/.freefall/decider/run1
    python scripts/next_step/train.py --eval-only --out ~/.freefall/decider/run1

Metrics per test set:
  top1        share of steps where the best-scored candidate is the real next command
  @p>=T       among steps where the top probability is at least T: coverage (share of
              steps) and accuracy; this is what pre-acting would see
  by_kind     top1 per kind of command (press, type into, key, done)
  stats       a simple statistics baseline: the candidate most often taken after the
              same previous command in training (else most often taken overall)
"""

from __future__ import annotations

import argparse
import collections
import glob
import hashlib
import json
import math
import os
import random
import sys
import time
from pathlib import Path

import torch

sys.path.insert(0, str(Path(__file__).parent))
from model import collate, load_base  # noqa: E402

THRESHOLDS = (0.5, 0.8, 0.9, 0.95)


def read(path):
    return [json.loads(line) for line in open(path, encoding="utf-8")]


def kind(cmd: str) -> str:
    if cmd == "done":
        return "done"
    if cmd.startswith("type into"):
        return "type into"
    return "press" if cmd.startswith('press "') else "key"


def save(obj, path: Path) -> None:
    """Never leaves half a file under the real name."""
    tmp = path.with_suffix(".tmp")
    torch.save(obj, tmp)
    os.replace(tmp, path)


def stats_baseline(train, test):
    after = collections.defaultdict(collections.Counter)
    overall = collections.Counter()
    for ex in train:
        g = ex["cands"][ex["label"]]
        prev = ex["history"][-1] if ex["history"] else "<start>"
        after[prev][g] += 1
        overall[g] += 1
    hits = 0
    for ex in test:
        prev = ex["history"][-1] if ex["history"] else "<start>"
        best = max(ex["cands"], key=lambda c: (after[prev][c], overall[c]))
        hits += best == ex["cands"][ex["label"]]
    return hits / max(1, len(test))


@torch.no_grad()
def evaluate(tok, model, rows, max_len, device, bs=8):
    model.eval()
    probs_top, correct = [], []
    t0 = time.perf_counter()
    for i in range(0, len(rows), bs):
        batch = rows[i : i + bs]
        ids, att, mpos, mmask, labels, kept = collate(tok, batch, max_len, device)
        with torch.autocast(device_type=device.split(":")[0], dtype=torch.bfloat16, enabled=device != "cpu"):
            scores = model(ids, att, mpos, mmask).float()
        p = scores.softmax(-1)
        top_p, top_i = p.max(-1)
        for b in range(len(batch)):
            probs_top.append(float(top_p[b]))
            correct.append(bool(labels[b] >= 0 and int(top_i[b]) == int(labels[b])))
    ms = (time.perf_counter() - t0) * 1000 / max(1, len(rows))
    out = {"n": len(rows), "top1": sum(correct) / max(1, len(rows)), "ms_per_step": round(ms, 1)}
    for t in THRESHOLDS:
        sel = [c for c, p in zip(correct, probs_top) if p >= t]
        out[f"p>={t}"] = {"coverage": len(sel) / max(1, len(rows)), "acc": (sum(sel) / len(sel)) if sel else None}
    kinds = collections.defaultdict(list)
    for ex, c in zip(rows, correct):
        kinds[kind(ex["cands"][ex["label"]])].append(c)
    out["by_kind"] = {k: {"n": len(v), "top1": sum(v) / len(v)} for k, v in sorted(kinds.items())}
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--data", default=str(Path.home() / ".freefall/decider/data"))
    ap.add_argument("--out", default=str(Path.home() / ".freefall/decider/run1"))
    ap.add_argument("--epochs", type=float, default=1.0)
    ap.add_argument("--bs", type=int, default=4)
    ap.add_argument("--accum", type=int, default=4)
    ap.add_argument("--lr", type=float, default=3e-5)
    ap.add_argument("--max-len", type=int, default=1280)
    ap.add_argument("--max-train", type=int, default=0)
    ap.add_argument("--eval-only", action="store_true")
    ap.add_argument("--init", default="", help="start from this checkpoint (model.pt)")
    ap.add_argument("--save-every", type=int, default=300, help="steps between saves to go on from (0: none)")
    ap.add_argument("--zero-shot", action="store_true", help="evaluate the untrained head (sanity floor)")
    ap.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    rng = random.Random(1)
    torch.manual_seed(1)

    train = []
    for f in sorted(glob.glob(f"{a.data}/*_train.jsonl")):
        train += read(f)
    tests = {Path(f).stem.removesuffix("_test"): read(f) for f in sorted(glob.glob(f"{a.data}/*_test.jsonl"))}
    rng.shuffle(train)
    if a.max_train:
        train = train[: a.max_train]

    tok, model = load_base(a.device)
    ckpt = out / "model.pt"
    resume = out / "resume.pt"
    if a.init:
        model.load_state_dict(torch.load(a.init, map_location=a.device))
    elif a.eval_only and ckpt.exists():
        model.load_state_dict(torch.load(ckpt, map_location=a.device))

    if not a.eval_only and not a.zero_shot:
        model.encoder.gradient_checkpointing_enable() if hasattr(
            model.encoder, "gradient_checkpointing_enable"
        ) else None
        # The 256k-token embedding table is 2/3 of the weights: frozen, it keeps
        # optimizer memory under 2 GB, next to Resolve on a 16 GB card.
        model.encoder.embeddings.tok_embeddings.weight.requires_grad_(False)
        params = [
            {"params": [p for p in model.encoder.parameters() if p.requires_grad], "lr": a.lr},
            {"params": model.head.parameters(), "lr": a.lr * 30},
        ]
        opt = torch.optim.AdamW(params, weight_decay=0.01)
        steps = math.ceil(len(train) * a.epochs / (a.bs * a.accum))
        sched = torch.optim.lr_scheduler.LambdaLR(
            opt, lambda s: min(1.0, (s + 1) / max(1, steps // 20)) * max(0.0, 1 - s / steps)
        )
        model.train()
        seen, step, t0, run_loss = 0, 0, time.perf_counter(), 0.0
        order = (train * math.ceil(a.epochs))[: int(len(train) * a.epochs)]
        # A run that was cut short goes on where it last saved, if nothing else changed.
        same = hashlib.sha256(json.dumps([order, a.bs, a.accum, a.lr, a.max_len, a.init]).encode()).hexdigest()
        start = 0
        if resume.exists():
            state = torch.load(resume, map_location="cpu", weights_only=False)
            if state["same"] == same:
                model.load_state_dict(state["model"])
                opt.load_state_dict(state["opt"])
                sched.load_state_dict(state["sched"])
                rng.setstate(state["rng"])
                step = start = state["step"]
                seen = step * a.accum
                print(f"going on from step {step}/{steps}", flush=True)
            del state

        def keep():
            state = {"model": model.state_dict(), "opt": opt.state_dict(), "sched": sched.state_dict()}
            save({**state, "rng": rng.getstate(), "step": step, "same": same}, resume)

        for i in range(seen * a.bs, len(order), a.bs):
            batch = []
            for ex in order[i : i + a.bs]:
                ex = dict(ex)
                if rng.random() < 0.5:  # do not let the model learn list positions
                    idx = list(range(len(ex["cands"])))
                    rng.shuffle(idx)
                    ex["label"] = idx.index(ex["label"])
                    ex["cands"] = [ex["cands"][j] for j in idx]
                batch.append(ex)
            ids, att, mpos, mmask, labels, _ = collate(tok, batch, a.max_len, a.device)
            with torch.autocast(device_type="cuda", dtype=torch.bfloat16, enabled=a.device != "cpu"):
                scores = model(ids, att, mpos, mmask).float()
            loss = torch.nn.functional.cross_entropy(scores, labels, ignore_index=-100) / a.accum
            if torch.isfinite(loss):
                loss.backward()
                run_loss += float(loss) * a.accum
            seen += 1
            if seen % a.accum == 0:
                torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
                opt.step()
                sched.step()
                opt.zero_grad(set_to_none=True)
                step += 1
                if step % 50 == 0:
                    el = time.perf_counter() - t0
                    print(
                        f"step {step}/{steps} loss {run_loss / (50 * a.accum):.3f} {el / (step - start):.2f}s/step",
                        flush=True,
                    )
                    run_loss = 0.0
                if a.save_every and step % a.save_every == 0:
                    keep()
        save(model.state_dict(), ckpt)
        if a.save_every:
            keep()

    report = {"train_examples": len(train), "trained": not a.zero_shot}
    for name, rows in tests.items():
        report[name] = evaluate(tok, model, rows, a.max_len, a.device)
        report[name]["stats_baseline_top1"] = stats_baseline(train, rows)
        print(name, json.dumps(report[name]), flush=True)
    (out / ("report_zero_shot.json" if a.zero_shot else "report.json")).write_text(json.dumps(report, indent=2))
    resume.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
