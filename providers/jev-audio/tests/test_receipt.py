"""Receipt contract tests (T3): per-run facts recorded as a JSON receipt.

Required fields per the parent T2 decision: checkpoint sha, runtime sha,
input provenance, schema, decision, exit status, measured latency and peak
memory.
"""
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from jev_audio import pins, profiles, receipt

REQUIRED_TOP = {
    "receipt_version", "wrapper_version", "timestamp_utc",
    "provider_kind", "model_identity",
    "checkpoint", "runtime", "input", "schema", "decision",
    "exit_status", "latency_ms", "peak_memory", "caveats",
}
REQUIRED_CHECKPOINT = {"repo", "revision_sha", "path", "part1_bytes",
                       "part1_bytes_expected", "size_ok"}
REQUIRED_RUNTIME = {"package", "version", "git_sha", "pinned_sha",
                    "sha_match", "tokenizers_version", "tokenizers_pin_ok"}
REQUIRED_INPUT = {"path", "sha256", "bytes", "channels", "sample_rate_hz",
                  "duration_s"}


def make_receipt(**overrides):
    base = dict(
        schema_name="noul",
        question="Is there human speech in audio_0?",
        labels=None,
        score_values=None,
        audio_info={"path": "/tmp/x.wav", "sha256": "0" * 64,
                    "bytes": 320044, "channels": 1,
                    "sample_rate_hz": 16000, "duration_s": 2.0},
        audio_sha256="0" * 64,
        decision={"type": "noul", "noul": 0.99},
        exit_status=0,
        latency_ms=12.3,
        peak_rss_gib=2.4,
        runtime_observed={"git_sha": pins.RUNTIME_SHA,
                          "version": pins.RUNTIME_VERSION,
                          "tokenizers_version": "0.23.3"},
    )
    base.update(overrides)
    return receipt.build_receipt(**base)


class ReceiptFields(unittest.TestCase):
    def test_all_required_top_level_fields(self):
        r = make_receipt()
        for field in REQUIRED_TOP:
            self.assertIn(field, r, f"missing receipt field: {field}")

    def test_provider_kind_and_model_identity(self):
        # odd T2 / S2: ADR 0002 shared envelope — wire kind (axis 1) and
        # the engine-scoped cross-provider identity <provider>+<model-id>,
        # never the bare model id. Asserted against pins.py values.
        r = make_receipt()
        self.assertEqual(r["provider_kind"], "one-shot-cli")
        self.assertEqual(
            r["model_identity"],
            f"jev-audio+{pins.CHECKPOINT_REPO}@{pins.CHECKPOINT_SHA}")

    def test_checkpoint_section(self):
        r = make_receipt()
        for field in REQUIRED_CHECKPOINT:
            self.assertIn(field, r["checkpoint"])
        self.assertEqual(r["checkpoint"]["revision_sha"], pins.CHECKPOINT_SHA)

    def test_runtime_section_pins(self):
        r = make_receipt()
        for field in REQUIRED_RUNTIME:
            self.assertIn(field, r["runtime"])
        self.assertEqual(r["runtime"]["pinned_sha"], pins.RUNTIME_SHA)
        self.assertTrue(r["runtime"]["sha_match"])

    def test_input_provenance(self):
        r = make_receipt()
        for field in REQUIRED_INPUT:
            self.assertIn(field, r["input"])
        self.assertEqual(r["input"]["sha256"], "0" * 64)

    def test_sha_mismatch_flagged(self):
        r = make_receipt(runtime_observed={"git_sha": "deadbeef",
                                           "version": "0.1.0",
                                           "tokenizers_version": "0.23.3"})
        self.assertFalse(r["runtime"]["sha_match"])

    def test_caveats_present(self):
        r = make_receipt()
        self.assertTrue(r["caveats"])
        joined = " ".join(r["caveats"]).lower()
        self.assertIn("noul", joined)
        self.assertIn("advisory", joined)

    def test_timeout_section_defaults(self):
        r = make_receipt()
        self.assertEqual(r["timeout"], {"limit_s": None, "exceeded": False})

    def test_timeout_section_records_exceeded(self):
        r = make_receipt(timeout_s=120.0, timed_out=True)
        self.assertEqual(r["timeout"], {"limit_s": 120.0, "exceeded": True})

    def test_receipt_is_json_serializable(self):
        import json
        json.dumps(make_receipt())  # must not raise

    def test_non_numeric_tokenizers_version_pin_not_ok(self):
        # R2-duplicate-tokenizers-check: receipt consumes the shared robust
        # check; a non-numeric version fails the pin (False), never raises.
        r = make_receipt(runtime_observed={"git_sha": pins.RUNTIME_SHA,
                                           "version": "0.1.0",
                                           "tokenizers_version": "abc"})
        self.assertFalse(r["runtime"]["tokenizers_pin_ok"])


class CheckpointPathFollowsProfile(unittest.TestCase):
    """odd jev-audit-hardening T6: receipt checkpoint.path records the
    ACTIVE profile's launch-contract model dir (profiles.launch_contract),
    not pins.MODEL_DIR directly. Additive: no other receipt field changes
    shape; model_identity stays engine-scoped as before."""

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def _fixture(self, **overrides):
        base = dict(
            name="fixture",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        base.update(overrides)
        return profiles.RuntimeProfile(**base)

    def test_custom_model_dir_recorded(self):
        # RED (T6): a profile declaring a custom model_dir must have its
        # launch-contract model dir recorded, not the pins path.
        fixture = self._fixture(model_dir="/opt/custom-model")
        r = make_receipt(profile=fixture)
        self.assertEqual(r["checkpoint"]["path"], "/opt/custom-model")
        # Additive: the rest of the checkpoint section keeps its shape.
        self.assertEqual(r["checkpoint"]["repo"], "example/fixture-model")
        self.assertEqual(r["checkpoint"]["revision_sha"], "e" * 40)

    def test_default_profile_keeps_pins_path(self):
        # PRESERVE: no profile (defensive None -> resolve_profile) keeps
        # the pins-declared path exactly as before.
        r = make_receipt()
        self.assertEqual(r["checkpoint"]["path"], str(pins.MODEL_DIR))

    def test_unset_model_dir_inherits_pins_path(self):
        # PRESERVE: a profile that does not declare model_dir inherits the
        # pins-declared launch contract (launch_contract semantics).
        fixture = self._fixture()
        r = make_receipt(profile=fixture)
        self.assertEqual(r["checkpoint"]["path"], str(pins.MODEL_DIR))


class CheckpointPart1BytesFollowsProfile(unittest.TestCase):
    """R3-receipt-part1-bytes-model-dir-mismatch /
    R2-receipt-checkpoint-mixed-sources: part1_bytes (and size_ok) are
    measured from the ACTIVE profile's launch-contract model dir — the
    same single source as checkpoint.path — never pins.MODEL_DIR
    directly. A profile that swaps the model dir swaps the measured
    checkpoint with it."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def _fixture(self, **overrides):
        base = dict(
            name="fixture",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        base.update(overrides)
        return profiles.RuntimeProfile(**base)

    def test_part1_bytes_measured_from_profile_model_dir(self):
        model_dir = self.dir / "model"
        model_dir.mkdir()
        (model_dir / pins.CHECKPOINT_PART1).write_bytes(b"\x00" * 42)
        fixture = self._fixture(model_dir=str(model_dir),
                                checkpoint_part1_bytes=42)
        r = make_receipt(profile=fixture)
        self.assertEqual(r["checkpoint"]["path"], str(model_dir))
        self.assertEqual(r["checkpoint"]["part1_bytes"], 42)
        self.assertTrue(r["checkpoint"]["size_ok"])

    def test_size_ok_false_when_profile_model_dir_size_differs(self):
        model_dir = self.dir / "model"
        model_dir.mkdir()
        (model_dir / pins.CHECKPOINT_PART1).write_bytes(b"\x00" * 7)
        fixture = self._fixture(model_dir=str(model_dir),
                                checkpoint_part1_bytes=42)
        r = make_receipt(profile=fixture)
        self.assertEqual(r["checkpoint"]["part1_bytes"], 7)
        self.assertFalse(r["checkpoint"]["size_ok"])

    def test_missing_part1_in_profile_model_dir_is_none(self):
        model_dir = self.dir / "empty-model"
        model_dir.mkdir()
        fixture = self._fixture(model_dir=str(model_dir))
        r = make_receipt(profile=fixture)
        self.assertIsNone(r["checkpoint"]["part1_bytes"])
        self.assertFalse(r["checkpoint"]["size_ok"])

    def test_default_profile_part1_bytes_from_pins_model_dir(self):
        # PRESERVE: the default profile inherits the pins-declared model
        # dir via launch_contract, so part1_bytes keeps measuring the
        # pins path exactly as before (call-time patch of pins.MODEL_DIR).
        with mock.patch.object(pins, "MODEL_DIR", self.dir):
            (self.dir / pins.CHECKPOINT_PART1).write_bytes(b"\x00" * 7)
            r = make_receipt()
        self.assertEqual(r["checkpoint"]["path"], str(self.dir))
        self.assertEqual(r["checkpoint"]["part1_bytes"], 7)


if __name__ == "__main__":
    unittest.main()