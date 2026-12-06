# omlx proxy rate limiting via adapter

Wire the rate-limiter adapter into the real omlx-client proxy (`serve`), and
retire our thin `providers/omlx` duplicate now that the real client consumes
the adapter directly.

## Specs

- S1: «aunque quedara como esta ahora, estoy seguro que internamente necesita el proxy que ya existe e hicimos» — omlx-client's `serve` proxy needs the adapter's concurrency + RPM control
- S2: user authorization (ask_user_question): «Sí, wire completo» — path dependency + RateLimiter in serve with config in env.json layers
- S3: user authorization: «Retirarlo» — remove providers/omlx from our workspace once the real client uses the adapter
- S4: established pattern: work on branch feat, squash to main at the end (our repo)

## Tasks

- T1, S1–S2, inline (omlx repo): RED tests
  for limits resolution (env > env.json `limits` object > defaults) and for
  the serve 503 path when the limiter never admits; then wire: path dep on
  the adapter, `Limits` in config.rs layered like the rest, `RateLimiter`
  acquired after request-body read and before upstream open (lease RAII
  through forwarding, `/healthz` unthrottled, blocking acquire = backpressure,
  503 only for degenerate config). slot_ttl default 600s = READ_TIMEOUT so a
  live generation never becomes a zombie. Commit: rate-limited proxy.
- T2, S3, inline (our repo, branch feat): remove `providers/omlx` from
  workspace and README (omlx-client is the omlx consumer now; nan is the
  reference plugin). Commit: retire thin omlx plugin.
- T3, S1–S4: full verification both repos (our suite + omlx-client tests),
  squash our feat → main. omlx repo stays on its feature branch (user's call
  to merge; their feat/proxy-auto-compact is also unmerged).

## Log

- L1 (user, verbatim): «no hablaba del rate limitre corem si no de la impl de
  omlx, porque ya tenemos dir organizado para omlx, pero aunque quedara como
  esta ahora, estoy seguro que internamente necesita el proxy que ya existe
  e hicimos»
- L2 (user, authorizations): wire completo del adapter en omlx-client con
  config en env.json; retirar providers/omlx.
- L3 (evidence): omlx repo = <omlx repo>/scripts/omlx_provider, branch
  feat/proxy-auto-compact @ 9fd0282 (serve.rs is a thread-per-connection
  forwarding proxy, no limits today; config.rs layers env > env.json >
  server settings). Path dep from there: <this repo>/rate-limiter-adapter.
- L4 (evidence, T1): omlx repo branch feat/rate-limited-proxy: wire commit
  3845db7 (config Limits + serve lease gate, verified 40/40 in isolated
  worktree). A concurrent live session in that repo collided with this work:
  its commit 68e5283 was orphaned by a reset and restored byte-identical as
  04b5c0a; its in-flight serve.rs edits transiently dropped the wire (live
  tree has it back, 11 refs). History left untouched from here — that
  session owns the live tree.
- L5 (delivery, T2+T3): providers/omlx retired from our workspace (README
  points at omlx-client as the OMLX consumer); squash-merged feat into main.
- L6 (evidence, final-state review): lineage review-c6caeaf655d14912
  APPROVED (risk + readability over 9cc6c27..main), authority burned.
  Advisories logged as later work: R1-001/R2-001 Debug derive on api_key
  (nan config.rs), R1-002 unsanitized Authorization header via format!
  (nan provider.rs:83, CRLF hardening), R1-003/R2-003 undocumented 600s
  timeout_global (provider.rs:38), R2-002 O(N) deadline scan doc
  (semaphore.rs:188).
- L7 (evidence, hardening review): commit 342c305 (api_key Debug redaction
  + control-character key validation) APPROVED, lineage
  review-03cb0ae12a0340b3, authority burned. Advisory R3-001: validation
  allows non-ASCII bytes (0x80-0xFF) in the key — RFC-strict header
  tokenization could reject them; follow-up if the upstream enforces it.
- L8 (evidence, verifier round 2): PARTIAL FAIL caught a real leak —
  NanConfigBuilder still derived Debug with the raw api_key (the public
  builder path). Fixed with the same hand-implemented redacting Debug +
  the verifier's regression test; scratch /tmp/verify-nan.t4Cbzj removed.
  All other verdicts PASS (validate_api_key coverage, test quality,
  no regressions).
- L9 (final): consolidated hardening candidate on main (63a3293) APPROVED
  by lineage review-193043039f059acb, authority burned, zero findings.
  Feature omlx-adapter-wire closed: our repo main @ 63a3293.
- L10 (correction, after the fact): the branch `feat/rate-limited-proxy`
  never survived as a branch — it does not exist locally or on origin, and
  `git branch -a --contains 3845db7` reports only `main`, `origin/main` and
  the docs branch. `3845db7` reached `main`, and the whole proxy was then
  removed on purpose in `5726d38` ("refactor(omlx-client): drop the serve
  proxy and use the server's own port and path"), recorded as ADR 0001
  `scripts/omlx_provider/docs/adr/0001-drop-serve-proxy.md`, status
  accepted. So the adapter's only live consumer is the nan plugin; nothing
  consumes it from the OMLX client today. L4 and T1 above named the branch
  as though it existed — corrected here rather than rewriting the log.
  `.gitmodules` in the workspace root also pinned `branch =
  feat/rate-limited-proxy` for the local_llm submodule; it is `main` now.
  Two defects the removed code carried, recorded so a future revival fixes
  them instead of inheriting them: the lease is reclaimed by a TTL measured
  from acquire while `READ_TIMEOUT` is per syscall, so a live SSE stream
  outlives its slot and upstream concurrency exceeds `max_concurrent`
  (reproduced with `max_concurrent:1, slot_ttl_secs:1`: two concurrent
  streams); and `Limits` defaults to `max_concurrent: 16`, above the
  server's own `scheduler.max_concurrent_requests` of 8, while malformed or
  zero `limits` values are accepted silently.
