"""Convert AgentNet (xlangai/AgentNet, MIT) trajectories into Freefall
fine-tuning examples: one chat example per step, in the same shape as the
brain's own training recorder (src/freefall/training.py), so both sets can be
mixed.

Each example is the Freefall system prompt, a user text like a planner turn
(task, screenshot size, the commands so far) and the step's action as
Freefall command lines. AgentNet writes pyautogui calls with coordinates as
fractions of the screen; they become pixels of the screenshot, scaled like a
Freefall frame (long edge 1280).

Only steps that convert cleanly are kept: a trajectory with any action that
has no Freefall line (or a step marked wrong by AgentNet's own verifier) is
cut at that step. Failed or unverified tasks are skipped unless asked for.
Every produced line is checked with Freefall's own parser.

    python scripts/agentnet_to_freefall.py agentnet_ubuntu_5k.jsonl out.jsonl \\
        [--images DIR] [--width 1920 --height 1080] [--all]

Without --images the screen size comes from --width/--height (AgentNet's
Ubuntu set records no size per task); with --images each screenshot's own
size is read and steps whose screenshot is missing are skipped.
"""

from __future__ import annotations

import argparse
import ast
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from freefall.brain.prompt import system_prompt  # noqa: E402
from freefall.commands import Command, parse_line  # noqa: E402

FRAME_EDGE = 1280  # the brain's frames: long edge at most this (pixels.max_frame_edge)
SCROLL_PX = 120  # pixels per wheel click
KEY_NAMES = {
    "enter": "return",
    "esc": "escape",
    "del": "delete",
    "pgdn": "pagedown",
    "pgup": "pageup",
    "win": "cmd",
    "command": "cmd",
    "super": "cmd",
    "alt": "option",
    "ctrl": "control",
}


def frame_size(width: int, height: int) -> tuple[int, int]:
    scale = min(1.0, FRAME_EDGE / max(width, height))
    return round(width * scale), round(height * scale)


def quote(text: str) -> str:
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n") + '"'


def key(name: str) -> str:
    k = str(name).strip().lower()
    return KEY_NAMES.get(k, k)


class Converter:
    """pyautogui calls of one trajectory -> Freefall lines. Keeps the pointer
    position (a drag starts where the last move or click left it)."""

    def __init__(self, width: int, height: int):
        self.w, self.h = width, height
        self.pointer: tuple[int, int] | None = None

    def xy(self, kw: dict) -> tuple[int, int]:
        x, y = float(kw["x"]), float(kw["y"])
        if x > 1 or y > 1:  # absolute screen pixels in a few records
            raise ValueError("absolute coordinates")
        p = (min(self.w - 1, round(x * self.w)), min(self.h - 1, round(y * self.h)))
        self.pointer = p
        return p

    def call(self, line: str) -> list[str] | None:
        """Freefall lines for one call, [] for a no-op, None when there is no
        Freefall equivalent."""
        tree = ast.parse(line.strip(), mode="eval").body
        if not isinstance(tree, ast.Call):
            return None
        name = ast.unparse(tree.func)
        args = [ast.literal_eval(a) for a in tree.args]
        kw = {k.arg: ast.literal_eval(k.value) for k in tree.keywords if k.arg}
        if name == "pyautogui.click":
            x, y = self.xy(kw)
            button = kw.get("button", "left")
            clicks = int(kw.get("clicks", 1))
            extra = (f" {button}" if button != "left" else "") + (f" x{clicks}" if clicks > 1 else "")
            return [f"click {x} {y}{extra}"]
        if name == "pyautogui.rightClick":
            x, y = self.xy(kw)
            return [f"click {x} {y} right"]
        if name == "pyautogui.doubleClick":
            x, y = self.xy(kw)
            return [f"double {x} {y}"]
        if name == "computer.tripleClick":
            x, y = self.xy(kw)
            return [f"click {x} {y} x3"]
        if name == "pyautogui.moveTo":
            x, y = self.xy(kw)
            return [f"move {x} {y}"]
        if name == "pyautogui.dragTo":
            if self.pointer is None or kw.get("button", "left") != "left":
                return None
            x0, y0 = self.pointer
            x, y = self.xy(kw)
            return [f"drag {x0} {y0} {x} {y}"]
        if name in ("pyautogui.write", "pyautogui.typewrite"):
            text = kw.get("message", args[0] if args else "")
            return [f"type {quote(text)}"] if text else []
        if name == "pyautogui.press":
            keys = kw.get("keys", args[0] if args else None)
            presses = int(kw.get("presses", 1))
            if isinstance(keys, list):
                return [f"press {key(k)}" for k in keys] * presses
            return [f"press {key(keys)}"] * presses if keys else None
        if name == "pyautogui.hotkey":
            keys = args[0] if args and isinstance(args[0], list) else args
            return [f"press {'+'.join(key(k) for k in keys)}"] if keys else None
        if name == "pyautogui.scroll":
            clicks = int(args[0] if args else kw.get("clicks", 0))
            x, y = self.pointer or (self.w // 2, self.h // 2)
            return [f"scroll {x} {y} 0 {-clicks * SCROLL_PX}"] if clicks else []
        if name == "computer.wait":
            return ["wait 1000"]
        if name == "computer.terminate":
            return ["done"] if kw.get("status", args[0] if args else "") == "success" else None
        return None

    def step(self, code: str) -> list[str] | None:
        out: list[str] = []
        for line in code.splitlines():
            if not line.strip():
                continue
            try:
                lines = self.call(line)
            except (ValueError, SyntaxError, KeyError, TypeError):
                return None
            if lines is None:
                return None
            out.extend(lines)
        return out


def valid(lines: list[str], width: int, height: int) -> bool:
    return all(isinstance(parse_line(line, width=width, height=height), Command) for line in lines)


def user_text(task: str, width: int, height: int, done_lines: list[str], turn: int) -> str:
    confirmed = "; ".join(f"{line} (ok)" for line in done_lines[-12:]) or "none"
    return (
        f"Task: {task}\nScreenshot: {width}x{height} px\nHeld modifiers: none\n"
        f"Confirmed commands: {confirmed}\nTurn {turn} of 30. Reply with command lines only."
    )


def convert(record: dict, system: str, size, keep_failed: bool = False) -> list[dict]:
    """The examples of one trajectory. `size(image_name)` gives the screen
    size of a step's screenshot, or None when it is missing."""
    if not keep_failed and record.get("task_completed") is not True:
        return []
    task = record.get("instruction") or record.get("natural_language_task") or ""
    examples: list[dict] = []
    done_lines: list[str] = []
    conv: Converter | None = None
    for turn, step in enumerate(record.get("traj", []), 1):
        value = step.get("value", {})
        if value.get("last_step_correct") is False and turn > 1:
            break  # the step before was wrong: what follows repairs it
        screen = size(step.get("image"))
        if screen is None:
            break
        if conv is None:
            conv = Converter(*frame_size(*screen))
        lines = conv.step(value.get("code", ""))
        if lines is None or not valid(lines, conv.w, conv.h):
            break
        if lines == ["done"]:
            lines = [f"done {quote(value.get('action') or 'done')}"]
        examples.append(
            {
                "kind": "turn",
                "source": "agentnet",
                "task_id": record.get("task_id"),
                "turn": turn,
                "task": task,
                "system": system,
                "user": user_text(task, conv.w, conv.h, done_lines, turn),
                "images": [step.get("image")],
                "response": "\n".join(lines) + "\n",
                # The annotator's reasoning, for a thought + action mix (OpenCUA L2).
                "thought": value.get("thought"),
            }
        )
        done_lines.extend(lines)
    return examples


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("src")
    ap.add_argument("dst")
    ap.add_argument("--images", help="folder with the unpacked screenshots")
    ap.add_argument("--width", type=int, default=1920)
    ap.add_argument("--height", type=int, default=1080)
    ap.add_argument("--all", action="store_true", help="keep failed and unverified tasks too")
    ap.add_argument(
        "--index",
        action="store_true",
        help="write the compact text index for <data_dir>/examples/ (task, turn, context, answer) instead",
    )
    a = ap.parse_args()
    system = system_prompt("pixels", platform="linux", app_client=True)
    if a.images:
        from PIL import Image

        def size(name):
            p = Path(a.images) / str(name)
            if not name or not p.is_file():
                return None
            with Image.open(p) as im:
                return im.size
    else:

        def size(name):
            return (a.width, a.height)

    tasks = kept = steps = 0
    with open(a.src) as src, open(a.dst, "w") as dst:
        for line in src:
            tasks += 1
            ex = convert(json.loads(line), system, size, a.all)
            kept += bool(ex)
            steps += len(ex)
            for e in ex:
                if a.index:
                    # The turn text without its task line and its closing "Turn N of 30" line.
                    context = "\n".join(e["user"].split("\n")[1:-1])
                    e = {"task": e["task"], "turn": e["turn"], "context": context, "answer": e["response"]}
                dst.write(json.dumps(e, ensure_ascii=False) + "\n")
    print(f"{tasks} tasks, {kept} with examples, {steps} steps -> {a.dst}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
