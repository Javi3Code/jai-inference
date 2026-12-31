# jev-audio

Provisional one-shot wrapper for the Jev audio-decision engine
(`Qwen-Audio-3.1-Jev-Tiny`): audio in, typed decision out
(`choice` / `noul` / `score`). It wraps the pinned third-party MLX runtime
`vanch007/mlx-qwen-audio-jev` and the pinned checkpoint
`vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit` (HF `d53cf105…`) behind a small
CLI — through a **runtime profile layer** that declares those identities so
new runtimes can join without modifying the core. It is **never a server**:
it starts, decides, exits — the single-server
rule is untouched.

**Boundary:** this is a non-core sibling component of the monorepo. The
gateway core never depends on it and never assumes it; a local installation
activates it through a configuration pointer only. It is a one-shot execution
wrapper, not a server or a proxy.

License gate (S4): weights CC BY-NC-SA 4.0, code MIT — **personal /
non-commercial use only**. Commercial use stops this provider.

## Contents

- [Usage](#usage)
- [Runtime profile layer](#runtime-profile-layer)
- [Admission (local concurrency cap)](#admission-local-concurrency-cap)
- [Receipt](#receipt)
- [Caveats (from the T1 spike)](#caveats-from-the-t1-spike)
- [Tests](#tests)
- [Layout](#layout)

## Usage

```bash
bin/jev-audio doctor                 # read-only pin/install verification
bin/jev-audio capabilities           # read-only decision-surface description
bin/jev-audio decide --schema noul \
    --question "Is there human speech in audio_0?" \
    --audio sample.wav --receipt receipt.json
bin/jev-audio decide --schema choice \
    --question "What language is spoken in audio_0?" \
    --labels "Spanish,English,French,German" --audio sample.wav
bin/jev-audio decide --schema score \
    --question "Rate the speech quality." \
    --labels "Very poor,Poor,Fair,Good,Excellent" --score-values 1,2,3,4,5 \
    --audio sample.wav
bin/jev-audio decide --schema noul --question Q --audio sample.wav \
    --max-concurrent 2 --receipt receipt.json   # raise the local cap
bin/jev-audio decide --schema noul --question Q --audio sample.wav \
    --profile NAME                             # run against another runtime profile
```

Input contract: wav, mono, 16 kHz, Int16 PCM (the default profile's
requirements; the active profile's requirements drive validation). Validation
happens locally —
bad input exits 2 before any model load. `score` requires 2–10 levels (the
runtime's own boundary, `protocol.py:52`) and `--score-values` must be finite
numbers (`inf`/`nan` are rejected). A runtime failure propagates its
exit status and is still recorded in the receipt.

The runtime child is bounded by `--timeout SECONDS` (default 120; must be a
**finite positive** number — `inf`/`nan` exit 2): a hung
runtime is killed — on POSIX the child's **whole process group** (TERM, then
KILL after a short grace, so any descendant the runtime spawned dies too),
the wrapper exits **4**, and the receipt records the
timeout (`timeout.exceeded: true`). Exit statuses: **0** decision on stdout;
**2** local validation failure (no model load, no receipt); **3** runtime
exited 0 but its output was not a parseable decision (receipt records the
failure); **4** runtime timeout (receipt records it); **5** admission
refused — the local concurrency cap is held, the runtime is never started
(refusal receipt records it); otherwise the runtime's
own exit status propagates. The receipt write is non-fatal: any receipt-write
error (unwritable path, non-serializable receipt, …) warns on stderr and
stdout still carries the decision JSON.

## Runtime profile layer

The wrapper core (cli, receipt, doctor, schema validation) reads the ACTIVE
runtime profile instead of hardcoded pins. `jev_audio/profiles.py` declares
`RuntimeProfile`: the runtime identity (package, version, git sha,
tokenizers pin), the checkpoint identity (repo, sha, part1 bytes), the audio
format requirements (channels, sample rate, sample width) and the default
timeout bound. `pins.py` remains the verified pin record and the declaration
source of the default profile, which reproduces the original pins
byte-for-byte.

Selecting the active profile — operator configuration, in this precedence:

1. `--profile NAME` flag (on `decide`, `doctor`, `capabilities`);
2. `JEV_AUDIO_PROFILE` env var;
3. the default profile.

An unknown profile name is a clean exit-2 validation error, never a
traceback. A new runtime joins by declaring and registering a profile — a
test-only fixture profile runs decide/doctor/capabilities end to end with the
core unmodified, proving the boundary.

**Boundary (ADR 0003):** profile choice is operator configuration — the
wrapper never auto-selects or substitutes a profile or model from input
content (audio format, schema, question text). The profile layer unifies
resource and lifecycle facts (identity, format requirements, timeout bounds);
it never homogenizes inference semantics across providers.

**No second runtime is declared.** The profile layer is a join boundary proven
end to end by a test-only fixture profile; `PROFILES` holds only the default
runtime. The only other audio runtime installed on this host (TinyASR, a
one-shot STT transcriber) does not speak the Jev protocol — incompatible argv,
transcript output, no typed-decision JSON or receipt contract — so it is not
and must not be declared as a Jev profile (V1 determination,
`odd/tasks/verification-backlog-2026-12-24.md` L2).

**Shared profile contract:** `local-profile.json` declares this
runtime against `contracts/local-profile-v1.schema.json` — provider
`jev-audio`, shape `one-shot-cli`, capability `decision` (the
`choice`/`noul`/`score` schemas), an **empty** `models` list (no host
checkpoint inventory in a tracked file; the concrete checkpoint id travels
in the local-only install preset, as the mflux adapter established),
probe `{argv: ["jev-audio", "--help"], expected_exit_code: 0}`, and
admission hooks `acquire`/`release` with `max_concurrent: 1`. It is a
contract-conforming **projection** of the layer above — `profiles.py` /
`pins.py` remain the source of truth for its pins, and the receipt identity
`jev-audio+<checkpoint repo>@<revision sha>` is unchanged. Schema gaps are
noted instead of papered over with invented fields: the schema's
`entry.binary` is a PATH command name, so the documented `bin/jev-audio`
launcher is projected as the command name `jev-audio`; the argv template
carries no `{model_id}` placeholder because the wrapper binds the
checkpoint through its profile layer; and the wall-clock run bound
(default 120 s) has no field in the contract's admission vocabulary. The
contract tripwire is `scripts/test_local_profile_contract.py`
(`JevAudioDeclarationValidationTest`).

## Admission (local concurrency cap)

`decide` takes a lease under a conservative local cap before the runtime is
contacted (ADR 0002 axis-5 discipline for local engines: the ceiling lives
in the provider module, durable state lives outside the repo, refusal happens
before the engine is contacted):

- **Cap:** default **1** concurrent `decide` run; override with
  `--max-concurrent N` or `JEV_AUDIO_MAX_CONCURRENT` (integer ≥ 1; invalid
  values exit 2).
- **State:** `admission.json` under the data dir
  (`~/.local/share/jev-audio-decision/admission.json`), override with
  `JEV_AUDIO_ADMISSION_STATE`. Holds the held leases (`pid`, `started_at`,
  `decision_id`) and the durable `refused_total` counter — no credentials,
  no audio content. Writes are atomic.
- **Refusal:** when the cap is held, `decide` refuses **before** the runtime
  is contacted: exit **5**, a refusal receipt
  (`admission: {refused: true, reason: "concurrency_cap", cap, active}`),
  and a durable `refused_total` increment.
- **Stale leases** are reclaimed lazily at acquire time: a lease whose pid
  is dead (POSIX) or whose age exceeds the TTL (180 s = the 120 s decide
  bound + 60 s grace) is dropped. A crash never leaks a lease beyond the
  TTL; the lease is also released in a `finally` path.

**Boundary (ADR 0003):** admission and caps are resource decisions only —
they never select, substitute or rewrite the model, checkpoint or parameters.
A refusal is a resource decision with a named kind, never a model decision.

`doctor` and `capabilities` carry an additive read-only
`admission: {cap, active, refused_total}` block; they never mutate the state
file.

## Receipt

`--receipt PATH` writes the per-run JSON receipt. Every receipt carries the
shared run-record envelope (ADR 0002 axis 3): `provider_kind:
"one-shot-cli"` and the engine-scoped cross-provider identity
`model_identity: "jev-audio+<checkpoint repo>@<revision sha>"` (never the
bare model id), plus an `admission` field on every receipt — a refused run
carries `{"refused": true, "reason": "concurrency_cap", "cap": N,
"active": M}`; a run that reached the runtime carries
`{"refused": false, "cap": N, "decision_id": ...}`. The audio-specific
fields are the per-kind payload inside that envelope: checkpoint sha,
runtime sha (verified against the venv's `direct_url.json`), input provenance
(sha256), schema, decision, exit status, timeout bound/flag, measured latency
and peak RSS from this wrapper's own run (`peak_memory.ru_maxrss_gib`,
platform-aware: Linux reports `ru_maxrss` in KB, macOS in bytes), plus the
standing caveats. Every
run that reaches the runtime writes a receipt — including failed runs
(runtime error, malformed output, timeout) — and an admission refusal writes
one too; only local validation failures
(exit 2) write none. Without `--receipt` the receipt goes to stderr; stdout
is always the decision JSON on success, and a receipt-write error never loses
it. Stats do NOT feed OS_monitor in this unit — the receipt is the contract a
future consumer may read.

## Caveats (from the T1 spike)

- `noul` is the speech gate; `choice`/`score` presume speech and are
  **advisory** (choice misclassified 1 of 3 speech samples in the spike).
- `tokenizers <1.0` pin is mandatory (1.x breaks loading).
- `choice` with 64 labels adds ~0.8 GiB peak memory.
- Spike samples were TTS-only; real-world speech untested.

## Tests

```bash
~/.local/share/jev-audio-decision/venv/bin/python -m unittest discover -s tests
```

136 stdlib-unittest cases (the runtime venv provides no pytest). Schema
boundary (choice 2–64, score 2–10), non-finite `--score-values` rejection,
non-finite `--timeout` rejection, receipt contract (including the timeout
section and the shared envelope / admission fields), local admission cap
(refusal before the runtime, exit 5, durable `refused_total`, lazy stale
lease reclaim, cap resolution), doctor/capabilities read-only including the
additive `admission` block, exit-status propagation, stub-runtime
tests for the timeout bound (including the process-group kill of a spawned
descendant), non-fatal receipt write, malformed-output receipt,
runtime-profile tests (resolution precedence, unknown-name exit 2,
profile-driven validation and reporting, and the second-profile end-to-end
proof with a test-only fixture profile), and the public doctor helpers /
shared tokenizers pin check (always run), and
one real one-shot decide per schema against the installed pinned runtime.

## Layout

- `jev_audio/pins.py` — the pins; a change here is a pin change, re-verify first.
- `jev_audio/profiles.py` — the runtime profile layer: `RuntimeProfile`, the
  default profile (from `pins.py`), the profile registry, and
  `resolve_profile` (`--profile` > `JEV_AUDIO_PROFILE` > default).
- `jev_audio/schema.py` — request + wav input validation (WAV requirements
  come from the active profile).
- `jev_audio/admission.py` — the local concurrency cap: durable lease state,
  refuse-before-contact, lazy stale-lease reclaim, `refused_total`.
- `jev_audio/receipt.py` — receipt builder (shared envelope + per-kind payload).
- `jev_audio/doctor.py` — doctor/capabilities (read-only).
- `jev_audio/cli.py` — the CLI.
- `bin/jev-audio` — launcher (uses the pinned venv's python; override with
  `JEV_AUDIO_PYTHON`).
- `local-profile.json` — the runtime profile declaration against
  `contracts/local-profile-v1.schema.json`: a contract-conforming
  projection of the profile layer above, never a second source; validated
  by `scripts/test_local_profile_contract.py`.