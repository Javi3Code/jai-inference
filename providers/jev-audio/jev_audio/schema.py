"""Request + input validation for the jev-audio wrapper.

Mirrors the runtime protocol boundary (choice: 2-64 labels, enforced by
`protocol.py:28-29` / `config.py:119` of the pinned runtime and re-verified
by the T1 spike) and the input contract. odd T2 / S1: the WAV format
requirements (channels, sample rate, sample width) are read from the ACTIVE
runtime profile, not from module constants; the constants below remain the
declaration source of DEFAULT_PROFILE's requirements (profiles.py imports
them once) and stay as backward-compatible re-exports. Validation happens
here, before the runtime is spawned, so bad input never pays a model load.
"""
import hashlib
import wave
from pathlib import Path

SCHEMAS = ("choice", "noul", "score")
MAX_LABELS = 64
MIN_LABELS = 2
MAX_SCORE_LEVELS = 10
MIN_SCORE_LEVELS = 2  # mirrors the runtime boundary (protocol.py:52: 2-10)
# Default-profile format requirements. These are the declaration source of
# DEFAULT_PROFILE (profiles.py imports them once to build it); validate_wav
# itself reads the ACTIVE profile (odd T2 / S1).
REQUIRED_CHANNELS = 1
REQUIRED_SAMPLE_RATE = 16000
REQUIRED_SAMPLE_WIDTH = 2  # Int16 PCM


class SchemaError(ValueError):
    """Invalid request or input; the wrapper exits 2 without running the model."""


def _sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def validate_request(schema: str, question: str, labels=None,
                     score_values=None) -> dict:
    if schema not in SCHEMAS:
        raise SchemaError(f"unknown schema {schema!r}; expected one of "
                          f"{', '.join(SCHEMAS)}")
    if not question or not question.strip():
        raise SchemaError(f"schema {schema!r} requires a non-empty --question")
    if schema == "noul":
        if labels:
            raise SchemaError("noul takes no labels")
        if score_values is not None:
            raise SchemaError("noul takes no --score-values")
        return {"schema": schema, "question": question,
                "labels": None, "score_values": None}
    if labels is None:
        raise SchemaError(f"schema {schema!r} requires --labels")
    labels = list(labels)
    if len(set(labels)) != len(labels):
        raise SchemaError("labels must be unique")
    if schema == "choice":
        if not (MIN_LABELS <= len(labels) <= MAX_LABELS):
            raise SchemaError(
                f"Choice criteria must contain {MIN_LABELS}-{MAX_LABELS} "
                f"options (got {len(labels)})")
        if score_values is not None:
            raise SchemaError("choice takes no --score-values")
        return {"schema": schema, "question": question,
                "labels": labels, "score_values": None}
    # score
    if not (MIN_SCORE_LEVELS <= len(labels) <= MAX_SCORE_LEVELS):
        raise SchemaError(
            f"Score criteria must contain {MIN_SCORE_LEVELS}-{MAX_SCORE_LEVELS} "
            f"levels (got {len(labels)})")
    if score_values is not None:
        score_values = list(score_values)
        if len(score_values) != len(labels):
            raise SchemaError(
                f"--score-values length {len(score_values)} does not match "
                f"{len(labels)} labels")
    return {"schema": schema, "question": question,
            "labels": labels, "score_values": score_values}


def describe_format(profile) -> str:
    """Human-readable format requirement of a runtime profile, e.g.
    'wav mono 16 kHz Int16 PCM' for the default profile (byte-identical to
    the pre-T2 capabilities string). Used by capabilities."""
    channels = ("mono" if profile.required_channels == 1
                else f"{profile.required_channels}-channel")
    rate = profile.required_sample_rate
    rate_s = (f"{rate // 1000}" if rate % 1000 == 0
              else f"{rate / 1000:g}")
    width = ("Int16" if profile.required_sample_width == 2
             else f"{profile.required_sample_width * 8}-bit")
    return f"wav {channels} {rate_s} kHz {width} PCM"


def validate_wav(path, profile=None) -> dict:
    """Validate the input contract against the ACTIVE runtime profile
    (odd T2 / S1): existing wav plus the profile's channel count, sample
    rate and sample width requirements. The default profile reproduces the
    pre-T2 contract (mono, 16 kHz, Int16 PCM) byte-for-byte."""
    if profile is None:
        # Lazy import: profiles.py imports this module to build
        # DEFAULT_PROFILE, so a module-level import here would be circular.
        from . import profiles
        profile = profiles.resolve_profile()
    p = Path(path)
    if not p.is_file():
        raise SchemaError(f"audio file not found: {p}")
    try:
        with wave.open(str(p), "rb") as w:
            channels = w.getnchannels()
            rate = w.getframerate()
            width = w.getsampwidth()
            frames = w.getnframes()
    except wave.Error as e:
        raise SchemaError(f"not a readable wav file: {p}: {e}") from e
    if channels != profile.required_channels:
        if profile.required_channels == 1:
            raise SchemaError(
                f"audio must be mono (got {channels} channels): {p}")
        raise SchemaError(
            f"audio must be {profile.required_channels} channels "
            f"(got {channels}): {p}")
    if rate != profile.required_sample_rate:
        raise SchemaError(
            f"audio must be {profile.required_sample_rate} Hz "
            f"(got {rate}): {p}")
    if width != profile.required_sample_width:
        if profile.required_sample_width == 2:
            raise SchemaError(
                f"audio must be Int16 PCM (got sampwidth {width}): {p}")
        raise SchemaError(
            f"audio must be sampwidth {profile.required_sample_width} "
            f"(got sampwidth {width}): {p}")
    return {
        "path": str(p),
        "sha256": _sha256(p),
        "channels": channels,
        "sample_rate_hz": rate,
        "sampwidth": width,
        "frames": frames,
        "duration_s": round(frames / rate, 6),
        "bytes": p.stat().st_size,
    }