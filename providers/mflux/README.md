# providers/mflux — mflux one-shot runtime profile adapter

The declarative `local-profile/v1` runtime profile for the mflux image
runtime, plus a one-shot runner with a receipt and an admission lease.
Adapter code and profile declarations are publishable repository content;
install-specific data — including which packs are installed on this host —
stays local and unpublished.

## What this adapter is

- `local-profile.json` — the runtime profile declaration conforming to
  `contracts/local-profile-v1.schema.json`: provider `mflux`, shape
  `one-shot-cli`, capabilities `image` (generation) and `upscale`, a
  per-family entry surface (binary `mflux-generate-z-image-turbo` with
  the argv template `--model {model_id}` as the declared default), an
  **empty** `models` list (the tracked declaration carries no
  installed-pack inventory — the installed set is resolved from the
  local-only install preset, see below), the probe declaration
  `{argv: ["mflux-generate-z-image-turbo", "--help"], expected_exit_code: 0}`,
  and the admission hooks `acquire`/`release` with `max_concurrent: 1`.
- `run.py` — a one-shot runner (stdlib only): resolves the caller's
  model id against the local install preset (or the profile's declared
  list when a profile declares models), takes the admission lease,
  invokes the model's **per-model entry** — the per-family CLI the
  runtime actually exposes — with `{model_id}` filled from the CALLER's
  id, and writes a JSON receipt carrying the engine-scoped identity
  `<provider>+<model-id>`. Named failures, never a fallback:
  `model-absent`, `invalid-profile` (the declaration or the local
  install preset is missing, unreadable or malformed — a non-string
  `argv_template` token is malformed, never a Python
  `TypeError`/`AttributeError`), `cli-absent`, `runtime-failed` (the
  CLI exited non-zero or could not be executed — an exec `OSError`),
  `runtime-timeout` (exit 1), validation errors (exit 2 — usage
  errors, invalid cap, non-finite `--timeout`), admission refusal
  (exit 5 with a refusal receipt, the runtime never contacted).
- `admission.py` — the self-contained one-shot admission lease. The
  discipline mirrors the documented precedent
  `providers/jev-audio/jev_audio/admission.py` (durable cap, refusal
  before contact, atomic state writes, flock-serialized lease cycle with
  a bounded wait, lazy stale-lease reclaim, durable refusal counter,
  run-bound-derived TTL) — **the seam between the two adapters is this
  documented precedent, never an import**: the language-neutral contract
  makes each runtime adapter self-contained, so no jev-audio internals
  are shared or imported.
  State lives outside the repository at
  `~/.local/share/mflux-oneshot/admission.json` (overridable with
  `MFLUX_ADMISSION_STATE`; cap overridable with `MFLUX_MAX_CONCURRENT`).
  Refusal accounting is named and honest: every refusal — the
  concurrency cap held, a state lock held elsewhere beyond the bounded
  wait (`lock_timeout`), or an OS failure creating/opening the state
  lock or writing the state (`state_error`) — surfaces as the named
  admission refusal (exit 5, refusal receipt, the runtime never
  contacted), never a bare traceback. The durable counters include
  EXACTLY the refusals they can persist: `concurrency_cap` refusals
  increment the state file's counter under the lock; a `lock_timeout`
  refusal — which by definition runs without the held lock — increments
  a DEDICATED bounded counter file (`<state>.locktimeouts`: a single
  small JSON document, atomically replaced under its OWN separate lock,
  bounded in size and read cost, NEVER the leases list and NEVER
  touching the state file), and the reported `refused_total` folds both
  counters. The counter's loader reads the document under a bounded read
  cap enforced BEFORE parsing: an oversized, corrupt, deeply-nested or
  unreadable counter artifact fails CLOSED deterministically (count 0,
  a bounded stderr warning, no uncaught exception), and the next
  recorded refusal's atomic replace heals it — the state file and the
  leases are never touched. A `state_error` refusal is surfaced (stderr + refusal
  receipt) but NOT durably counted: the OS failure that caused the
  refusal is precisely why the state surface — and any counter in it —
  is unavailable, so no count is pretended. A failed acquire leaves no
  stale lease or state behind (every state write is atomic).

## The installed set lives in the local preset

Which packs are installed on this host is install-specific data: it
never appears in a tracked file. The tracked declaration therefore
declares an **empty** `models` list, and the runner resolves the
installed set — model ids plus each model's per-family entry — from the
local-only install preset:

- path: env `MFLUX_LOCAL_PRESET` (the explicit override — it names any
  file and takes precedence), else the local install preset artifact
  `~/.config/jai-inference/local-install.json` — outside every
  repository;
- shape: the artifact carries the adapter's per-provider entry
  `{"providers": {"mflux": {"models": [{"model_id": "...",
  "entry": {"binary": "mflux-generate-z-image-turbo", "argv_template":
  ["--model", "{model_id}"]}}, ...]}}}`; the override file keeps the
  flat shape `{"provider": "mflux", "models": [...]}` — the loader
  accepts either shape at either path. The per-model `entry` override
  is the schema's per-model / per-family entry mechanism; a model
  without an override runs through the profile's declared default entry;
- a missing or malformed preset is the named error `invalid-profile`
  (malformed covers a non-string `argv_template` token — rejected at
  entry validation, never as a Python `TypeError`/`AttributeError`);
  a model id absent from the preset is the named error `model-absent`,
  checked BEFORE any admission state is touched and before the CLI is
  contacted.

This is the local-only half of the contract made concrete: the tracked
declaration is publishable, the operator's installed inventory is not.
The operator script (`scripts/local-install-preset.py`) is the
producer of the artifact; until a resolvable artifact exists on the
host, a run ends in the named error `invalid-profile` — never a silent
empty set, never a fallback.

## Surface consumed

Only the official mflux CLI surface (a uv tool installed on this host)
and the rows of the host's model registry (external to this repository,
the single source of host model facts) — never a runtime internal
interface, never the weights containers:

- [documentado: the host's model registry (external to this repository),
  nota «Servidor único» — `mflux` es un CLI one-shot, jamás un segundo
  servidor residente; la regla de servidor único nativo]
- [documentado: the host's model registry (external to this repository),
  nota «Runtimes de media: CLIs one-shot (2026-12-18/19)» y regla del
  operador 2026-12-18 — ningún trabajo de imagen, edición, upscale o
  vídeo pasa por el primario Qwen]
- [documentado: the host's model registry (external to this repository),
  nota «Ruta de upscale: SeedVR2 (candidato)» — la ruta de upscale pasa
  por `ByteDance-Seed/SeedVR2-3B` (apache-2.0) vía `mflux-upscale-seedvr2`
  del mflux 0.24.0 instalado]
- [documentado: la CLI documentada del familia z-image-turbo —
  `mflux-generate-z-image-turbo --model <model-id> ...` (la ejecución de
  generación del familia z-image-turbo)]
- [documentado: `contracts/local-profile-v1.schema.json` y the provider
  contract §10 — profile shape, identity, probe, per-model entry
  overrides and anti-router rules]

Flagged (cited `[observado]` only — flagged, not assumed
documented): the mflux 0.24.0 uv tool entry points on this host were
observed, not read from vendor documentation — the per-family CLIs
(`mflux-generate-z-image-turbo`, `mflux-generate-flux2`,
`mflux-upscale-seedvr2`, …) were observed on the host's `~/.local/bin`
PATH listing (read-only); `mflux-upscale-seedvr2 --help` exit 0
(2026-12-18, registry row); generation with the z-image-turbo family CLI
verified with mflux 0.24.0 (job-1 exit 0 after 35m22s,
2026-12-16). Which packs back those entry points on THIS host is
install-specific data and stays in the local preset (above) — never in
this tracked file.

## Readiness distinction: declared vs ready

The upscale capability is declared with its per-family CLI
(`mflux-upscale-seedvr2`, shipped by the mflux 0.24.0 uv tool), but the
`ByteDance-Seed/SeedVR2-3B` weights are **not downloaded**: the model is
declared, not ready. The distinction is now machine-resolved, not a
human-readable note alone:

- readiness = membership in the local install preset: a model is ready
  exactly when the operator's preset lists it with its per-model entry;
- `ByteDance-Seed/SeedVR2-3B` is absent from the preset until its
  weights are downloaded and the operator lists it, so a run against it
  is the named error `model-absent` — never a fallback to another model
  or runtime.

### Schema gaps (resolved and remaining)

1. **Per-model / per-family entry (RESOLVED).** `entry` was one binary +
   argv template, but mflux 0.24.0 exposes per-family CLIs
   (`mflux-generate-z-image-turbo` for the z-image-turbo family,
   `mflux-generate-flux2` for the flux2 family, `mflux-upscale-seedvr2`
   for the SeedVR2 route). The schema now carries an optional per-model
   `entry` override (`binary` + `argv_template`, the same guards as the
   top-level entry), and the tracked declaration uses the documented
   generation family CLI as its default entry.
2. **Declared-not-installed marker (RESOLVED through the preset).** The
   schema still has no per-model installed/ready flag, and it should not
   carry one: which packs are installed is install-specific.
   Readiness is resolved instead through preset membership — a model not
   in the local preset is `model-absent` — so the tracked declaration
   needs no installed/not-installed marker at all.
3. **Generation parameters remain a caller concern.** The `{model_id}`
   placeholder is still the only declared placeholder; generation
   parameters (prompt, output, steps, …) have no declared placeholder.

## What this adapter does NOT add

No server, no proxy, no daemon, no resident process of any kind:
mflux is a one-shot CLI, never a second resident server (the registry's
single-server rule). The runner starts a CLI child per run, bounds it
with a wall clock, and exits. No weights are downloaded or touched by
this adapter; the real mflux CLI is never invoked by its tests (stub
per-family CLIs stand in on PATH, and the model list and per-model
entries come from a temp preset — the tests never need, and never carry,
this host's installed-pack inventory).

## Anti-router

The runner validates, identifies and admits; it never selects,
substitutes or rewrites a model, endpoint or parameter. A model id
absent from the resolved set (the local preset, or the profile's
declared list when the profile declares models) is the named error
`model-absent` — never a fallback to another pack, never a rewrite. The
identity is always the engine-scoped pair `<provider>+<model-id>`, never
the bare model id.

## Verification

Stdlib only, no third-party dependency, no GPU work, no real mflux
invocation, no host inventory needed by the tests:

```sh
# mflux suite (stub per-family CLIs on PATH, temp local preset,
# hermetic admission state)
cd providers/mflux && python3 -m unittest discover -s tests

# contract tripwire (includes the declaration validation)
python3 -m unittest discover -s scripts -p test_local_profile_contract.py
```