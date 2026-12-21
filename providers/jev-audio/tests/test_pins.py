"""Pin constants must match the values verified on host by the T1 spike
(odd/jev-spike/SPIKE-REPORT.md, 2026-12-21). A change here is a pin change:
re-verify against the host before editing.
"""
import unittest

from jev_audio import pins


class PinConstants(unittest.TestCase):
    def test_checkpoint_sha(self):
        self.assertEqual(
            pins.CHECKPOINT_SHA,
            "d53cf1052bee6a17e89ce4090b1667190d2c1a39")

    def test_runtime_sha(self):
        self.assertEqual(
            pins.RUNTIME_SHA,
            "68db967fc0b1d2dd644d39e7ae3d0fcf273dc166")

    def test_checkpoint_repo(self):
        self.assertEqual(pins.CHECKPOINT_REPO,
                         "vanch007/Qwen-Audio-3.1-Jev-Tiny-MLX-8bit")

    def test_runtime_package(self):
        self.assertEqual(pins.RUNTIME_PACKAGE, "mlx-qwen-audio-jev")

    def test_tokenizers_pin_is_below_1(self):
        self.assertIn("<1.0", pins.TOKENIZERS_PIN)


if __name__ == "__main__":
    unittest.main()