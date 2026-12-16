"""Measure a planner model on converted AgentNet steps (agentnet_to_freefall.py).

For each test step whose answer is one pointer line (click, double, move,
drag) or a type/press line, the model gets the Freefall system prompt, the
step's user text and its screenshot (scaled to the frame size in the text)
and answers with command lines. Scored on its first line:

- verb: same command word as the human's (click / double / type / ...)
- hit@R: a pointer line within R pixels of the human's point (frame pixels)
- exact: type/press lines with the same text or keys

`--shots K` adds K solved steps from other tasks (retrieved by task-text
similarity, text only) before the question: few-shot help at run time
instead of training.

    python scripts/agentnet_eval.py examples.jsonl IMAGES --tasks test_tasks.json \\
        --base-url http://HOST:9000/v1 --model NAME [--limit 200] [--shots 3]

The API key is read from LUD_API_KEY (or OPENAI_API_KEY); it is never printed.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import json
import math
import os
import re
import time
from collections import Counter
from pathlib import Path

import sys

import httpx
from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from freefall.brain.prompt import system_prompt  # noqa: E402

POINTER = {"click", "double", "move", "drag"}


KEYS = {"ctrl": "control", "enter": "return", "esc": "escape", "alt": "option", "super": "cmd", "win": "cmd"}


def norm(line: str) -> str:
    """press ctrl+Enter -> press control+return; other lines lowercased."""
    line = line.strip().lower()
    if line.startswith("press "):
        return "press " + "+".join(KEYS.get(k, k) for k in line[6:].strip().split("+"))
    return line


def words(text: str) -> set[str]:
    return set(re.findall(r"[a-z0-9]{3,}", text.lower()))


def first_line(text: str) -> str:
    for line in text.splitlines():
        line = line.strip().strip("`")
        if line:
            return line
    return ""


def point(line: str) -> tuple[float, float] | None:
    parts = line.split()
    nums = [p for p in parts[1:] if re.fullmatch(r"-?\d+(\.\d+)?", p)]
    if parts and parts[0] == "drag" and len(nums) >= 4:
        return float(nums[2]), float(nums[3])
    if len(nums) >= 2:
        return float(nums[0]), float(nums[1])
    return None


def to_pixels(line: str, size: tuple[int, int]) -> str:
    parts = line.split()
    nums = [i for i, p in enumerate(parts) if re.fullmatch(r"-?\d+(\.\d+)?", p)][:4]
    for k, i in enumerate(nums):
        parts[i] = str(round(float(parts[i]) * size[k % 2] / 1000))
    return " ".join(parts)


def image_url(path: Path, size: tuple[int, int]) -> str:
    with Image.open(path) as im:
        im = im.convert("RGB").resize(size)
        buf = io.BytesIO()
        im.save(buf, "JPEG", quality=80)
    return "data:image/jpeg;base64," + base64.b64encode(buf.getvalue()).decode()


async def ask(client, args, key, messages):
    t = time.perf_counter()
    r = await client.post(
        f"{args.base_url}/chat/completions",
        headers={"Authorization": f"Bearer {key}"},
        json={"model": args.model, "messages": messages, "max_tokens": 80, "temperature": 0},
        timeout=120,
    )
    r.raise_for_status()
    return r.json()["choices"][0]["message"]["content"] or "", time.perf_counter() - t


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("examples")
    ap.add_argument("images")
    ap.add_argument("--tasks", required=True, help="JSON list of test task ids")
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--limit", type=int, default=200)
    ap.add_argument("--shots", type=int, default=0)
    ap.add_argument("--concurrency", type=int, default=2)
    ap.add_argument("--out", help="write per-step results (JSONL)")
    ap.add_argument(
        "--space", choices=["pixels", "norm1000"], default="pixels", help="coordinates the model is asked to write"
    )
    a = ap.parse_args()
    key = os.environ.get("LUD_API_KEY") or os.environ.get("OPENAI_API_KEY") or ""
    test = set(json.load(open(a.tasks)))
    examples = [json.loads(line) for line in open(a.examples)]
    pool = [e for e in examples if e["task_id"] not in test]
    pool_words = [words(e["task"]) for e in pool]
    steps = [
        e
        for e in examples
        if e["task_id"] in test
        and (Path(a.images) / e["images"][0]).is_file()
        and e["response"].count("\n") == 1
        and e["response"].split()[0] in POINTER | {"type", "press"}
    ][: a.limit]

    def shots_for(e) -> str:
        if not a.shots:
            return ""
        w = words(e["task"])
        best = sorted(range(len(pool)), key=lambda i: -len(w & pool_words[i]))[: a.shots * 4]
        seen, lines = set(), []
        for i in best:
            p = pool[i]
            if p["task_id"] in seen:
                continue
            seen.add(p["task_id"])
            lines.append(
                f"Example task: {p['task']}\n{p['user'].split(chr(10), 1)[1]}\nAnswer: {p['response'].strip()}"
            )
            if len(lines) == a.shots:
                break
        return "Solved steps from similar tasks (screenshots not shown):\n\n" + "\n\n".join(lines) + "\n\n"

    async def run():
        sem = asyncio.Semaphore(a.concurrency)
        results = []
        async with httpx.AsyncClient() as client:

            async def one(e):
                m = re.search(r"Screenshot: (\d+)x(\d+)", e["user"])
                size = (int(m.group(1)), int(m.group(2)))
                system, user = e["system"], e["user"]
                if a.space == "norm1000":
                    system = system_prompt("norm1000", platform="linux", app_client=True)
                    user = user.replace("px\n", "px; write every X Y on the 0-1000 grid\n", 1)
                content = [
                    {"type": "text", "text": shots_for(e) + user},
                    {"type": "image_url", "image_url": {"url": image_url(Path(a.images) / e["images"][0], size)}},
                ]
                async with sem:
                    try:
                        text, secs = await ask(
                            client,
                            a,
                            key,
                            [{"role": "system", "content": system}, {"role": "user", "content": content}],
                        )
                    except Exception as exc:
                        text, secs = f"error: {type(exc).__name__}", 0.0
                gold, got = first_line(e["response"]), first_line(text)
                if a.space == "norm1000":  # model wrote 0-1000: back to frame pixels
                    got = to_pixels(got, size)
                r = {"task_id": e["task_id"], "turn": e["turn"], "gold": gold, "got": got, "secs": round(secs, 2)}
                gv, mv = gold.split()[0], (got.split() or [""])[0]
                r["verb"] = gv == mv or (gv in {"click", "double"} and mv in {"click", "double"})
                if gv in POINTER:
                    gp, mp = point(gold), point(got)
                    r["dist"] = math.dist(gp, mp) if gp and mp else None
                else:
                    r["exact"] = norm(got) == norm(gold)
                results.append(r)

            await asyncio.gather(*(one(e) for e in steps))
        return results

    results = asyncio.run(run())
    if a.out:
        with open(a.out, "w") as f:
            for r in results:
                f.write(json.dumps(r, ensure_ascii=False) + "\n")
    n = len(results)
    ptr = [r for r in results if "dist" in r]
    kb = [r for r in results if "exact" in r]
    hit = lambda rad: sum(1 for r in ptr if r["dist"] is not None and r["dist"] <= rad)  # noqa: E731
    kinds = Counter(r["gold"].split()[0] for r in results)
    print(f"{a.model}, shots={a.shots}: {n} steps {dict(kinds)}")
    print(f"  right command word: {sum(r['verb'] for r in results) / n:.0%}")
    if ptr:
        print(
            f"  pointer within 25 px: {hit(25) / len(ptr):.0%}, 50 px: {hit(50) / len(ptr):.0%}, 100 px: {hit(100) / len(ptr):.0%}"
        )
    if kb:
        print(f"  type/press exact: {sum(r['exact'] for r in kb) / len(kb):.0%}")
    print(f"  median seconds per call: {sorted(r['secs'] for r in results)[n // 2]:.2f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
