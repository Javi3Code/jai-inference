"""Pin constants must match the values verified on host by the T1 spike
(odd/jev-spike/SPIKE-REPORT.md, 2026-12-21). A change here is a pin change:
re-verify against the host before editing.

Also covers the shared tokenizers pin check (R2-duplicate-tokenizers-check)
and the public doctor install helpers (R2-private-cross-module-deps).
"""
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from jev_audio import doctor, pins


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


class SharedTokenizersPinCheck(unittest.TestCase):
    """R2-duplicate-tokenizers-check: doctor and receipt must share ONE
    robust tokenizers pin check. The shared function is
    doctor.tokenizers_pin_ok; a non-numeric major version fails the pin
    (False) instead of raising ValueError, so the two consumers can never
    diverge."""

    def test_shared_function_is_robust(self):
        self.assertTrue(doctor.tokenizers_pin_ok("0.23.3"))
        self.assertTrue(doctor.tokenizers_pin_ok("0.20.0"))
        self.assertFalse(doctor.tokenizers_pin_ok("1.0.0"))
        self.assertFalse(doctor.tokenizers_pin_ok("2.1.0"))
        self.assertFalse(doctor.tokenizers_pin_ok("abc.1.2"))  # no ValueError
        self.assertFalse(doctor.tokenizers_pin_ok(None))
        self.assertFalse(doctor.tokenizers_pin_ok(""))

    def test_run_doctor_non_numeric_version_does_not_raise(self):
        # The old inline expression raised ValueError on a non-numeric major;
        # doctor must now report pin_ok False via the shared check.
        with mock.patch.object(doctor, "tokenizers_version",
                               return_value="abc.1.2"):
            doc = doctor.run_doctor()
        self.assertFalse(doc["checks"]["tokenizers_pin_ok"])

    def test_run_doctor_ok_version_reports_pin_ok(self):
        with mock.patch.object(doctor, "tokenizers_version",
                               return_value="0.23.3"):
            doc = doctor.run_doctor()
        self.assertTrue(doc["checks"]["tokenizers_pin_ok"])


class DoctorInstallHelpers(unittest.TestCase):
    """R2-private-cross-module-deps: the inter-module helpers are public
    (runtime_git_sha, tokenizers_version) and keep their behavior."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.sp = Path(self._tmp.name)

    def test_runtime_git_sha_reads_direct_url(self):
        dist = self.sp / "mlx-qwen-audio-jev-0.1.0.dist-info"
        dist.mkdir()
        (dist / "direct_url.json").write_text(
            '{"vcs_info": {"commit_id": "abc123def"}}')
        with mock.patch.object(pins, "site_packages", return_value=self.sp):
            self.assertEqual(doctor.runtime_git_sha(), "abc123def")

    def test_runtime_git_sha_missing_returns_none(self):
        with mock.patch.object(pins, "site_packages", return_value=self.sp):
            self.assertIsNone(doctor.runtime_git_sha())

    def test_tokenizers_version_reads_dist_info(self):
        (self.sp / "tokenizers-0.23.3.dist-info").mkdir()
        with mock.patch.object(pins, "site_packages", return_value=self.sp):
            self.assertEqual(doctor.tokenizers_version(), "0.23.3")

    def test_tokenizers_version_missing_returns_none(self):
        with mock.patch.object(pins, "site_packages", return_value=self.sp):
            self.assertIsNone(doctor.tokenizers_version())


if __name__ == "__main__":
    unittest.main()