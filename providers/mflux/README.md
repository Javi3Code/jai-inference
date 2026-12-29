# providers/mflux — mflux one-shot runtime profile adapter

T3 of `odd/tasks/local-provider-core.md` (S7, S8, S9): the declarative
`local-profile/v1` runtime profile for the mflux image runtimes installed
on this host, plus a one-shot runner with a receipt and an admission
lease. Adapter code and profile declarations are publishable repository
content; install-specific data stays local (S4).

## What this adapter is

- `local-profile.json` — the runtime profile declaration conforming to
  `contracts/local-profile-v1.schema.json`: provider `mflux`, shape
  `one-shot-cli`, capabilities `image` (generation) and `upscale`, entry
  binary `mflux` with the argv template `run --model {model_id}`, the two
  installed image packs as the declared-ready model set
  (`mflux-community/z-image-turbo-mflux-q4`,
  `mflux-community/flux2-klein-4b-mflux-q4`), the probe declaration
  `{argv: ["mflux", "--help"], expected_exit_code: 0}`, and the
  admission hooks `acquire`/`release` with `max_concurrent: 1`.
- `run.py` — a one-shot runner (stdlib only): validates the caller's
  model id against the declared set, takes the admission lease, invokes
  the declared CLI with `{model_id}` filled from the CALLER's id, and
  writes a JSON receipt carrying the engine-scoped identity
  `<provider>+<model-id>` (e.g. `mflux+mflux-community/z-image-turbo-mflux-q4`).
  Named failures, never a fallback (S7): `model-absent`,
  `invalid-profile`, `cli-absent`, `runtime-failed`, `runtime-timeout`
  (exit 1), validation errors (exit 2), admission refusal (exit 5 with a
  refusal receipt, the runtime never contacted).
- `admission.py` — the self-contained one-shot admission lease. The
  discipline mirrors the documented precedent
  `providers/jev-audio/jev_audio/admission.py` (durable cap, refusal
  before contact, atomic state writes, flock-serialized lease cycle with
  a bounded wait, lazy stale-lease reclaim, durable refusal counter,
  run-bound-derived TTL) — **the seam between the two adapters is this
  documented precedent, never an import**: S10 makes each runtime adapter
  self-contained, so no jev-audio internals are shared or imported.
  State lives outside the repository at
  `~/.local/share/mflux-oneshot/admission.json` (overridable with
  `MFLUX_ADMISSION_STATE`; cap overridable with `MFLUX_MAX_CONCURRENT`).

## Surface consumed

Only the official mflux CLI surface (a uv tool installed on this host) and
the registry rows of the single source of host model facts — never a
runtime internal interface, never the weights containers:

- [documentado: `local_llm/docs/models/registry.md` nota «Servidor
  único» — `mflux` es un CLI one-shot, jamás un segundo servidor
  residente; `docs/adr/0003-single-native-server.md` y el `AGENTS.md` del
  workspace `ai_suite`]
- [documentado: `local_llm/docs/models/registry.md` nota «Runtimes de
  media: CLIs one-shot (2026-12-18/19)» y regla del operador 2026-12-18 —
  ningún trabajo de imagen, edición, upscale o vídeo pasa por el primario
  Qwen; `odd/tasks/media-runtimes-fit.md` S1 y L2]
- [documentado: `local_llm/docs/models/registry.md` nota «Ruta de
  upscale: SeedVR2 (candidato)» — la ruta de upscale pasa por
  `ByteDance-Seed/SeedVR2-3B` (apache-2.0) vía `mflux-upscale-seedvr2`
  del mflux 0.24.0 instalado; `odd/tasks/media-runtimes-fit.md` S2a]
- [documentado: `contracts/local-profile-v1.schema.json` y
  `docs/provider-contract.md` §10 — profile shape, identity, probe and
  anti-router rules]

Flagged per S6 (cited `[observado]` only — flagged, not assumed
documented): the mflux 0.24.0 uv tool entry points on this host were
observed, not read from vendor documentation in the registry rows —
`mflux-upscale-seedvr2 --help` exit 0 (2026-12-18); generation verified
with `mflux-generate-z-image-turbo --model
mflux-community/z-image-turbo-mflux-q4` (job-1 exit 0 after 35m22s,
`local_llm/docs/ai/omlx-lab/image-model-mflux-z-image.md` §5, 2026-12-16);
`mflux-community/flux2-klein-4b-mflux-q4` weights on disk with no
execution or measurement (2026-12-27). The host's `~/.local/bin` exposes
the per-family entry points of the uv tool (`mflux-generate-z-image-turbo`,
`mflux-generate-flux2`, `mflux-upscale-seedvr2`, …), observed read-only.

## Readiness distinction: upscale declared, weights not ready (T3/S9)

The upscale capability is declared with its CLI (`mflux-upscale-seedvr2`,
shipped by the installed mflux 0.24.0 uv tool), but the
`ByteDance-Seed/SeedVR2-3B` weights are **not downloaded**: the model is
declared, not ready. The declaration keeps that distinction visible:

- the model is **absent from `models`** — the schema's models list
  declares what is READY, so a weights-not-downloaded model must not be
  listed there;
- the distinction rides in the `upscale` capability note (the CLI is
  present; the weights are not; a run is the named error `model-absent`,
  never a fallback).

### Schema gaps reported (not invented fields)

The schema (`contracts/local-profile-v1.schema.json`) cannot express two
things this runtime needs; both are reported here instead of papered over:

1. **No machine-readable per-model declared-not-installed marker.** A
   per-model override is only `probe.expected_exit_code` (a readiness
   EXPECTATION) or `health_path`; there is no readiness/installed flag.
   The distinction therefore lives in the capability note plus absence
   from `models` (human-readable, not machine-queryable).
2. **Single entry per profile.** `entry` is one binary + argv template;
   mflux 0.24.0 exposes per-family CLIs (`mflux-generate-z-image-turbo`
   for the z-image pack, `mflux-generate-flux2` for the flux2 family,
   `mflux-upscale-seedvr2` for the SeedVR2 route — all observed), which
   the single-entry shape cannot declare per model. The declaration
   follows the contract's canonical one-shot fixture entry (binary
   `mflux`, argv `run --model {model_id}`); the observed per-family
   entry points are recorded above, not invented as declaration fields.
   The `{model_id}` placeholder is also the only declared placeholder —
   generation parameters (prompt, output, steps, …) have no declared
   placeholder and are a caller concern outside this unit.

## What this adapter does NOT add

No server, no proxy, no daemon, no resident process of any kind (S8):
mflux is a one-shot CLI, never a second resident server (the registry's
single-server rule). The runner starts a CLI child per run, bounds it
with a wall clock, and exits. No weights are downloaded or touched by
this adapter; the real mflux CLI is never invoked by its tests (a stub
stands in on PATH).

## Anti-router (S7, ADR 0003)

The runner validates, identifies and admits; it never selects,
substitutes or rewrites a model, endpoint or parameter. A model id absent
from the declared set is the named error `model-absent` — never a
fallback to another pack, never a rewrite. The identity is always the
engine-scoped pair `<provider>+<model-id>`, never the bare model id.

## Install-specific values stay local (T5)

The declaration above is tracked, publishable content. Which packs are
installed on this host (single source:
`local_llm/docs/models/registry.md`), the local install preset, absolute
paths and this host's binaries all live in the local-only operator
artifact of T5 — never committed, never duplicated in the registry (S4).

## Verification

Stdlib only, no third-party dependency, no GPU work, no real mflux
invocation:

```sh
# mflux suite (stub CLI on PATH, hermetic admission state)
cd providers/mflux && python3 -m unittest discover -s tests

# contract tripwire (includes the declaration validation)
python3 -m unittest discover -s scripts -p test_local_profile_contract.py
```