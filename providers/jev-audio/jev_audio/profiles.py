"""Runtime profile layer (odd jev-runtime-agnostic T1 / S1).

The wrapper core (cli, receipt, doctor) reads the ACTIVE runtime profile
instead of hardcoded identity constants: a profile declares the runtime
identity (package, version, git sha, tokenizers pin), the checkpoint
identity (repo, sha, part1 bytes) and the audio format requirements
(channels, sample rate, sample width) plus the default wall-clock bound.

Single source of truth: `pins.py` remains the verified pin record (its
docstring requires host re-verification before any pin change) and is the
declaration source for DEFAULT_PROFILE — this module imports the pins
values exactly ONCE to build it. The core never reads the pins identity
constants directly; it reads a profile. A new runtime is incorporated by
declaring a new RuntimeProfile and registering it in PROFILES (operator
configuration via the name / `JEV_AUDIO_PROFILE` env / default — never an
automatic wrapper decision, ADR 0003).

S3 boundary (odd jev-runtime-agnostic T3): profile choice is OPERATOR
CONFIGURATION ONLY — the `--profile` flag, the `JEV_AUDIO_PROFILE` env var,
or the default, in that order of precedence. The wrapper never auto-selects
or substitutes a profile based on input content (audio format, schema,
question text), and the profile layer unifies resource and lifecycle facts
(identity, format requirements, timeout bounds) without homogenizing
inference semantics across providers (ADR 0003).

Format requirements mirror `schema.py`'s constants for now (imported once,
no duplication); T2 moves WAV validation onto the active profile.

Launch contract (odd jev-audit-hardening T2 / S1): a profile also declares
HOW the wrapper executes its runtime — `runtime_cli` (the command /
executable to spawn) and `model_dir` (the model directory passed as
--model). An unset field (None) inherits the pins-declared value, resolved
AT CALL TIME by `launch_contract` so the single source of truth stays
pins.py and call-time patches (the stub mechanism T1's admission tests use)
keep working. `launch_contract` is the ONLY reader of the pins launch
constants outside pins.py; the core (cli) reads the profile through it and
never touches pins directly — the wrapper EXECUTES the active profile
instead of merely describing it (ADR 0003: profile choice remains operator
configuration only).

Stdlib only — no new dependencies.
"""
import os
from dataclasses import dataclass

from . import pins, schema

# Operator configuration: the active profile name may be set here. An
# explicit name passed to resolve_profile wins over this env var.
PROFILE_ENV_VAR = "JEV_AUDIO_PROFILE"


class ProfileError(ValueError):
    """Unknown profile name. The CLI turns this into a clean exit-2
    validation message — never a traceback."""


@dataclass(frozen=True)
class RuntimeProfile:
    """The runtime identity, checkpoint identity and format requirements
    the wrapper core runs against."""

    name: str
    # Runtime (code) identity.
    runtime_package: str
    runtime_version: str
    runtime_sha: str
    tokenizers_pin: str
    # Checkpoint (weights) identity.
    checkpoint_repo: str
    checkpoint_sha: str
    checkpoint_part1_bytes: int
    # Audio format requirements (validated against the active profile).
    required_channels: int
    required_sample_rate: int
    required_sample_width: int
    # Default wall-clock bound for the one-shot runtime child (seconds).
    default_timeout_s: float
    # Launch contract (odd jev-audit-hardening T2 / S1): how the wrapper
    # EXECUTES this profile's runtime. `runtime_cli` is the command /
    # executable to spawn; `model_dir` is the model directory passed as
    # --model. None means "inherit the pins-declared launch contract"
    # (resolved at call time by launch_contract — the single source of
    # truth stays pins.py). The core never reads the pins launch constants
    # directly: it reads the profile through launch_contract.
    runtime_cli: str | None = None
    model_dir: str | None = None


# DEFAULT_PROFILE reproduces today's pins byte-for-byte: the values are
# imported from pins.py once, never retyped here.
DEFAULT_PROFILE = RuntimeProfile(
    name="default",
    runtime_package=pins.RUNTIME_PACKAGE,
    runtime_version=pins.RUNTIME_VERSION,
    runtime_sha=pins.RUNTIME_SHA,
    tokenizers_pin=pins.TOKENIZERS_PIN,
    checkpoint_repo=pins.CHECKPOINT_REPO,
    checkpoint_sha=pins.CHECKPOINT_SHA,
    checkpoint_part1_bytes=pins.CHECKPOINT_PART1_BYTES,
    required_channels=schema.REQUIRED_CHANNELS,
    required_sample_rate=schema.REQUIRED_SAMPLE_RATE,
    required_sample_width=schema.REQUIRED_SAMPLE_WIDTH,
    default_timeout_s=120.0,
)

# Registry of known profiles. The default profile is always present; a new
# runtime is incorporated by registering its profile here (or via
# mock.patch.dict in tests) — the core logic never changes.
PROFILES = {
    DEFAULT_PROFILE.name: DEFAULT_PROFILE,
}


def launch_contract(profile) -> tuple[str, str]:
    """The (runtime_cli, model_dir) pair the wrapper executes for `profile`.

    A profile that declares its own launch contract uses it; an unset field
    (None) inherits the pins-declared value, resolved AT CALL TIME so the
    single source of truth stays pins.py and call-time patches (the stub
    mechanism T1's admission tests use) keep working. This is the only
    place outside pins.py that reads the pins launch constants; the core
    (cli) reads the profile through this function, never pins directly.
    """
    cli_path = profile.runtime_cli
    if cli_path is None:
        cli_path = str(pins.RUNTIME_CLI)
    model_dir = profile.model_dir
    if model_dir is None:
        model_dir = str(pins.MODEL_DIR)
    return cli_path, model_dir


def resolve_profile(name_or_none=None) -> RuntimeProfile:
    """The active profile: explicit name -> registry entry; else the
    JEV_AUDIO_PROFILE env var when set (non-empty); else DEFAULT_PROFILE.

    Raises ProfileError (a clean ValueError) for an unknown name — the CLI
    exits 2 with a named message, never a traceback.
    """
    name = name_or_none
    if name is None:
        name = os.environ.get(PROFILE_ENV_VAR)
    if not name:
        return DEFAULT_PROFILE
    profile = PROFILES.get(name)
    if profile is None:
        known = ", ".join(sorted(PROFILES)) or "(none)"
        raise ProfileError(
            f"unknown profile {name!r}; known profiles: {known} "
            f"(set via name or {PROFILE_ENV_VAR})")
    return profile
