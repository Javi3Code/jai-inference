"""Per-run JSON receipt: the contract a future OS_monitor consumer may read.

Records the facts of one decide run: checkpoint sha, runtime sha, input
provenance, schema, decision, exit status, measured latency / peak memory
from this wrapper's own run, and the admission outcome. Stats do NOT feed
OS_monitor in this unit.

Shared envelope (ADR 0002 axis 3, odd T2 / S2): every receipt carries the
wire kind `provider_kind` (axis 1: jev-audio is `one-shot-cli` — a process
started per run that exits at the end, no port, no server) and the
cross-provider engine-scoped identity `model_identity` — the pair
`<provider>+<model-id>`, here `jev-audio+<checkpoint repo>@<revision sha>`
built from `pins.py`, never the bare model id. The audio-specific fields
below are the per-kind payload inside that envelope.

The `admission` field records the local concurrency-cap outcome (odd T1 /
S1): a refused run carries
`{"refused": true, "reason": "concurrency_cap", "cap": N, "active": M}`
and exits 5 (the runtime was never started); a run that reached the runtime
carries `{"refused": false, "cap": N, "decision_id": ...}`. The refusal
receipt carries the same envelope fields as any other receipt.
"""
import json
from datetime import datetime, timezone
from pathlib import Path

from . import __version__, doctor, pins

CAVEATS = [
    "noul is the speech gate; choice/score presume speech and are advisory "
    "(T1 spike: choice misclassified 1 of 3 speech samples)",
    "tokenizers <1.0 pin is mandatory (1.x breaks model loading)",
    "choice with 64 labels adds ~0.8 GiB MLX peak memory",
    "T1 spike samples were TTS-only; real-world speech untested",
    "licence gate: weights CC BY-NC-SA 4.0 / code MIT — personal / "
    "non-commercial use only",
]

# ADR 0002 axis 1 wire kind for jev-audio: a process started per run that
# exits at the end; no port, no server, no proxy.
PROVIDER_KIND = "one-shot-cli"

# ADR 0002 cross-provider model identity: the engine-scoped pair
# <provider>+<model-id>, never the bare model id. The model-id here is the
# pinned checkpoint repo@revision sha (pins.py).
MODEL_IDENTITY = (f"jev-audio+{pins.CHECKPOINT_REPO}"
                  f"@{pins.CHECKPOINT_SHA}")


def build_receipt(*, schema_name: str, question: str, labels, score_values,
                  audio_info: dict, audio_sha256: str, decision, exit_status: int,
                  latency_ms: float, peak_rss_gib: float,
                  runtime_observed: dict,
                  timeout_s: float | None = None,
                  timed_out: bool = False,
                  admission: dict | None = None) -> dict:
    audio_path = Path(audio_info["path"])
    part1 = pins.MODEL_DIR / pins.CHECKPOINT_PART1
    part1_bytes = part1.stat().st_size if part1.is_file() else None
    observed_sha = runtime_observed.get("git_sha")
    return {
        "receipt_version": 1,
        "wrapper_version": __version__,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "provider_kind": PROVIDER_KIND,
        "model_identity": MODEL_IDENTITY,
        "checkpoint": {
            "repo": pins.CHECKPOINT_REPO,
            "revision_sha": pins.CHECKPOINT_SHA,
            "path": str(pins.MODEL_DIR),
            "part1_bytes": part1_bytes,
            "part1_bytes_expected": pins.CHECKPOINT_PART1_BYTES,
            "size_ok": part1_bytes == pins.CHECKPOINT_PART1_BYTES,
        },
        "runtime": {
            "package": pins.RUNTIME_PACKAGE,
            "version": runtime_observed.get("version"),
            "git_sha": observed_sha,
            "pinned_sha": pins.RUNTIME_SHA,
            "sha_match": observed_sha == pins.RUNTIME_SHA,
            "tokenizers_version": runtime_observed.get("tokenizers_version"),
            "tokenizers_pin_ok":
                doctor.tokenizers_pin_ok(
                    runtime_observed.get("tokenizers_version")),
        },
        "input": {
            "path": str(audio_path),
            "sha256": audio_sha256,
            "bytes": audio_info["bytes"],
            "channels": audio_info["channels"],
            "sample_rate_hz": audio_info["sample_rate_hz"],
            "duration_s": audio_info["duration_s"],
        },
        "schema": {
            "name": schema_name,
            "question": question,
            "labels": labels,
            "score_values": score_values,
        },
        "decision": decision,
        "exit_status": exit_status,
        "timeout": {"limit_s": timeout_s, "exceeded": timed_out},
        "admission": admission if admission is not None else {"refused": False},
        "latency_ms": round(latency_ms, 3),
        "peak_memory": {
            "ru_maxrss_gib": round(peak_rss_gib, 4),
            "source": "resource.getrusage(RUSAGE_CHILDREN).ru_maxrss",
        },
        "caveats": list(CAVEATS),
    }


def write_receipt(receipt: dict, path) -> None:
    Path(path).write_text(json.dumps(receipt, indent=2,
                                     ensure_ascii=False) + "\n")