"""jev-audio: provisional one-shot wrapper for the Jev audio-decision engine.

Wraps the pinned third-party MLX runtime `vanch007/mlx-qwen-audio-jev` and the
pinned checkpoint `vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit` behind a
one-shot `decide` CLI plus read-only `doctor`/`capabilities` views. Never a
server: starts, decides, exits (single-server rule intact).
"""
__version__ = "0.1.0"