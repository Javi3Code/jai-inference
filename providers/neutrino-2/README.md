# providers/neutrino-2 — Neutrino-2 local runtime profile adapter

T2 of `odd/tasks/local-provider-core.md` (S7, S8, S9): the declarative
`local-profile/v1` runtime profile for the resident Neutrino-2 endpoint,
plus a one-shot readiness probe runner. Adapter code and profile
declarations are publishable repository content; install-specific data
stays local (S4).

## What this adapter is

- `local-profile.json` — the runtime profile declaration conforming to
  `contracts/local-profile-v1.schema.json`: provider `neutrino-2`, shape
  `resident-server`, entry loopback `127.0.0.1:8010` with health path
  `/health`, served model id `neutrino-2` (engine-scoped identity
  `neutrino-2+neutrino-2`, `<provider>+<model-id>` per
  `docs/provider-contract.md` §10), capability `chat` (the chat surface
  also serves tool-calling; the schema's task vocabulary is closed and
  has no tool-calling kind, so it is declared as a note on `chat`, never
  an invented kind), and the probe declarations: top-level
  `{path: /health, expected_status: 200}` plus the per-model models-list
  probe `/v1/models`.
- `probe.py` — a one-shot readiness probe runner (stdlib only): executes
  the declared probe against a target base URL with a bounded timeout.
  Exit 0 only when the runtime answers the declared health status AND
  the models list contains the declared model id; otherwise exit 1 with
  a named reason: `unreachable`, `unexpected-status`, `model-absent`,
  `invalid-payload`, `invalid-profile`.

## Surface consumed

The adapter consumes only the documented OpenAI-compatible surface of
the resident Fermion endpoint — `GET /health`, `GET /v1/models`, and the
chat surface (`POST /v1/chat/completions`, incl. `tool_calls`) — never
any internal runtime interface, and never the `.weights` containers:

- [documented: `local_llm/docs/models/registry.md` row
  `FermionResearch/Neutrino-2` — resident endpoint `127.0.0.1:8010` via
  launchd agent `sh.jai.fermion-neutrino2` running
  `fermion serve neutrino-2 --host 127.0.0.1 --port 8010 --ctx 32k
  --served-model-name neutrino-2`; `GET /health` HTTP 200, `GET
  /v1/models` HTTP 200 listing `neutrino-2` (`context_window` 32768),
  chat and tool-calling HTTP 200, observed 2026-12-29; re-confirmed
  read-only from this worktree on the T2 run: `/health` 200, `/v1/models`
  200 with id `neutrino-2`]
- [documented: `docs/provider-contract.md` §10 (local-profile/v1) and
  `contracts/local-profile-v1.schema.json` — profile shape, identity,
  probe and anti-router rules]

## What this adapter does NOT add

No server, no proxy, no daemon, no resident process of any kind (S8):
the resident Neutrino-2 server is host state managed by launchd outside
this repository; this adapter only declares the runtime and probes it
read-only. The backlog proxy/provider shape in
`odd/tasks/neutrino-2-provider.md` is NOT implemented here — that
document is unauthorized backlog; nothing in it is consumed by this
adapter.

## Anti-router (S7, ADR 0003)

The probe validates, identifies and reports; it never selects,
substitutes or rewrites a model, endpoint or parameter. A model id
absent from the declared set is the named error `model-absent` — never
a fallback to whatever the runtime lists.

## Install-specific values stay local (T5)

The declaration above is tracked, publishable content. Which profiles
are installed on this host, and the local install preset, live in the
local-only operator artifact of T5 — never committed, never duplicated
in the registry (S4).

## Verification

Stdlib only, no third-party dependency:

```sh
# probe suite (fake in-process server, ephemeral loopback port)
cd providers/neutrino-2 && python3 -m unittest discover -s tests

# contract tripwire (includes the declaration validation)
python3 -m unittest discover -s scripts -p test_local_profile_contract.py
```