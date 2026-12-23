import asyncio
import threading
import time

from freefall.clock import SessionClock
from freefall.telemetry import Telemetry, read_run


def test_a_slow_disk_does_not_hold_up_the_run(tmp_path):
    t = Telemetry(tmp_path, SessionClock())
    disk, write = threading.Event(), t._fh.write
    t._fh.write = lambda line: disk.wait(5) and write(line)
    t0 = time.monotonic()
    for i in range(100):
        t.event("x", i=i)
    assert time.monotonic() - t0 < 1
    disk.set()
    t.flush()
    assert [r["i"] for r in read_run(t.path)] == list(range(100))
    t.event("last")
    t.close()
    t.event("after the end")
    assert read_run(t.path)[-1]["type"] == "last"


def test_a_full_disk_costs_the_log_and_not_the_run(tmp_path, capsys):
    def full(line):
        raise OSError(28, "No space left on device")

    t = Telemetry(tmp_path, SessionClock())
    t._fh.write = full
    t.event("x")
    t.event("x")
    t.close()
    assert capsys.readouterr().err.count("run log not written") == 1


def test_a_loop_that_stands_still_is_logged_with_the_code_it_stood_in(tmp_path):
    def blocking_call():
        time.sleep(0.6)

    async def run():
        with t.stalls(asyncio.get_running_loop()):
            await asyncio.sleep(0.15)
            blocking_call()
            await asyncio.sleep(0.2)

    t = Telemetry(tmp_path, SessionClock())
    asyncio.run(run())
    t.close()
    stall = next(r for r in read_run(t.path) if r["type"] == "stall" and "blocking_call" in r["where"])
    assert stall["s"] >= 0.5
