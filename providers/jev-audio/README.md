# jev-audio

Provisional one-shot wrapper for the Jev audio-decision engine
(`Qwen-Audio-3.1-Jev-Tiny`): audio in, typed decision out
(`choice` / `noul` / `score`). It wraps the pinned third-party MLX runtime
`vanch007/mlx-qwen-audio-jev` and the pinned checkpoint
`vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit` (HF `d53cf105…`) behind a small
CLI. It is **never a server**: it starts, decides, exits — the single-server
rule is untouched.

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
bad input exits 2 before any model load. A runtime failure propagates its
exit status and is still recorded in the receipt.

## Receipt

`--receipt PATH` writes the per-run JSON receipt: checkpoint sha, runtime
sha (verified against the venv's `direct_url.json`), input provenance
(sha256), schema, decision, exit status, measured latency and peak RSS from
this wrapper's own run, plus the standing caveats. Without `--receipt` the
receipt goes to stderr; stdout is always the decision JSON. Stats do NOT
feed OS_monitor in this unit — the receipt is the contract a future consumer
may read.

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

39 stdlib-unittest cases (the runtime venv provides no pytest). Schema
boundary (choice 2–64), receipt contract, doctor/capabilities read-only,
exit-status propagation, and one real one-shot decide per schema against the
installed pinned runtime.

## Layout

- `jev_audio/pins.py` — the pins; a change here is a pin change, re-verify first.
- `jev_audio/schema.py` — request + wav input validation.
- `jev_audio/receipt.py` — receipt builder.
- `jev_audio/doctor.py` — doctor/capabilities (read-only).
- `jev_audio/cli.py` — the CLI.
- `bin/jev-audio` — launcher (uses the pinned venv's python; override with
  `JEV_AUDIO_PYTHON`).