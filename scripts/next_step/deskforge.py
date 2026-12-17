"""DeskForge-1M (MIT, docling-project/DeskForge-1M): 19 real Linux apps, AT-SPI
elements per screen, recorded clicks with natural-language instructions.

Only the small index tables and, per sampled click, the before-screen's
leaf.json are fetched (HTTP range requests into the shard tars), so no
screenshots and no 1 TB download. One example per click:
task = its instruction, app = target app, history = earlier clicks of the
episode, candidates = the target app's actionable elements.

    python scripts/next_step/deskforge.py --train 40000 --test 1500
"""

from __future__ import annotations

import argparse
import json
import random
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
sys.path.insert(0, str(Path.home() / ".freefall/decider/pylib"))
import build_data as bd  # noqa: E402

ROOT = Path.home() / ".freefall/datasets/deskforge/index"
URL = "https://huggingface.co/datasets/docling-project/DeskForge-1M/resolve/main/"


def fetch(m, tries=4):
    req = urllib.request.Request(
        URL + m["tar_path"], headers={"Range": f"bytes={m['byte_offset']}-{m['byte_offset'] + m['byte_size'] - 1}"}
    )
    for i in range(tries):
        try:
            return json.loads(urllib.request.urlopen(req, timeout=60).read())
        except Exception:
            import time

            time.sleep(5 * (i + 1))
    return None


def el_name(e):
    return bd.clean(e.get("name") or e.get("visible_text") or e.get("inner_text") or "").replace("￼", "").strip()


def actionable(e):
    a = e.get("attrs") or {}
    st = a.get("states") or {}
    inter = e.get("interaction") or {}
    return bool(inter.get("actionable") or a.get("action_names") or st.get("editable") or st.get("focusable"))


def build(split_name, n, rng, max_cands):
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    ins = pq.read_table(
        ROOT / f"instructions/{split_name}.parquet",
        columns=["transition_id", "before_key", "target_uid", "primary_instruction"],
    ).to_pylist()
    tr = pq.read_table(
        ROOT / f"transitions/{split_name}.parquet",
        columns=[
            "transition_id",
            "episode_id",
            "action_index",
            "action_target_role",
            "action_target_text",
            "action_target_app",
            "transition_train_eligible",
        ],
    ).to_pylist()
    tr_by = {t["transition_id"]: t for t in tr}
    by_ep: dict = {}
    for t in tr:
        by_ep.setdefault(t["episode_id"], []).append(t)
    rng.shuffle(ins)
    ins = [
        i
        for i in ins
        if i["primary_instruction"] and tr_by.get(i["transition_id"], {}).get("transition_train_eligible")
    ][: int(n * 1.3)]
    keys = {i["before_key"] for i in ins}
    sm = pq.read_table(
        ROOT / "shard_members.parquet",
        columns=["observation_key", "kind", "tar_path", "byte_offset", "byte_size"],
        filters=[("kind", "=", "leaf")],
    )
    sm = sm.filter(pc.is_in(sm["observation_key"], value_set=__import__("pyarrow").array(list(keys)))).to_pylist()
    loc = {m["observation_key"]: m for m in sm}
    out = []

    def one(i):
        t = tr_by[i["transition_id"]]
        m = loc.get(i["before_key"])
        if m is None:
            return None
        leaf = fetch(m)
        if not leaf:
            return None
        app = t["action_target_app"]
        els = [e for e in leaf if e.get("app_name") == app and actionable(e)]
        target = next((e for e in leaf if e.get("uid") == i["target_uid"] or e.get("id") == i["target_uid"]), None)
        name = el_name(target) if target else bd.clean(t["action_target_text"])
        role = bd.role_word((target or {}).get("role") or t["action_target_role"])
        if not name:
            return None
        gold = bd.el_cmd("type into" if role in bd.TYPEABLE else "press", name, role)
        cands = list(bd.element_cands([(el_name(e), bd.role_word(e.get("role"))) for e in els]).values())
        if gold not in cands:
            cands.append(gold)
        hist = []
        for p in sorted(by_ep.get(t["episode_id"], []), key=lambda x: x["action_index"]):
            if p["action_index"] >= t["action_index"]:
                break
            pn = bd.clean(p["action_target_text"])
            if pn:
                hist.append(bd.el_cmd("press", pn, bd.role_word(p["action_target_role"])))
        return bd.finish(
            "deskforge", split_name, t["episode_id"], i["primary_instruction"], app, hist, cands, gold, rng, max_cands
        )

    with ThreadPoolExecutor(16) as pool:
        for k, ex in enumerate(pool.map(one, ins)):
            if ex:
                out.append(ex)
            if len(out) >= n:
                break
            if k % 2000 == 0:
                print(split_name, k, len(out), flush=True)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=str(Path.home() / ".freefall/decider/data"))
    ap.add_argument("--train", type=int, default=40000)
    ap.add_argument("--test", type=int, default=1500)
    a = ap.parse_args()
    rng = random.Random(9)
    for split, n, fname in (("test_app", a.test, "deskforge_test.jsonl"), ("train", a.train, "deskforge_train.jsonl")):
        rows = build(split, n, rng, 96)
        with open(Path(a.out) / fname, "w", encoding="utf-8") as fh:
            for r in rows:
                fh.write(json.dumps(r, ensure_ascii=False) + "\n")
        print(fname, len(rows), flush=True)


if __name__ == "__main__":
    main()
