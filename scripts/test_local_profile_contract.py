#!/usr/bin/env python3
"""Contract test for `contracts/local-profile-v1.schema.json` (T1; S7, S8, S10).

The local runtime profile v1 is a language-neutral contract artifact
(S10): a JSON Schema under `contracts/` plus its section in
`docs/provider-contract.md` (§10), following the existing cross-language
sharing pattern (`contracts/usage-v1.schema.json`,
`contracts/admission-parity-v1.json`). Each runtime's adapter implements
the contract in its own stack; this test is the contract tripwire on the
Python side, wired into `scripts/check.sh`'s python component.

The suite validates BOTH fixture profiles (one per shape —
`resident-server` and `one-shot-cli`) and the real adapter declarations
(`providers/neutrino-2/local-profile.json`, T2; `providers/mflux/
local-profile.json`, T3) against the schema and asserts the
rejections S7 and S8 require, through the schema-validation public entry
only (load schema, load profile, validate — no private internals):

- a profile naming a fallback/substitute model is rejected (S7, ADR 0003);
- a profile carrying an absolute host path is rejected (S4/S8 — install-
  specific values live in the local-only preset, never in the tracked
  profile);
- a profile with a secret-looking field is rejected (no secret fields
  anywhere);
- a profile with an unknown task kind is rejected (the task enum is the
  closed vocabulary);
- a one-shot-cli declaration whose `models` is empty or absent VALIDATES
  (R1-001 correction: which packs are installed is install-specific data
  — S4 — so the installed set may be resolved from the local-only install
  preset (T5) instead of the tracked profile), and a per-model `entry`
  override (binary + argv_template, R3-001 correction: per-family CLI
  entry points) validates with the same absolute-path and
  additionalProperties guards as the top-level entry.

Stdlib only — no pytest, no jsonschema dependency (the check.sh python
gate is stdlib-only): the validation below is a minimal JSON Schema
subset validator implementing exactly the keywords this schema uses. A
guard test proves the schema never uses a keyword the validator does not
implement, so a green run can never be a vacuous pass.
"""

import json
import re
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CONTRACTS = REPO_ROOT / "contracts"
SCHEMA_PATH = CONTRACTS / "local-profile-v1.schema.json"
USAGE_SCHEMA_PATH = CONTRACTS / "usage-v1.schema.json"
RESIDENT_FIXTURE = CONTRACTS / "local-profile-v1-resident-fixture.json"
ONE_SHOT_FIXTURE = CONTRACTS / "local-profile-v1-one-shot-fixture.json"
# T2 (odd/tasks/local-provider-core.md): the real Neutrino-2 adapter
# declaration must validate against the schema exactly like the fixtures.
NEUTRINO2_PROFILE = REPO_ROOT / "providers" / "neutrino-2" / "local-profile.json"
# T3 (odd/tasks/local-provider-core.md): the real mflux one-shot adapter
# declaration must validate against the schema exactly like the fixtures.
MFLUX_PROFILE = REPO_ROOT / "providers" / "mflux" / "local-profile.json"
# T4 (odd/tasks/local-provider-core.md): the real jev-audio adapter
# declaration must validate against the schema exactly like the fixtures.
JEV_AUDIO_PROFILE = REPO_ROOT / "providers" / "jev-audio" / "local-profile.json"

# The JSON Schema keywords the minimal validator below implements. The
# guard test fails loudly if the schema ever uses a keyword outside this
# set, so the validator can never silently ignore a constraint.
SUPPORTED_KEYWORDS = frozenset({
    "$schema", "title", "description", "type", "required", "properties",
    "additionalProperties", "enum", "items", "minItems", "pattern",
    "default", "minimum", "maximum", "allOf", "if", "then",
})


def _type_ok(value, expected):
    if expected == "object":
        return isinstance(value, dict)
    if expected == "array":
        return isinstance(value, list)
    if expected == "string":
        return isinstance(value, str)
    if expected == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if expected == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if expected == "boolean":
        return isinstance(value, bool)
    raise AssertionError("unsupported schema type: %r" % (expected,))


def validate(instance, schema, path="$"):
    """Validate `instance` against `schema`; return the list of error
    strings (empty list == valid). Supports exactly the keywords in
    SUPPORTED_KEYWORDS; anything else is a hard failure, never ignored."""
    errors = []

    expected_type = schema.get("type")
    if expected_type is not None:
        if not _type_ok(instance, expected_type):
            errors.append("%s: expected type %s, got %s"
                          % (path, expected_type, type(instance).__name__))
            return errors

    if isinstance(instance, dict):
        for key in schema.get("required", []):
            if key not in instance:
                errors.append("%s: missing required key %r" % (path, key))
        properties = schema.get("properties", {})
        for key, subschema in properties.items():
            if key in instance:
                errors.extend(validate(instance[key], subschema,
                                       "%s.%s" % (path, key)))
        additional = schema.get("additionalProperties", True)
        if additional is False:
            for key in instance:
                if key not in properties:
                    errors.append("%s: undeclared property %r is not allowed"
                                  % (path, key))

    if isinstance(instance, list):
        items = schema.get("items")
        if isinstance(items, dict):
            for index, item in enumerate(instance):
                errors.extend(validate(item, items,
                                       "%s[%d]" % (path, index)))
        if "minItems" in schema and len(instance) < schema["minItems"]:
            errors.append("%s: array has %d items, minimum is %d"
                          % (path, len(instance), schema["minItems"]))

    if isinstance(instance, str):
        pattern = schema.get("pattern")
        if pattern is not None and not re.search(pattern, instance):
            errors.append("%s: %r does not match pattern %r"
                          % (path, instance, pattern))

    if isinstance(instance, (int, float)) and not isinstance(instance, bool):
        if "minimum" in schema and instance < schema["minimum"]:
            errors.append("%s: %r is below minimum %r"
                          % (path, instance, schema["minimum"]))
        if "maximum" in schema and instance > schema["maximum"]:
            errors.append("%s: %r is above maximum %r"
                          % (path, instance, schema["maximum"]))

    if "enum" in schema and instance not in schema["enum"]:
        errors.append("%s: %r is not one of %r"
                      % (path, instance, schema["enum"]))

    for subschema in schema.get("allOf", []):
        errors.extend(validate(instance, subschema, path))

    if "if" in schema:
        if validate(instance, schema["if"], path) == [] and "then" in schema:
            errors.extend(validate(instance, schema["then"], path))

    return errors


def _schema_keywords(node, found):
    """Collect every keyword used at a schema position (properties, items,
    if/then, allOf branches); property NAMES are data, not keywords."""
    if not isinstance(node, dict):
        return
    for key, value in node.items():
        found.add(key)
        if key == "properties" and isinstance(value, dict):
            for subschema in value.values():
                _schema_keywords(subschema, found)
        elif key in ("items", "if", "then") and isinstance(value, dict):
            _schema_keywords(value, found)
        elif key == "additionalProperties" and isinstance(value, dict):
            _schema_keywords(value, found)
        elif key == "allOf" and isinstance(value, list):
            for subschema in value:
                _schema_keywords(subschema, found)


def _property_names(node, acc):
    """Collect every property name declared anywhere in the schema."""
    if isinstance(node, dict):
        properties = node.get("properties")
        if isinstance(properties, dict):
            acc.update(properties.keys())
        for value in node.values():
            _property_names(value, acc)
    elif isinstance(node, list):
        for value in node:
            _property_names(value, acc)


class LocalProfileSchemaTest(unittest.TestCase):

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.usage_schema = json.loads(USAGE_SCHEMA_PATH.read_text())
        cls.resident = json.loads(RESIDENT_FIXTURE.read_text())
        cls.one_shot = json.loads(ONE_SHOT_FIXTURE.read_text())

    def test_same_draft_as_the_usage_v1_schema(self):
        # S10: the contract shares the existing draft/style of
        # contracts/usage-v1.schema.json — same $schema, same file home.
        self.assertEqual(self.schema["$schema"], self.usage_schema["$schema"])

    def test_schema_only_uses_keywords_the_validator_implements(self):
        # Guard against a vacuous green: every keyword in the schema must
        # be one the minimal validator above actually enforces.
        found = set()
        _schema_keywords(self.schema, found)
        unsupported = found - SUPPORTED_KEYWORDS
        self.assertEqual(
            unsupported, set(),
            "schema uses JSON Schema keywords the contract-test validator "
            "does not implement: %s" % sorted(unsupported))

    def test_model_identity_format_is_documented_in_the_schema(self):
        # S8: the identity is `<provider>+<model-id>`, never the bare model
        # id — documented in the schema descriptions.
        self.assertIn("<provider>+<model-id>", self.schema["description"])
        model_id_schema = self.schema["properties"]["models"]["items"] \
            ["properties"]["model_id"]
        self.assertIn("<provider>+<model-id>", model_id_schema["description"])

    def test_no_router_vocabulary_in_any_declared_property(self):
        # S7 (ADR 0003): no field may express model selection,
        # substitution, fallback or routing — enforced structurally by
        # additionalProperties:false, pinned here at the vocabulary level.
        names = set()
        _property_names(self.schema, names)
        router = re.compile(
            r"(?i)(fallback|substitut|rout|rewrit|prefer|select)")
        offenders = sorted(n for n in names if router.search(n))
        self.assertEqual(offenders, [],
                         "schema declares router vocabulary: %s" % offenders)

    def test_no_secret_field_names_anywhere_in_the_schema(self):
        # No secret fields anywhere (S4/S8): the tracked profile is
        # publishable content; install-specific secrets stay out.
        names = set()
        _property_names(self.schema, names)
        secret = re.compile(
            r"(?i)(secret|credential|password|api_key|token|auth)")
        offenders = sorted(n for n in names if secret.search(n))
        self.assertEqual(offenders, [],
                         "schema declares secret-looking fields: %s"
                         % offenders)


class FixtureValidationTest(unittest.TestCase):

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.resident = json.loads(RESIDENT_FIXTURE.read_text())
        cls.one_shot = json.loads(ONE_SHOT_FIXTURE.read_text())

    def test_resident_server_fixture_validates(self):
        errors = validate(self.resident, self.schema)
        self.assertEqual(errors, [],
                         "resident-server fixture must validate: %s"
                         % "; ".join(errors))

    def test_one_shot_cli_fixture_validates(self):
        errors = validate(self.one_shot, self.schema)
        self.assertEqual(errors, [],
                         "one-shot-cli fixture must validate: %s"
                         % "; ".join(errors))


class Neutrino2DeclarationValidationTest(unittest.TestCase):
    """T2 tripwire: the real adapter declaration under providers/
    neutrino-2/ is contract content — it must validate against the schema
    through the same public entry the fixtures use (load schema, load
    profile, validate). The fixture profiles above stay untouched."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.neutrino2 = json.loads(NEUTRINO2_PROFILE.read_text())

    def test_neutrino2_declaration_validates(self):
        errors = validate(self.neutrino2, self.schema)
        self.assertEqual(
            errors, [],
            "providers/neutrino-2/local-profile.json must validate against "
            "local-profile/v1: %s" % "; ".join(errors))


class MfluxDeclarationValidationTest(unittest.TestCase):
    """T3 tripwire: the real mflux adapter declaration under providers/
    mflux/ is contract content — it must validate against the schema
    through the same public entry the fixtures use (load schema, load
    profile, validate). The fixture profiles above stay untouched."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.mflux = json.loads(MFLUX_PROFILE.read_text())

    def test_mflux_declaration_validates(self):
        errors = validate(self.mflux, self.schema)
        self.assertEqual(
            errors, [],
            "providers/mflux/local-profile.json must validate against "
            "local-profile/v1: %s" % "; ".join(errors))

    def test_mflux_declaration_declares_no_installed_pack_inventory(self):
        # R1-001 (S4): which packs are installed is install-specific data
        # that stays local and unpublished — the tracked mflux declaration
        # must not carry the host's installed-pack inventory, so its
        # `models` list is empty and the installed set is resolved from
        # the local-only install preset (T5).
        self.assertEqual(self.mflux.get("models", []), [],
                         "the tracked mflux declaration must not carry "
                         "installed-pack inventory; models must be empty")


class JevAudioDeclarationValidationTest(unittest.TestCase):
    """T4 tripwire: the real jev-audio adapter declaration under
    providers/jev-audio/ is contract content — it must validate against
    the schema through the same public entry the fixtures use (load
    schema, load profile, validate). The fixture profiles above stay
    untouched. The jev-audio profile layer (jev_audio/profiles.py) stays
    the source of truth for its own pins: the declaration is a
    contract-conforming projection of that layer, never a second source."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.jev_audio = json.loads(JEV_AUDIO_PROFILE.read_text())

    def test_jev_audio_declaration_validates(self):
        errors = validate(self.jev_audio, self.schema)
        self.assertEqual(
            errors, [],
            "providers/jev-audio/local-profile.json must validate against "
            "local-profile/v1: %s" % "; ".join(errors))

    def test_jev_audio_declaration_carries_no_host_checkpoint_inventory(self):
        # T4/S4 (R1-001, as the mflux adapter established): the
        # model/checkpoint ids travel in the local-only install preset
        # (T5) — the tracked jev-audio declaration must not hardcode this
        # host's checkpoint, so its `models` list is empty. The pins stay
        # in the jev-audio profile layer (jev_audio/profiles.py, sourced
        # from the verified pins in jev_audio/pins.py): the source of
        # truth for its own pins, never duplicated here.
        self.assertEqual(self.jev_audio.get("models", []), [],
                         "the tracked jev-audio declaration must not carry "
                         "host checkpoint inventory; models must be empty")


class PresetResolvedModelsTest(unittest.TestCase):
    """R1-001 correction: a tracked one-shot-cli declaration may leave
    `models` empty or absent — the installed set is then resolved from the
    local-only install preset (T5). The schema must accept both forms,
    validated through the same public entry (load schema, validate)."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.one_shot = json.loads(ONE_SHOT_FIXTURE.read_text())

    def test_empty_models_list_validates(self):
        mutated = json.loads(json.dumps(self.one_shot))
        mutated["models"] = []
        errors = validate(mutated, self.schema)
        self.assertEqual(
            errors, [],
            "a one-shot-cli declaration with an empty models list must "
            "validate (installed set resolved from the local preset): %s"
            % "; ".join(errors))

    def test_absent_models_list_validates(self):
        mutated = json.loads(json.dumps(self.one_shot))
        del mutated["models"]
        errors = validate(mutated, self.schema)
        self.assertEqual(
            errors, [],
            "a one-shot-cli declaration without a models list must "
            "validate (installed set resolved from the local preset): %s"
            % "; ".join(errors))


class PerModelEntryOverrideTest(unittest.TestCase):
    """R3-001 correction: a one-shot-cli runtime whose CLI surface is
    per-model / per-family (mflux 0.24.0 exposes per-family entry points,
    not a single generic run) declares a per-model `entry` override with
    binary + argv_template. The override carries the same guards as the
    top-level one-shot entry: a command name (never an absolute path),
    argv tokens that never start with '/', and no undeclared property."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.one_shot = json.loads(ONE_SHOT_FIXTURE.read_text())

    def _with_override(self, override):
        mutated = json.loads(json.dumps(self.one_shot))
        mutated["models"][0]["entry"] = override
        return mutated

    def test_per_model_entry_override_validates(self):
        errors = validate(self._with_override({
            "binary": "mflux-generate-z-image-turbo",
            "argv_template": ["--model", "{model_id}"],
        }), self.schema)
        self.assertEqual(
            errors, [],
            "a per-model entry override must validate: %s"
            % "; ".join(errors))

    def test_override_with_absolute_binary_is_rejected(self):
        errors = validate(self._with_override({
            "binary": "/usr/local/bin/mflux-generate-z-image-turbo",
            "argv_template": ["--model", "{model_id}"],
        }), self.schema)
        self.assertTrue(
            errors,
            "a per-model entry override with an absolute binary must fail")

    def test_override_with_absolute_argv_token_is_rejected(self):
        errors = validate(self._with_override({
            "binary": "mflux-generate-z-image-turbo",
            "argv_template": ["/opt/models/pack", "{model_id}"],
        }), self.schema)
        self.assertTrue(
            errors,
            "a per-model entry override with an absolute argv token must "
            "fail")

    def test_override_with_undeclared_property_is_rejected(self):
        # additionalProperties:false stays intact on the override: a
        # router- or secret-shaped key inside it is an invalid profile.
        errors = validate(self._with_override({
            "binary": "mflux-generate-z-image-turbo",
            "argv_template": ["--model", "{model_id}"],
            "fallback_binary": "some-other-cli",
        }), self.schema)
        self.assertTrue(
            errors,
            "a per-model entry override with an undeclared property must "
            "fail")


class RejectionTests(unittest.TestCase):
    """Each rejection asserts the S7/S8 rule through the same public
    entry the fixtures use: load the schema, validate the mutated
    profile, require a non-empty error list."""

    @classmethod
    def setUpClass(cls):
        cls.schema = json.loads(SCHEMA_PATH.read_text())
        cls.resident = json.loads(RESIDENT_FIXTURE.read_text())
        cls.one_shot = json.loads(ONE_SHOT_FIXTURE.read_text())

    def test_fallback_or_substitute_model_field_is_rejected(self):
        # S7: a profile naming a fallback/substitute model must fail.
        mutated = json.loads(json.dumps(self.resident))
        mutated["fallback_model"] = "some-other-model"
        mutated["models"][0]["substitute_model"] = "yet-another-model"
        self.assertTrue(validate(mutated, self.schema),
                        "a profile naming a fallback/substitute model "
                        "must fail validation")

    def test_absolute_path_is_rejected(self):
        # S4/S8: no absolute host paths in the tracked profile — the
        # binary is a command name, argv entries never an absolute path.
        mutated = json.loads(json.dumps(self.one_shot))
        mutated["entry"]["binary"] = "/usr/local/bin/mflux"
        mutated["entry"]["argv_template"].append("/opt/models/pack")
        self.assertTrue(validate(mutated, self.schema),
                        "a profile with an absolute host path must fail "
                        "validation")

    def test_secret_looking_field_is_rejected(self):
        # No secret fields anywhere in the tracked profile.
        mutated = json.loads(json.dumps(self.resident))
        mutated["api_key"] = "sk-0123456789abcdef"
        mutated["entry"]["token"] = "hunter2"
        self.assertTrue(validate(mutated, self.schema),
                        "a profile with a secret-looking field must fail "
                        "validation")

    def test_unknown_task_kind_is_rejected(self):
        # The task enum is the closed vocabulary; an unknown kind fails.
        mutated = json.loads(json.dumps(self.resident))
        mutated["capabilities"][0]["task"] = "telepathy"
        self.assertTrue(validate(mutated, self.schema),
                        "a profile with an unknown task kind must fail "
                        "validation")


if __name__ == "__main__":
    unittest.main()