#!/usr/bin/env python3
"""Contract tripwire for `contracts/provider-guarantees-v1.json`.

The provider-guarantees contract is the machine-readable declaration of
the cross-cutting guarantee vocabulary that JAI offers across the three
provider kinds — omlx (HTTP proxy), nan (HTTP relay) and jev-audio
(one-shot-cli wrapper) — documented in `docs/provider-contract.md` §8.
It uniform the guarantees JAI offers, never the engines: each kind
declares, per guarantee category (limits/admission, named refusals,
lifecycle, observability), what it provides today with concrete
evidence anchors — repo-relative file paths plus the test/function
identifier cited in that file.

This suite is the drift tripwire (S4 of
`odd/tasks/pending-improvements-wave.md`, verification backlog V2):

- the contract's shape and vocabulary coherence: the closed four-category
  guarantee vocabulary, exactly the three provider kinds, the kind
  taxonomy shapes (resident-server vs one-shot-cli, ADR 0002), and the
  refusal vocabulary (every named refusal carries either an HTTP status
  or an exit code, names unique per kind);
- every declared evidence anchor exists: the file is present under the
  repo root and the cited identifier actually occurs in that file, so a
  renamed function, moved file or deleted test fails the suite instead
  of silently rotting the contract.

Style follows `scripts/test_local_profile_contract.py`: stdlib-only
unittest, no pytest, no dependencies, wired into `scripts/check.sh`'s
`run_python` full-mode steps.
"""

import json
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CONTRACT_PATH = REPO_ROOT / "contracts" / "provider-guarantees-v1.json"

# The closed guarantee vocabulary (§8 of docs/provider-contract.md): the
# four categories every provider kind must declare.
GUARANTEE_VOCABULARY = frozenset({
    "limits_admission", "named_refusals", "lifecycle", "observability",
})

# The three provider kinds the contract covers (docs/provider-contract.md
# §8): the two resident HTTP surfaces and the one-shot local wrapper.
PROVIDER_KINDS = frozenset({"omlx", "nan", "jev-audio"})

# The kind taxonomy of ADR 0002 as the contract must express it: the two
# resident HTTP kinds are resident-server; jev-audio is one-shot-cli.
EXPECTED_SHAPES = {
    "omlx": "resident-server",
    "nan": "resident-server",
    "jev-audio": "one-shot-cli",
}

# The durable per-run record identity per kind: the two proxies emit
# `usage/v1` (§5); jev-audio keeps the per-kind JSON receipt and does not
# extend usage/v1 (§7).
EXPECTED_USAGE_RECORDS = {
    "omlx": "usage/v1",
    "nan": "usage/v1",
    "jev-audio": "receipt",
}


def _collect_anchors(contract):
    """Yield (kind, category, anchor) for every evidence anchor in the
    contract, so the anchor tests iterate one flat list."""
    for kind_id, kind in sorted(contract["provider_kinds"].items()):
        for category, guarantee in sorted(kind["guarantees"].items()):
            for anchor in guarantee["evidence"]:
                yield kind_id, category, anchor


class ContractShapeTest(unittest.TestCase):
    """Shape and vocabulary coherence of the contract artifact."""

    @classmethod
    def setUpClass(cls):
        cls.contract = json.loads(CONTRACT_PATH.read_text())

    def test_contract_identity_and_version(self):
        self.assertEqual(self.contract["contract"], "provider-guarantees")
        self.assertEqual(self.contract["version"], "v1")
        self.assertTrue(
            isinstance(self.contract.get("notes"), str)
            and self.contract["notes"].strip(),
            "the contract must carry its additive-only notes")

    def test_vocabulary_is_the_closed_four_category_set(self):
        self.assertEqual(
            frozenset(self.contract["guarantee_vocabulary"]),
            GUARANTEE_VOCABULARY,
            "the guarantee vocabulary is the closed four-category set")

    def test_exactly_the_three_provider_kinds(self):
        self.assertEqual(
            frozenset(self.contract["provider_kinds"]), PROVIDER_KINDS,
            "the contract covers exactly the three provider kinds")

    def test_every_kind_declares_every_vocabulary_category(self):
        for kind_id, kind in self.contract["provider_kinds"].items():
            self.assertEqual(
                frozenset(kind["guarantees"]), GUARANTEE_VOCABULARY,
                "%s must declare every guarantee category" % kind_id)

    def test_every_guarantee_carries_a_claim_and_non_empty_evidence(self):
        for kind_id, kind in self.contract["provider_kinds"].items():
            for category, guarantee in kind["guarantees"].items():
                claim = guarantee.get("claim")
                self.assertTrue(
                    isinstance(claim, str) and claim.strip(),
                    "%s/%s must carry a non-empty claim" % (kind_id, category))
                evidence = guarantee.get("evidence")
                self.assertTrue(
                    isinstance(evidence, list) and evidence,
                    "%s/%s must carry non-empty evidence" % (kind_id, category))


class KindCoherenceTest(unittest.TestCase):
    """The coherence result across the three kinds, pinned structurally."""

    @classmethod
    def setUpClass(cls):
        cls.contract = json.loads(CONTRACT_PATH.read_text())

    def test_shapes_match_the_kind_taxonomy(self):
        for kind_id, expected in EXPECTED_SHAPES.items():
            self.assertEqual(
                self.contract["provider_kinds"][kind_id]["shape"], expected,
                "%s must declare the %s shape" % (kind_id, expected))

    def test_usage_record_identity_per_kind(self):
        for kind_id, expected in EXPECTED_USAGE_RECORDS.items():
            self.assertEqual(
                self.contract["provider_kinds"][kind_id]["usage_record"],
                expected,
                "%s must declare the %s durable per-run record"
                % (kind_id, expected))

    def test_refusals_carry_an_http_status_or_an_exit_code(self):
        for kind_id, kind in self.contract["provider_kinds"].items():
            refusals = kind["guarantees"]["named_refusals"]["refusals"]
            self.assertTrue(refusals,
                            "%s must declare its named refusals" % kind_id)
            for refusal in refusals:
                has_status = "status" in refusal
                has_exit = "exit_code" in refusal
                self.assertNotEqual(
                    has_status, has_exit,
                    "%s refusal %r must carry exactly one of status/"
                    "exit_code" % (kind_id, refusal.get("name")))
                if has_status:
                    self.assertIsInstance(refusal["status"], int)
                    self.assertGreaterEqual(refusal["status"], 400)
                    self.assertLessEqual(refusal["status"], 599)
                else:
                    self.assertIsInstance(refusal["exit_code"], int)
                    self.assertGreaterEqual(refusal["exit_code"], 1)

    def test_refusal_names_are_unique_per_kind(self):
        for kind_id, kind in self.contract["provider_kinds"].items():
            refusals = kind["guarantees"]["named_refusals"]["refusals"]
            names = [refusal["name"] for refusal in refusals]
            self.assertEqual(
                len(names), len(set(names)),
                "%s refusal names must be unique: %s" % (kind_id, names))

    def test_http_kinds_refuse_with_status_and_the_one_shot_with_exit_codes(
            self):
        # The resident HTTP kinds answer refusals on the wire (HTTP
        # status); the one-shot CLI kind refuses through exit codes.
        for kind_id in ("omlx", "nan"):
            refusals = self.contract["provider_kinds"][kind_id]["guarantees"][
                "named_refusals"]["refusals"]
            for refusal in refusals:
                self.assertIn(
                    "status", refusal,
                    "%s refusal %r must carry an HTTP status"
                    % (kind_id, refusal["name"]))
        refusals = self.contract["provider_kinds"]["jev-audio"]["guarantees"][
            "named_refusals"]["refusals"]
        for refusal in refusals:
            self.assertIn(
                "exit_code", refusal,
                "jev-audio refusal %r must carry an exit code"
                % refusal["name"])


class EvidenceAnchorTest(unittest.TestCase):
    """Every declared evidence anchor must exist: the file is present
    under the repo root and the cited identifier occurs in that file. A
    renamed function, moved file or deleted test fails here instead of
    silently rotting the contract."""

    @classmethod
    def setUpClass(cls):
        cls.contract = json.loads(CONTRACT_PATH.read_text())

    def test_anchor_paths_are_repo_relative_and_present(self):
        missing = []
        for kind_id, category, anchor in _collect_anchors(self.contract):
            rel = anchor["path"]
            self.assertFalse(
                rel.startswith("/"),
                "%s/%s anchor %r must be repo-relative, not absolute"
                % (kind_id, category, rel))
            if not (REPO_ROOT / rel).is_file():
                missing.append("%s/%s: %s" % (kind_id, category, rel))
        self.assertEqual(missing, [],
                         "evidence anchors point at missing files: %s"
                         % missing)

    def test_cited_identifier_is_present_in_its_file(self):
        absent = []
        for kind_id, category, anchor in _collect_anchors(self.contract):
            identifier = anchor["identifier"]
            text = (REPO_ROOT / anchor["path"]).read_text(
                encoding="utf-8", errors="replace")
            if identifier not in text:
                absent.append("%s/%s: %r not found in %s"
                             % (kind_id, category, identifier,
                                anchor["path"]))
        self.assertEqual(absent, [],
                         "evidence anchors cite identifiers that do not "
                         "exist in their file: %s" % absent)

    def test_every_anchor_carries_path_and_identifier(self):
        for kind_id, category, anchor in _collect_anchors(self.contract):
            self.assertTrue(
                isinstance(anchor.get("path"), str) and anchor["path"],
                "%s/%s anchor must carry a path" % (kind_id, category))
            self.assertTrue(
                isinstance(anchor.get("identifier"), str)
                and anchor["identifier"],
                "%s/%s anchor %r must carry an identifier"
                % (kind_id, category, anchor["path"]))


if __name__ == "__main__":
    unittest.main()