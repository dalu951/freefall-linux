#!/usr/bin/env python3
"""How long a task takes from the typed request to the end, over the whole
chain: the real client, the real brain and a real window.

    python3 clients/linux/scripts/speed.py                      # stand-in model
    python3 clients/linux/scripts/speed.py --config FILE        # your own model
    python3 clients/linux/scripts/speed.py --cosmic               # as on a COSMIC (Wayland) desktop
    python3 clients/linux/scripts/speed.py --brain-src OTHER/src --client OTHER/freefall-linux

Nothing shows up on your desktop and nothing of yours is touched: the run has
its own hidden display (Xvfb), its own session bus, its own home folder for the
client and its own data folder for the brain. With `--config` the brain asks
the models that file names, so a hosted one costs what it costs.

Each task is checked against what the keypad shows at the end: a fast wrong
answer counts as wrong. "new" tasks are sums nobody asked for before; "known"
ones are two sums asked in turn, which the brain learned and plays back;
"again" is the last one once more, its result still on screen.

With `--cosmic` a cosmic-comp of its own runs inside that hidden display, and
the keypad and the client use Wayland there: the client reads the window
through the compositor, as on a real COSMIC desktop.

Needs: xvfb, at-spi2-core, dbus, PyGObject with GTK 4 (or --toolkit gtk3, or qt6 with PyQt6), a Python
with the brain installed (--python, default: this checkout's .venv) and the
built client (--client, default: clients/target/release/freefall-linux).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
APP = "freefall-keypad"
TOKEN = secrets.token_hex(32)  # proves the client and this brain to each other


def sums(n: int) -> list[tuple[str, str]]:
    return [(f"add {a} and {b}", str(a + b)) for a, b in ((12 + 7 * i, 7 + 5 * i) for i in range(n))]


# What leads from a program back to the desktop session it was started in.
SESSION = {
    "DESKTOP_SESSION",
    "DESKTOP_STARTUP_ID",
    "NOTIFY_SOCKET",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "XDG_ACTIVATION_TOKEN",
    "XDG_CURRENT_DESKTOP",
    "XDG_SEAT",
    "XDG_SESSION_ID",
    "XDG_VTNR",
}


class StandIn(BaseHTTPRequestHandler):
    """Plans the sum, and judges it done once the keypad shows the result,
    after a fixed time per request."""

    protocol_version = "HTTP/1.1"
    plan_s, judge_s, expects = 0.6, 0.4, True

    def log_message(self, *a):
        pass

    def do_GET(self):
        self.reply("{}", "application/json", 404)

    def reply(self, body: str, kind: str, status: int = 200) -> None:
        data = body.encode()
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        q = json.loads(self.rfile.read(int(self.headers["content-length"])))
        content = q["messages"][-1]["content"]
        text = content if isinstance(content, str) else content[-1]["text"]
        a, b = map(int, (re.findall(r"add (\d+) and (\d+)", text) or [(0, 0)])[-1])
        if q.get("max_tokens") == 1:
            out = "ok"  # a prompt sent ahead
        elif text.startswith("{"):
            time.sleep(self.judge_s)
            p = 0.95 if f'"{a + b}"' in json.loads(text)["text"] else 0.05
            asked = json.loads(text).get("questions")
            # A yes/no question alone is answered with the number itself.
            out = json.dumps({"answers": [self.judge(x, p) for x in asked]}) if asked else str(p)
        else:
            time.sleep(self.plan_s)
            keys = ["C", *str(a), "+", *str(b), "="]
            acted = 'press "' in text.rsplit("Confirmed commands:", 1)[-1][:60]
            if re.search(r'button "OK"', text):
                out = f'press "OK"\nexpect "{a + b}"\n'
            elif not acted:
                out = "press " + " ".join(f'"{k}"' for k in keys) + (f'\nexpect "{a + b}"\n' if self.expects else "\n")
            else:
                over = f'expect "{a + b}"\n' if self.expects else 'done "ok"\n'
                out = over if f'"{a + b}"' in text else "wait 300\n"
        chunk = json.dumps({"choices": [{"delta": {"content": out}}]})
        self.reply(f"data: {chunk}\n\ndata: [DONE]\n\n", "text/event-stream")

    @staticmethod
    def judge(q: dict, p: float) -> dict:
        value = {"predicate": ("probability", p), "score": ("score", 0)}.get(q["type"])
        key, v = value or ("choice", q["options"][0])
        return {"name": q["name"], "type": q["type"], key: v}


class Run:
    def __init__(self, args):
        self.args, self.procs = args, []
        self.dir = Path(tempfile.mkdtemp(prefix="freefall-speed-"))

    def start(self, name: str, cmd: list[str], env: dict, **kw) -> subprocess.Popen:
        with open(self.dir / f"{name}.log", "wb") as log:
            p = subprocess.Popen(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, **kw)
        self.procs.append(p)
        return p

    def stop(self) -> None:
        """Only what this run started, last first."""
        for p in reversed(self.procs):
            p.terminate()
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()

    def display(self) -> str:
        r, w = os.pipe()
        cmd = ["Xvfb", "-displayfd", str(w), "-screen", "0", "1280x1000x24", "-nolisten", "tcp"]
        self.start("xvfb", cmd, dict(os.environ), pass_fds=[w])
        os.close(w)
        with os.fdopen(r) as f:
            number = f.readline().strip()
        if not number.isdigit():
            raise SystemExit("Xvfb did not start")
        return f":{number}"

    def cosmic(self, env: dict) -> dict:
        """A compositor inside the hidden display, and the variables that lead
        to it. No system bus: it is not to speak to the login manager."""
        home = self.dir / "compositor"
        home.mkdir()
        own = dict(env, HOME=str(home), XDG_CONFIG_HOME=str(home / "c"), XDG_STATE_HOME=str(home / "s"))
        own.update(COSMIC_BACKEND="winit", DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={home}/none")
        # It tells the user's service manager about its display; here it must not.
        no_systemctl = home / "systemctl"
        no_systemctl.write_text("#!/bin/sh\nexit 1\n")
        no_systemctl.chmod(0o755)
        own["PATH"] = f"{home}:{env.get('PATH', os.defpath)}"
        p = self.start("compositor", [self.args.compositor], own)
        run_dir = Path(env["XDG_RUNTIME_DIR"])
        for _ in range(200):
            found = [f.name for f in run_dir.glob("wayland-*") if f.is_socket()]
            if found:
                wayland = dict(env, WAYLAND_DISPLAY=found[0], XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="COSMIC")
                wayland.update(GDK_BACKEND="wayland", QT_QPA_PLATFORM="wayland")
                del wayland["DISPLAY"]
                return wayland
            if p.poll() is not None:
                break
            time.sleep(0.05)
        raise SystemExit(f"{self.args.compositor} did not start; see {self.dir}/compositor.log (--keep)")

    def main(self) -> int:
        args = self.args
        env = dict(os.environ, DISPLAY=self.display(), GDK_BACKEND="x11", GTK_A11Y="atspi", NO_AT_BRIDGE="0")
        # Nothing leads back to the user's own desktop: on Wayland the client
        # would ask its portal to share the screen.
        for name in list(env):
            if name in SESSION or name.startswith("COSMIC_"):
                del env[name]
        run_dir = self.dir / "run"
        run_dir.mkdir(mode=0o700)
        env.update(XDG_SESSION_TYPE="x11", XDG_RUNTIME_DIR=str(run_dir))
        env.pop("AT_SPI_BUS_ADDRESS", None)
        env.update(LIBGL_ALWAYS_SOFTWARE="1", GSK_RENDERER="cairo", GTK_MODULES="gail:atk-bridge")
        env.update(QT_QPA_PLATFORM="xcb", QT_LINUX_ACCESSIBILITY_ALWAYS_ON="1")
        prop = ["org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "IsEnabled", "<true>"]
        bus = ["gdbus", "call", "--session", "-d", "org.a11y.Bus", "-o", "/org/a11y/bus", "-m", *prop]
        subprocess.run(bus, env=env, check=True, stdout=subprocess.DEVNULL)
        if args.cosmic:
            env = self.cosmic(env)
        status = self.dir / "keypad.txt"
        late = ["--late-ms", str(args.late_ms), *([] if args.ask is None else ["--ask", args.ask])]
        fixture = ROOT / "clients/linux/fixtures/keypad.py"
        self.start("keypad", [args.fixture_python, str(fixture), str(status), "--toolkit", args.toolkit, *late], env)

        config = args.config
        if config is None:
            StandIn.plan_s, StandIn.judge_s = args.plan_ms / 1000, args.judge_ms / 1000
            StandIn.expects = not args.no_expect
            server = ThreadingHTTPServer(("127.0.0.1", 0), StandIn)
            server.handle_error = lambda *a: None  # the brain hangs up on answers it no longer needs
            threading.Thread(target=server.serve_forever, daemon=True).start()
            config = self.dir / "config.toml"
            config.write_text(
                'provider = "openai-compatible:m"\ndecider = "structured:openai-compatible:m"\nstt = "fake:x"\n'
                f'[base_urls]\nopenai-compatible = "http://127.0.0.1:{server.server_port}/v1"\n'
            )
        url = f"ws://127.0.0.1:{args.port}/v1/session"
        own = dict(env, FREEFALL_OWNER_TOKEN=TOKEN, FREEFALL_OWNER_BRAIN=url)
        runs = self.dir / "runs"
        brain = dict(own, FREEFALL_DATA_DIR=str(self.dir / "data"), PYTHONPATH=str(args.brain_src))
        serve = [args.python, "-m", "freefall", "serve", "--port", str(args.port), "--config", str(config)]
        self.start("brain", [*serve, "--runs-dir", str(runs)], brain)
        home = self.dir / "home"
        home.mkdir()
        client = dict(own, HOME=str(home), XDG_CONFIG_HOME=str(home / "c"), XDG_STATE_HOME=str(home / "s"))
        time.sleep(args.warm_s)

        a, b, *new = sums(args.new + 2)
        tasks = [("new", t) for t in new]
        if args.known:
            tasks += [("learning", a), ("learning", b)]
            tasks += [("known", (a, b)[i % 2]) for i in range(args.known)]
            tasks += [("again", tasks[-1][1])]
        rows: dict[str, list[tuple[float, bool]]] = {"new": [], "learning": [], "known": [], "again": []}
        for i, (kind, (task, want)) in enumerate(tasks):
            status.write_text("")
            cmd = [args.client, "--brain", url, "--private", APP, "--mode", "background", "--yes", "--text", task]
            before = set(runs.glob("*.jsonl"))
            t0 = time.monotonic()
            with open(self.dir / f"client{i}.log", "wb") as log:
                subprocess.run([*cmd, "--seconds", str(args.timeout)], env=client, stdout=log, stderr=log)
            took, got = time.monotonic() - t0, status.read_text()
            rows[kind].append((took, got == want))
            print(f"{kind:9}{task:22}{took:7.2f} s  shows {got or '-':8}{'' if got == want else 'WRONG'}")
            for f in set(runs.glob("*.jsonl")) - before:
                self.phases(f)
        print()
        for kind, r in rows.items():
            if r:
                times = sorted(t for t, _ in r)
                right = sum(ok for _, ok in r)
                print(
                    f"{kind:9} median {statistics.median(times):5.2f} s  best {times[0]:5.2f} s  right {right}/{len(r)}"
                )
        print(f"logs: {self.dir}" if args.keep else "")
        return 0

    def phases(self, log: Path) -> None:
        """What the time went to, from the brain's own log."""
        for line in log.read_text().splitlines():
            r = json.loads(line)
            kind, t = r.get("type"), r.get("t", 0)
            if kind == "turn":
                print(f"    {t:6.2f} turn {r['turn']} asked")
            elif kind == "turn_done":
                tokens = f"{r.get('input_tokens')} in, {r.get('output_tokens')} out"
                print(f"    {t:6.2f} turn {r['turn']} read: {r['commands']} lines, {tokens}, {r.get('server') or ''}")
            elif kind == "decision":
                names = ", ".join(f"{a['name']}={a.get('probability', a.get('score'))}" for a in r["answers"])
                print(f"    {t:6.2f} judged {names} in {r['ms']:.0f} ms {r.get('server') or ''}")
            elif kind in ("macro_replay", "macro_done", "early_done", "expected", "late_reaction", "run_done"):
                print(f"    {t:6.2f} {kind} {r.get('error') or ''}")
            elif kind == "stall":
                who = "the whole process" if r["whole"] else r["where"]
                print(f"    {t:6.2f} STALL {r['s']:.2f} s in {who}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--config", type=Path, help="the brain's config with your own model (default: a stand-in model)")
    ap.add_argument("--plan-ms", type=float, default=600, help="stand-in model: time per plan")
    ap.add_argument("--judge-ms", type=float, default=400, help="stand-in model: time per check")
    ap.add_argument("--no-expect", action="store_true", help="stand-in model: do not predict the result")
    ap.add_argument("--new", type=int, default=3, help="sums asked once")
    ap.add_argument("--known", type=int, default=3, help="repeats of one sum after it was learned")
    ap.add_argument("--toolkit", choices=["gtk4", "gtk3", "qt6"], default="gtk4")
    ap.add_argument("--cosmic", action="store_true", help="run on Wayland, in a hidden cosmic-comp")
    ap.add_argument("--compositor", default="cosmic-comp", help="path of cosmic-comp (for --cosmic)")
    ap.add_argument("--late-ms", type=int, default=0, help="the keypad shows results this much later (a slow app)")
    ap.add_argument(
        "--ask", metavar="TITLE", help="the keypad asks in a dialog before it shows the result ('': no title)"
    )
    ap.add_argument("--client", default=str(ROOT / "clients/target/release/freefall-linux"))
    ap.add_argument("--brain-src", type=Path, default=ROOT / "src", help="src folder of the brain to measure")
    ap.add_argument("--python", default=str(ROOT / ".venv/bin/python"), help="Python with the brain installed")
    ap.add_argument("--fixture-python", default="/usr/bin/python3", help="Python with PyGObject")
    ap.add_argument("--port", type=int, default=8797)
    ap.add_argument("--timeout", type=int, default=40, help="seconds per task")
    ap.add_argument("--warm-s", type=float, default=5, help="seconds the brain gets to start")
    ap.add_argument("--keep", action="store_true", help="keep the logs")
    args = ap.parse_args()
    if not sys.platform.startswith("linux"):
        raise SystemExit("speed.py runs on Linux only")
    if "FREEFALL_SPEED_INNER" not in os.environ:
        # A session bus of its own: nothing reaches the user's.
        os.execvpe(
            "dbus-run-session",
            ["dbus-run-session", "--", sys.executable, *sys.argv],
            dict(os.environ, FREEFALL_SPEED_INNER="1"),
        )
    run = Run(args)
    try:
        return run.main()
    finally:
        run.stop()
        if not args.keep:
            shutil.rmtree(run.dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
