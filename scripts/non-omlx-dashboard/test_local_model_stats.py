#!/usr/bin/env python3
"""T1 tests: the local-model-stats/v1 schema, fixture and validator.

Stdlib unittest only. Reads the shared fixture
(scripts/non-omlx-dashboard/local-model-stats-v1.schema.json) the same way the
repository's other contract tripwires do: one fixture file, read by the tests.
"""

import json
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import schema_validator  # noqa: E402

SCHEMA_PATH = HERE / "local-model-stats-v1.schema.json"
FIXTURE_PATH = HERE / "fixtures" / "sample-document.json"

GROUP_NAMES = ("health", "model", "memory", "spec", "knobs", "performance", "control", "traffic")


def load_schema():
    with SCHEMA_PATH.open(encoding="utf-8") as handle:
        return json.load(handle)


def load_fixture():
    with FIXTURE_PATH.open(encoding="utf-8") as handle:
        return json.load(handle)


class SchemaShapeTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()

    def test_wire_identity_is_local_model_stats_v1(self):
        self.assertEqual(self.schema["properties"]["schema"]["const"], "local-model-stats/v1")

    def test_record_requires_identity_and_state_fields(self):
        required = set(self.schema["required"])
        for field in ("schema", "provider", "model_id", "model_identity",
                      "execution_kind", "endpoint", "last_seen", "state"):
            self.assertIn(field, required)

    def test_every_group_is_declared_with_source_and_observed_at(self):
        definitions = self.schema["definitions"]
        for group in GROUP_NAMES:
            self.assertIn(group, self.schema["properties"], group)
            definition = definitions[group]
            self.assertEqual(definition["type"], "object", group)
            self.assertIn("source", definition["required"], group)
            self.assertIn("observed_at", definition["required"], group)
            self.assertIn("source", definition["properties"], group)
            self.assertIn("observed_at", definition["properties"], group)
            self.assertFalse(definition["additionalProperties"], group)

    def test_absent_map_reasons_and_known_groups(self):
        absent = self.schema["definitions"]["absent"]
        self.assertEqual(set(absent["propertyNames"]["enum"]), set(GROUP_NAMES))
        self.assertGreaterEqual(absent["additionalProperties"]["minLength"], 1)


class FixtureValidationTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()
        self.fixture = load_fixture()

    def test_fixture_envelope_shape(self):
        self.assertEqual(self.fixture["schema"], "local-model-stats/v1")
        self.assertIsInstance(self.fixture["records"], list)
        self.assertEqual(set(self.fixture["summary"]),
                         {"declared", "available", "unavailable", "out_of_scope"})

    def test_fixture_records_validate_against_schema(self):
        self.assertGreaterEqual(len(self.fixture["records"]), 1)
        for record in self.fixture["records"]:
            errors = schema_validator.validate(record, self.schema)
            self.assertEqual(errors, [], "%s: %s" % (record.get("provider"), errors))

    def test_fixture_covers_available_unavailable_and_out_of_scope(self):
        states = {record["state"] for record in self.fixture["records"]}
        self.assertEqual(states, {"available", "unavailable", "out-of-scope"})

    def test_absent_groups_have_no_placeholder_values(self):
        available = [r for r in self.fixture["records"] if r["state"] == "available"][0]
        for group in available["absent"]:
            self.assertNotIn(group, available,
                             "absent group %s must not carry placeholder fields" % group)


class ValidatorTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()
        self.record = load_fixture()["records"][0]

    def test_unknown_top_level_key_is_rejected(self):
        record = dict(self.record)
        record["bogus"] = 1
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(errors)
        self.assertTrue(any("bogus" in e for e in errors), errors)

    def test_unknown_group_key_is_rejected(self):
        record = dict(self.record)
        record["health"] = dict(record["health"])
        record["health"]["extra_metric"] = 1
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(errors)
        self.assertTrue(any("extra_metric" in e for e in errors), errors)

    def test_invalid_execution_kind_is_rejected(self):
        record = dict(self.record)
        record["execution_kind"] = "streaming-magic"
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(any("execution_kind" in e for e in errors), errors)

    def test_invalid_state_is_rejected(self):
        record = dict(self.record)
        record["state"] = "great"
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(any("state" in e for e in errors), errors)

    def test_wrong_type_for_uptime_is_rejected(self):
        record = dict(self.record)
        record["health"] = dict(record["health"])
        record["health"]["uptime_s"] = "a while"
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(any("uptime_s" in e for e in errors), errors)

    def test_absent_field_is_valid(self):
        record = dict(self.record)
        record["health"] = dict(record["health"])
        del record["health"]["uptime_s"]
        self.assertEqual(schema_validator.validate(record, self.schema), [])

    def test_missing_identity_field_is_rejected(self):
        record = dict(self.record)
        del record["model_identity"]
        errors = schema_validator.validate(record, self.schema)
        self.assertTrue(any("model_identity" in e for e in errors), errors)


if __name__ == "__main__":
    unittest.main()
