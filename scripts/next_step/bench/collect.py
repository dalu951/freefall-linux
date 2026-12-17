"""Collect varied Freefall runs on a hidden X display (:98) for the next-step decider.
Own brain on 127.0.0.1:8786 (decider worktree, macros off, training recorded into
~/.freefall/decider/bench/data/training). Nothing appears on the desktop."""

import json
import os
import random
import subprocess
import sys
import time

B = os.path.expanduser("~/.freefall/decider/bench")
# Checkout whose src/ the brain runs from, and that checkout's venv python.
WT = os.environ.get(
    "FREEFALL_CHECKOUT", os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
)
PY = os.environ.get("FREEFALL_PYTHON", os.path.join(WT, ".venv", "bin", "python"))
DISP = ":98"
rng = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 11)
N = int(sys.argv[1]) if len(sys.argv) > 1 else 60

OPS = [("plus", "+"), ("minus", "−"), ("mal", "×"), ("geteilt durch", "÷")]


def calc_task():
    a, b = rng.randint(2, 999), rng.randint(2, 99)
    w, s = rng.choice(OPS)
    if w == "geteilt durch":
        a = b * rng.randint(2, 40)
    form = rng.choice(
        [
            "rechne {a} {w} {b}",
            "was ist {a} {w} {b}",
            "berechne {a} {w} {b}",
            "wie viel ist {a} {w} {b}",
            "tippe {a} {s} {b} in den Rechner und rechne aus",
            "what is {a} {e} {b}",
        ]
    )
    e = {"plus": "plus", "minus": "minus", "mal": "times", "geteilt durch": "divided by"}[w]
    return "rechner", form.format(a=a, w=w, b=b, s=s, e=e)


VOR = ["Anna", "Ben", "Clara", "David", "Emma", "Felix", "Greta", "Hannes"]
NACH = ["Müller", "Schmidt", "Weber", "Wagner", "Becker", "Hoffmann"]
STADT = ["Berlin", "Hamburg", "Köln", "Leipzig", "Bremen", "Mainz"]


def form_task():
    v, n, s = rng.choice(VOR), rng.choice(NACH), rng.choice(STADT)
    t = rng.choice(
        [
            f"trage als Vorname {v} und als Nachname {n} ein und speichere",
            f"fülle das Formular aus: {v} {n} aus {s}, E-Mail {v.lower()}@example.org, dann speichern",
            f"setze die Stadt auf {s}, abonniere den Newsletter und speichere",
            f"akzeptiere die AGB, trage {v} als Vorname ein und speichere",
            "stelle die Sprache auf English und speichere",
            f"Fill in first name {v} and last name {n}, then save",
            "lösche alle Eingaben mit Zurücksetzen",
            f"trage die Telefonnummer 0{rng.randint(151, 179)} {rng.randint(1000000, 9999999)} ein und speichere",
        ]
    )
    return "formular", t


ITEMS = ["Brot holen", "Arzt anrufen", "Rechnung zahlen", "Blumen gießen", "Paket abholen", "Garage aufräumen"]


def todo_task():
    i = rng.choice(ITEMS)
    t = rng.choice(
        [
            f"füge die Aufgabe {i} hinzu",
            "hake Milch kaufen ab",
            "markiere Auto waschen als erledigt",
            "hake Steuer machen ab und lösche die erledigten Aufgaben",
            f"füge {i} hinzu und hake es gleich ab",
            f"Add the task {i}",
            "lösche alle Aufgaben",
        ]
    )
    return "aufgaben", t


APP_CMD = {
    "rechner": ["python3", "-I", f"{B}/rechner.py"],
    "formular": ["python3", "-I", f"{B}/apps.py", "formular"],
    "aufgaben": ["python3", "-I", f"{B}/apps.py", "aufgaben"],
}
APP_NAME = {"rechner": "rechner-test", "formular": "formular-test", "aufgaben": "aufgaben-test"}


def start_x():
    if not os.path.exists("/tmp/.X11-unix/X98"):
        p = subprocess.Popen(
            ["Xvfb", DISP, "-screen", "0", "1280x800x24", "-nolisten", "tcp"],
            stdout=open(f"{B}/xvfb.log", "w"),
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        open(f"{B}/xvfb.pid", "w").write(str(p.pid))
        time.sleep(1.5)
    assert os.path.exists("/tmp/.X11-unix/X98"), "no hidden display"


def app_env():
    e = {k: v for k, v in os.environ.items() if k != "WAYLAND_DISPLAY"}
    e.update(DISPLAY=DISP, GDK_BACKEND="x11", XDG_SESSION_TYPE="x11")
    return e


def start_brain():
    env = dict(os.environ)
    for line in open(os.path.expanduser("~/.config/lud-orch/gateway.env")):
        k, _, v = line.strip().partition("=")
        if k in ("LUD_API_KEY", "LUD_GATEWAY_URL"):
            env[k] = v.strip().strip('"').strip("'")
    env.update(
        FREEFALL_ALLOW_CLEARTEXT_BASE_URL="1",
        FREEFALL_DATA_DIR=f"{B}/data",
        FREEFALL_MACROS="false",
        PYTHONPATH=f"{WT}/src",
    )
    os.makedirs(f"{B}/data", exist_ok=True)
    os.makedirs(f"{B}/runs", exist_ok=True)
    p = subprocess.Popen(
        [
            PY,
            "-m",
            "freefall.cli",
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "8786",
            "--stt",
            "fake:none",
            "--record-training",
            "--runs-dir",
            f"{B}/runs",
        ],
        cwd=WT,
        env=env,
        stdout=open(f"{B}/brain.log", "w"),
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    open(f"{B}/brain.pid", "w").write(str(p.pid))
    time.sleep(10)
    return p


def main():
    start_x()
    brain = start_brain()
    gens = [calc_task] * 5 + [form_task] * 3 + [todo_task] * 3
    log = open(f"{B}/collect.jsonl", "a")
    try:
        for k in range(N):
            app, task = rng.choice(gens)()
            a = subprocess.Popen(
                APP_CMD[app],
                env=app_env(),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            time.sleep(2.5)
            t0 = time.time()
            try:
                p = subprocess.run(
                    [
                        f"{B}/freefall-linux",
                        "--brain",
                        "ws://127.0.0.1:8786/v1/session",
                        "--private",
                        APP_NAME[app],
                        "--mode",
                        "background",
                        "--confirm",
                        "--seconds",
                        "60",
                        "--text",
                        task,
                    ],
                    env=app_env(),
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=100,
                )
                rc = p.returncode
            except subprocess.TimeoutExpired:
                rc = "timeout"
            a.terminate()
            a.wait(5)
            r = {"k": k, "app": app, "task": task, "rc": rc, "secs": round(time.time() - t0, 1)}
            log.write(json.dumps(r, ensure_ascii=False) + "\n")
            log.flush()
            print(json.dumps(r, ensure_ascii=False), flush=True)
    finally:
        brain.terminate()


main()
