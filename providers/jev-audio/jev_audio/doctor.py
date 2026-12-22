"""Read-only doctor / capabilities views (T3).

`doctor` verifies the pinned install on this host without mutating anything:
venv, runtime CLI, runtime git sha, tokenizers pin, checkpoint dir + shard
size, licence files. `capabilities` describes the decision surface.

odd T1 / S1: identity facts (runtime sha, checkpoint repo/sha/bytes,
package, tokenizers pin) are read from the ACTIVE runtime profile, not from
the pins constants directly. Each function takes an optional profile and
falls back to `profiles.resolve_profile()` (explicit name / env /
default) when none is passed; the CLI resolves once per run and passes it.
"""
import json
import re
from pathlib import Path

from . import admission, pins, profiles, schema

LICENCE_FILES = ("LICENSE", "LICENSE_CODE.txt", "LICENSE_MEGATRON.txt")


def runtime_git_sha(profile=None):
    """Observed runtime commit from the venv's direct_url.json (uv metadata).

    Public: part of the inter-module API — cli.py records it in receipts.
    The dist-info package name comes from the active profile's runtime
    package (odd T1 / S1).
    """
    if profile is None:
        profile = profiles.resolve_profile()
    sp = pins.site_packages()
    # dist-info dirs use the import name (underscores); the CLI/package name
    # uses hyphens. Match either.
    patterns = (f"{profile.runtime_package}-*.dist-info",
                f"{profile.runtime_package.replace('-', '_')}-*.dist-info")
    for pattern in patterns:
        for dist in sp.glob(pattern):
            url = dist / "direct_url.json"
            if url.is_file():
                try:
                    doc = json.loads(url.read_text())
                    return doc.get("vcs_info", {}).get("commit_id")
                except (json.JSONDecodeError, OSError):
                    return None
    return None


def tokenizers_version():
    """Observed tokenizers version from the venv's dist-info (or None).

    Public: part of the inter-module API — cli.py records it in receipts.
    """
    sp = pins.site_packages()
    for dist in sp.glob("tokenizers-*.dist-info"):
        m = re.match(r"tokenizers-(\d+\.\d+\.\d+[^-]*)\.dist-info", dist.name)
        if m:
            return m.group(1)
    return None


def tokenizers_pin_ok(version: str | None) -> bool:
    """True iff `version` satisfies the tokenizers <1.0 pin.

    The single shared implementation used by both doctor and receipt so the
    two can never diverge (R2-duplicate-tokenizers-check): a missing or
    non-numeric major version fails the pin (False) instead of raising.
    """
    if not version:
        return False
    try:
        major = int(version.split(".")[0])
    except ValueError:
        return False
    return major < 1


def run_doctor(profile=None) -> dict:
    # odd T1 / S1: identity facts come from the active profile.
    if profile is None:
        profile = profiles.resolve_profile()
    checks = {}
    checks["venv_python"] = (pins.VENV_DIR / "bin" / "python").is_file()
    checks["runtime_cli"] = pins.RUNTIME_CLI.is_file()
    git_sha = runtime_git_sha(profile)
    checks["runtime_git_sha"] = git_sha
    checks["runtime_sha_match"] = git_sha == profile.runtime_sha
    tok = tokenizers_version()
    checks["tokenizers_version"] = tok
    checks["tokenizers_pin_ok"] = tokenizers_pin_ok(tok)
    checks["checkpoint_dir"] = pins.MODEL_DIR.is_dir()
    part1 = pins.MODEL_DIR / pins.CHECKPOINT_PART1
    part1_bytes = part1.stat().st_size if part1.is_file() else None
    checks["checkpoint_part1_bytes"] = part1_bytes
    checks["checkpoint_size_ok"] = (
        part1_bytes == profile.checkpoint_part1_bytes)
    checks["licence_files"] = {
        name: (pins.MODEL_DIR / name).is_file() for name in LICENCE_FILES}
    checks["licence_gate"] = ("weights CC BY-NC-SA 4.0 / code MIT — "
                              "personal / non-commercial use only")
    required = ("venv_python", "runtime_cli", "runtime_sha_match",
                "tokenizers_pin_ok", "checkpoint_dir", "checkpoint_size_ok")
    ok = all(checks[k] for k in required)
    doc = {"status": "ok" if ok else "degraded", "checks": checks}
    # odd T1 / S1: additive profile name field (existing shape unchanged).
    doc["profile"] = profile.name
    # odd T3 / S1: admission observability, additive to the existing shape.
    doc["admission"] = admission.status()
    return doc


def capabilities(profile=None) -> dict:
    # odd T1 / S1: the pins block reports the ACTIVE profile's identity.
    if profile is None:
        profile = profiles.resolve_profile()
    return {
        "engine": "Qwen-Audio-3.1-Jev-Tiny (audio encoder + decision heads; "
                  "typed decisions, never generated text)",
        "lifecycle": "one-shot start-and-exit; never a server, no port",
        # odd T1 / S1: additive profile name field.
        "profile": profile.name,
        "input": {
            # odd T2 / S1: the format requirement is reported from the
            # ACTIVE profile (byte-identical string for the default
            # profile); the structured fields are additive.
            "format": schema.describe_format(profile),
            "max_audio": 1,
            "required_channels": profile.required_channels,
            "required_sample_rate_hz": profile.required_sample_rate,
            "required_sample_width": profile.required_sample_width,
        },
        "schemas": {
            "choice": {"min_labels": 2, "max_labels": 64,
                       "note": "advisory head; presume speech presence"},
            "noul": {"range": [0.0, 1.0],
                     "note": "the speech gate; use this to gate other heads"},
            "score": {"max_levels": 10,
                      "note": "advisory head; presume speech presence"},
        },
        "pins": {
            "checkpoint_repo": profile.checkpoint_repo,
            "checkpoint_sha": profile.checkpoint_sha,
            "runtime_package": profile.runtime_package,
            "runtime_sha": profile.runtime_sha,
            "tokenizers_pin": profile.tokenizers_pin,
        },
        # odd T3 / S1: read-only admission view (cap/active/refused_total),
        # additive to the existing shape.
        "admission": admission.status(),
        "caveats": [
            "licence gate: weights CC BY-NC-SA 4.0 / code MIT — personal / "
            "non-commercial use only; commercial use stops this provider",
            "noul is the gate; choice/score are advisory and presume speech",
            "choice_64 adds ~0.8 GiB peak memory",
            "tokenizers <1.0 pin mandatory",
            "T1 spike samples were TTS-only",
        ],
    }