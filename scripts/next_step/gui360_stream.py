"""Convert all of GUI-360 without keeping it: download a chunk of raw trajectory
files, turn them into decider examples, delete the raw files, repeat.
The raw set is ~25 GB; the examples ~300 MB.

    python scripts/next_step/gui360_stream.py --chunk 800
"""

from __future__ import annotations

import argparse
import json
import random
import shutil
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import build_data  # noqa: E402

REPO = "vyokky/GUI-360"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=str(Path.home() / ".freefall/decider/data"))
    ap.add_argument("--chunk", type=int, default=800)
    ap.add_argument("--max-cands", type=int, default=96)
    a = ap.parse_args()
    from huggingface_hub import HfApi, hf_hub_download

    state = Path(a.out) / "gui360_stream_done.txt"
    done = set(state.read_text().split()) if state.exists() else set()
    local = Path.home() / ".freefall/datasets/gui360"
    done |= {str(p.relative_to(local)) for p in local.glob("*/data/**/*.jsonl")}  # converted in the first pass
    files = [
        f
        for f in HfApi().list_repo_files(REPO, repo_type="dataset")
        if f.startswith(("train/data/", "test/data/")) and f.endswith(".jsonl") and f not in done
    ]
    print(f"{len(files)} files left", flush=True)
    tmp = Path.home() / ".freefall/decider/tmp_gui360"
    rng = random.Random(len(done))
    for n in range(0, len(files), a.chunk):
        part = files[n : n + a.chunk]
        shutil.rmtree(tmp, ignore_errors=True)
        got = []
        for f in part:
            for attempt in range(6):
                try:
                    got.append(hf_hub_download(REPO, f, repo_type="dataset", local_dir=tmp))
                    break
                except Exception as exc:  # rate limit or network: back off
                    print("retry", f, exc.__class__.__name__, flush=True)
                    time.sleep(20 * (attempt + 1))
        out = build_data.gui360(a.max_cands, rng, files=sorted(got))
        idx = len(list(Path(a.out).glob("gui360_s*_train.jsonl")))
        for split, rows in out.items():
            with open(Path(a.out) / f"gui360_s{idx:02d}_{split}.jsonl", "w", encoding="utf-8") as fh:
                for r in rows:
                    fh.write(json.dumps(r, ensure_ascii=False) + "\n")
        with open(state, "a") as fh:
            fh.write("\n".join(part) + "\n")
        shutil.rmtree(tmp, ignore_errors=True)
        print(f"chunk {idx}: {n + len(part)}/{len(files)} files", flush=True)


if __name__ == "__main__":
    main()
