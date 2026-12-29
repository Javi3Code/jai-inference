#!/usr/bin/env python3
"""Declaration pins for the mflux runtime profile (T3; S7, S8, S9;
R1-001 / R3-001 corrections).

Structural pins on the tracked declaration itself (the same pattern as
providers/neutrino-2/tests/test_probe.py's DeclarationPinsTest): provider
key, one-shot shape, the per-model entry mapping mechanism, the EMPTY
installed set (which packs are installed is install-specific data — S4 —
so the tracked declaration carries no installed-pack inventory; the
installed set is resolved from the local-only install preset, T5), the
documented per-family CLI entry surface, the image + upscale capability
vocabulary, and the readiness distinction the contract now resolves
machine-readably through the preset: a model is ready exactly when it is
listed in the local preset, and `ByteDance-Seed/SeedVR2-3B` (weights not
downloaded) is absent from it, so a run against it is the named error
`model-absent`, never a fallback.

Schema validity of this file is pinned by
scripts/test_local_profile_contract.py; this class pins the concrete T3
values so a silent edit of the declaration cannot slip through.
"""
import json
import unittest
from pathlib import Path

PROVIDER_DIR = Path(__file__).resolve().parents[1]
PROFILE = PROVIDER_DIR / "local-profile.json"

SEEDVR2 = "ByteDance-Seed/SeedVR2-3B"


class DeclarationPinsTest(unittest.TestCase):

    @classmethod
    def setUpClass(cls):
        cls.profile = json.loads(PROFILE.read_text())

    def test_declaration_pins_the_t3_facts(self):
        self.assertEqual(self.profile["provider"], "mflux")
        self.assertEqual(self.profile["shape"], "one-shot-cli")
        # R3-001: the declared entry is the documented per-family CLI
        # surface (mflux 0.24.0 exposes per-family entry points, not a
        # generic `mflux run`); per-model entries ride in the local
        # preset, and this is the default when a model declares none.
        entry = self.profile["entry"]
        self.assertEqual(entry["binary"], "mflux-generate-z-image-turbo")
        self.assertEqual(entry["argv_template"],
                         ["--model", "{model_id}"])
        probe = self.profile["probe"]
        self.assertEqual(probe["argv"],
                         ["mflux-generate-z-image-turbo", "--help"])
        self.assertEqual(probe["expected_exit_code"], 0)
        tasks = [c["task"] for c in self.profile["capabilities"]]
        self.assertEqual(tasks, ["image", "upscale"])

    def test_tracked_declaration_carries_no_installed_pack_inventory(self):
        # R1-001 (S4): which packs are installed is install-specific
        # data that stays local and unpublished — the tracked declaration
        # declares an EMPTY installed set; the runner resolves the
        # installed set (model ids + per-model entries) from the local-only
        # install preset (T5).
        self.assertEqual(self.profile.get("models", []), [])

    def test_image_note_declares_the_preset_resolved_installed_set(self):
        # The image capability note must state where the installed set
        # comes from (the local preset) and cite the per-family CLI
        # surface — without naming this host's installed packs.
        image = [c for c in self.profile["capabilities"]
                 if c["task"] == "image"]
        self.assertEqual(len(image), 1)
        note = image[0].get("note", "")
        self.assertIn("preset", note)
        self.assertIn("mflux-generate-z-image-turbo", note)

    def test_upscale_is_declared_without_the_undownloaded_weights_as_ready(self):
        # T3/S9: the upscale route (SeedVR2 via mflux-upscale-seedvr2)
        # is declared, but the ByteDance-Seed/SeedVR2-3B weights are NOT
        # downloaded: the model is declared, not ready. Readiness is now
        # machine-resolved: a model is ready exactly when the local
        # preset lists it, and this model is absent from it — a run is
        # the named error `model-absent`, never a fallback (S7).
        upscale = [c for c in self.profile["capabilities"]
                   if c["task"] == "upscale"]
        self.assertEqual(len(upscale), 1)
        note = upscale[0].get("note", "")
        self.assertIn("mflux-upscale-seedvr2", note)
        self.assertIn(SEEDVR2, note)
        self.assertIn("preset", note)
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