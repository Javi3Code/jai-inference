# jev-audio

Provisional one-shot wrapper for the Jev audio-decision engine
(`Qwen-Audio-3.1-Jev-Tiny`): audio in, typed decision out
(`choice` / `noul` / `score`). It wraps the pinned third-party MLX runtime
`vanch007/mlx-qwen-audio-jev` and the pinned checkpoint
`vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit` (HF `d53cf105…`) behind a small
CLI. It is **never a server**: it starts, decides, exits — the single-server
rule is untouched.

**Boundary:** this is a non-core sibling component of the monorepo. The
gateway core never depends on it and never assumes it; a local installation
activates it through a configuration pointer only. It is a one-shot execution
wrapper, not a server or a proxy.

Licence gate (S4): weights CC BY-NC-SA 4.0, code MIT — **personal /
non-commercial use only**. Commercial use stops this provider.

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
```

Input contract: wav, mono, 16 kHz, Int16 PCM. Validation happens locally —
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
failure); **4** runtime timeout (receipt records it); otherwise the runtime's
own exit status propagates. The receipt write is non-fatal: any receipt-write
error (unwritable path, non-serializable receipt, …) warns on stderr and
stdout still carries the decision JSON.

## Receipt

`--receipt PATH` writes the per-run JSON receipt: checkpoint sha, runtime
sha (verified against the venv's `direct_url.json`), input provenance
(sha256), schema, decision, exit status, timeout bound/flag, measured latency
and peak RSS from this wrapper's own run (`peak_memory.ru_maxrss_gib`,
platform-aware: Linux reports `ru_maxrss` in KB, macOS in bytes), plus the
standing caveats. Every
run that reaches the runtime writes a receipt — including failed runs
(runtime error, malformed output, timeout); only local validation failures
(exit 2) write none. Without `--receipt` the receipt goes to stderr; stdout
is always the decision JSON on success, and a receipt-write error never loses
it. Stats do NOT feed OS_monitor in this unit — the receipt is the contract a
future consumer may read.

## Caveats (from the T1 spike, `odd/jev-spike/SPIKE-REPORT.md`)

- `noul` is the speech gate; `choice`/`score` presume speech and are
  **advisory** (choice misclassified 1 of 3 speech samples in the spike).
- `tokenizers <1.0` pin is mandatory (1.x breaks loading).
- `choice` with 64 labels adds ~0.8 GiB peak memory.
- Spike samples were TTS-only; real-world speech untested.

## Tests

```bash
~/.local/share/jev-audio-decision/venv/bin/python -m unittest discover -s tests
```

73 stdlib-unittest cases (the runtime venv provides no pytest). Schema
boundary (choice 2–64, score 2–10), non-finite `--score-values` rejection,
non-finite `--timeout` rejection, receipt contract (including the timeout
section), doctor/capabilities read-only, exit-status propagation, stub-runtime
tests for the timeout bound (including the process-group kill of a spawned
descendant), non-fatal receipt write, malformed-output receipt,
and the public doctor helpers / shared tokenizers pin check (always run), and
one real one-shot decide per schema against the installed pinned runtime.

## Layout

- `jev_audio/pins.py` — the pins; a change here is a pin change, re-verify first.
- `jev_audio/schema.py` — request + wav input validation.
- `jev_audio/receipt.py` — receipt builder.
- `jev_audio/doctor.py` — doctor/capabilities (read-only).
- `jev_audio/cli.py` — the CLI.
- `bin/jev-audio` — launcher (uses the pinned venv's python; override with
  `JEV_AUDIO_PYTHON`).