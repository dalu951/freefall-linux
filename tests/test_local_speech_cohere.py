"""Cohere Transcribe backend and the start-time engine choice, offline:
torch, transformers and huggingface_hub are stand-ins."""

import sys
import types

import pytest

from freefall import config as config_mod
from freefall.audio import cohere_speech as cs
from freefall.audio import local_speech
from freefall.audio.stt import make_stt, voice_stays_local
from freefall.cli import _key_vendor, main, serve_notes, stt_choice
from freefall.config import Config, load_config

GB = cs.GIB


def test_ids_are_local_specs_pinned_to_a_revision():
    for spec in (cs.NANO, cs.FULL):
        assert local_speech.is_local(spec) and spec in local_speech.specs()
        assert len(cs.MODELS[spec].revision) == 40
        assert make_stt(spec, Config()).name == spec
        assert voice_stays_local(Config(stt=spec)) and _key_vendor(spec) is None
    assert cs.MODELS[cs.NANO].repo == "CohereLabs/cohere-transcribe-2.0-nano"
    assert cs.MODELS[cs.FULL].repo == "CohereLabs/cohere-transcribe-2.0"
    assert local_speech.DEFAULT == "parakeet:v3"  # the default without a GPU is unchanged


def test_vram_thresholds():
    assert cs.BIG_VRAM == 8 * GB and cs.SMALL_VRAM == 2 * GB
    both = {cs.NANO, cs.FULL}
    assert cs.choose(None, both)[0] is None
    assert cs.choose(8 * GB, both)[0] == cs.FULL
    assert cs.choose(8 * GB - 1, both)[0] == cs.NANO
    assert cs.choose(2 * GB, both)[0] == cs.NANO
    assert cs.choose(2 * GB - 1, both)[0] is None


def test_an_installed_model_beats_a_bigger_one():
    spec, why = cs.choose(12 * GB, {cs.NANO})
    assert spec == cs.NANO and f"speech-model install {cs.FULL}" in why
    spec, why = cs.choose(4 * GB, {cs.FULL})
    assert spec is None and cs.NANO in why
    spec, why = cs.choose(12 * GB, set())
    assert spec is None and f"speech-model install {cs.NANO}" in why


@pytest.fixture
def cohere_state(monkeypatch):
    state = {"runtime": True, "ready": {cs.NANO}, "free": 4 * GB, "parakeet": None, "probed": 0}
    monkeypatch.setattr(cs, "runtime_available", lambda: state["runtime"])
    monkeypatch.setattr(cs, "installed", lambda spec: spec in state["ready"])

    def problem(spec):
        return state["parakeet"] if spec == local_speech.DEFAULT else None

    monkeypatch.setattr(local_speech, "problem", problem)

    def probe():
        state["probed"] += 1
        return state["free"]

    state["probe"] = probe
    return state


def test_auto_stt_picks_cohere_on_a_gpu(cohere_state):
    assert local_speech.auto_stt("openai:x", cohere_state["probe"])[0] == cs.NANO
    cohere_state["ready"] = {cs.NANO, cs.FULL}
    cohere_state["free"] = 9 * GB
    assert local_speech.auto_stt("openai:x", cohere_state["probe"])[0] == cs.FULL


def test_auto_stt_falls_back_to_parakeet_then_to_the_configured_default(cohere_state):
    cohere_state["free"] = None
    spec, why = local_speech.auto_stt("openai:x", cohere_state["probe"])
    assert spec == "parakeet:v3" and "no CUDA GPU" in why
    cohere_state["parakeet"] = "not downloaded"
    assert local_speech.auto_stt("openai:x", cohere_state["probe"])[0] == "openai:x"


def test_auto_stt_does_not_touch_the_gpu_without_extra_or_model(cohere_state):
    cohere_state["runtime"] = False
    spec, why = local_speech.auto_stt("openai:x", cohere_state["probe"])
    assert spec == "parakeet:v3" and "pip install -e '.[cohere-stt]'" in why and "\n" not in why
    cohere_state["runtime"], cohere_state["ready"] = True, set()
    _, why = local_speech.auto_stt("openai:x", cohere_state["probe"])
    assert "speech-model install cohere:transcribe-2-nano" in why
    assert cohere_state["probed"] == 0


def test_an_explicit_stt_always_wins(monkeypatch, cohere_state):
    monkeypatch.setattr(config_mod, "CONFIG_PATHS", [])
    monkeypatch.delenv("FREEFALL_STT", raising=False)
    assert load_config().stt_auto
    assert not load_config(overrides={"stt": "parakeet:v3"}).stt_auto
    monkeypatch.setenv("FREEFALL_STT", "openai:gpt-4o-mini-transcribe")
    assert not load_config().stt_auto
    cfg = Config(stt="parakeet:v3")  # stt_auto is off unless load_config saw no stt
    assert stt_choice(cfg) == "speech-to-text parakeet:v3: set explicitly" and cfg.stt == "parakeet:v3"


def test_serve_notes_log_the_choice(monkeypatch):
    monkeypatch.setattr(local_speech, "auto_stt", lambda fallback: (cs.NANO, "3.0 GB VRAM free"))
    cfg = Config(provider="fake:demo", decider="local", stt_auto=True)
    notes = serve_notes(cfg)
    assert cfg.stt == cs.NANO and not cfg.stt_auto
    assert notes[0] == f"speech-to-text {cs.NANO}: chosen at start (3.0 GB VRAM free)"


def test_missing_extra_and_model_are_explained(monkeypatch):
    monkeypatch.setattr(cs, "runtime_available", lambda: False)
    assert "pip install -e '.[cohere-stt]'" in local_speech.problem(cs.NANO)
    with pytest.raises(local_speech.LocalSpeechError, match="cohere-stt"):
        local_speech._run(cs.FULL, b"")
    monkeypatch.setattr(cs, "runtime_available", lambda: True)
    monkeypatch.setattr(cs, "installed", lambda spec: False)
    assert local_speech.problem(cs.NANO).endswith(f"freefall speech-model install {cs.NANO}")


class FakeTensor(dict):
    def to(self, device, dtype=None):
        self["moved"] = (device, dtype)
        return self


@pytest.fixture
def fake_torch(monkeypatch):
    # The model turns PCM into arrays with numpy (part of the cohere-stt extra).
    pytest.importorskip("numpy")
    seen = {"threads": None, "requests": [], "loaded": []}
    cuda = types.SimpleNamespace(is_available=lambda: seen.get("cuda", False))

    class Mode:
        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    torch = types.SimpleNamespace(
        cuda=cuda,
        bfloat16="bf16",
        float32="fp32",
        set_num_threads=lambda n: seen.__setitem__("threads", n),
        inference_mode=Mode,
    )

    class Processor:
        def apply_transcription_request(self, audio, language):
            seen["requests"].append((len(audio), language))
            return FakeTensor(input_features=audio)

        def decode(self, out, skip_special_tokens, audio_chunk_index):
            return [" Hallo Welt "]

    class Net:
        def to(self, device):
            seen["device"] = device
            return self

        def eval(self):
            return self

        def generate(self, **kw):
            return [[1, 2]]

    class AutoProcessor:
        @staticmethod
        def from_pretrained(repo, **kw):
            seen["loaded"].append((repo, kw))
            return Processor()

    class AutoModelForSpeechSeq2Seq:
        @staticmethod
        def from_pretrained(repo, dtype, **kw):
            seen["dtype"] = dtype
            return Net()

    transformers = types.SimpleNamespace(
        AutoProcessor=AutoProcessor, AutoModelForSpeechSeq2Seq=AutoModelForSpeechSeq2Seq
    )
    monkeypatch.setitem(sys.modules, "torch", torch)
    monkeypatch.setitem(sys.modules, "transformers", transformers)
    return seen


def pcm(seconds=1.0):
    return bytes(2 * int(16000 * seconds))


def test_gpu_when_cuda_works(fake_torch):
    fake_torch["cuda"] = True
    m = cs.Model(cs.NANO)
    assert (m.device, m.dtype, fake_torch["device"], fake_torch["threads"]) == ("cuda", "bf16", "cuda", None)
    repo, kw = fake_torch["loaded"][0]
    assert repo == cs.MODELS[cs.NANO].repo
    assert kw == {"revision": cs.MODELS[cs.NANO].revision, "local_files_only": True}


def test_cpu_fallback(fake_torch):
    m = cs.Model(cs.FULL)
    assert (m.device, m.dtype, fake_torch["device"]) == ("cpu", "fp32", "cpu")
    assert fake_torch["threads"] >= 1


def test_language_de_is_passed(fake_torch, monkeypatch):
    monkeypatch.setenv("FREEFALL_SPEECH_LANGUAGE", "de-DE")
    m = cs.Model(cs.NANO)
    assert m.transcribe(pcm(), 16000) == "Hallo Welt"
    assert m.transcribe(pcm(), 16000, "fr") == "Hallo Welt"
    assert m.transcribe(pcm(), 16000, "xx") == "Hallo Welt"  # unknown hint: the preference
    assert [lang for _, lang in fake_torch["requests"]] == ["de", "fr", "de"]
    assert m.transcribe(pcm(0.05), 16000) == ""  # too short to transcribe


def test_no_known_language_lets_the_model_detect(fake_torch, monkeypatch):
    for env in ("FREEFALL_SPEECH_LANGUAGE", "LANGUAGE", "LANG"):
        monkeypatch.setenv(env, "")
    monkeypatch.setattr(sys, "platform", "linux")
    assert cs.Model(cs.NANO).language is None


def test_partials_retranscribe_through_the_shared_model(fake_torch, monkeypatch):
    monkeypatch.setattr(local_speech, "problem", lambda spec: None)
    monkeypatch.setattr(local_speech, "_model", None)
    t = make_stt(cs.NANO, Config(stt=cs.NANO, stt_language="de"))
    import asyncio

    assert asyncio.run(t.transcribe(pcm(1), 16000)) == "Hallo Welt"
    assert asyncio.run(t.transcribe(pcm(2), 16000)) == "Hallo Welt"
    assert [n for n, _ in fake_torch["requests"]] == [16000, 32000]
    assert len(fake_torch["loaded"]) == 1 and fake_torch["requests"][0][1] == "de"
    monkeypatch.setattr(local_speech, "_model", None)


@pytest.fixture
def fake_hub(monkeypatch):
    calls = []

    class Strategy:
        def execute(self):
            calls.append("execute")

    hub = types.SimpleNamespace(
        snapshot_download=lambda repo, revision, token: calls.append(("download", repo, revision, token)),
        try_to_load_from_cache=lambda repo, f, revision: f"/cache/{repo}/{revision}/{f}",
        scan_cache_dir=lambda: types.SimpleNamespace(
            delete_revisions=lambda rev: calls.append(("delete", rev)) or Strategy()
        ),
    )
    monkeypatch.setitem(sys.modules, "huggingface_hub", hub)
    monkeypatch.setattr(cs, "runtime_available", lambda: True)
    return calls


def test_speech_model_install_status_remove(fake_hub, capsys):
    assert main(["speech-model", "install", cs.NANO]) == 0
    m = cs.MODELS[cs.NANO]
    assert ("download", m.repo, m.revision, False) in fake_hub
    assert capsys.readouterr().out.splitlines()[-1] == "ready"
    main(["speech-model", "status"])
    assert f"{cs.NANO} ready" in capsys.readouterr().out
    assert main(["speech-model", "remove", cs.NANO]) == 0
    assert ("delete", m.revision) in fake_hub and "execute" in fake_hub


def test_install_without_the_extra_says_how(monkeypatch, capsys):
    monkeypatch.setattr(cs, "runtime_available", lambda: False)
    assert main(["speech-model", "install", cs.FULL]) == 1
    assert "pip install -e '.[cohere-stt]'" in capsys.readouterr().out
