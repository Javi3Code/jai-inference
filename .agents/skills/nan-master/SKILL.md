---
name: nan-master
description: "nan, nan-proxy, nan provider, nan relay, nan gates, budget guard, image budget, nan.builders proxy. Master skill for the nan component: the Go relay that enforces platform-rendered gates in front of the nan provider."
license: Apache-2.0
metadata:
  author: gentleman-programming
  version: "1.0"
---

## Activation Contract

Invoke when working on `providers/nan/` — the Go relay (module `github.com/Javi3Code/nan-proxy`) that puts measured limits in front of the nan provider. It is the SINGLE nan component in this monorepo.

**Do NOT activate for:**
- nan cluster configuration, API keys, model selection, credit optimization — use the ai_suite `nan-builders` skill (References); do not duplicate it here.
- The retired Rust `providers/nan` crate (zero consumers; ai_suite ODD feature doc `odd/tasks/monorepo-jai-inference.md` L15).

## Hard Rules

- Limits come only from `jai-full-agent.gates/v1` artifacts rendered by `jai_full_agent`'s `scripts/render-gates.mjs`. Never hand-edit a gates artifact or invent a default limit; an unstated dimension is unmetered.
- Keep the startup refusals: no `--gates`, or a gate `enforced: false`, stops the process.
- Do not resurrect the retired Rust nan-provider crate without a real consumer.
- The caller's own `Authorization` header is the only credential; never read keys from the environment or log them.
- The image budget is the only number the relay owns: `NAN_PROXY_IMAGES_PER_MONTH` (default 25), `NAN_PROXY_CREDITS_PER_DAY` (default 10), persisted in `NAN_PROXY_BUDGET_STATE` (default `~/.local/state/nan-proxy/budget.json`). Never store runtime state in the repo.

## What it serves

OpenAI-compatible surface only: `/v1/models`, `/v1/chat/completions`, `/v1/embeddings`, `/v1/images/generations`, `/v1/images/edits`; anything else is `404`. Saturated requests get an OpenAI-shaped `429`.

## Decision Gates

| Change | Route |
| --- | --- |
| Limit numbers (concurrency, RPM, TTL) | Manifest in jai_full_agent, then re-render gates — not this repo |
| Image/credit budget | `internal/budget/guard.go` + the env vars above |
| Artifact parsing/validation | `internal/gates/gates.go` |
| Relay behavior (routes, forwarding, 429/404, metrics) | `internal/relay/`, `internal/ratelimit/`, `cmd/nan-proxy/` |

## Execution Steps

1. From `providers/nan/`: `go build ./...` then `go test ./...` (6 packages; tests use `httptest` only, never the real provider).
2. Run the relay only from a rendered artifact: `./scripts/start.sh <gates.json> [listen]` (default `127.0.0.1:8083`).
3. Sandbox first: render gates into a `mktemp -d` copy, throwaway port; never point at the live installation.
4. After any behavior change, update `providers/nan/README.md` and this skill in the same work unit.

## Output Contract

- Report files changed, exact commands with exit codes, package/test counts.
- State which gate dimension or budget window the change affects.
- Never report limits you did not read from an artifact.
## References

- [nan-builders](/Users/javitxy/workspaces/ai_suite/.agents/skills/nan-builders/SKILL.md) — cluster config and model selection (sibling workspace)
- `providers/nan/README.md` — full budget and refusal contract
