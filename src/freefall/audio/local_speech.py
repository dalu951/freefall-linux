"""Speech-to-text on this computer: a small catalog of open models, run by
ONNX Runtime on the CPU through onnx-asr.

Specs: `parakeet:v3`, `canary:180m-flash`, `whisper:small`, `whisper:turbo`,
and on a GPU `cohere:transcribe-2-nano` and `cohere:transcribe-2`
(cohere_speech.py, the `cohere-stt` extra; installed into the Hugging Face
cache instead of the folder below).
A model is fetched once with `freefall speech-model install <spec>`, pinned to
one revision and checked against the hashes below. After that nothing leaves
the machine to transcribe.

Needs the `local-stt` extra (onnx-asr, onnxruntime, numpy). Freefall.dmg's
brain ships with it (hashed in scripts/brain-lock.txt) and install.sh adds it
on Python 3.12 or 3.13. Nothing installs Python packages at runtime: only
the model files are downloaded, each checked against its SHA-256.
"""

from __future__ import annotations

import asyncio
import hashlib
import importlib.metadata
import os
import shutil
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Iterable

import httpx

from . import cohere_speech

RATE = 16_000
THREADS = 4  # more is slower for Parakeet on the machines measured
CHUNK = 1 << 20


UNSUPPORTED = (
    "On-device speech needs Python 3.12 or 3.13; Freefall runs on "
    f"{sys.version_info[0]}.{sys.version_info[1]} here. Install Python 3.13, delete the .venv folder in the Freefall folder, then run: make app"
)


NO_RUNTIME = (
    "On-device speech is not part of this brain (the local-stt extra). Freefall.dmg includes it; "
    "for a source install with Python 3.12 or 3.13, run in the Freefall folder: make app"
)

LINUX_HINT = (
    " On Linux, install it into this brain with: pip install -e '.[local-stt]' (Python 3.12 or 3.13), "
    "or use the Freefall Linux AppImage built with on-device speech."
)
if sys.platform.startswith("linux"):
    UNSUPPORTED += LINUX_HINT
    NO_RUNTIME += LINUX_HINT


class LocalSpeechError(RuntimeError):
    """The local model cannot run. The message is for the user.

    `detail`: the whole reason, for brain.log, when the message is the short
    line push to talk shows (the app's overlay fits 40 characters)."""

    def __init__(self, message: str, detail: str | None = None):
        super().__init__(message)
        self.detail = detail or message


@dataclass(frozen=True)
class LocalModel:
    folder: str
    repo: str
    revision: str
    files: dict[str, tuple[str, int, str]]  # saved name: (name in the repo, bytes, sha256)
    kind: str  # onnx-asr's model type
    variant: str  # the file name suffix onnx-asr looks for
    languages: tuple[str, ...] = ()  # must be told the language, one of these; () detects it
    # Older revisions that also serve some of these exact files, tried in order
    # when `revision` answers 404 or other bytes: upstream repos rewrite their
    # history, and the hashes, not the revision, decide what is installed.
    older: tuple[str, ...] = ()


MODELS = {
    # 0.3.0 pinned 36f28a2, which upstream removed on 17 Dec 2026. 676e7df
    # serves the same four files byte for byte.
    "parakeet:v3": LocalModel(
        "parakeet-tdt-0.6b-v3-int8",
        "istupakov/parakeet-tdt-0.6b-v3-onnx",
        "676e7dfc730a954fba4463b3c03611ab513fa273",
        {
            "config.json": ("config.json", 131, "7bca5613d27a6afbd685bc7fed04a216e75370c5e62db1d14dbd97bbdc8b29cd"),
            "vocab.txt": ("vocab.txt", 93939, "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d"),
            "decoder_joint-model.int8.onnx": (
                "decoder_joint-model.int8.onnx",
                18202004,
                "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70",
            ),
            "encoder-model.int8.onnx": (
                "encoder-model.int8.onnx",
                652183999,
                "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09",
            ),
        },
        "nemo-conformer-tdt",
        "int8",
        older=(
            "52f237ef8ceb35228717b31a9f689eec2b5d704b",  # config.json and vocab.txt
            "30888a17aa193ffcca9f8c9348bc03cee370bcc5",  # vocab.txt and both weights
        ),
    ),
    # The int8 encoder invents text on CPUs without VNNI (Intel Macs), so this
    # pairs the full-precision encoder with the int8 decoder. 0.3.0 pinned
    # a9b578f, which upstream removed; no revision left serves its weights, so
    # these are a5a8427's re-exported weights (checked by transcribing).
    "canary:180m-flash": LocalModel(
        "canary-180m-flash-mix",
        "istupakov/canary-180m-flash-onnx",
        "a5a8427ca53ed2a2f3e7ef61b7bb5fe9c77b50cb",
        {
            "config.json": ("config.json", 193, "9aaa81c1b2c812b338e9ad4fbe008ce5e8f0dea54adcf7730b5409af0e494734"),
            "vocab.txt": ("vocab.txt", 53555, "2dae6fc7815f9640645e0c765522b278ee0cef49b482d91f6913e334628d3e77"),
            "decoder-model.mix.onnx": (
                "decoder-model.int8.onnx",
                85230868,
                "ee46ef52e0c998483814808e6fac5e7bb004e1356aadd478b237fb15798fc5bd",
            ),
            "encoder-model.mix.onnx": (
                "encoder-model.onnx",
                497185209,
                "26bb3b5d51019dc52ab2896204e39544b1df38612c36a9f653db44380fa37bff",
            ),
        },
        "nemo-conformer-aed",
        "mix",
        ("en", "de", "es", "fr"),
    ),
    "whisper:small": LocalModel(
        "whisper-small-quantized",
        "onnx-community/whisper-small",
        "36050c46d777d46dc4b5f43f6d90574fc38f8732",
        {
            "config.json": ("config.json", 2227, "457854d452f17661e197d74aee12b8e74fb75ba30ebfaa7426d0d61ea1e08a18"),
            "vocab.json": ("vocab.json", 1036584, "50d6a919f0a0601d56a04eb583c780d18553aa388254ba3158eb6a00f13e2c1a"),
            "added_tokens.json": (
                "added_tokens.json",
                34604,
                "9715fd2243b6f06a5858b5e32950d2853f73dd5bc201aafcf76f5082a2d8acd1",
            ),
            "encoder_model_quantized.onnx": (
                "onnx/encoder_model_quantized.onnx",
                92326160,
                "a43a83f3c5361cd591cfa7c36f14b43cf7cb22f47a415cc14a8d557be800fa92",
            ),
            "decoder_model_merged_quantized.onnx": (
                "onnx/decoder_model_merged_quantized.onnx",
                156750845,
                "ec07c3cbb64172c39791e26ee870a65ac22b458c36722bfe2776b3dbf741e0c9",
            ),
        },
        "whisper",
        "quantized",
    ),
    "whisper:turbo": LocalModel(
        "whisper-large-v3-turbo-quantized",
        "onnx-community/whisper-large-v3-turbo",
        "360ebcde2559d60bb474678be3c1de9ef347d01a",
        {
            "config.json": ("config.json", 1332, "35cd83669f75bc2867f3b3a4461850392d5e308cd6ea951c3700539883c28df1"),
            "vocab.json": ("vocab.json", 1036558, "e2aa043ef015641d363d8288e7c241c85e36a5c761fb303598e0710233344387"),
            "added_tokens.json": (
                "added_tokens.json",
                34648,
                "3c51f66c4c21f9e126970078f11ae77a78c74aee8df606ee9daba86e467108e0",
            ),
            "encoder_model_quantized.onnx": (
                "onnx/encoder_model_quantized.onnx",
                644822195,
                "d2f853dc3254fdc0079f55dd4433ea716ac98ec5574d3b475f288f2a77cebba9",
            ),
            "decoder_model_merged_quantized.onnx": (
                "onnx/decoder_model_merged_quantized.onnx",
                439936716,
                "61481bd3be3a445d5a4b9070e8f8b2c6cc4fbbbbdc9f0e7ed048a132b8b84e0d",
            ),
        },
        "whisper",
        "quantized",
    ),
}
DEFAULT = "parakeet:v3"


def is_local(spec: str) -> bool:
    return spec in MODELS or spec in cohere_speech.MODELS


def specs() -> list[str]:
    """Every model `speech-model` knows, ONNX ones first."""
    return [*MODELS, *cohere_speech.MODELS]


def runtime_problem(spec: str) -> str | None:
    """Why the Python packages this model needs are missing, or None."""
    if spec in cohere_speech.MODELS:
        return None if cohere_speech.runtime_available() else cohere_speech.NO_RUNTIME
    if not python_supported():
        return UNSUPPORTED
    if not runtime_available():
        return NO_RUNTIME
    return None


def models_root() -> Path:
    root = os.environ.get("FREEFALL_MODELS_DIR")
    if root:
        return Path(root).expanduser()
    if sys.platform == "darwin":
        return Path.home() / "Library/Application Support/Freefall/models"
    return Path.home() / ".freefall/models"


def model_dir(spec: str) -> Path:
    return models_root() / MODELS[spec].folder


def xdg_data_home() -> Path:
    """$XDG_DATA_HOME, or ~/.local/share when it is unset or not absolute."""
    data = os.environ.get("XDG_DATA_HOME", "")
    return Path(data) if data and os.path.isabs(data) else Path.home() / ".local/share"


def other_copies() -> list[Path]:
    """Model folders of another app that may hold the same files (Handy)."""
    if sys.platform == "darwin":
        return [Path.home() / "Library/Application Support/com.pais.handy/models"]
    if sys.platform.startswith("linux"):
        return [xdg_data_home() / "com.pais.handy/models"]
    return []


def python_supported() -> bool:
    """The versions the extra's pins have wheels for (pyproject.toml)."""
    return (3, 12) <= sys.version_info[:2] < (3, 14)


def runtime_available() -> bool:
    """Whether the `local-stt` extra is installed. pip and uv write INSTALLER
    after a package's files, so an interrupted install does not count."""
    try:
        return all(
            importlib.metadata.distribution(d).read_text("INSTALLER") for d in ("onnx-asr", "onnxruntime", "numpy")
        )
    except importlib.metadata.PackageNotFoundError:
        return False


def problem(spec: str) -> str | None:
    """Why this model cannot run now and what to do about it, or None."""
    fix = f"Download it in Settings > Voice, or run: freefall speech-model install {spec}"
    if spec in cohere_speech.MODELS:
        fix = f"Download it with: freefall speech-model install {spec}"
    if why := runtime_problem(spec):
        return why
    if not installed(spec):
        return f"The speech model {spec} is not downloaded. {fix}"
    return None


def downloaded(exclude: str = "") -> str | None:
    """A speech model on this computer that can run now, other than `exclude`:
    push to talk's fallback when the configured speech-to-text cannot work."""
    for spec in MODELS:
        if spec != exclude and problem(spec) is None:
            return spec
    return None


def installed(spec: str) -> bool:
    """Sizes only: the hashes were checked when the files were written."""
    if spec in cohere_speech.MODELS:
        return cohere_speech.installed(spec)
    folder = model_dir(spec)
    return all(
        (folder / n).is_file() and (folder / n).stat().st_size == size for n, (_, size, _) in MODELS[spec].files.items()
    )


def install(
    spec: str,
    progress: Callable[[float], None] = lambda _: None,
    *,
    copies: Iterable[Path] | None = None,
    http: httpx.Client | None = None,
) -> Path:
    """Copy or download the model. A file appears under its name only after
    its hash matched, so a stopped download never looks installed. A Cohere
    model goes into the Hugging Face cache (returns that cache's folder)."""
    if spec in cohere_speech.MODELS:
        try:
            cohere_speech.install(spec, progress)
        except cohere_speech.CohereSpeechError as exc:
            raise LocalSpeechError(str(exc)) from exc
        return Path(os.environ.get("HF_HUB_CACHE") or Path.home() / ".cache/huggingface/hub")
    model = MODELS[spec]
    folder = model_dir(spec)
    try:
        folder.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise LocalSpeechError(f"Cannot create the speech model folder: {exc.strerror or exc}") from exc
    total = sum(size for _, size, _ in model.files.values())
    done = 0
    client = http or httpx.Client(follow_redirects=True, timeout=httpx.Timeout(30.0))
    try:
        for name, (remote, size, sha) in model.files.items():
            target = folder / name

            # The helper runs within this iteration with these file values.
            def save(chunks: Iterable[bytes], target=target, size=size, sha=sha, done=done) -> bool:
                digest, got = hashlib.sha256(), 0
                fd, temp_path = tempfile.mkstemp(prefix=f"{target.name}.", suffix=".part", dir=folder)
                part = Path(temp_path)
                try:
                    with os.fdopen(fd, "wb") as f:
                        for chunk in chunks:
                            got += len(chunk)
                            if got > size:
                                return False
                            f.write(chunk)
                            digest.update(chunk)
                            progress(min(1.0, (done + got) / total))
                    if digest.hexdigest() != sha:
                        return False
                    part.replace(target)
                    return True
                finally:
                    part.unlink(missing_ok=True)

            def read(path: Path) -> Iterable[bytes]:
                with path.open("rb") as f:
                    while chunk := f.read(CHUNK):
                        yield chunk

            sources = [target, *(d / model.folder / remote for d in (other_copies() if copies is None else copies))]
            gone = 0
            revisions = (model.revision, *model.older)
            try:
                ok = any(p.is_file() and p.stat().st_size == size and save(read(p)) for p in sources)
                for revision in () if ok else revisions:
                    with client.stream(
                        "GET", f"https://huggingface.co/{model.repo}/resolve/{revision}/{remote}"
                    ) as resp:
                        if resp.status_code == 404:
                            gone += 1
                            continue
                        resp.raise_for_status()
                        if ok := save(resp.iter_bytes(CHUNK)):
                            break
            except httpx.HTTPError as exc:
                raise LocalSpeechError(
                    f"Download failed ({type(exc).__name__}). Check your connection and try again."
                ) from exc
            if not ok and gone == len(revisions):
                raise LocalSpeechError(
                    f"The file {name} of {spec} is no longer where this version of Freefall downloads it from "
                    "(the model's publisher moved it). Update Freefall, or pick another speech model."
                )
            if not ok:
                raise LocalSpeechError(f"The downloaded file {name} is not the expected one. Try again.")
            done += size
    except OSError as exc:
        raise LocalSpeechError(f"Cannot save the speech model: {exc.strerror or exc}") from exc
    finally:
        if http is None:
            client.close()
    return folder


def remove(spec: str) -> None:
    if spec in cohere_speech.MODELS:
        try:
            cohere_speech.remove(spec)
        except cohere_speech.CohereSpeechError as exc:
            raise LocalSpeechError(str(exc)) from exc
        return
    folder = model_dir(spec)
    try:
        shutil.rmtree(folder)
    except OSError as exc:
        if isinstance(exc, FileNotFoundError) and not folder.exists():
            return
        raise LocalSpeechError(f"Cannot remove the speech model: {exc.strerror or exc}") from exc


def language(supported: tuple[str, ...]) -> str:
    """The user's first preferred language the model knows, else its first."""
    wanted = [os.environ.get("FREEFALL_SPEECH_LANGUAGE", "")]
    if sys.platform == "darwin":
        try:
            from Foundation import NSLocale

            wanted += list(NSLocale.preferredLanguages())
        except ImportError:
            pass
    if sys.platform.startswith("linux"):
        wanted += os.environ.get("LANGUAGE", "").split(":")  # the desktop's ordered language list
    wanted.append(os.environ.get("LANG", ""))
    for tag in wanted:
        code = tag.replace("_", "-").split("-")[0].lower()
        if code in supported:
            return code
    return supported[0]


class Model:
    def __init__(self, spec: str):
        import numpy as np
        import onnx_asr
        import onnxruntime as ort

        m = MODELS[spec]
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = min(THREADS, os.cpu_count() or 1)
        opts.log_severity_level = 3
        self.np, self.spec = np, spec
        self.options = {"language": language(m.languages)} if m.languages else {}
        self.asr = onnx_asr.load_model(
            m.kind, str(model_dir(spec)), quantization=m.variant, sess_options=opts, providers=["CPUExecutionProvider"]
        )

    def transcribe(self, pcm: bytes, rate: int, language_hint: str = "") -> str:
        audio = wave(self.np, pcm, rate)
        if audio is None:
            return ""
        # The loaded model is shared. Override its default only for this utterance.
        options = {"language": language_hint} if language_hint in MODELS[self.spec].languages else self.options
        return str(self.asr.recognize(audio, sample_rate=RATE, **options)).strip()


def wave(np: Any, pcm: bytes, rate: int) -> Any:
    """16-bit PCM as float32 at 16 kHz, or None when shorter than 0.1 s."""
    out = np.frombuffer(pcm[: len(pcm) // 2 * 2], np.int16).astype(np.float32) / 32768
    if rate != RATE and len(out):
        at = np.arange(int(len(out) * RATE / rate)) * rate / RATE
        out = np.interp(at, np.arange(len(out)), out).astype(np.float32)
    return out if len(out) >= RATE // 10 else None


_model: Model | cohere_speech.Model | None = None
_lock = threading.Lock()  # one load, and one utterance at a time


def _run(spec: str, pcm: bytes | None, rate: int = RATE, language_hint: str = "") -> str:
    global _model
    with _lock:
        if _model is None or _model.spec != spec:
            if why := problem(spec):
                raise LocalSpeechError(why)
            _model = None  # free the other one first
            _model = cohere_speech.Model(spec) if spec in cohere_speech.MODELS else Model(spec)
        return _model.transcribe(pcm, rate, language_hint) if pcm is not None else ""


def auto_stt(fallback: str, probe: Callable[[], int | None] = cohere_speech.free_vram) -> tuple[str, str]:
    """The speech-to-text engine when the user set none, and one line why:
    a Cohere model that fits the free VRAM (cohere_speech.choose), else
    Parakeet when it is ready, else `fallback` (the configured default).
    Measures the GPU only when the extra and a model are installed."""
    if not cohere_speech.runtime_available():
        why = "the cohere-stt extra is missing (pip install -e '.[cohere-stt]')"
        spec = None
    elif not (ready := {s for s in cohere_speech.MODELS if cohere_speech.installed(s)}):
        why = f"no Cohere model is downloaded (freefall speech-model install {cohere_speech.NANO})"
        spec = None
    else:
        spec, why = cohere_speech.choose(probe(), ready)
    if spec:
        return spec, why
    if problem(DEFAULT) is None:
        return DEFAULT, why
    return fallback, why


def preload(spec: str) -> None:
    """Load the model in the background, so the first request does not wait."""
    if problem(spec) is None:
        threading.Thread(target=_run, args=(spec, None), name="speech-model", daemon=True).start()


class LocalTranscription:
    def __init__(self, spec: str, language_hint: str = ""):
        self.name = spec
        self.language_hint = language_hint
        self.last_ms = 0.0

    async def warm(self) -> None:
        """Load the model now (seconds), so the first request does not wait."""
        await asyncio.to_thread(_run, self.name, None)

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        t0 = time.perf_counter()
        text = await asyncio.to_thread(_run, self.name, pcm, rate, self.language_hint)
        self.last_ms = (time.perf_counter() - t0) * 1000
        return text
