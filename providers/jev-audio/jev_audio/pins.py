"""Pins verified on host by the T1 spike (odd/jev-spike/SPIKE-REPORT.md,
2026-12-21). A change here is a pin change: re-verify against the host and
the HF/Git origins before editing.
"""
from pathlib import Path

# Checkpoint (weights): CC BY-NC-SA 4.0 — personal / non-commercial use only.
CHECKPOINT_REPO = "vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit"
CHECKPOINT_SHA = "d53cf1052bee6a17e89ce4090b1667190d2c1a39"
CHECKPOINT_PART1 = "part-00001.safetensors"
CHECKPOINT_PART1_BYTES = 1_387_959_667

# Runtime (code): MIT. One-shot CLI/library, not a server.
RUNTIME_PACKAGE = "mlx-qwen-audio-jev"
RUNTIME_VERSION = "0.1.0"
RUNTIME_SHA = "68db967fc0b1d2dd644d39e7ae3d0fcf273dc166"

# Mandatory dependency pin: tokenizers 1.x breaks model loading (S5).
TOKENIZERS_PIN = ">=0.20.0,<1.0"

VENV_DIR = Path.home() / ".local/share/jev-audio-decision/venv"
MODEL_DIR = Path.home() / ".local/share/jev-audio-decision/model"
RUNTIME_CLI = VENV_DIR / "bin" / RUNTIME_PACKAGE


def site_packages() -> Path:
    """The venv's site-packages dir (python version discovered, not pinned)."""
    lib = VENV_DIR / "lib"
    for d in sorted(lib.glob("python3.*")):
        sp = d / "site-packages"
        if sp.is_dir():
            return sp
    return lib / "python3" / "site-packages"