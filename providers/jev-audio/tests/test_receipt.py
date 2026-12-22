"""Receipt contract tests (T3): per-run facts recorded as a JSON receipt.

Required fields per the parent T2 decision: checkpoint sha, runtime sha,
input provenance, schema, decision, exit status, measured latency and peak
memory.
"""
import unittest

from jev_audio import pins, receipt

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


if __name__ == "__main__":
    unittest.main()