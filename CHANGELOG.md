# jai-inference

Rate-limited, observable inference for local and remote model providers.

A monorepo holding the rate-limiter core, the OMLX local-server proxy and the NaN relay, plus loop guard, shared gateway surfaces, tools and scripts.

## Contents

| Release | Date | One-liner |
| --- | --- | --- |
| [Unreleased](#unreleased) | — | No pending changes. |
| [0.7.0](#070---2026-12-31) | 2026-12-31 | The pending-improvements wave: the loop-guard comment honesty fix, the mflux admission-hardening advisories, the local-install preset ownership marker with bounded reads, and the provider guarantee matrix with its drift tripwire. |
| [0.6.1](#061---2026-12-30) | 2026-12-30 | The loop-guard advisory polish wave: the cycle cap refusal message derives from the public constant, a saturated cycle product is refused with an honest overflow detail instead of a false equality, and the crate invariant and the proxies' boundary wording state the real prerequisite against the bounded history. |
| [0.6.0](#060---2026-12-30) | 2026-12-30 | The local runtime profile wave: the language-neutral local-profile/v1 contract, the Neutrino-2 resident-server and mflux one-shot adapters, the jev-audio contract declaration, and the local-only install preset manager — plus the loop-guard cycle adapter wave: the structural cycle detector in the crate, its omlx config and per-detector `/stats` diagnostics, and its nan Go mirror with counter and installer pass-through. |
| [0.5.0](#050---2026-12-29) | 2026-12-29 | Text decisions through NaN, safer loop detection, exact admission and durable proxy metrics. |
| [0.4.0](#040---2026-12-24) | 2026-12-24 | The per-model limits and rate-queueing wave (omlx dedicated pools, nan bounded-queue parking), the jev-audio admission hardening with real-concurrent-process validation and real-hardware MLX lifecycle proof, and the README accuracy fixes. |
| [0.3.0](#030---2026-12-22) | 2026-12-22 | The jev-audio infrastructure release: the first non-HTTP local execution under the shared admission discipline (durable cap, refuse-before-contact, observability, shared run-record envelope) and a runtime-profile layer that lets new runtimes join without modifying the core. |
| [0.2.3](#023---2026-12-22) | 2026-12-22 | The post-0.2.2 formatting fix: the omlx serve-proxy test tuples are reformatted so the fast gate passes end to end; no behavior changed. |
| [0.2.2](#022---2026-12-22) | 2026-12-22 | The post-0.2.1 documentation pass: the product identity is stated as a unified control-and-protection layer for local inference (ADR 0004), and the omlx serve config table is corrected to the shipped retry default. |
| [0.2.1](#021---2026-12-22) | 2026-12-22 | The post-0.2.0 consolidation: safe defaults (omlx retries off unless opted in), honest bench rate metrics, and package licensing aligned with the root MITNC-1.0 declaration. |
| [0.2.0](#020---2026-12-22) | 2026-12-22 | The December minor: the provisional Jev audio-decision provider wrapper and the reproducible load harness for the real providers, with their hardening passes and the omlx test port allocator. |
| [0.1.0](#010---2026-12-20) | 2026-12-20 | The full merged history from the repository's start: rate-limiter core, OMLX and NaN providers, loop guard, gateway surfaces, tools, scripts, docs, tests and benchmarks. |

## [Unreleased]

No pending changes.

---

## [0.7.0] - 2026-12-31

The pending-improvements wave: every advisory recorded after 0.6.1 is dispositioned — the loop-guard reachability comment states acceptance and refusal correctly, the mflux admission hardening closes its five recorded advisories plus two review rounds, the local install preset requires real ownership with bounded reads and names legacy artifacts, and the provider guarantee matrix becomes a tracked contract with a drift tripwire.

> **Highlight** — the mflux lock-timeout refusal accounting never touches the admission state: refusals are counted in a dedicated bounded counter file with a race-free, fail-closed loader, and every guard keeps the existing named-error and exit-code conventions.

### Added

- **provider guarantee matrix** — `contracts/provider-guarantees-v1.json` declares the shared guarantees (limits/admission, named refusals, lifecycle, observability) per provider kind — omlx HTTP proxy, nan HTTP relay, jev one-shot wrapper — with their concrete surfaces; the stdlib tripwire `scripts/test_provider_guarantees.py` validates the contract shape and that every declared anchor exists in the repository, wired into `scripts/check.sh` full mode (`dd7f5fa`).

### Fixed

- **loop-guard: the cycle reachability comment states acceptance and refusal correctly** — the omlx config comments that inverted the reachability rule now state it as shipped: refused when the prerequisite exceeds 64, accepted when it fits (`848ab28`). Comment-only; no behavior, message or test changed.
- **mflux: timeouts and argv tokens are guarded** — `--timeout` accepts only finite numbers (NaN and infinity refused as a named validation error, exit 2), and non-string argv tokens in a profile or model entry are a named declaration error, never a Python `TypeError` (`c79cfc4`).
- **mflux: OS errors in admission acquire and subprocess exec are named failures** — an `OSError` while creating or opening the admission state lock surfaces as a named admission error leaving no stale lease, and a `subprocess.run` exec failure goes through the existing runtime-failure exit/receipt path, never an uncaught traceback (`c79cfc4`).
- **mflux: lock-timeout refusals are counted without touching admission state** — a `lock_timeout` refusal is recorded in the durable refusals counter through a separate counter file that never carries leases, so the accounting can never clobber the lease list the lock holder wrote (`2355468`).
- **mflux: the lock-timeout counter is bounded and race-free** — the dedicated counter is a bounded JSON document with atomic complete writes under its own lock, short-write and torn-record handling, and a bounded fail-closed loader (size cap before parse, total error handling); the refusal-accounting docs now state exactly which refusals the durable counters include (`15089ae`, `4cb87de`).
- **mflux: the refusal tests are deterministic** — the `state_error` refusal test injects its `OSError` instead of relying on a chmod that a privileged process ignores (`15089ae`).
- **preset: ownership is proven by an explicit managed marker with strict schema** — `--uninstall` accepts only a preset this script wrote: marker plus validated version and providers list; a foreign JSON that merely contains `preset_version` + `providers` is refused, and only the exact 4-key baseline shape counts as legacy (`8412941`, `b73eb8d`).
- **preset: reads are bounded and total** — target and catalog reads are size-capped with decode/OS error handling before JSON parse; no unbounded `read_text` of an arbitrary target (`8412941`).
- **preset: legacy markerless artifacts are named with their migration step** — `--uninstall` on a legacy preset keeps the strict refusal (exit 2, file byte-intact, never deleted) and now states the exact non-destructive migration; foreign 2-key JSON keeps the generic refusal (`148b43f`, `b73eb8d`).
- **check-install: the symlink probe is isolated** — the probe no longer relies on a fixed pre-existing path; it uses a unique mktemp directory under the isolated prefix and cleans it up (`8412941`).
- **contracts: guarantee anchors and pass-through classification are honest** — the drift tripwire requires every declared identifier to appear as code (comments and docstrings stripped), the upstream 429 pass-through is an annotated `upstream_passthrough` field rather than a JAI-issued refusal, and the bounded-read docstring states the exact cap+1 probe (`b73eb8d`).

### Changed

- **mflux: the error-text bound is renamed to cover both uses** — `RELEASE_WARNING_LIMIT` becomes `BOUNDED_ERROR_TEXT_LIMIT`, named for bounding both the refusal detail and the `state_error` detail (`15089ae`).
- **jev-audio: no second runtime profile is declared** — the README states the determination: the only other installed audio runtime (TinyASR STT) is incompatible with the Jev protocol, so `PROFILES` stays default-only — no second engine, no fake profile; the real `decide` run against the installed MLX runtime was validated as host evidence with no code change (`342d562`).

---

## [0.6.1] - 2026-12-30

The advisory polish of the loop-guard cycle adapter: the crate states its own invariant honestly, the omlx and nan boundary wording matches the shipped reachability check, and a saturated cycle product is refused with an honest detail instead of a false equality.

> **Highlight** — a saturated cycle product is now refused with an honest overflow detail instead of a false equality, and the CycleMaxPeriodTooHigh message derives from the public cap constant.

### Fixed

- **loop-guard: the cycle cap refusal message tracks the public cap** — the `CycleMaxPeriodTooHigh` message now derives from `CycleDetector::MAX_PERIOD` instead of a hardcoded literal, so a change to the constant cannot leave a stale refusal message naming the wrong bound (`47db02b`).
- **omlx: a saturated cycle product is refused with an honest overflow detail** — the cycle reachability check uses `checked_mul`: an overflowing product is refused with a saturation statement carrying no equality at all, and a fitting product prints the true product and its prerequisite, never a false `A * B = C` equality (`47db02b`).

### Changed

- **loop-guard: the `MAX_PERIOD` doc states the crate's real invariant** — the crate enforces a bounded evaluated period range and finite per-evaluation work, with a saturating prerequisite that can never overflow; whether `min_history` fits a consumer's retained history is the consumer's own check — the crate fixes no history size (`47db02b`).
- **boundary wording aligned in the omlx config and the nan mirror** — both now state the true prerequisite (`max_period * min_repetitions - 1`) against the proxies' bounded 64-entry history, and that fitting it is the startup reachability check's job, not the `max_period` bound's (`47db02b`).

---

## [0.6.0] - 2026-12-30

The local runtime profile wave: every local runtime declares itself against one language-neutral contract, two new adapters join it — the Neutrino-2 resident-endpoint probe and the mflux one-shot runner — and the host's installed inventory moves into a local-only preset that never touches a tracked file. The loop-guard cycle adapter wave adds the structural cycle detector (A-B-A-B and longer cycles) to the crate, exposes it through omlx config with per-detector `/stats` diagnostics, and mirrors it in the nan Go relay with its own detection counter, env family and installer pass-through.

> **Highlight** — `contracts/local-profile-v1.schema.json` is the first contract artifact that declares a local runtime without shared code: provider key, lifecycle shape, the engine-scoped `<provider>+<model-id>` identity and the anti-router rule are one tracked, publishable document, and each adapter implements it in its own stack.

### Added

- **local runtime profile contract v1** — `contracts/local-profile-v1.schema.json`, with two fixture profiles and the tripwire `scripts/test_local_profile_contract.py` wired into `scripts/check.sh --full`: the language-neutral contract artifact each runtime's adapter implements in its own stack — no shared code, no new resident server, daemon or proxy. Two shapes only, `resident-server` and `one-shot-cli`; the engine-scoped identity `<provider>+<model-id>` (ADR 0002 axis 3); the anti-router rule (ADR 0003) made structural — the schema declares no field that selects, substitutes or rewrites a model, endpoint or parameter, and a model absent from the declared set is a named error, never a fallback; no secrets and no absolute host paths anywhere (`35fcbd1`).
- **Neutrino-2 resident-server adapter** — `providers/neutrino-2/`: the declarative `local-profile/v1` profile for the resident Neutrino-2 endpoint (shape `resident-server`, capability `chat`) plus a one-shot readiness probe runner (stdlib only) that exits 0 only when the runtime answers the declared health status AND the models list contains the declared model id; named failures (`unreachable`, `unexpected-status`, `model-absent`, `invalid-payload`, `invalid-profile`), never a fallback — and no server, proxy or daemon of its own (`9b98b09`).
- **mflux one-shot adapter** — `providers/mflux/`: the `one-shot-cli` profile for the mflux image runtime plus a one-shot runner with a per-run JSON receipt carrying the engine-scoped identity, and a self-contained admission lease that mirrors the documented jev-audio precedent (durable cap, refusal before contact, flock-serialized lease cycle, exit-5 refusal receipt) without importing any jev-audio code; admission state lives outside the repository (`4f88819`). The contract gained a per-model `entry` override for per-family CLI surfaces, and the mflux declaration keeps its installed inventory local with an empty `models` list (`67cbac8`).
- **jev-audio profile declaration** — `providers/jev-audio/local-profile.json`: a contract-conforming projection of the wrapper's runtime-profile layer — `profiles.py` / `pins.py` remain the source of truth and the receipt identity `jev-audio+<checkpoint repo>@<revision sha>` is unchanged — with an empty `models` list so no checkpoint inventory lands in a tracked file (`b099c2f`).
- **local-only install preset manager** — `scripts/local-install-preset.py`: manages the artifact `$HOME/.config/jai-inference/local-install.json`, outside every repository and never committed — which local runtime profiles are installed on this host plus the one-shot model→entry mapping the adapters resolve. It reads the profile catalog from `providers/*/local-profile.json` (repo facts, never host inventory), points at the model registry without duplicating it, is idempotent (a same-declaration re-run is byte-identical and reports `unchanged`), previews with `--dry-run`, and reverses with `--uninstall`; `scripts/check-install.sh` verifies the full lifecycle under an isolated prefix (`f3aefe2`).
- **loop-guard: cycle detector** — `CycleDetector` flags structural cycles (A-B-A-B and longer) over the signature history, appended after no-progress in the shared policy order, and off by default: a detector's prerequisite is declared via `LoopDetector::min_history`, so detectors are skipped until enough history exists (`2189efe`).
- **loop-guard: std-only benchmark** — `loop-guard/examples/loop_guard_bench.rs`, a stdlib-only benchmark example for the detector pipeline, no dependencies beyond the standard library (`2189efe`).
- **omlx: `limits.loop_guard.cycle` config and per-detector diagnostics** — wires the cycle block into the policy after no-progress (defaults min_repetitions 2, max_period 4, stop_after unset; refusals name the key), layers like every loop-guard key (`OMLX_LIMITS_JSON` over file over defaults), adds `LoopPolicy::detector_names` as the order source of truth, and extends the additive `/stats` loop_guard section with `detectors` and `fired` counts (`f3c0aa3`).
- **nan: cycle mirror, detection counter and installer pass-through** — mirrors the crate `CycleDetector` and min-history gating in the Go relay with the `NAN_LOOP_GUARD_CYCLE*` env family (defaults min_repetitions 2, max_period 4, stop_after unset; named refusals), emits `nan_proxy_loop_guard_detections_total{detector}` over the one fixed label set when the guard is enabled, forwards the four vars through the installer, extends the parity tripwire for the cycle fixture defaults, and syncs the README (`85b72d1`).

### Changed

- **mflux model set resolves from the local install preset** — the tracked mflux declaration carries an empty `models` list; the runner resolves the installed set — model ids plus each model's per-family entry — from the local preset (the `MFLUX_LOCAL_PRESET` override, else `~/.config/jai-inference/local-install.json`), and a model absent from the resolved set is the named error `model-absent`, checked before any admission state is touched and before the CLI is contacted (`aa1cde2`).

### Fixed

- **mflux: a malformed model list is refused, not fallen back on** — a present, non-empty `models` list with a malformed entry, or a malformed per-model `entry` override, is the named error `invalid-profile` — never a silent skip and never a fallback to the preset (`8d1d77d`).
- **mflux: lease release is best-effort** — `release()` runs from the runner's finally path, so a lock or state-write failure during release now emits one bounded stderr warning instead of raising (the run's outcome stands), and the lease the release could not drop is reclaimed lazily by the TTL / dead-pid rules at the next acquire (`65e4f57`).
- **neutrino-2: the probe never follows redirects** — a 3xx answer on a declared path is reported as the named failure `unexpected-status`; the redirect chain's final status is never presented as the declared path's answer and the redirect target is never contacted (`92341f0`).
- **preset manager: malformed and unmanaged operations are refused by name** — `--uninstall` on a target that is not a managed preset document is the named error `not-a-preset` (the file stays byte-intact), an `--entry` for a resident-server profile is `resident-entry`, an undeclared model is `undeclared-model`, a repeated provider+model is `duplicate-entry`, and any destination resolving inside the checkout — through any symlink — is `repo-write` (exit 2, nothing created) (`fc9bda4`).
- **cycle configuration is bounded** — `max_period` is capped at 32 (`CycleMaxPeriodTooHigh`), the cycle prerequisite is computed with saturating arithmetic and an overflow-safe period guard, and both proxies refuse a cycle configuration whose prerequisite exceeds the bounded 64-entry history, naming the offending key/variable; omlx references the runtime `LOOP_GUARD_HISTORY` constant exposed crate-visibly so the bound cannot drift (`821cb44`).
- **cycle prerequisite compared against the history bound** — the reachability check now tests `max_period * min_repetitions - 1` against the 64-entry history in both omlx and the nan Go mirror, so a product of 65 (prerequisite 64) is accepted and only 66+ is refused; boundary tests and READMEs updated (`8f390f4`).

### Tests

- **local-profile/v1 contract tripwire** — 22 tests (green at `fc9bda4`): both fixture profiles validate against the schema and the anti-router / shape rejections hold, under a stdlib-only minimal JSON Schema subset validator; the tripwire grew with each declaration it validates (`35fcbd1`, `9b98b09`, `4f88819`, `67cbac8`, `b099c2f`).
- **local install preset manager suite** — 27 tests (green at `fc9bda4`): create, byte-identical idempotent re-run, `--dry-run` plan, `--uninstall` and its clean no-op, the named refusals and the in-checkout write guard, all under a temp prefix (`f3aefe2`, `fc9bda4`).
- **adapter suites** — the Neutrino-2 probe suite (10 tests; fake in-process server, ephemeral loopback port, and the standalone fake binds the requested port so the probe tests pin the declared endpoint, `746cf13`) and the mflux suite (36 tests; stub per-family CLIs on PATH, a temp local preset, hermetic admission state — the real mflux CLI is never invoked), all green at `fc9bda4`.

---

## [0.5.0] - 2026-12-29

NaN now serves structured text decisions through the same admission controls as chat. Both proxies can distinguish repeated tool calls from ordinary traffic on a shared endpoint.

> **Highlight** — Set a repeat threshold and `stop_after` with declared signatures to stop repeated tool calls without blocking unrelated requests to the same URL. Clients supply `X-Omlx-Tool-Signature`; unsigned requests break the run.

### Added

- **NaN text decisions** — Send `choice`, `predicate` or `score` questions to `POST /v1/decisions`. The relay preserves the request and records input, cached and zero output tokens without changing chat accounting (`c8a0a2e`).
- **Declared tool signatures** — Both proxies can treat missing or blank signatures as unknown instead of comparing request paths. The original fallback remains the default (`c90f6ae`).
- **NaN installation settings** — The launchd installer forwards explicit loop guard and stream idle timeout settings. Restate them on reinstall to keep them (`8fb6857`, `c90f6ae`).

- **nan: /metrics counters survive restarts** — cumulative `nan_proxy_*_total` lines persist behind `NAN_PROXY_METRICS_STATE` with a tolerant load (missing = zero start, damaged = one warning and zero start, never blocking startup) and an atomic 0600 snapshot saved every 5 s only when a counter changed; new lines `nan_proxy_counters_since_seconds` and `nan_proxy_metrics_state_write_failures_total`; the installer defaults `~/.local/state/nan-proxy/metrics.json` (`7388da4`).
- **bench: bounded soak mode** — `--soak --soak-minutes` (1..720 hard cap) runs continuous low-concurrency load split into 60 s windows, each with p50/p95/p99, response/successful rps, error rate and status counts, plus a documented first-vs-last degradation trend flag; every existing hard constraint and exit status is preserved (`da89791`).
- **rate-limiter: injectable monotonic clock** — the core reads every timing decision through `MonoClock`: `SystemClock` stays the default (byte-identical behavior) and `clock::test_clock::FakeClock` makes window slides, TTL reclamation and idle eviction deterministic and sleep-free; `RateLimiter::new_with_clock` / `KeyedRateLimiter::try_new_with_clock` are additive constructors and the clock never travels through `Config` (`8079ba9`).

### Fixed

- **Queued requests after an RPM change** — If a new or reduced rate limit cannot fit a waiting request, it now returns `CostTooLarge` without spending budget or waiting for the lease to expire. Requests that still fit keep their place (`712751b`).
- **Reserved capacity** — The admission probe now reports `Busy` when the remaining slots are reserved for other classes, matching the actual admission decision (`712751b`).
- **NaN rolling rate limit** — A credential could spend nearly twice its budget in a minute. Each rolling 60-second window now admits at most `requestsPerMinute`, with bounded memory and unchanged queueing, concurrency and refusal shapes (`d5db708`).
- **nan: exact rate-admission refund and metrics-state env** — AllowID/RefundID refund the admission the request actually took (prune before splice), so out-of-order refunds cannot delete a live admission and over-admit; the installer only defaults `NAN_PROXY_METRICS_STATE` when it is truly unset, so a set-but-empty value travels verbatim (`bb33b3c`).
- **nan: non-regular metrics-state path refused at startup** — startup stats the configured path and refuses an existing directory or any other non-regular target, degrading to per-process counters with the single documented warning instead of a pump that fails and warns every 5 s (`9435aa4`).
- **nan: one answered-status policy** — `writeUpstreamFailureError` derives its status and code from `relayAnsweredStatus` (one classification site); `Config.Usage` normalizes unset and typed-nil to a no-op log through a single accessor so `main.go` needs no per-site guard (`9349839`).
- **nan: departures and invalid UTF-8 counted only when real** — the SSE watcher confirms terminal delivery on a successful write, so a failed write before delivery is a real departure; the UTF-8 validator scans only bytes the client accepted, so undelivered bytes never count, mark or warn (`a07e0f1`).
- **bench: soak hardening from native review** — `error_rate` divides by known outcomes only (deadline overruns excluded from the denominator, still recorded separately); the trend reads `error_rate` with explicit None handling; the trend verdict is recomputed and persisted after the loop on every exit path; SIGINT/SIGTERM stop a soak gracefully with partial results; handler wiring is proven by a mutation-verified test (`853eb95`, `790dc04`, `fa768fe`).

- **nan: usage records omit what is unknown** — a client-departure record omits `status` instead of inventing a phantom 200 (the contract's null semantics: a required key genuinely unknown is omitted, never invented), and an upstream-failure record keeps the admission-time model instead of an empty one; `status` leaves the schema's required keys (`a033405`).
- **nan: structured failure log lines** — every relay-authored failure logs one key=value line with request_id, model, caller, path, status, cause, attempts and duration_ms, and `nan_proxy_stream_client_left_total` moves only when the client leaves before the terminal completion signal (`8f36d15`).
- **nan: escaped failure log values** — the failure-line serializer percent-encodes every field byte outside the token set, so a model or path carrying whitespace or control characters can neither split a record nor forge a token; benign pinned values stay byte-identical (`1abe425`).
- **nan: invalid-UTF-8 responses flagged** — a streaming-safe validator forwards every byte unchanged and carries at most a partial rune tail; an invalid body counts once in `nan_proxy_response_invalid_utf8_total`, marks `response_invalid_utf8` on the usage record and emits one correlated warning (`8f98084`).
- **nan: usage-log failures counted, not swallowed** — a failed usage write moves `nan_proxy_usage_write_failures_total` and logs one correlated warning per failed record; an absorbed rotation failure moves `nan_proxy_usage_rotation_failures_total` and warns once, not per request (`7863f6d`).
- **nan-installer: atomic binary swap** — the candidate and the backup are staged beside the served binary with mktemp and swapped with a single rename, so a concurrent exec always sees the old or the new complete binary and an interrupted install leaves the old one in place (`008cf6f`).
- **nan-installer: rollback restores via direct rename** — the `.prev` backup binary, plist and limits are restored with a same-directory rename instead of an install copy: atomic, no data copy, zero extra disk space, so rollback survives disk pressure (`f1a9835`, `f952990`).
- **nan-installer: check-install hygiene** — the installer passes all 98 check-install checks: the help text no longer matches the source-line regex, every write statement targets a documented destination, and the served binary is never written in place (`46fe8d4`).
- **omlx: failure rows in the request log** — dead-upstream transport failures (proxy-answered 502), admission refusals (503) and the retry re-acquire-failure 502 each append one usage/v1 row in the existing shape, and the log now keeps the last parseable usage block instead of the first, matching nan (`040f4da`).
- **nan: TTL reclaim cancels the in-flight upstream request** — a lease TTL-reclaimed while its upstream request is still in flight now cancels that request through the per-generation abort handle, so reclaim frees real execution and not just logical capacity; a reclaimed generation can never cancel a later lease that reused the slot, and the independent bounds (response-header wait, request timeout, stream idle watchdog, client-disconnect cancellation) stay intact (`b73a99a`).
- **gate: pre-existing fmt/clippy/gofmt failures fixed** — the omlx serve-test formatting and one clippy lint, and gofmt on three untouched nan files, were repaired so `scripts/check.sh` passes end to end (`2b45732`).

### Docs

- **Provider setup** — The [README](README.md) and provider guides now distinguish live counters from request history and explain signature requirements, reinstall settings and input billing for NaN decisions (`099ab3a`).
- **nan: rolling-window gate documented** — the rolling-window rate gate and the concurrency headroom recommendation are documented for operators (`72ef84e`).
- **READMEs simplified and decorated** — the root README is rebuilt as a scannable front door (TOC, components table, port table, docs map), the component READMEs get consistent TOCs, the gitignored local-only citations are dropped and two LICENSE links now point at the tracked LICENSE.md (`8867766`).
- **usage schema description** — the local-only `docs/provider-contract.md` citation is dropped from the schema's top-level `description`; the `status` null rule is unchanged (`1cc4ce8`).
- **README maturity labels** — production-proven versus experimental labeling of the components plus the clock-API note (`9ad3b2f`).

### Tests

- **Soak write failures** — A deterministic clock keeps the simulated disk error on the third incremental write even on slow runners. The test also checks that the saved trend reflects the final windows (`60f05f5`).
- **Release checks** — Fixed a Clippy warning in the parity fixture loader and applied Rust formatting to the signature policy. Both proxy tests now describe their identical unsigned requests accurately (`548634f`, `4fb468a`).
- **bench soak coverage** — 37 tests across the soak mode and its hardening (suite 77 → 114), including the mutation-verified handler-wiring proof, the mid-window skipped accounting and the known-outcome error-rate pins (`da89791`..`fa768fe`).
- **nan failure-path coverage** — six client-departure and model-fallback tests through the public relay path (`a033405`), the failure-log suite and its escaping cases (`8f36d15`, `1abe425`), and the invalid-UTF-8 and usage-failure suites (`8f98084`, `7863f6d`).
- **omlx request-log coverage** — eight tests through the public route path, with the full suite green at 289 + 32 (`040f4da`).
- **installer safety-property checks** — `check_no_live_copy` now proves the real property: in-place writes onto a served binary still fail, and a rename passes only when proven same-directory, with unproven and cross-device variants observed failing (`008cf6f`, `f1a9835`).
- **rate-limiter: poisoned-lock recovery** — poisoning the pool, window and semaphore locks and asserting recovery through the `into_inner` paths, proven load-bearing by mutation probe (`8079ba9`).
- **nan: kill-during-write recovery** — SIGKILL mid-write against the persisted metrics-state and budget files, asserting safe recovery on restart; the atomic temp+rename design is pinned by the tests (`7b3bace`).
- **cross-language admission parity** — `contracts/admission-parity-v1.json` golden vectors (window-edge admission, FIFO expiry order, retry-after reporting, RPM window, plus Rust-only slot/TTL scenarios) consumed by `rate-limiter-adapter/tests/admission_parity_tests.rs` and `providers/nan/internal/ratelimit/admission_parity_test.go`; neither stack hardcodes vectors (`61e1b52`).

---

## [0.4.0] - 2026-12-24

The jev-audit-hardening wave and the per-model limits wave: admission leases become a real transaction with a bounded wait, the wrapper executes the active runtime profile end to end, the portable Python suites join the CI gate, the omlx proxy now observes the local reranker end to end, and local installs declare their own per-model pools and queue rate overflow instead of refusing it.

> **Highlight** — admission leases are now serialized: the read-check-write cycle runs under an exclusive flock with a bounded wait that refuses instead of blocking forever, and each lease's TTL is derived from its run bound, so a lease is never stale while its owner pid is alive and within bound.

### Added

- **serialized admission leases** — the read-check-write lease cycle in acquire()/release() now runs under an exclusive flock on `<state>.lock`; TTL is derived from the run bound (`timeout_s + 60 s` grace), so a lease is never stale while its owner pid is alive and within its bound.
- **bounded admission lock wait** — a state lock held elsewhere beyond `LOCK_WAIT_S` (10 s) refuses with `AdmissionRefused(reason="lock_timeout")` on the exit-5 refusal-receipt path instead of blocking indefinitely; the runtime is never started.
- **profile launch contract** — `RuntimeProfile` declares `runtime_cli`/`model_dir`; `launch_contract()` resolves declared-or-pins at call time and the wrapper executes the active profile, never pins directly; the default profile's command stays byte-identical.
- **per-lease TTL observability** — `admission.status()` reports live leases with their effective `ttl_s` additively; the existing `cap`/`active`/`refused_total` keys are unchanged.
- **python suites gated in CI** — `check.sh` gains a python component (rust|go|python|all): the stdlib-only jev-audio unittest and bench suites run in full mode behind `JAI_ALLOW_HEAVY_CHECKS=1`, fast mode runs a compileall smoke, and SHA-pinned `setup-python` joins the fast and full CI jobs; MLX/runtime-bound tests stay double-gated and never run on ubuntu CI.
- **rerank e2e probe** — the e2e full profile probes `POST /v1/rerank` end to end (HTTP 200, non-empty ordered `relevance_score`), picking the model with the same rerank needle as `capabilities`; `quick` stays byte-identical and the exit-code contract is unchanged.
- **rerank capability visibility** — `capabilities` reports a `rerank` entry with the same `{supported, model}` shape as embeddings/vision/audio, and `doctor` gains a rerank check (ok when a reranker is listed, warn when none); additive only, no server mutation.

### Changed

- **receipt checkpoint follows the active profile** — `build_receipt` resolves the model dir through `profiles.launch_contract()` instead of `pins.MODEL_DIR` directly (the default profile keeps the pins path), and checkpoint `part1_bytes`/`size_ok` are measured from the same active-profile source; `model_identity` is untouched.

### Fixed

- **contention-only lock retry** — `_state_lock` retries only lock contention and re-raises other OSErrors with their real cause; `release()` is best-effort and swallows the typed lock timeout; the refusal message is single-sourced via `str(e)`. Closes 5 advisories of review-a75def1bcd71ddf4.

### Docs

- **admission/profile docs reconciled** — one normative staleness rule in `acquire()`, advisory-flock semantics documented, docstring drift removed, and the `check.sh` `run_python` comment matched to code.
- **unified change-context refs** — code comments across the wave use one resolvable reference form (bare commit SHAs) instead of audit tokens.

### Per-model limits and rate queueing (omlx + nan)

> **Highlight** — dedicated rerank and embeddings models get their own configured limiter pool in the omlx proxy, the local install templates that shape from the first run, and the nan relay parks rate-limited callers in its existing bounded admission queue instead of refusing them instantly.

#### Added

- **per-model limits in the config layer** — `Limits.models` (`BTreeMap<String, ModelLimits>`) with `max_concurrent`, `max_requests_per_minute`, `max_tokens_per_minute` and `max_waiters`, merged per model and per key, with an explicit `null` keeping the inherited value; new API `model_ids()`, `limits_for_model()`, `try_adapter_config_for_model()` leaves `try_adapter_config()` unchanged for the default pool.
- **per-model limiter pools in serve** — each configured model resolves to its own `RateLimiter` and token budget; `/stats` gains an additive `models` object and `/admin/limits` (+ `/reset`) accepts an optional `model`; `X-Omlx-Limiter-In-Use` carries the resolved pool's live `max`. Adaptive governing stays on the default pool only.
- **install template for per-model pools** — `init-config.sh` emits `limits.max_concurrent` mirroring the server's `scheduler.max_concurrent_requests` and one `{"max_concurrent": 2, "max_requests_per_minute": 120}` entry per detected rerank/embeddings model; with neither present the config stays byte-identical to a template without `limits`.
- **rate-limited requests park in nan's bounded queue** — rate and concurrency share one admission queue (`queueWaitMs`, `maxQueued`); a rate-blocked caller waits for a refill timer and consumes neither a rate token nor a concurrency slot until both bounds are satisfiable. Queue-full, wait expiry, client departure and stated zeros (`queueWaitMs: 0` or `maxQueued: 0`) keep `429 rate_limit_exceeded` + honest `Retry-After`; `nan_proxy_queued_total` counts rate waiters, `nan_proxy_rejected_rate_total` moves only on real refusals, and `queue_wait_ms` records the wait.

#### Fixed

- **explicit-null model limit resets and exclusive pool headers** — per-model `null` resets honor the inherited value and `X-Omlx-Limiter-In-Use` reports the resolved pool's `in_use` numerator (`85b0227`).
- **malformed scheduler value in init-config** — a non-object `scheduler` no longer crashes the template; the heuristic and the 2/120 bounds are documented inline and the README states the scheduler precondition for the byte-identical no-limits shape (`c48d55c`).
- **mixed-None AdmissionRefused messages** — keep the known value when one side of the message is `None` (`95bd285`).

#### Docs

- **nan 60 RPM scope** — the observed upstream bound (60 RPM / 7 concurrent) is per API key (`cred:<fingerprint>`), never a global ceiling; headerless callers use `ip:<address>`, and unstated dimensions, unproxied 404 paths, `/healthz` and `/metrics` never spend it. Local `limits.json` sets `maxConcurrent: 7` so overflow parks at the relay instead of the upstream answering 429. README, omlx-provider-master, nan-master and limits-contract updated alongside the code.

#### Tests

- **per-model and rate-queue coverage** — Rust unit/integration tests for `limits.models`, serve pools and `/admin/limits`; three bash tests pin the init-config template, no-dedicated-models byte identity and independent sub-key gating (41 passed, 0 failed); six Go tests in `internal/relay/rate_queue_test.go` pin queue admission on refill, honest expiry refusal, instant refusal with `queueWaitMs: 0`, queue-full refusal, cancellation with no token spent and combined rate/concurrency bounds (`go test ./...` green).

### Tests

- **derived lease TTL invariant** — `DEFAULT_LEASE_TTL_S` is asserted equal to the default profile bound + `LEASE_GRACE_S` and to 180.0, so profile drift that changes admission lease lifetime fails a test (closes advisory R3-TTL-DRIFT-UNPROVED).
- **launch and race coverage** — launch PRESERVE tests assert the full argv including the spawned executable; a 6-process barrier race vs cap 1, the retry-then-succeed lock branch, and WIN/REFUSED/OTHER race classification are pinned so infrastructure faults are not misreported as cap violations.

---

## [0.3.0] - 2026-12-22

The jev-audio infrastructure release: admission, observability and a shared run-record envelope for the first non-HTTP local execution, plus a runtime-profile layer that makes the wrapper runtime-agnostic without touching the core.

> **Highlight** — jev-audio became the first non-HTTP local execution under JAI's shared admission discipline: a durable concurrency cap that refuses before the runtime is contacted, observable through doctor/capabilities, with a runtime-profile layer (--profile / JEV_AUDIO_PROFILE) that lets new runtimes join without modifying the core.

### Added

- **local admission cap** — a durable lease state outside the repo with a conservative default cap (1, `--max-concurrent` / `JEV_AUDIO_MAX_CONCURRENT`), refusal before the runtime is contacted (exit 5 with an `admission` receipt field), and lazy stale-lease reclaim by pid/TTL.
- **admission observability** — `doctor` and `capabilities` carry an additive `admission: {cap, active, refused_total}` block with a durable refusal counter.
- **shared run-record envelope** — receipts carry `provider_kind: "one-shot-cli"` and the engine-scoped `model_identity` (`jev-audio+<repo>@<sha>`, never the bare model id) on success and refusal receipts, per the ADR 0002 envelope.
- **runtime profile layer** — `RuntimeProfile` declares runtime/checkpoint identity and format requirements; the core reads the active profile (`--profile` > `JEV_AUDIO_PROFILE` > default); a test-only fixture profile proves new runtimes join without modifying the core.

### Docs

- **boundary stated everywhere** — admission and profiles are resource/operator decisions only: they never select, substitute or rewrite the model (ADR 0003), documented in both READMEs, provider-contract §7 and the jev-audio-master skill.

### Tests

- **suite 75 → 136** — admission (11), envelope (3), observability (11), profile layer (16), profile-driven validation (14) and second-profile proof (7) cases, with default-profile byte-identity pinned.

## [0.2.3] - 2026-12-22

The single formatting fix after 0.2.2: the omlx serve-proxy test tuples are reformatted so the local fast gate passes end to end. No behavior changed.

> **Highlight** — `cargo fmt` compliance restored in the omlx test suite: the two limits-env test tuples are reformatted; the fast gate (fmt, clippy, build, gofmt, vet) now passes end to end.

### Tests

- **serve_proxy test formatting** — the two limits-env tuples in `providers/omlx/tests/serve_proxy.rs` are reformatted to rustfmt style; no test logic, assertion or fixture changed.

## [0.2.2] - 2026-12-22

The documentation pass after 0.2.1: the product identity is stated for the first time, and one stale config-table default is corrected. No code changed.

> **Highlight** — JAI's identity is declared: a unified control and protection layer for local AI inference, independent of the underlying model and runtime (ADR 0004); the anti-router boundary (ADR 0003) and the provider-kind taxonomy (ADR 0002) are unchanged.

### Docs

- **product identity (ADR 0004)** — the README now states JAI as a unified control-and-protection layer for local AI inference; the semantic dictionary gains entry 11 (`JAI` — product identity, never a binary); Jev is positioned as an adapter of a specialized execution engine evolving toward runtime-agnosticism; loop-guard is recorded as the cross-cutting protection mechanism, configurable and transparent.
- **omlx serve config table** — the retry default shown in the serve config table is corrected to the shipped off-by-default behavior, so the docs match what 0.2.1 actually ships.

## [0.2.1] - 2026-12-22

The consolidation pass after the external 0.2.0 review: the risky default became a safe one, the load harness stopped overstating its throughput, and every package now declares the license the repository actually ships.

> **Highlight** — omlx serve retries are off by default: a retry can re-execute a generation the provider may already have run, so re-enabling it is now an explicit opt-in gated on a valid Idempotency-Key.

### Changed

- **omlx: retries off by default** — `serve.retry.enabled` now defaults to false; the retry mechanism is unchanged (still gated on a syntactically valid Idempotency-Key and only before the first upstream byte), and an end-to-end test pins the off-by-default path.
- **bench: honest rate metrics** — the ambiguous `throughput_rps` (which counted 429 and 5xx answers as work) is split into `response_rps` (all HTTP responses per second) and `successful_rps` (2xx only) in both `bench/load_bench.py` and the sibling harness `scripts/bench-load.py`; no-retry behavior, provenance, atomic writes and exit codes are unchanged.
- **license: manifests aligned with MITNC-1.0** — rate-limiter-adapter, loop-guard and omlx-client now declare `license-file` pointing at the root LICENSE.md instead of a plain MIT that misdeclared the NO CLAUDE restriction; the stale plain-MIT `providers/omlx/LICENSE` is removed and the README states per-component licensing.
- **jev-audio: sibling boundary documented** — the wrapper is declared a non-core sibling backend: the gateway core never depends on it, local installations activate it through configuration only, and its weights stay CC BY-NC-SA 4.0 (personal / non-commercial use).

### Fixed

- **publish-check: license path contract** — the required-license check states its crate-relative contract explicitly (resolved after the script changes into the crate directory, so it is independent of the caller's working directory) while keeping its observable output unchanged; verified from three working directories.

---

## [0.2.0] - 2026-12-22

The December minor: two new components — the provisional Jev audio-decision provider wrapper and the reproducible load harness for the real providers — plus the hardening passes that followed them and the omlx test port allocator.

> **Highlight** — the load harness became the reproducible instrument of the stack: named profiles, hard caps, host facts and provenance on every results document, hardened by two follow-up passes and measured against the real provider endpoints.

### Added

- **jev-audio provider** — a provisional one-shot audio-decision wrapper (`providers/jev-audio/`): audio in, typed decision out (`choice` / `noul` / `score`) over the pinned Jev-Tiny MLX runtime; `decide` / `doctor` / `capabilities` and a per-run JSON receipt; never a server. Weights CC BY-NC-SA 4.0, code MIT — personal / non-commercial use only.
- **bench: reproducible load harness** — `bench/load_bench.py`, stdlib only: drives the real provider endpoints with named profiles (low / mid / high), reports p50/p95/p99 and throughput, and writes JSON results with host facts and a provenance field under hard caps (concurrency ≤ 8, 60 s deadline per profile, ≤ 1000 requests per level); never starts a server, never retries, never records a credential value.

### Changed

- **jev-audio hygiene** — shared tokenizers pin check, public doctor helpers, a broader receipt guard, and `--timeout` validated finite.

### Fixed

- **jev-audio: bounded runtime** — `--timeout` bounds the runtime child (a hung runtime is killed and the wrapper exits 4); receipt writes are guarded so stdout never loses the decision, and malformed runtime output is recorded in the receipt.
- **jev-audio: strict validation** — finite score values, a minimum of 2 score levels, and a platform-aware `ru_maxrss` divisor.
- **jev-audio: process-group timeout kill** — a timed-out runtime is killed as a whole process group (SIGTERM, 2 s grace, SIGKILL; POSIX-gated) so spawned descendants cannot survive, and pipe descriptors are closed when the drain fails; the receipt and exit-4 behavior are unchanged.
- **bench: failure semantics** — exit 4 on total failure, healthz error detail in the not-measured record, no header echo, guarded writes, and a 1000-request cap per level.
- **bench: provenance and attribution** — a provenance field on every results document, unique result filenames, per-field host facts, `deadline_overrun` attribution, a stub `fail_after` hook, and always-run CLI contract tests.
- **bench: hardening** — guarded host facts, atomic incremental writes with stop-on-write-failure, provenance on both write paths, a byte-bound truncation marker, totals recomputation, and an https-safe endpoint slug.
- **bench: follow-up hardening** — the eight documented advisories closed: host facts sampled once per run, non-OSError write failures classified and reported (exit 2), fsync of the file before rename and of the directory after, temp files registered and swept at exit, a hermetic port probe, guarded health-close and summary keys; the requests-per-level cap refusal states the cap and how to change it (no override: an override would reintroduce the unbounded queue the cap prevents).
- **bench: honest durability reporting** — a directory-fsync failure after a successful rename is reported as a distinct stderr durability warning instead of a false write failure; real write failures keep the same exit-code contract.

### Tests

- **omlx proxy test ports** — allocated via an atomic counter instead of the racy `free_port()` probe.
- **bench CLI contract** — the CLI contract tests run on every suite run.
- **bench and jev-audio suites** — 74 and 75 tests: the new cases pin the follow-up behaviors (durability warning, process-group kill, pipe close) and PRESERVE cases pin the unchanged behavior.

## [0.1.0] - 2026-12-20

Everything merged since the repository began on 2026-11-29: the rate-limiter core, the two provider proxies, loop guard, shared telemetry and capability surfaces, plus the tools, scripts, docs, tests and benchmarks that went with them.

> **Highlight** — the rate-limiter core grew from a slot semaphore into a full admission-control layer: keyed per-caller limiters, priority classes with reserved shares, a weighted RPM window and a sample-driven adaptive concurrency limit, consumed by both proxies.

### Added

- **Concurrency adapter with TTL reclamation** — a slot-based semaphore in pure std that tracks every slot so hung requests get recycled; the foundation both providers build on.
- **RPM sliding window** — an exact requests-per-minute budget composed into acquire: a request needs free capacity and rate budget; zero-limit configs surface an error instead of parking forever.
- **Bounded waiter queue** — callers wait in a bounded queue and shed early with AcquireError instead of piling up.
- **Admission metrics in Stats** — grant, shed, timeout and wait counters, so enforcement is observable without a metrics dependency.
- **Shadow mode, kill switch and enforce fraction** — limits can be observed before they enforce and switched off at runtime.
- **Weighted cost per request** — the RPM window charges each request its declared cost, not a flat one.
- **Admission probe and standard rate-limit headers** — callers can probe admission and read standard headers back.
- **Keyed limiter** — per-caller limiters with bounded state and idle eviction, so many callers stay cheap.
- **Priority classes** — reserved concurrency shares keep priority work moving when the pool is full.
- **Runtime limit setters** — limits change additively while the proxies run.
- **Adaptive concurrency limit (R9)** — a sample-driven estimator that tunes the concurrency limit to observed latency.
- **omlx: cumulative token totals** — /stats reports cumulative token totals.
- **omlx: bounded adaptive overload controller** — opt-in AIMD adaptation over bounded pressure signals (GPU, VRAM, queue depth) that floors limits under extreme pressure; byte-identical when disabled.
- **omlx: loopback admin endpoints** — live control of limits over loopback-only endpoints.
- **omlx: priority field carried** — a client-supplied priority field is carried through, inert for now.
- **omlx: durable usage/v1 request log** — one record per request on disk by default, capped and rotated.
- **omlx: bounded upstream retries** — upstream 5XX and transport failures retried with capped exponential backoff, only before the first upstream byte, aborting on client disconnect.
- **NaN relay: gate-driven metering** — reads the platform's rendered gate artifact and refuses to guess: unknown schema, duplicate upstream or a declared-only gate stops startup.
- **NaN relay: streaming surface** — forwards /v1/models, chat completions and embeddings byte for byte, streamed as it arrives; over-budget requests get an OpenAI-shaped 429 with an honest Retry-After.
- **NaN relay: caller token bucket** — per-key continuous-refill metering with an injectable clock; an empty limit stays empty, never a substituted default.
- **NaN relay: image spend budget** — image routes served behind a persistent monthly/daily budget that survives restart; unrecordable state refuses instead of serving blind.
- **NaN relay: operations contract** — a stable binary path and start script that refuses to start when the artifact is missing rather than inventing limits.
- **NaN: loopback-only by default** — a non-loopback listen address stops the process unless explicitly opted in; health and metrics answer loopback clients only.
- **NaN: API key resolution** — a helper script resolves the key in repo and installed layouts; the local key file is gitignored.
- **NaN: richer usage records** — request_id, queue_wait_ms, refusal model and optional reasoning_tokens per request.
- **NaN: uniform per-model caps** — model-agnostic per-model concurrency caps counted as caps, not reservations.
- **NaN: safe reinstalls** — canary-verified reinstalls that roll back a failed restart.
- **loop-guard** — a zero-dependency detection crate (repeat signature, burn rate, no progress) with observe/inject/stop actions, wired additively into omlx and mirrored natively in Go for nan under one wire contract.
- **gateway: common telemetry names** — one documented metric set (requests_total, requests_failed_total, requests_rejected_total) exposed through both proxies' existing surfaces.
- **gateway: capability probes** — an omlx capabilities subcommand and a loopback-only /capabilities endpoint on nan report what each provider can serve.
- **GPUI dashboard** — a native control panel polling /stats and driving admin endpoints, settings-driven and embeddable; later withdrawn by owner decision, the APIs remain the consumption surface.
- **smart-retrieval** — provider-agnostic semantic retrieval over candidate lists with measured evidence and a zero-dependency keyword fallback; later moved out to a sibling repo with full history.
- **smart-retrieval: find_related** — resolves the observation and candidate pool from Engram, so the tool discovers semantic neighbours instead of returning empty, and records why a call returned nothing.
- **smart-retrieval: telemetry** — opt-in per-request usage telemetry with test-call separation, a single rotation, per-tool breakdown and a maintenance tool.
- **smart-retrieval: endpoint split** — embed and rerank endpoints resolved per capability and exposed through plugin settings, with a measurable cap on embedded text and the query-side instruction the embedder expects.
- **smart-retrieval: caches** — content-hash embedding cache kept on disk across processes, rerank scores cached keyed by everything that can change them, and per-query records persisted so paired tests are possible.
- **scripts: model-registry view** — a read-only view across omlx and nan.
- **CI** — the local gate runs on every push and pull request, actions pinned to SHAs with least-privilege permissions, and the Go suite runs under the race detector.

### Changed

- **Monorepo consolidation** — omlx-client moved in as the single OMLX component, nan-proxy moved in as the single NaN component, and smart-retrieval was added by subtree then moved out to a sibling repo; providers/ restructured so each provider holds one real component.
- **Thin omlx plugin retired** — omlx-client's serve proxy enforces the rate limiter directly via a path dependency; the duplicate crate was removed.
- **Initial Rust nan provider superseded** — the early OpenAI-compatible Rust nan provider was retired in favour of the Go relay, which is the single NaN component.
- **Hardening squash** — slot lifecycle, generation checks, fair ticket-order admission, a bounded acquire path and deterministic hardening tests across the modules, wired into Gentle Shell.
- **Config surfaces swept** — hard-coded serve mechanics and adaptive tunables moved into named config keys with refusal of invalid values; defaults byte-identical to the old literals.
- **Admin routes single source of truth** — nan's adminRoutes table drives both registration and guarding, so a route cannot drift unguarded.
- **Caller-owned inference parameters** — the proxy keeps caller-supplied inference parameters caller-owned.
- **serve.rs split** — serve.rs divided into responsibility modules.
- **Upstream retry defaults** — nan retries shipped enabled, then default off by owner decision; omlx retries default on under a bounded policy.
- **Usage logging default on** — nan logs usage by default and refuses empty-limit rate gates; omlx's usage log is durable by default.
- **Performance** — O(1) window weight sums, a waiter queue without O(n) per-operation cost, one request-body parse per request, and embeddings kept on disk so fresh processes stop re-embedding.
- **Dashboard withdrawn** — the gateway-dashboard crate was removed by owner decision; GET /stats and the loopback admin endpoints remain the consumption surface.
- **License** — MIT replaced by MIT + NO CLAUDE License (MITNC-1.0).
- **Toolchain and dependencies** — nan requires the patched Go 1.26.12 toolchain; serde_json patched to 1.0.157.
- **Lint hygiene** — clippy, rustfmt and cargo fmt satisfied across the crates and the Go relay.
- **Chores** — machine-local paths scrubbed, .DS_Store and local design records ignored, package metadata completed.

### Fixed

- **NaN relay: base path joining** — the upstream base path is joined instead of doubled.
- **NaN relay: no self-loop** — forwarding uses the artifact's real upstream address, never the relay's own listener.
- **NaN: model caps and aliases** — strict cap for unlisted models, alias normalization, empty-limit gates refused and guarded reloads.
- **NaN: usage log durability** — the log stays writable across a failed rotation, the cap is enforced, rotations are counted correctly, and upstream_error is marked on every forwarded error status.
- **NaN: bounded waits** — the upstream header wait is bounded so a hung upstream frees its slot; in-flight buckets are counted regardless of cap and the empty-name bucket leak is stopped.
- **NaN: installer hardening** — live artifact paths accepted as a copy source, validation gaps closed, advisories closed and the unbufferable retry answer pinned.
- **NaN: retries and streams** — dead-upstream failures retried, truncated streams classified, transient failures intercepted before any client byte.
- **NaN: credentials** — api_key redacted in Debug output and control-character keys rejected.
- **NaN: slot waiting** — a full pool waits for a concurrency slot instead of refusing at once.
- **omlx: stats and health** — portable sampler resolution, /stats health fields, live limits with a backpressure header, and microsecond timestamps in the request log.
- **omlx: bounded resources** — admission waits, per-request body memory, client writes, the inbound header wait (dedicated 60s deadline), inbound body reads and proxy connections (256 default) all bounded; explicit null max_connections treated as unset.
- **omlx: request log** — capped, per-chunk tail copies dropped, and rotations no longer miscounted (shared with nan).
- **omlx: installer freshness** — the candidate is rebuilt when linked sources change, with freshness widened to every linked file and same-second edits.
- **omlx: client disconnects** — a client disconnect during an upstream wait is noticed, and interrupted streams are logged.
- **omlx: idempotency gate** — upstream retries are gated on a caller idempotency key.
- **rate-limiter: R9 arithmetic** — the adaptive estimator's arithmetic is saturating, and the adaptive limit stays inside the floor under the runtime setter.
- **smart-retrieval: recall and honesty** — Engram candidate terms OR-joined instead of whole-phrase LIKE, automatic keyword fallback marked degraded, empty results record why, and no invented provider failure for an explainable empty.
- **smart-retrieval: settings** — credentials refused by name shape rather than substring, the apikey spelling gap closed, and booleans refused where numbers belong.
- **dashboard: live limits** — read live limits from /stats (crate later withdrawn).
- **CI** — the repository is checked out before the local setup action.
- **bench** — the first throttle ends the run.

### Docs

- **READMEs** — given one shape for a public repository, simplified module readmes, dependency classes separated, feature summary and defaults clarified, cargo install channel and component split documented, strict serve-key count disambiguated, and tracked markdown synced with the delivered state.
- **Skills** — rate-limiter-master, nan-master and jai-inference-gateway added; omlx-provider-master moved into the monorepo; the telemetry-review skill versioned, relocated, credited and installed from skills/; smart-retrieval dropped from the layout doc after its move out; install instructions pointed at the renamed dir.
- **ODD records** — final-state review approval and advisories recorded, final hardening approval recorded and the feature closed, phantom branch corrected and the proxy removal recorded.
- **omlx docs** — adaptive loop blocking guarantee corrected, sampler_bin aligned with portable resolution, and the removed qwen cap dropped from the Pi adapter README.
- **References** — security, install and limiter references brought in line with the code; CI and omlx docs made truthful.
- **Research** — notes on retrieval practice with sources and their strength.
- **Bench docs** — the first local-vs-remote embedding A/B recorded, measurements published rather than machine config, throughput measured with the argument against the pipeline, the query instruction measured end to end, numbers put where the eye lands, and the bench-load row pointed at the tracked script.
- **Contract docs** — the tier and degradation contract corrected in the README, and the license section pointed at LICENSE.md.

### Tests

- **usage/v1 contract** — pinned with a schema both emitters validate.
- **loop-guard contract** — the Go mirror tripwire derived from a shared fixture.
- **omlx harness** — the interrupted-stream wait fails only after a generous deadline, proxy startup retries on the free-port bind race, zombie_processes scoped, and proxy children reaped unconditionally via ProxyGuard.
- **nan harness** — credential-only identity pinned for the per-caller budget, the reinstall-safety harness made deterministic, the stress harness measures true per-model peaks and orders wave outcomes, and the retries-default test is hermetic with the passthrough body asserted.
- **smart-retrieval harness** — an agentic end-to-end check drives the real tools, the embedding payload is pinned to what a local server actually returns, tools tests run on the suite, the test harness stops writing state and spending quota, and benches use a fixture port that means nothing outside the machine.

### Benchmarks

- **Embedding A/B** — two embedding endpoints measured in one run, with repeated runs aggregated into a median and a spread.
- **Request budget** — a cost stated before it is spent, and the first throttle ends the run.
- **Load harness** — a reproducible load harness with a recorded baseline.
- **Telemetry analyzer** — observed-behavior analysis over the two durable installation logs (omlx usage/v1 and nan per-request usage), Python stdlib only, no network.

*Format inspired by Keep a Changelog and Semantic Versioning.*