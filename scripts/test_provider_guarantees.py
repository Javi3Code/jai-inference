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
  repo root and the cited identifier actually occurs in that file AS
  CODE — comment and docstring mentions do not count — so a renamed
  function, moved file or deleted test fails the suite instead of
  silently rotting the contract.

Style follows `scripts/test_local_profile_contract.py`: stdlib-only
unittest, no pytest, no dependencies, wired into `scripts/check.sh`'s
`run_python` full-mode steps.
"""

import io
import json
import tempfile
import tokenize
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


def _strip_python_non_code(text):
    """Blank out Python comments and standalone string statements
    (docstrings), keeping every code token in place — the result keeps
    line/column positions, so substring checks see code only. String
    literals that are part of an expression (a dict key, a call
    argument) stay: anchors may cite them. Unparseable source falls
    back to the raw text (the weaker guarantee of the two — never a
    silent pass for a missing anchor)."""
    try:
        tokens = list(tokenize.generate_tokens(io.StringIO(text).readline))
    except (tokenize.TokenError, IndentationError, SyntaxError):
        return text
    lines = text.splitlines(keepends=True)

    def blank(start, end):
        row0, col0 = start
        row1, col1 = end
        for row in range(row0 - 1, row1):
            line = lines[row]
            lo = col0 if row == row0 - 1 else 0
            hi = col1 if row == row1 - 1 else len(line.rstrip("\r\n"))
            hi = max(hi, lo)
            lines[row] = line[:lo] + " " * (hi - lo) + line[hi:]

    for token in tokens:
        if token.type == tokenize.COMMENT:
            blank(token.start, token.end)
        elif token.type == tokenize.STRING:
            row0, col0 = token.start
            row1, col1 = token.end
            before = lines[row0 - 1][:col0]
            after = lines[row1 - 1][col1:]
            if not before.strip() and not after.strip():
                # A standalone string statement — a docstring — is not
                # code for anchor purposes.
                blank(token.start, token.end)
    return "".join(lines)


def _strip_c_style_comments(text, rust=False):
    """Remove `//` line comments (including `///` and `//!` doc
    comments) and `/* ... */` block comments from Rust/Go source,
    keeping string and character literals so anchors that cite string
    literals still match. Conservative scanner: `"` strings (with
    backslash escapes), Go backtick raw strings, and Rust `'<char>'`
    literals never open a comment."""
    out = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(text[i:j])
            i = j
        elif ch == "`" and not rust:
            j = text.find("`", i + 1)
            j = n if j < 0 else j + 1
            out.append(text[i:j])
            i = j
        elif (rust and ch == "'" and i + 2 < n and text[i + 2] == "'"
                and text[i + 1] != "\n"):
            out.append(text[i:i + 3])  # a '<char>' literal
            i += 3
        elif ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                i += 1
        elif ch == "/" and i + 1 < n and text[i + 1] == "*":
            i += 2
            while i + 1 < n and not (text[i] == "*" and text[i + 1] == "/"):
                i += 1
            i = min(i + 2, n)
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _code_text(root, rel_path):
    """The CODE text of `rel_path` under `root`: comments and docstrings
    removed, so an anchor's identifier must appear as code — a comment-
    only mention of a missing identifier does not keep the tripwire green
    (R2-DriftTripwireOverclaim). Files whose language has no comment
    syntax to strip (e.g. the JSON contract artifacts) are returned
    as-is — the substring check is exact there."""
    path = root / rel_path
    text = path.read_text(encoding="utf-8", errors="replace")
    suffix = path.suffix
    if suffix == ".py":
        return _strip_python_non_code(text)
    if suffix in (".rs", ".go"):
        return _strip_c_style_comments(text, rust=suffix == ".rs")
    return text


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

    def test_upstream_passthrough_is_separate_from_named_refusals(self):
        # R2-ContractPassthroughRefusalAmbiguity: `named_refusals` keeps
        # its refusals list strictly JAI-issued refusals; the upstream's
        # own 429 pass-through — not a JAI refusal — lives in a separate,
        # clearly named field with its honest note, never inside the
        # refusals list.
        named = self.contract["provider_kinds"]["omlx"]["guarantees"][
            "named_refusals"]
        passthrough = named.get("upstream_passthrough")
        self.assertIsInstance(
            passthrough, dict,
            "omlx must represent the upstream 429 pass-through in a "
            "separate field, never inside the refusals list")
        self.assertEqual(passthrough.get("status"), 429)
        note = passthrough.get("note")
        self.assertIsInstance(note, str)
        self.assertTrue(note.strip(),
                        "the pass-through must carry its honest note")
        refusal_names = [refusal["name"] for refusal in named["refusals"]]
        self.assertNotIn(passthrough.get("name"), refusal_names,
                         "the pass-through is not a JAI-issued refusal")
        for refusal in named["refusals"]:
            self.assertNotIn(
                "passthrough", refusal.get("name", "").lower(),
                "a refusal entry must not be an upstream pass-through")


class EvidenceAnchorTest(unittest.TestCase):
    """Every declared evidence anchor must exist: the file is present
    under the repo root and the cited identifier occurs in that file AS
    CODE — a comment or docstring mention does not count. A renamed
    function, moved file or deleted test fails here instead of silently
    rotting the contract."""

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
            if identifier not in _code_text(REPO_ROOT, anchor["path"]):
                absent.append("%s/%s: %r not found as code in %s"
                             % (kind_id, category, identifier,
                                anchor["path"]))
        self.assertEqual(absent, [],
                         "evidence anchors cite identifiers that do not "
                         "exist as code in their file: %s" % absent)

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


class AnchorCodeCheckTest(unittest.TestCase):
    """R2-DriftTripwireOverclaim: the anchor check pins identifiers AS
    CODE — a comment or docstring mention of a missing identifier does
    not keep the tripwire green. The fixtures exercise the same
    `_code_text` helper the anchor test uses, against a temp root."""

    def write(self, root, rel_path, content):
        target = root / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")

    def test_comment_or_docstring_only_mentions_do_not_count(self):
        with tempfile.TemporaryDirectory(prefix="jai-anchor-probe.") as tmp:
            root = Path(tmp)
            self.write(root, "mod.py",
                       "def live():\n"
                       "    '''gone_helper is only in a docstring.'''\n"
                       "# gone_helper is also only in a comment.\n"
                       "live()\n")
            self.write(root, "mod.rs",
                       "//! gone_helper2 is only in a module doc comment.\n"
                       "/// gone_helper2 is only in a doc comment.\n"
                       "// gone_helper2 is only in a line comment.\n"
                       "/* gone_helper2 is only in a block comment. */\n"
                       "fn live() {}\n")
            self.write(root, "main.go",
                       "// gone_helper3 is only in a comment.\n"
                       "/* gone_helper3 is only in a block comment. */\n"
                       "package main\n")
            for rel_path, identifier in (("mod.py", "gone_helper"),
                                         ("mod.rs", "gone_helper2"),
                                         ("main.go", "gone_helper3")):
                self.assertNotIn(
                    identifier, _code_text(root, rel_path),
                    "%s: a comment-only mention must not count as code"
                    % rel_path)
            # The code itself still counts.
            self.assertIn("live", _code_text(root, "mod.py"))
            self.assertIn("fn live", _code_text(root, "mod.rs"))
            self.assertIn("package main", _code_text(root, "main.go"))

    def test_string_literals_are_code_and_survive_the_strip(self):
        # Anchors cite string literals (Go refusal codes, dict keys) as
        # code: the strip removes comments and docstrings only, never
        # literals that are part of an expression.
        with tempfile.TemporaryDirectory(prefix="jai-anchor-probe.") as tmp:
            root = Path(tmp)
            self.write(root, "literal.go",
                       'package main\n\n'
                       'const kept = "kept_code"\n'
                       '// "gone_code" is only in a comment.\n')
            self.write(root, "literal.py",
                       'DATA = {"kept_key": 1}\n'
                       '# "gone_key" is only in a comment.\n')
            go = _code_text(root, "literal.go")
            self.assertIn('"kept_code"', go)
            self.assertNotIn('"gone_code"', go)
            py = _code_text(root, "literal.py")
            self.assertIn('"kept_key"', py)
            self.assertNotIn('"gone_key"', py)


if __name__ == "__main__":
    unittest.main()