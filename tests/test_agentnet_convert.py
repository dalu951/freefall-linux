"""AgentNet trajectories -> Freefall examples (scripts/agentnet_to_freefall.py)."""

import importlib.util
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "agentnet_to_freefall", Path(__file__).resolve().parents[1] / "scripts" / "agentnet_to_freefall.py"
)
an = importlib.util.module_from_spec(spec)
spec.loader.exec_module(an)


def step(code, correct=True, image="a.png"):
    return {"image": image, "value": {"code": code, "last_step_correct": correct, "action": "Finish", "thought": "t"}}


def run(*steps, done=True):
    rec = {"task_id": "x", "instruction": "Do it", "task_completed": done, "traj": list(steps)}
    return an.convert(rec, "SYS", lambda name: (1920, 1080))


def test_pyautogui_calls_become_freefall_lines_in_frame_pixels():
    ex = run(
        step("pyautogui.click(x=0.5, y=0.5)"),
        step("pyautogui.rightClick(x=0.1, y=0.2)"),
        step("pyautogui.moveTo(x=0.1, y=0.1)\npyautogui.dragTo(x=0.2, y=0.2, button='left')"),
        step("pyautogui.write(message='he said \"hi\"')"),
        step("pyautogui.hotkey(['ctrl', 's'])"),
        step("pyautogui.press('enter')"),
        step("pyautogui.scroll(-3)"),
        step("computer.terminate(status='success')"),
    )
    assert [e["response"] for e in ex] == [
        "click 640 360\n",
        "click 128 144 right\n",
        "move 128 72\ndrag 128 72 256 144\n",
        'type "he said \\"hi\\""\n',
        "press control+s\n",
        "press return\n",
        "scroll 256 144 0 360\n",
        'done "Finish"\n',
    ]
    assert "Screenshot: 1280x720 px" in ex[0]["user"]
    assert "Confirmed commands: click 640 360 (ok)" in ex[1]["user"]


def test_a_trajectory_is_cut_at_a_wrong_or_unconvertible_step():
    assert len(run(step("pyautogui.click(x=0.5, y=0.5)"), step("pyautogui.click(x=0.6, y=0.5)", correct=False))) == 1
    assert len(run(step("pyautogui.click(x=0.5, y=0.5)"), step("pyautogui.hscroll(3)"))) == 1
    assert run(step("pyautogui.click(x=0.5, y=0.5)"), done=False) == []
