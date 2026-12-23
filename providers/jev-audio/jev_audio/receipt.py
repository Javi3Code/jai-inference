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
built from the ACTIVE runtime profile (odd T1 / S1: the profile layer, not
hardcoded pins constants), never the bare model id. The audio-specific
fields below are the per-kind payload inside that envelope.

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

from . import __version__, doctor, pins, profiles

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


def model_identity(profile) -> str:
    """ADR 0002 cross-provider model identity: the engine-scoped pair
    <provider>+<model-id>, never the bare model id. The model-id here is
    the active profile's checkpoint repo@revision sha (odd T1 / S1)."""
    return f"jev-audio+{profile.checkpoint_repo}@{profile.checkpoint_sha}"


def build_receipt(*, schema_name: str, question: str, labels, score_values,
                  audio_info: dict, audio_sha256: str, decision, exit_status: int,
                  latency_ms: float, peak_rss_gib: float,
                  runtime_observed: dict,
                  timeout_s: float | None = None,
                  timed_out: bool = False,
                  admission: dict | None = None,
                  profile=None) -> dict:
    # odd T1 / S1: identity fields come from the ACTIVE runtime profile.
    # The CLI resolves the profile once per run and passes it explicitly;
    # the fallback keeps direct callers (and tests) working.
    if profile is None:
        profile = profiles.resolve_profile()
    # odd jev-audit-hardening T6 + review-a75def1bcd71ddf4 fix 1:
    # checkpoint provenance has ONE source — the ACTIVE profile's
    # launch-contract model dir (the same pair the wrapper executes).
    # checkpoint.path records it, and part1_bytes / size_ok are measured
    # from it too (never pins.MODEL_DIR directly): a profile that swaps
    # the model dir swaps the measured checkpoint with it. A profile that
    # declares no model_dir inherits the pins-declared value via
    # launch_contract, and the None-profile fallback above resolves to
    # DEFAULT_PROFILE, so the default/defensive case is unchanged.
    _, model_dir = profiles.launch_contract(profile)
    audio_path = Path(audio_info["path"])
    part1 = Path(model_dir) / pins.CHECKPOINT_PART1
    part1_bytes = part1.stat().st_size if part1.is_file() else None
    observed_sha = runtime_observed.get("git_sha")
    return {
        "receipt_version": 1,
        "wrapper_version": __version__,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "provider_kind": PROVIDER_KIND,
        "model_identity": model_identity(profile),
        "checkpoint": {
            "repo": profile.checkpoint_repo,
            "revision_sha": profile.checkpoint_sha,
            "path": model_dir,
            "part1_bytes": part1_bytes,
            "part1_bytes_expected": profile.checkpoint_part1_bytes,
            "size_ok": part1_bytes == profile.checkpoint_part1_bytes,
        },
        "runtime": {
            "package": profile.runtime_package,
            "version": runtime_observed.get("version"),
            "git_sha": observed_sha,
            "pinned_sha": profile.runtime_sha,
            "sha_match": observed_sha == profile.runtime_sha,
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