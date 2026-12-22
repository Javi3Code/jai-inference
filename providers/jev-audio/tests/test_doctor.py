"""Doctor/capabilities admission observability tests (odd T3 / S1):
`doctor` and `capabilities` report the admission block
`{cap, active, refused_total}` as an additive, backward-compatible key.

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

from jev_audio import admission, cli, doctor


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

    def _live_lease(self, decision_id="held"):
        return {"pid": os.getpid(), "started_at": time.time(),
                "decision_id": decision_id}

    def test_doctor_reports_admission_block(self):
        self._seed_counter_format([self._live_lease()], refused_total=3)
        doc = doctor.run_doctor()
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 1, "refused_total": 3})

    def test_doctor_admission_cap_reflects_env_override(self):
        with mock.patch.dict(os.environ, {admission.CAP_ENV_VAR: "3"}):
            doc = doctor.run_doctor()
        self.assertEqual(doc["admission"]["cap"], 3)

    def test_doctor_admission_is_additive(self):
        # Backward compatibility: the existing doctor keys stay, and the
        # admission block carries exactly cap/active/refused_total.
        doc = doctor.run_doctor()
        self.assertIn("status", doc)
        self.assertIn("checks", doc)
        self.assertEqual(sorted(doc["admission"]),
                         ["active", "cap", "refused_total"])

    def test_legacy_state_file_reports_zero_refused_total(self):
        # A bare-list state file (pre-T3 format) loads as refused_total 0.
        self._seed([self._live_lease()])
        doc = doctor.run_doctor()
        self.assertEqual(doc["admission"]["refused_total"], 0)
        self.assertEqual(doc["admission"]["active"], 1)

    def test_capabilities_includes_admission_block(self):
        self._seed_counter_format([self._live_lease()], refused_total=7)
        doc = doctor.capabilities()
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 1, "refused_total": 7})

    def test_cli_doctor_json_carries_admission_block(self):
        self._seed_counter_format([], refused_total=2)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            cli.main(["doctor"])
        doc = json.loads(out.getvalue())
        self.assertEqual(doc["admission"],
                         {"cap": 1, "active": 0, "refused_total": 2})


if __name__ == "__main__":
    unittest.main()