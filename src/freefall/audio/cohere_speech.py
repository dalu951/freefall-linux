"""Cohere Transcribe 2 on this computer, through transformers: on the GPU
when CUDA works (bf16), else on the CPU (fp32, slower).

Specs: `cohere:transcribe-2-nano` (about 450M parameters, 0.9 GB, about
1.5 GB of VRAM) and `cohere:transcribe-2` (2B, 4.3 GB, about 5 GB of VRAM).
Both are Apache-2.0 and not gated. `freefall speech-model install <spec>`
downloads one revision into the standard Hugging Face cache, without a token;
after that, transcription is offline (`local_files_only`).

Needs the `cohere-stt` extra (torch and transformers, several GB), which no
brain ships: install it yourself. Without CUDA it runs on the CPU.

local_speech.py dispatches here; this module imports torch and transformers
only when a model loads, or when the brain asks the GPU how much memory is free.
"""

from __future__ import annotations

import importlib.metadata
import os
from dataclasses import dataclass
from typing import Callable

GIB = 1024**3
# Free VRAM (not total: a local LLM may share the GPU) needed to pick a model
# by itself at brain start. Measured peaks: 2B about 5.0 GB, Nano about 1.5 GB,
# each with the CUDA context; the rest is headroom for long utterances.
BIG_VRAM = 8 * GIB
SMALL_VRAM = 2 * GIB
THREADS = 4  # CPU fallback, as the ONNX models
MAX_NEW_TOKENS = 448

NANO = "cohere:transcribe-2-nano"
FULL = "cohere:transcribe-2"

NO_RUNTIME = (
    "Cohere Transcribe needs the cohere-stt extra (torch and transformers, several GB). "
    "Install it into this brain with: pip install -e '.[cohere-stt]'"
)


@dataclass(frozen=True)
class CohereModel:
    repo: str
    revision: str


MODELS = {
    NANO: CohereModel("CohereLabs/cohere-transcribe-2.0-nano", "bb5db01cc62986c11ea68c7e141ca95a262cc35b"),
    FULL: CohereModel("CohereLabs/cohere-transcribe-2.0", "e317dfd3fbb332e2478a9d8f6672a5a73731ce6b"),
}
# The files the model and its processor read; a snapshot without them is not installed.
FILES = (
    "config.json",
    "generation_config.json",
    "model.safetensors",
    "processor_config.json",
    "tokenizer.json",
    "tokenizer_config.json",
)
# Languages the model is told (its prompt slot). Anything else: it detects.
LANGUAGES = ("ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh")
EXTRA = ("torch", "transformers", "huggingface-hub")


class CohereSpeechError(RuntimeError):
    """The model cannot be installed or removed. The message is for the user."""


def runtime_available() -> bool:
    """Whether the `cohere-stt` extra is installed (metadata only, no import)."""
    try:
        return all(importlib.metadata.distribution(d).read_text("INSTALLER") for d in EXTRA)
    except importlib.metadata.PackageNotFoundError:
        return False


def installed(spec: str) -> bool:
    """Every file of the pinned revision is in the Hugging Face cache."""
    try:
        from huggingface_hub import try_to_load_from_cache
    except ImportError:
        return False
    m = MODELS[spec]
    return all(isinstance(try_to_load_from_cache(m.repo, f, revision=m.revision), str) for f in FILES)


def install(spec: str, progress: Callable[[float], None] = lambda _: None) -> None:
    from huggingface_hub import snapshot_download

    m = MODELS[spec]
    progress(0.0)
    try:
        snapshot_download(m.repo, revision=m.revision, token=False)
    except Exception as exc:  # network, disk, or a revision that went away
        raise CohereSpeechError(f"Download of {spec} failed ({type(exc).__name__}). Try again.") from exc
    progress(1.0)


def remove(spec: str) -> None:
    from huggingface_hub import scan_cache_dir

    try:
        scan_cache_dir().delete_revisions(MODELS[spec].revision).execute()
    except Exception as exc:
        raise CohereSpeechError(f"Cannot remove the speech model: {exc}") from exc


def device(torch) -> str:
    return "cuda" if torch.cuda.is_available() else "cpu"


def free_vram() -> int | None:
    """Free bytes on the current CUDA GPU, or None without CUDA or torch.
    Imports torch (about a second), so callers check the extra first."""
    try:
        import torch

        return int(torch.cuda.mem_get_info()[0]) if torch.cuda.is_available() else None
    except Exception:
        return None


def choose(free: int | None, ready: set[str]) -> tuple[str | None, str]:
    """The Cohere model to use by default, or None, and one line why.
    An installed model beats a bigger one that is not downloaded."""
    if free is None:
        return None, "no CUDA GPU"
    gb = f"{free / GIB:.1f} GB VRAM free"
    if free >= BIG_VRAM and FULL in ready:
        return FULL, gb
    if free >= SMALL_VRAM and NANO in ready:
        more = "" if free < BIG_VRAM else f"; {FULL} would fit too: freefall speech-model install {FULL}"
        return NANO, gb + more
    if free < SMALL_VRAM:
        return None, f"only {gb}, Cohere needs {SMALL_VRAM // GIB} GB"
    if ready:  # only the 2B model, and it does not fit
        return None, f"only {gb}, {FULL} needs {BIG_VRAM // GIB} GB; install {NANO}"
    return None, f"{gb}, but no Cohere model is downloaded: freefall speech-model install {NANO}"


class Model:
    def __init__(self, spec: str):
        import numpy as np
        import torch
        from transformers import AutoModelForSpeechSeq2Seq, AutoProcessor

        from .local_speech import language

        m = MODELS[spec]
        self.np, self.torch, self.spec = np, torch, spec
        self.device = device(torch)
        self.dtype = torch.bfloat16 if self.device == "cuda" else torch.float32
        if self.device == "cpu":
            torch.set_num_threads(min(THREADS, os.cpu_count() or 1))
        # "auto" first: no preferred language the model knows means it detects.
        lang = language(("auto", *LANGUAGES))
        self.language = None if lang == "auto" else lang
        kw = {"revision": m.revision, "local_files_only": True}
        self.processor = AutoProcessor.from_pretrained(m.repo, **kw)
        model = AutoModelForSpeechSeq2Seq.from_pretrained(m.repo, dtype=self.dtype, **kw)
        # The checkpoint's generation config sets max_length too; with our
        # max_new_tokens that logs a warning on every utterance.
        if (gen := getattr(model, "generation_config", None)) is not None:
            gen.max_length = None
        self.model = model.to(self.device).eval()

    def transcribe(self, pcm: bytes, rate: int, language_hint: str = "") -> str:
        from .local_speech import wave

        audio = wave(self.np, pcm, rate)
        if audio is None:
            return ""
        lang = language_hint if language_hint in LANGUAGES else self.language
        inputs = self.processor.apply_transcription_request(audio, language=lang).to(self.device, dtype=self.dtype)
        with self.torch.inference_mode():
            out = self.model.generate(**inputs, max_new_tokens=MAX_NEW_TOKENS)
        text = self.processor.decode(out, skip_special_tokens=True, audio_chunk_index=inputs.get("audio_chunk_index"))
        return str(text[0]).strip()
