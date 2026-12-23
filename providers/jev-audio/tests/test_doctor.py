"""Doctor/capabilities admission observability tests (odd T3 / S1):
`doctor` and `capabilities` report the admission block
`{cap, active, refused_total, leases}` as an additive, backward-compatible
key.

Hermetic: the admission state is redirected to a temp file and the cap
env var is cleared, so no pinned runtime install is required — the
admission block is independent of the pins.
"""
import contextlib
import io
import json
import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from jev_audio import admission, cli, doctor, profiles


class AdmissionObservabilityTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        # Hermetic admission state; snapshot + pop so a host cap override
        # cannot leak into the expected default cap.
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ[admission.STATE_ENV_VAR] = str(self.state)
        os.environ.pop(admission.CAP_ENV_VAR, None)

    def _seed(self, doc):
        self.state.write_text(json.dumps(doc))

    def _seed_counter_format(self, leases, refused_total=0):
        self._seed({"leases": leases, "refused_total": refused_total})

    def _live_lease(self, decision_id="held", ttl_s=None):
        lease = {"pid": os.getpid(), "started_at": time.time(),
                 "decision_id": decision_id}
        if ttl_s is not None:
            lease["ttl_s"] = ttl_s
        return lease

    def test_doctor_reports_admission_block(self):
        lease = self._live_lease(ttl_s=360.0)
        self._seed_counter_format([lease], refused_total=3)
        doc = doctor.run_doctor()
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 1, "refused_total": 3,
                          "leases": [{"pid": os.getpid(),
                                      "started_at": lease["started_at"],
                                      "decision_id": "held",
                                      "ttl_s": 360.0}]})

    def test_doctor_admission_cap_reflects_env_override(self):
        with mock.patch.dict(os.environ, {admission.CAP_ENV_VAR: "3"}):
            doc = doctor.run_doctor()
        self.assertEqual(doc["admission"]["cap"], 3)

    def test_doctor_admission_is_additive(self):
        # Backward compatibility: the existing doctor keys stay, and the
        # admission block carries exactly cap/active/refused_total/leases.
        doc = doctor.run_doctor()
        self.assertIn("status", doc)
        self.assertIn("checks", doc)
        self.assertEqual(sorted(doc["admission"]),
                         ["active", "cap", "leases", "refused_total"])

    def test_legacy_state_file_reports_zero_refused_total(self):
        # A bare-list state file (pre-T3 format) loads as refused_total 0.
        self._seed([self._live_lease()])
        doc = doctor.run_doctor()
        self.assertEqual(doc["admission"]["refused_total"], 0)
        self.assertEqual(doc["admission"]["active"], 1)

    def test_capabilities_includes_admission_block(self):
        # A legacy lease without ttl_s reports the default effective TTL.
        lease = self._live_lease()
        self._seed_counter_format([lease], refused_total=7)
        doc = doctor.capabilities()
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 1, "refused_total": 7,
                          "leases": [{"pid": os.getpid(),
                                      "started_at": lease["started_at"],
                                      "decision_id": "held",
                                      "ttl_s": admission.DEFAULT_LEASE_TTL_S}]})

    def test_doctor_reports_per_lease_effective_ttl(self):
        # R4-lease-ttl-no-observability residual: the read-only admission
        # block exposes every held lease's EFFECTIVE ttl_s alongside
        # cap/active/refused_total (additive), so an operator can tell a
        # 120 s-bounded lease from a multi-hour one without reading the
        # state file. A legacy lease without ttl_s reports the default.
        now = time.time()
        self._seed_counter_format([
            {"pid": os.getpid(), "started_at": now,
             "decision_id": "bounded", "ttl_s": 360.0},
            {"pid": os.getpid(), "started_at": now,
             "decision_id": "legacy"},
        ])
        block = doctor.run_doctor()["admission"]
        self.assertEqual(block["active"], 2)
        self.assertEqual({l["decision_id"]: l["ttl_s"]
                          for l in block["leases"]},
                         {"bounded": 360.0,
                          "legacy": admission.DEFAULT_LEASE_TTL_S})
        # Stale leases are not held: excluded from the entries.
        aged = now - (admission.DEFAULT_LEASE_TTL_S + 10)
        self._seed_counter_format([
            {"pid": os.getpid(), "started_at": aged,
             "decision_id": "stale"}])
        self.assertEqual(doctor.run_doctor()["admission"]["leases"], [])

    def test_cli_doctor_json_carries_admission_block(self):
        self._seed_counter_format([], refused_total=2)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            cli.main(["doctor"])
        doc = json.loads(out.getvalue())
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 0, "refused_total": 2,
                          "leases": []})


class FormatRequirementsFromActiveProfile(unittest.TestCase):
    """odd T2 / S1+S2: capabilities report the ACTIVE profile's format
    requirements (additive structured fields; the format string stays
    byte-identical for the default profile)."""

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def _fixture(self, **overrides):
        base = dict(
            name="fixture8k",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=8000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        base.update(overrides)
        return profiles.RuntimeProfile(**base)

    def test_capabilities_default_format_unchanged(self):
        caps = doctor.capabilities()
        self.assertEqual(caps["input"]["format"],
                         "wav mono 16 kHz Int16 PCM")
        self.assertEqual(caps["input"]["required_channels"], 1)
        self.assertEqual(caps["input"]["required_sample_rate_hz"], 16000)
        self.assertEqual(caps["input"]["required_sample_width"], 2)

    def test_capabilities_report_fixture_profile_requirements(self):
        fixture = self._fixture()
        with mock.patch.dict(profiles.PROFILES, {"fixture8k": fixture}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture8k"}):
            caps = doctor.capabilities()
        self.assertEqual(caps["profile"], "fixture8k")
        self.assertEqual(caps["input"]["format"],
                         "wav mono 8 kHz Int16 PCM")
        self.assertEqual(caps["input"]["required_channels"], 1)
        self.assertEqual(caps["input"]["required_sample_rate_hz"], 8000)
        self.assertEqual(caps["input"]["required_sample_width"], 2)

    def test_doctor_reports_active_profile_name(self):
        fixture = self._fixture()
        with mock.patch.dict(profiles.PROFILES, {"fixture8k": fixture}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture8k"}):
            doc = doctor.run_doctor()
        self.assertEqual(doc["profile"], "fixture8k")


if __name__ == "__main__":
    unittest.main()