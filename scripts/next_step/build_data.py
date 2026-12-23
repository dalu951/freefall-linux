"""Build next-step decider examples from public datasets and Freefall's own runs.

One example = one step: the task, the app, the last few commands, the
candidate next commands (one per named element, plus common keys and done)
and the index of the command that was really taken.

    python scripts/next_step/build_data.py --out ~/.freefall/decider/data

Sources (each optional, skipped when missing):
  gui360   ~/.freefall/datasets/gui360/{train,test}/data/**.jsonl
           (vyokky/GUI-360, MIT; Windows Word/Excel/PowerPoint, UIA controls)
  osworld  ~/.freefall/datasets/osworld_rexx/data/*.parquet
           (REXX-NEW/computer-use, Apache-2.0; Ubuntu, AT-SPI tree)
  freefall ~/.freefall/training/*/examples.jsonl (own recorded runs)
  written  scripts/next_step/written/*.json (tasks made up by Claude Fable, see written.md)
  sums     generated: sums typed on a keypad

Output: <out>/<source>_<split>.jsonl with
  {"src","split","group","task","app","history","cands","label"}
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import random
import re
import sys
from pathlib import Path

HOME = Path.home()
DATASETS = HOME / ".freefall" / "datasets"
HISTORY = 3
MAX_NAME = 48

# Keys every example offers, so a key press is never the odd one out.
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


def clean(name: str) -> str:
    name = re.sub(r"\s+", " ", str(name or "")).strip().replace('"', "'")
    return name[:MAX_NAME]


def role_word(role: str) -> str:
    r = (role or "").lower().replace("-", " ").replace("_", " ")
    r = {
        "push button": "button",
        "toggle button": "toggle",
        "page tab": "tab",
        "tabitem": "tab",
        "menuitem": "menu item",
        "listitem": "list item",
        "treeitem": "tree item",
        "edit": "field",
        "entry": "field",
        "text box": "field",
        "combobox": "combo box",
        "checkbox": "check box",
        "radiobutton": "radio button",
        "dataitem": "cell",
        "table cell": "cell",
        "hyperlink": "link",
    }.get(r, r)
    return r or "element"


TYPEABLE = {"field", "combo box", "document", "cell", "spin button", "password text", "terminal"}


def el_cmd(verb: str, name: str, role: str) -> str:
    """The candidate text for acting on one element."""
    return f'{verb} "{name}" [{role}]'


def element_cands(elements: list[tuple[str, str]]) -> dict[str, str]:
    """(name, role) -> default candidate; duplicates collapse to one."""
    out: dict[str, str] = {}
    for name, role in elements:
        if not name:
            continue
        verb = "type into" if role in TYPEABLE else "press"
        out.setdefault(name.lower() + "|" + role, el_cmd(verb, name, role))
    return out


def finish(src, split, group, task, app, history, el_cands: list[str], gold: str, rng, max_cands: int):
    """Assemble one example; None when the gold command is not representable."""
    keys = [f"press {k}" for k in COMMON_KEYS]
    cands = list(dict.fromkeys(el_cands + keys + [DONE]))
    if gold not in cands:
        if gold.startswith("press ") and '"' not in gold:
            cands.append(gold)  # a rarer key: still a fair candidate
        else:
            return None
    if len(cands) > max_cands:
        others = [c for c in cands if c != gold]
        keep = set(rng.sample(others, max_cands - 1)) | {gold}
        cands = [c for c in cands if c in keep]  # keep screen order
    return {
        "src": src,
        "split": split,
        "group": group,
        "task": task,
        "app": app,
        "history": history[-HISTORY:],
        "cands": cands,
        "label": cands.index(gold),
    }


def split_of(group: str, test_share: float = 0.1) -> str:
    h = int(hashlib.sha1(group.encode()).hexdigest()[:8], 16) / 0xFFFFFFFF
    return "test" if h < test_share else "train"


# --------------------------------------------------------------------- GUI-360
VK = {
    "VK_CONTROL": "ctrl",
    "VK_SHIFT": "shift",
    "VK_MENU": "alt",
    "ENTER": "return",
    "VK_RETURN": "return",
    "TAB": "tab",
    "VK_TAB": "tab",
    "ESC": "escape",
    "VK_ESCAPE": "escape",
    "BACKSPACE": "backspace",
    "DELETE": "delete",
    "DEL": "delete",
    "UP": "up",
    "DOWN": "down",
    "LEFT": "left",
    "RIGHT": "right",
    "HOME": "home",
    "END": "end",
    "PGDN": "pagedown",
    "F2": "f2",
}


def win_keys(keys: str) -> str | None:
    """'{VK_CONTROL}s' -> 'ctrl+s', '{ENTER}' -> 'return'; plain text -> None."""
    toks = re.findall(r"\{([^}]+)\}|(.)", keys or "")
    if not toks or not any(t[0] for t in toks):
        return None
    parts = []
    for brace, ch in toks:
        if brace:
            b = brace.split()[0].upper()
            if b not in VK:
                return None
            parts.append(VK[b])
        else:
            parts.append(ch.lower())
    mods = [p for p in parts if p in ("ctrl", "shift", "alt")]
    rest = [p for p in parts if p not in ("ctrl", "shift", "alt")]
    if len(rest) != 1:
        return None
    return "+".join(mods + rest)


def inside(rect, x, y) -> bool:
    l, t, r, b = rect
    return l <= x <= r and t <= y <= b


def gui360(max_cands: int, rng, files: list[str] | None = None) -> dict[str, list]:
    if files is None:
        files = sorted(glob.glob(str(DATASETS / "gui360" / "*" / "data" / "**" / "*.jsonl"), recursive=True))
    out = {"train": [], "test": []}
    skipped = 0
    for f in files:
        split = split_of(Path(f).stem, 0.15)  # by trajectory: GUI-360's own split is incomplete here
        steps = [json.loads(line) for line in open(f, encoding="utf-8")]
        steps.sort(key=lambda s: s.get("step_id", 0))
        history: list[str] = []
        for s in steps:
            st = s["step"]
            act = st.get("action") or {}
            ctr = (st.get("control_infos") or {}).get("uia_controls_info") or []
            elements = [(clean(c.get("control_text")), role_word(c.get("control_type"))) for c in ctr]
            by_label = {str(c.get("label")): c for c in ctr}
            fn = act.get("function") or ""
            args = act.get("args") or {}
            gold = None
            if st.get("status") in ("FINISH", "OVERALL_FINISH") and not fn:
                if history and history[-1] == DONE:
                    continue  # UFO closes a subtask and then the task: one done
                gold = DONE
            elif fn == "click":
                c = by_label.get(str(act.get("control_label") or ""))
                if c is None and args.get("x") is not None and args.get("y") is not None:
                    hits = [c for c in ctr if c.get("control_rect") and inside(c["control_rect"], args["x"], args["y"])]
                    c = min(
                        hits,
                        key=lambda c: (
                            (c["control_rect"][2] - c["control_rect"][0])
                            * (c["control_rect"][3] - c["control_rect"][1])
                        ),
                        default=None,
                    )
                if c is not None and clean(c.get("control_text")):
                    name, role = clean(c.get("control_text")), role_word(c.get("control_type"))
                    verb = (
                        "double"
                        if args.get("double")
                        else (
                            "right-click"
                            if args.get("button") == "right"
                            else ("type into" if role in TYPEABLE else "press")
                        )
                    )
                    gold = el_cmd(verb, name, role)
            elif fn == "type":
                k = win_keys(args.get("keys", ""))
                if k:
                    gold = f"press {k}"
                else:
                    c = by_label.get(str(act.get("control_label") or ""))
                    if c is not None and clean(c.get("control_text")):
                        gold = el_cmd("type into", clean(c.get("control_text")), role_word(c.get("control_type")))
                        if role_word(c.get("control_type")) not in TYPEABLE:
                            gold = None
            cands = list(element_cands(elements).values())
            if gold and gold.split(" [")[0].startswith(("double", "right-click")):
                cands.append(gold)  # one alternative verb per screen is fair game
            if gold and ("type into" in gold) and gold not in cands:
                cands.append(gold)
            ex = (
                finish(
                    "gui360",
                    split,
                    s.get("execution_id", f),
                    s.get("request", ""),
                    s.get("app_domain", ""),
                    history,
                    cands,
                    gold,
                    rng,
                    max_cands,
                )
                if gold
                else None
            )
            if ex:
                out[split].append(ex)
            else:
                skipped += 1
            history.append(gold or (f"(api {fn})" if fn else "(other)"))
    print(f"gui360: {len(out['train'])} train, {len(out['test'])} test, {skipped} steps skipped", file=sys.stderr)
    return out


# --------------------------------------------------------------------- OSWorld
APP_OF = {
    "chrome": "Google Chrome",
    "gimp": "GIMP",
    "libreoffice_calc": "LibreOffice Calc",
    "libreoffice_impress": "LibreOffice Impress",
    "libreoffice_writer": "LibreOffice Writer",
    "multi_apps": "desktop",
    "os": "desktop",
    "thunderbird": "Thunderbird",
    "vlc": "VLC",
    "vs_code": "VS Code",
}
NOT_ACTIONABLE = {
    "label",
    "text",
    "paragraph",
    "heading",
    "section",
    "static",
    "panel",
    "filler",
    "image",
    "document frame",
    "frame",
    "window",
    "scroll pane",
    "table",
    "tool bar",
    "status bar",
    "separator",
    "layered pane",
    "split pane",
    "viewport",
    "internal frame",
    "form",
    "block quote",
}


def parse_tree(text: str):
    els = []
    for line in (text or "").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) < 4:
            continue
        m1 = re.match(r"\((-?\d+), (-?\d+)\)", parts[-2])
        m2 = re.match(r"\((-?\d+), (-?\d+)\)", parts[-1])
        if not (m1 and m2):
            continue
        cx, cy, w, h = int(m1[1]), int(m1[2]), int(m2[1]), int(m2[2])
        role = role_word(parts[0])
        els.append((clean("\t".join(parts[1:-2])), role, (cx - w / 2, cy - h / 2, cx + w / 2, cy + h / 2)))
    return els


def pyautogui_gold(action: str, els):
    a = action or ""
    m = re.search(
        r"pyautogui\.(click|doubleClick|rightClick|tripleClick)\((\d+(?:\.\d+)?),\s*(\d+(?:\.\d+)?)(.*?)\)", a
    )
    if m:
        x, y = float(m[2]), float(m[3])
        hits = [e for e in els if e[0] and e[1] not in NOT_ACTIONABLE and inside(e[2], x, y)]
        if not hits:
            hits = [e for e in els if e[0] and inside(e[2], x, y)]
        if not hits:
            return None
        e = min(hits, key=lambda e: (e[2][2] - e[2][0]) * (e[2][3] - e[2][1]))
        verb = {"doubleClick": "double", "rightClick": "right-click"}.get(m[1])
        if not verb:
            verb = (
                "right-click"
                if "button='right'" in m[4]
                else ("double" if "clicks=2" in m[4] else ("type into" if e[1] in TYPEABLE else "press"))
            )
        return el_cmd(verb, e[0], e[1])
    m = re.search(r"pyautogui\.hotkey\(([^)]*)\)", a)
    if m:
        ks = [k.strip(" '\"").lower() for k in m[1].split(",")]
        ks = [{"enter": "return", "esc": "escape", "control": "ctrl"}.get(k, k) for k in ks]
        return "press " + "+".join(ks)
    m = re.search(r"pyautogui\.press\(['\"](\w+)['\"]", a)
    if m:
        k = {"enter": "return", "esc": "escape"}.get(m[1].lower(), m[1].lower())
        return f"press {k}"
    if a.strip().upper() in ("DONE", "FAIL") or "DONE" == a.strip():
        return DONE
    return None


def osworld(max_cands: int, rng) -> dict[str, list]:
    sys.path.insert(0, str(HOME / ".freefall" / "decider" / "pylib"))
    try:
        import pyarrow.parquet as pq
    except ImportError:
        print("osworld: pyarrow missing, skipped", file=sys.stderr)
        return {}
    out = {"train": [], "test": []}
    n = skipped = 0
    for f in sorted(glob.glob(str(DATASETS / "osworld_rexx" / "data" / "*.parquet"))):
        t = pq.read_table(f, columns=["task_id", "domain", "instruction", "actions", "accessibility_trees"])
        for row in t.to_pylist():
            split = split_of(row["task_id"], 0.3)
            history: list[str] = []
            for action, tree in zip(row["actions"], row["accessibility_trees"]):
                els = parse_tree(tree)
                gold = pyautogui_gold(action, els)
                if gold is None and "typewrite" in (action or "") or "write(" in (action or ""):
                    gold = None  # typing at the focus: no element to rank
                cands = list(element_cands([(e[0], e[1]) for e in els if e[1] not in NOT_ACTIONABLE]).values())
                if gold and gold not in cands and '"' in gold:
                    cands.append(gold)  # target was a label-like element
                ex = (
                    finish(
                        "osworld",
                        split,
                        row["task_id"],
                        row["instruction"],
                        APP_OF.get(row["domain"], row["domain"]),
                        history,
                        cands,
                        gold,
                        rng,
                        max_cands,
                    )
                    if gold
                    else None
                )
                n += 1
                if ex:
                    out[split].append(ex)
                else:
                    skipped += 1
                history.append(gold or "(other)")
    print(f"osworld: {len(out['train'])} train, {len(out['test'])} test, {skipped}/{n} steps skipped", file=sys.stderr)
    return out


# --------------------------------------------------------------------- Freefall
EL_RE = re.compile(r'^#(\d+) (.+?)(?: "(.*?)")?(?: = "(.*?)")?(?: \(disabled\))? @')


def _freefall_runs(root: Path, src: str, max_cands: int, rng, app_of, split_fn, only_done: bool):
    out: dict[str, list] = {}
    for f in sorted(glob.glob(str(root / "*" / "examples.jsonl"))):
        rows = [json.loads(line) for line in open(f, encoding="utf-8")]
        status = {str(r.get("run")): r.get("status") for r in rows if r.get("kind") == "run"}
        for r in rows:
            if r.get("kind") != "turn" or (only_done and status.get(str(r.get("run"))) != "done"):
                continue
            u = r["user"]
            els = {}
            for ln in u.splitlines():
                m = EL_RE.match(ln)
                if m:
                    els[m[1]] = (clean(m[3] or ""), role_word(m[2]))
            m = re.search(r"Confirmed commands: (.*)", u)
            history = []
            if m and m[1].strip() != "none":
                history = [
                    h.strip()
                    for h in re.findall(
                        r'(press "[^"]*"|press #\d+|type #\d+ "[^"]*"|focus #\d+|done "[^"]*"|press [a-z0-9+]+)', m[1]
                    )
                ]

            def norm(cmd, els=els):
                cmd = cmd.strip()
                m = re.match(r"(press|focus|type) #(\d+)", cmd)
                if m and m[2] in els and els[m[2]][0]:
                    n, role = els[m[2]]
                    return el_cmd("type into" if (role in TYPEABLE or m[1] != "press") else "press", n, role)
                m = re.match(r'press "(.*)"$', cmd)
                if m:
                    for n, role in els.values():
                        if n == clean(m[1]):
                            return el_cmd("type into" if role in TYPEABLE else "press", n, role)
                if cmd.startswith("done"):
                    return DONE
                m = re.match(r"press ([a-z0-9+]+)$", cmd)
                if m:
                    return cmd
                return None

            hist = [norm(h) or h for h in history]
            cands = list(element_cands(list(els.values())).values())
            group = f"{Path(f).parent.name}:{r.get('run')}"
            split = split_fn(r["task"])
            for cmd in r["response"].splitlines():
                gold = norm(cmd)
                if gold and (not hist or hist[-1] != gold or not gold.startswith("type into")):
                    ex = finish(src, split, group, r["task"], app_of(r["task"]), hist, cands, gold, rng, max_cands)
                    if ex:
                        out.setdefault(split, []).append(ex)
                hist.append(gold or cmd.strip())
    print(f"{src}: " + ", ".join(f"{len(v)} {k}" for k, v in out.items()), file=sys.stderr)
    return out


def freefall(max_cands: int, rng) -> dict[str, list]:
    """The user's own runs (~/.freefall/training): test only."""
    return _freefall_runs(
        HOME / ".freefall" / "training",
        "freefall",
        max_cands,
        rng,
        lambda t: "Taschenrechner",
        lambda t: "test",
        only_done=False,
    )


def bench(max_cands: int, rng) -> dict[str, list]:
    """Runs collected on the hidden test display (scripts in ~/.freefall/decider/bench):
    successful runs only, split by task text (25 % test)."""
    b = HOME / ".freefall" / "decider" / "bench"
    apps = {}
    if (b / "collect.jsonl").exists():
        for line in open(b / "collect.jsonl", encoding="utf-8"):
            c = json.loads(line)
            apps[c["task"]] = {"rechner": "Rechner", "formular": "Formular", "aufgaben": "Aufgaben"}.get(
                c["app"], c["app"]
            )
    return _freefall_runs(
        b / "data" / "training",
        "bench",
        max_cands,
        rng,
        lambda t: apps.get(t, "?"),
        lambda t: split_of(t, 0.25),
        only_done=True,
    )


# --------------------------------------------------------------------- GroundCUA
GC_CAT = {
    "Button": "button",
    "Menu": "menu item",
    "Input Elements": "field",
    "Navigation": "tab",
    "Sidebar": "list item",
    "Visual Elements": "image",
    "Information Display": "text",
    "Others": "element",
}


def groundcua(max_cands: int, rng, limit: int = 40000) -> dict[str, list]:
    """ServiceNow/GroundCUA (MIT): one screenshot's elements + a functional
    instruction ("manage customer payments") -> the element it means. One-step
    tasks, so no history. Needs data/** and instruction_tuning extracted."""
    root = DATASETS / "groundcua"
    files = [
        root / "x" / "groundcua_data" / f
        for f in ("functional_instructions.json", "functional_instructions_extra.json")
    ]
    if not files[0].exists():
        return {}
    shots = {}
    for d in (root / "data").glob("*"):
        for f in d.glob("*.json"):
            shots[f.stem] = f
    rows = []
    for f in files:
        if f.exists():
            rows += json.load(open(f, encoding="utf-8"))
    rng.shuffle(rows)
    out = {"train": [], "test": []}
    cache: dict = {}
    for r in rows:
        if len(out["train"]) + len(out["test"]) >= limit:
            break
        f = shots.get(r["id"])
        if f is None:
            continue
        if r["id"] not in cache:
            if len(cache) > 5000:
                cache.clear()
            cache[r["id"]] = json.load(open(f, encoding="utf-8"))
        els = [(clean(e.get("text")), GC_CAT.get(e.get("category") or "Others", "element")) for e in cache[r["id"]]]
        name = clean(r.get("text"))
        role = GC_CAT.get(r.get("category") or "Others", "element")
        if not name:
            continue
        gold = el_cmd("type into" if role in TYPEABLE else "press", name, role)
        cands = list(element_cands(els).values())
        if gold not in cands:
            cands.append(gold)
        split = split_of(r["id"], 0.05)
        ex = finish(
            "groundcua", split, r["id"], r["instruction"], r.get("platform", ""), [], cands, gold, rng, max_cands
        )
        if ex:
            out[split].append(ex)
    print(f"groundcua: {len(out['train'])} train, {len(out['test'])} test", file=sys.stderr)
    return out


# ------------------------------------------------------------------- own use
STEP_RE = re.compile(r'^(press|type into) "(.*)" \[(.+)\]$')


def own_use(max_cands: int, rng, root: Path | None = None, gap_s: float = 600) -> dict[str, list]:
    """The user's own clicks and typing (src/freefall/own_use.py), split by
    day and app (15 % test). Task: the window title; history: earlier steps in
    the same app, unless the user paused more than gap_s."""
    root = root or HOME / ".freefall" / "own_use"
    out: dict[str, list] = {"train": [], "test": []}
    for f in sorted(root.glob("*.jsonl")):
        hist: dict[str, list[str]] = {}
        last_t: dict[str, float] = {}
        for line in open(f, encoding="utf-8"):
            try:
                r = json.loads(line)
            except ValueError:
                continue
            app, gold = r.get("app", ""), r.get("step", "")
            m = STEP_RE.match(gold)
            if not m or not app:
                continue
            if r.get("t", 0) - last_t.get(app, 0) > gap_s:
                hist[app] = []
            last_t[app] = r.get("t", 0)
            els = element_cands([(clean(n), role) for n, role in r.get("cands", [])])
            els[clean(m[2]).lower() + "|" + m[3]] = gold  # the verb the user really used
            group = f"{f.stem}|{app}"
            split = split_of(group, 0.15)
            ex = finish(
                "own_use",
                split,
                group,
                r.get("window") or app,
                app,
                hist[app],
                list(els.values()),
                gold,
                rng,
                max_cands,
            )
            if ex:
                out[split].append(ex)
            hist[app].append(gold)
    return out


# ------------------------------------------------------------------- written
KEY_RE = re.compile(r"^press [a-z0-9+]+$")


def written_problems(data: dict) -> list[str]:
    """What is wrong with one file of made-up tasks (written.md); [] when fine."""
    out = []
    screens, tasks = data.get("screens") or {}, data.get("tasks") or []
    if not data.get("app") or not screens or not tasks:
        return ["needs app, screens and tasks"]
    known = {
        name: set(element_cands([(clean(n), role_word(r)) for n, r in els]).values()) for name, els in screens.items()
    }
    for name, cands in known.items():
        if len(cands) < 6:
            out.append(f"screen {name}: only {len(cands)} elements")
    seen, used = set(), set()
    for t in tasks:
        task, steps = t.get("task", ""), t.get("steps") or []
        where = f"task {task[:50]!r}"
        if task in seen or not task:
            out.append(f"{where}: empty or there twice")
        seen.add(task)
        if not steps or steps[-1][1] != DONE or any(c == DONE for _, c in steps[:-1]):
            out.append(f"{where}: needs exactly one done, at the end")
        for screen, cmd in steps:
            used.add(screen)
            if screen not in known:
                out.append(f"{where}: no screen {screen!r}")
            elif cmd != DONE and not KEY_RE.match(cmd) and cmd not in known[screen]:
                out.append(f"{where}: {cmd} is not on screen {screen!r}")
    out += [f"screen {name}: used by no task" for name in screens if name not in used]
    return out


def written(max_cands: int, rng, root: Path | None = None) -> dict[str, list]:
    """Made-up tasks, split by app (15 % test): an app in the test set is one
    the model never saw. A file with a problem stops the build."""
    out: dict[str, list] = {"train": [], "test": []}
    for f in sorted((root or Path(__file__).parent / "written").glob("*.json")):
        data = json.loads(f.read_text(encoding="utf-8"))
        if problems := written_problems(data):
            raise SystemExit(f"{f.name}: " + "; ".join(problems[:5]))
        cands = {
            name: list(element_cands([(clean(n), role_word(r)) for n, r in els]).values())
            for name, els in data["screens"].items()
        }
        split = split_of(f.stem.rpartition("_")[0] or f.stem, 0.15)  # an app's languages stay together
        for t in data["tasks"]:
            hist: list[str] = []
            for screen, gold in t["steps"]:
                group = f"{f.stem}|{t['task']}"
                ex = finish("written", split, group, t["task"], data["app"], hist, cands[screen], gold, rng, max_cands)
                if ex:
                    out[split].append(ex)
                hist.append(gold)
    return out


# ---------------------------------------------------------------------- sums
SUM_WORDS = [
    ("+", ["+", "plus", "und"], ["+", "plus"]),
    ("−", ["-", "minus", "weniger"], ["-", "minus"]),
    ("×", ["*", "mal", "x"], ["*", "times", "x"]),
    ("÷", ["/", "geteilt durch", "durch"], ["/", "divided by", "over"]),
]
SUM_DE = ["rechne {}", "was ist {}", "wie viel ist {}", "{} bitte", "tippe {} ein", "{}", "berechne mal {}"]
SUM_EN = ["what is {}", "calculate {}", "{}", "work out {}", "add up {}", "type {} and give me the result"]


def sums(max_cands: int, rng, count: int = 600) -> dict[str, list]:
    """Digits of the task pressed in order. The screen stays the one the turn
    began with, as the guesser sees it: the planner writes all lines at once."""
    out: dict[str, list] = {"train": [], "test": []}
    for i in range(count):
        german = rng.random() < 0.6
        sign, de, en = rng.choice(SUM_WORDS)
        a, b = (rng.randint(1, 10 ** rng.randint(1, 3)) for _ in "ab")
        task = rng.choice(SUM_DE if german else SUM_EN).format(f"{a} {rng.choice(de if german else en)} {b}")
        old = rng.choice(["0", "0", str(rng.randint(1, 999))])
        clear, equals = rng.choice([("C", "="), ("AC", "="), ("Löschen" if german else "Clear", "=")])
        names = [*"789456123", "0", ".", *"+−×÷", equals, clear, "(", ")", "%"]
        if rng.random() < 0.5:
            rng.shuffle(names)
        els = [(old, rng.choice(["text", "label", "field"])), *((n, "button") for n in names)]
        cands = list(element_cands(els).values())
        presses = [*([clear] if old != "0" else []), *str(a), sign, *str(b), equals]
        split = split_of(f"{a}{sign}{b}", 0.1)
        hist: list[str] = []
        app = "Taschenrechner" if german else "Calculator"
        for gold in [*(el_cmd("press", n, "button") for n in presses), DONE]:
            ex = finish("sums", split, f"sum{i}", task, app, hist, cands, gold, rng, max_cands)
            if ex:
                out[split].append(ex)
            hist.append(gold)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=str(HOME / ".freefall" / "decider" / "data"))
    ap.add_argument("--max-cands", type=int, default=96)
    ap.add_argument("--only", default="gui360,osworld,freefall,bench")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    rng = random.Random(7)
    for name in a.only.split(","):
        parts = globals()[name](a.max_cands, rng)
        for split, rows in parts.items():
            with open(Path(a.out) / f"{name}_{split}.jsonl", "w", encoding="utf-8") as fh:
                for r in rows:
                    fh.write(json.dumps(r, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    main()
