#!/usr/bin/env python3
"""Declaration pins for the mflux runtime profile (T3; S7, S8, S9).

Structural pins on the tracked declaration itself (the same pattern as
providers/neutrino-2/tests/test_probe.py's DeclarationPinsTest): provider
key, one-shot shape, entry binary + argv template, the two installed image
packs as the declared-ready model set, the image + upscale capability
vocabulary, and the readiness distinction the schema forces —
`ByteDance-Seed/SeedVR2-3B` is declared (upscale capability note: the CLI
`mflux-upscale-seedvr2` ships with the uv tool mflux 0.24.0) but NOT ready
(weights not downloaded), so it must be ABSENT from `models`, the schema's
declared-ready list. The schema has no machine-readable per-model
declared-not-installed marker (per-model probe overrides are readiness
EXPECTATIONS only) — the gap is reported, not papered over with an
invented field.

Schema validity of this file is pinned by
scripts/test_local_profile_contract.py; this class pins the concrete T3
values so a silent edit of the declaration cannot slip through.
"""
import json
import unittest
from pathlib import Path

PROVIDER_DIR = Path(__file__).resolve().parents[1]
PROFILE = PROVIDER_DIR / "local-profile.json"

Z_IMAGE = "mflux-community/z-image-turbo-mflux-q4"
KLEIN = "mflux-community/flux2-klein-4b-mflux-q4"
SEEDVR2 = "ByteDance-Seed/SeedVR2-3B"


class DeclarationPinsTest(unittest.TestCase):

    @classmethod
    def setUpClass(cls):
        cls.profile = json.loads(PROFILE.read_text())

    def test_declaration_pins_the_t3_facts(self):
        self.assertEqual(self.profile["provider"], "mflux")
        self.assertEqual(self.profile["shape"], "one-shot-cli")
        entry = self.profile["entry"]
        self.assertEqual(entry["binary"], "mflux")
        self.assertEqual(entry["argv_template"],
                         ["run", "--model", "{model_id}"])
        model_ids = [m["model_id"] for m in self.profile["models"]]
        self.assertEqual(model_ids, [Z_IMAGE, KLEIN])
        probe = self.profile["probe"]
        self.assertEqual(probe["argv"], ["mflux", "--help"])
        self.assertEqual(probe["expected_exit_code"], 0)
        tasks = [c["task"] for c in self.profile["capabilities"]]
        self.assertEqual(tasks, ["image", "upscale"])

    def test_upscale_is_declared_without_the_undownloaded_weights_as_ready(self):
        # T3/S9: the upscale CLI (mflux-upscale-seedvr2, uv tool mflux
        # 0.24.0) is declared, but the ByteDance-Seed/SeedVR2-3B weights
        # are NOT downloaded: the model is declared, not ready. The
        # schema's models list declares what is READY, so the
        # weights-not-downloaded model must be absent from it; the
        # distinction rides in the upscale capability note (the schema
        # has no machine-readable declared-not-installed marker — a
        # reported contract gap, never an invented field).
        upscale = [c for c in self.profile["capabilities"]
                   if c["task"] == "upscale"]
        self.assertEqual(len(upscale), 1)
        note = upscale[0].get("note", "")
        self.assertIn("mflux-upscale-seedvr2", note)
        self.assertIn(SEEDVR2, note)
        model_ids = [m["model_id"] for m in self.profile["models"]]
        self.assertNotIn(SEEDVR2, model_ids)

    def test_admission_declares_acquire_release_hooks_with_cap_one(self):
        # S8 / the schema's admission object: the runtime invokes the
        # acquire/release hooks around a run; the durable lease cap is
        # the conservative 1 (one local one-shot run at a time).
        adm = self.profile.get("admission") or {}
        self.assertEqual(adm.get("hooks"), ["acquire", "release"])
        self.assertEqual(adm.get("limits", {}).get("max_concurrent"), 1)


if __name__ == "__main__":
    unittest.main()