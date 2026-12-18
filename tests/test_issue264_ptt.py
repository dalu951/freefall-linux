"""Issue #264: push to talk must never answer with the generic bad_event."""

import asyncio

from test_server import HEADER, client, send, until

# Not silence: the brain never transcribes a silent recording.


def voiced(n):
    return b"\x00\x10\x00\xf0" * (n // 4)


def test_quick_tap_without_audio_is_not_a_bad_event():
    async def run():
        async with client() as (ws, s):
            await send(ws, "input.audio.end", pointer=dict(x=1, y=2))
            err = await until(ws, "error")
            assert err["code"] == "audio_empty", err
            # The session still works afterwards.
            await ws.send(HEADER.pack(2, 0, 1) + voiced(160))
            await send(ws, "input.audio.end")
            await until(ws, "task.updated", title="search")

    asyncio.run(run())


def test_talk_while_transcribing_waits_its_turn_and_does_not_leak_audio(monkeypatch):
    gate = asyncio.Event()
    calls = []

    class SlowSTT:
        name = "fake:slow"

        async def transcribe(self, pcm, rate):
            calls.append(len(pcm))
            if len(calls) == 1:
                await gate.wait()
            return ""

    monkeypatch.setattr("freefall.server.session.make_stt", lambda *a, **kw: SlowSTT())

    async def run():
        async with client() as (ws, s):
            await ws.send(HEADER.pack(2, 0, 1) + voiced(160))
            await send(ws, "input.audio.end")
            await asyncio.sleep(0.05)
            await ws.send(HEADER.pack(2, 0, 2) + voiced(320))
            await send(ws, "input.audio.end")
            # Hands-free talk ends utterances at each pause: the second one
            # waits for the first instead of being dropped.
            await asyncio.sleep(0.05)
            assert len(s.audio_queue) == 1
            gate.set()
            await asyncio.sleep(0.05)
            # The next utterance carries only its own audio.
            await ws.send(HEADER.pack(2, 0, 3) + voiced(480))
            await send(ws, "input.audio.end")
            await asyncio.sleep(0.05)

    asyncio.run(run())
    assert calls == [160, 320, 480], calls


def test_too_many_waiting_utterances_are_refused(monkeypatch):
    gate = asyncio.Event()

    class SlowSTT:
        name = "fake:slow"

        async def transcribe(self, pcm, rate):
            await gate.wait()
            return ""

    monkeypatch.setattr("freefall.server.session.make_stt", lambda *a, **kw: SlowSTT())

    async def run():
        async with client() as (ws, s):
            for seq in range(1, 6):
                await ws.send(HEADER.pack(2, 0, seq) + voiced(160))
                await send(ws, "input.audio.end")
            err = await until(ws, "error")
            assert err["code"] == "audio_busy", err
            assert len(s.audio_queue) == 3
            await s.stop()
            assert not s.audio_queue
            gate.set()

    asyncio.run(run())


class _Planner:
    def __init__(self):
        self.said = []

    def user_said(self, text):
        self.said.append(text)


def test_speech_while_a_task_plans_reaches_the_planner_not_a_new_task():
    async def run():
        async with client() as (ws, s):
            busy = asyncio.get_running_loop().create_future()
            s.job, s.planning = busy, _Planner()
            await s._listen_one(voiced(4800))
            assert s.planning.said == ["search"]
            assert not s.spoken_next
            busy.cancel()

    asyncio.run(run())


def test_speech_while_busy_without_a_planner_starts_after_the_task():
    async def run():
        async with client() as (ws, s):
            busy = asyncio.get_running_loop().create_future()
            s.job = busy
            await s._listen_one(voiced(4800))
            assert list(s.spoken_next) == ["search"]
            busy.set_result(None)
            s.after_task()
            await s.spoken_job
            assert not s.spoken_next
            await until(ws, "task.updated", title="search")

    asyncio.run(run())


def test_stop_forgets_speech_waiting_for_the_turn():
    async def run():
        async with client() as (ws, s):
            busy = asyncio.get_running_loop().create_future()
            s.job = busy
            await s._listen_one(voiced(4800))
            assert s.spoken_next
            await s.stop()
            assert not s.spoken_next

    asyncio.run(run())
