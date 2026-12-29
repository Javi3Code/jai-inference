#!/usr/bin/env python3
"""T3 tests: the self-contained static HTML dashboard export."""

import json
import re
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import render  # noqa: E402

FIXTURE_PATH = HERE / "fixtures" / "sample-document.json"
TS = "2026-12-29T12:00:00Z"
ALL_GROUPS = ("health", "model", "memory", "spec", "knobs", "performance", "control", "traffic")
URL_RE = re.compile(r"https?://[^\s\"'<>]+")


def load_fixture():
    with FIXTURE_PATH.open(encoding="utf-8") as handle:
        return json.load(handle)


def unavailable_document(reason="needs api key", web_ui="http://127.0.0.1:8010/"):
    record = {
        "schema": "local-model-stats/v1",
        "provider": "neutrino",
        "runtime": "fermion",
        "model_id": None,
        "model_identity": None,
        "execution_kind": "resident-openai-http",
        "endpoint": "http://127.0.0.1:8010",
        "web_ui": web_ui,
        "state": "unavailable",
        "reason": reason,
        "last_seen": None,
        "health": {"source": "runtime", "observed_at": TS,
                   "reachable": False, "reason": reason},
        "absent": {group: "no source: provider unavailable" for group in ALL_GROUPS},
    }
    return {
        "schema": "local-model-stats/v1",
        "generated_at": TS,
        "records": [record],
        "summary": {"declared": 1, "available": 0,
                    "unavailable": 1, "out_of_scope": 0},
    }


class HtmlExportTests(unittest.TestCase):
    def setUp(self):
        self.fixture = load_fixture()
        self.html = render.render_html(self.fixture)

    def test_render_is_deterministic_golden(self):
        self.assertEqual(self.html, render.render_html(self.fixture))
        self.assertIn("<!DOCTYPE html>", self.html)
        self.assertIn('lang="es"', self.html)
        self.assertIn("tabular-nums", self.html)

    def test_renders_model_cards_and_totals(self):
        self.assertIn('data-provider="neutrino"', self.html)
        self.assertIn('data-state="available"', self.html)
        self.assertIn("neutrino+neutrino-2", self.html)
        self.assertIn("32768", self.html)
        self.assertIn("5.47", self.html)
        self.assertIn("Disponibles: 1 · Sin datos: 1 · Fuera de alcance: 1 · Declarados: 3",
                      self.html)
        self.assertIn("2026-12-29T12:00:00Z", self.html)

    def test_absent_groups_render_sin_datos(self):
        self.assertIn("sin datos", self.html.lower())
        self.assertIn("Capa de control", self.html)
        self.assertIn("Tráfico", self.html)
        self.assertIn("no source: no control-layer proxy fronts neutrino", self.html)
        self.assertIn("no source: no durable per-request record for neutrino", self.html)

    def test_only_declared_runtime_urls_appear(self):
        allowed = set()
        for record in self.fixture["records"]:
            for key in ("endpoint", "web_ui"):
                value = record.get(key)
                if value:
                    allowed.add(value)
        found = {match.rstrip(".,);") for match in URL_RE.findall(self.html)}
        self.assertTrue(found)
        self.assertLessEqual(found, allowed, found - allowed)
        self.assertFalse(any(":8000" in url for url in found), found)
        self.assertNotIn("<link", self.html)
        self.assertNotIn("<script", self.html)
        self.assertNotIn("@import", self.html)

    def test_unavailable_renders_no_responde_and_never_a_dead_link(self):
        html = render.render_html(unavailable_document())
        self.assertIn("no responde", html.lower())
        self.assertIn("needs api key", html)
        self.assertNotIn('href="http://127.0.0.1:8010/"', html)

    def test_out_of_scope_renders_fuera_de_alcance(self):
        self.assertIn("fuera de alcance", self.html.lower())
        self.assertIn("out of scope: non-OMLX view", self.html)

    def test_no_credential_is_rendered(self):
        document = unavailable_document(reason="needs api key")
        document["records"][0]["absent"]["traffic"] = "sk-super-secret-sentinel"
        html = render.render_html(document)
        self.assertNotIn("sk-super-secret-sentinel", html)

    def test_html_escapes_untrusted_values(self):
        document = unavailable_document(reason="<script>alert(1)</script>")
        html = render.render_html(document)
        self.assertNotIn("<script>alert(1)</script>", html)
        self.assertIn("&lt;script&gt;", html)


if __name__ == "__main__":
    unittest.main()
