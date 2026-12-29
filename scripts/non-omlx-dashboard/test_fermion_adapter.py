#!/usr/bin/env python3
"""T2 tests: the Fermion / Neutrino-2 read-only adapter and the collector.

Stdlib unittest only. Every HTTP case runs against a local
http.server stub bound to 127.0.0.1:0 — no live Fermion, no live server,
no chat/completion request ever sent.
"""

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import adapters  # noqa: E402
import collector  # noqa: E402
import schema_validator  # noqa: E402

FIXED_TS = "2026-12-29T12:00:00Z"
SCHEMA_PATH = HERE / "local-model-stats-v1.schema.json"
COLLECTOR_PATH = HERE / "collector.py"


def fixed_clock():
    return FIXED_TS


def load_schema():
    with SCHEMA_PATH.open(encoding="utf-8") as handle:
        return json.load(handle)


def healthy_payload():
    return {
        "status": "ok",
        "auth_required": False,
        "version": "0.3.29",
        "port": 8010,
        "pid": os.getpid(),
        "uptime_s": 2465.7,
        "model": "neutrino-2",
        "resident_gb": 5.47,
        "spec_enabled": True,
        "spec_label": "draft-tree",
        "kv_label": "Fermion-KV (Balanced)",
        "max_seq": 32768,
        "last_spec_tau": 1.53,
        "last_decode_tok_s": 61.43,
    }


MODELS_PAYLOAD = {
    "object": "list",
    "data": [{"id": "neutrino-2", "object": "model",
              "owned_by": "fermion-research", "context_window": 32768}],
}


class _StubHandler(BaseHTTPRequestHandler):
    def _record(self):
        self.server.requests.append((self.command, self.path))

    def do_GET(self):
        self._record()
        route = self.server.routes.get(self.path)
        if route is None:
            self._send(404, b'{"error":"not found"}')
            return
        status, payload, delay = route
        if delay:
            time.sleep(delay)
        if isinstance(payload, bytes):
            data = payload
        else:
            data = json.dumps(payload).encode("utf-8")
        self._send(status, data)

    def do_POST(self):
        self._record()
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        self._send(405, b'{"error":"method not allowed"}')

    def _send(self, status, data):
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, fmt, *fmt_args):
        pass


class _StubServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, routes):
        super().__init__(("127.0.0.1", 0), _StubHandler)
        self.routes = routes
        self.requests = []


def run_stub(routes, fn):
    server = _StubServer(routes)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = "http://127.0.0.1:%d" % server.server_port
        return fn(base, server)
    finally:
        server.shutdown()
        server.server_close()


def decl_for(base):
    return adapters.ProviderDecl(
        provider="neutrino",
        runtime="fermion",
        execution_kind="resident-openai-http",
        endpoint=base,
        web_ui=base + "/",
        adapter="fermion",
    )


def free_closed_port():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


class FermionHealthyAdapterTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()

    def test_healthy_stub_yields_exact_normalized_record(self):
        def check(base, server):
            document = collector.collect([decl_for(base)], timeout=5.0, clock=fixed_clock)
            return document, server

        routes = {
            "/health": (200, healthy_payload(), 0),
            "/v1/models": (200, MODELS_PAYLOAD, 0),
        }
        document, server = run_stub(routes, check)
        self.assertEqual(document["schema"], "local-model-stats/v1")
        self.assertEqual(document["generated_at"], FIXED_TS)
        self.assertEqual(len(document["records"]), 1)
        record = document["records"][0]

        self.assertEqual(record["schema"], "local-model-stats/v1")
        self.assertEqual(record["provider"], "neutrino")
        self.assertEqual(record["model_id"], "neutrino-2")
        self.assertEqual(record["model_identity"], "neutrino+neutrino-2")
        self.assertEqual(record["execution_kind"], "resident-openai-http")
        self.assertEqual(record["state"], "available")
        self.assertEqual(record["last_seen"], FIXED_TS)
        self.assertTrue(record["endpoint"].startswith("http://127.0.0.1:"))
        self.assertEqual(record["web_ui"], record["endpoint"] + "/")

        health = record["health"]
        self.assertEqual(health["source"], "runtime")
        self.assertEqual(health["observed_at"], FIXED_TS)
        self.assertIs(health["reachable"], True)
        self.assertEqual(health["status"], "ok")
        self.assertEqual(health["version"], "0.3.29")
        self.assertEqual(health["port"], 8010)
        self.assertEqual(health["pid"], os.getpid())
        self.assertEqual(health["uptime_s"], 2465.7)

        model = record["model"]
        self.assertEqual(model["source"], "runtime")
        self.assertEqual(model["model_id"], "neutrino-2")
        self.assertEqual(model["context_window"], 32768)

        memory = record["memory"]
        self.assertEqual(memory["resident_gb"], 5.47)
        self.assertIsInstance(memory["rss_bytes"], int)
        self.assertGreater(memory["rss_bytes"], 0)
        self.assertEqual(memory["source"],
                         {"resident_gb": "runtime", "rss_bytes": "host"})

        spec = record["spec"]
        self.assertIs(spec["spec_enabled"], True)
        self.assertEqual(spec["spec_label"], "draft-tree")
        self.assertEqual(spec["spec_tau"], 1.53)
        self.assertNotIn("spec_mode", spec)

        knobs = record["knobs"]
        self.assertEqual(knobs["kv_label"], "Fermion-KV (Balanced)")
        self.assertEqual(knobs["max_seq"], 32768)

        performance = record["performance"]
        self.assertEqual(performance["source"], "runtime")
        self.assertEqual(performance["decode_tok_s"], 61.43)
        self.assertNotIn("prefill_s", performance)

        self.assertNotIn("control", record)
        self.assertNotIn("traffic", record)
        self.assertIn("control", record["absent"])
        self.assertIn("traffic", record["absent"])
        self.assertTrue(record["absent"]["control"].startswith("no source"))
        self.assertTrue(record["absent"]["traffic"].startswith("no source"))

        self.assertEqual(schema_validator.validate(record, self.schema), [])
        self.assertEqual(document["summary"],
                         {"declared": 1, "available": 1,
                          "unavailable": 0, "out_of_scope": 0})
        self.assertEqual(collector.exit_status(document), 0)

    def test_collector_only_sends_get_and_never_a_chat_request(self):
        def check(base, server):
            collector.collect([decl_for(base)], timeout=5.0, clock=fixed_clock)
            return list(server.requests)

        routes = {
            "/health": (200, healthy_payload(), 0),
            "/v1/models": (200, MODELS_PAYLOAD, 0),
        }
        requests = run_stub(routes, check)
        self.assertEqual(requests, [("GET", "/health"), ("GET", "/v1/models")])
        methods = {method for method, _ in requests}
        self.assertEqual(methods, {"GET"})
        paths = {path for _, path in requests}
        self.assertNotIn("/v1/chat/completions", paths)

    def test_missing_uptime_is_absent_never_zero(self):
        payload = healthy_payload()
        del payload["uptime_s"]

        def check(base, server):
            return collector.collect([decl_for(base)], timeout=5.0,
                                     clock=fixed_clock)["records"][0]

        record = run_stub({"/health": (200, payload, 0),
                           "/v1/models": (200, MODELS_PAYLOAD, 0)}, check)
        self.assertNotIn("uptime_s", record["health"])
        self.assertIsNone(record["health"].get("uptime_s"))
        self.assertEqual(schema_validator.validate(record, load_schema()), [])

    def test_missing_recent_response_metadata_marks_performance_absent(self):
        payload = healthy_payload()
        del payload["last_decode_tok_s"]
        del payload["last_spec_tau"]

        def check(base, server):
            return collector.collect([decl_for(base)], timeout=5.0,
                                     clock=fixed_clock)["records"][0]

        record = run_stub({"/health": (200, payload, 0),
                           "/v1/models": (200, MODELS_PAYLOAD, 0)}, check)
        self.assertNotIn("performance", record)
        self.assertIn("performance", record["absent"])
        self.assertTrue(record["absent"]["performance"].startswith("no source"))
        self.assertNotIn("spec_tau", record["spec"])
        self.assertEqual(schema_validator.validate(record, load_schema()), [])

    def test_spec_enabled_false_is_preserved_not_treated_as_absent(self):
        payload = healthy_payload()
        payload["spec_enabled"] = False

        def check(base, server):
            return collector.collect([decl_for(base)], timeout=5.0,
                                     clock=fixed_clock)["records"][0]

        record = run_stub({"/health": (200, payload, 0),
                           "/v1/models": (200, MODELS_PAYLOAD, 0)}, check)
        self.assertIs(record["spec"]["spec_enabled"], False)

    def test_models_failure_keeps_health_and_omits_model_group(self):
        def check(base, server):
            return collector.collect([decl_for(base)], timeout=5.0,
                                     clock=fixed_clock)["records"][0]

        record = run_stub({"/health": (200, healthy_payload(), 0),
                           "/v1/models": (500, {"error": "boom"}, 0)}, check)
        self.assertEqual(record["state"], "available")
        self.assertNotIn("model", record)
        self.assertIn("model", record["absent"])
        self.assertTrue(record["absent"]["model"].startswith("no source"))
        self.assertNotIn("context_window", json.dumps(record))
        self.assertEqual(schema_validator.validate(record, load_schema()), [])


class FermionFailureTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()

    def test_401_reports_needs_api_key_and_no_credential(self):
        no_credential_sentinel = "sk-super-secret-sentinel"

        def check(base, server):
            document = collector.collect([decl_for(base)], timeout=5.0,
                                         clock=fixed_clock)
            return document, server

        routes = {"/health": (401, {"error": "unauthorized"}, 0)}
        document, server = run_stub(routes, check)
        record = document["records"][0]
        self.assertEqual(record["state"], "unavailable")
        self.assertEqual(record["reason"], "needs api key")
        self.assertIs(record["health"]["reachable"], False)
        self.assertEqual(record["health"]["reason"], "needs api key")
        self.assertIsNone(record["model_identity"])
        self.assertIsNone(record["last_seen"])
        self.assertEqual(collector.exit_status(document), 1)
        self.assertEqual(server.requests, [("GET", "/health")])
        dumped = json.dumps(document)
        self.assertIn("needs api key", dumped)
        self.assertNotIn(no_credential_sentinel, dumped)
        self.assertNotIn("Authorization", dumped)
        self.assertEqual(schema_validator.validate(record, self.schema), [])

    def test_timeout_is_honest_unavailable_and_exits_partial(self):
        def check(base, server):
            return collector.collect([decl_for(base)], timeout=0.15,
                                     clock=fixed_clock)

        routes = {"/health": (200, healthy_payload(), 0.6)}
        document = run_stub(routes, check)
        record = document["records"][0]
        self.assertEqual(record["state"], "unavailable")
        self.assertEqual(record["reason"], "timeout")
        self.assertIs(record["health"]["reachable"], False)
        self.assertEqual(collector.exit_status(document), 1)
        self.assertEqual(schema_validator.validate(record, self.schema), [])

    def test_unreachable_endpoint_is_honest_unavailable(self):
        base = "http://127.0.0.1:%d" % free_closed_port()
        document = collector.collect([decl_for(base)], timeout=1.0,
                                     clock=fixed_clock)
        record = document["records"][0]
        self.assertEqual(record["state"], "unavailable")
        self.assertTrue(record["reason"].startswith("endpoint unreachable"),
                        record["reason"])
        self.assertIs(record["health"]["reachable"], False)
        self.assertEqual(collector.exit_status(document), 1)
        self.assertEqual(schema_validator.validate(record, self.schema), [])


class ProviderTableTests(unittest.TestCase):
    def setUp(self):
        self.schema = load_schema()

    def test_default_table_declares_neutrino_and_absent_seams(self):
        providers = {d.provider: d for d in adapters.PROVIDERS}
        self.assertEqual(list(providers),
                         ["neutrino", "nan", "jev-audio", "mflux", "omlx"])
        neutrino = providers["neutrino"]
        self.assertEqual(neutrino.endpoint, "http://127.0.0.1:8010")
        self.assertEqual(neutrino.web_ui, "http://127.0.0.1:8010/")
        self.assertEqual(neutrino.execution_kind, "resident-openai-http")
        self.assertEqual(providers["nan"].endpoint, "http://127.0.0.1:8083")
        self.assertEqual(providers["jev-audio"].execution_kind, "one-shot-cli")
        self.assertIsNone(providers["jev-audio"].endpoint)
        self.assertEqual(providers["mflux"].execution_kind, "one-shot-cli")
        self.assertIsNone(providers["omlx"].endpoint)
        for decl in adapters.PROVIDERS:
            if decl.endpoint:
                self.assertNotIn(":8000", decl.endpoint)
                self.assertNotIn(":8082", decl.endpoint)

    def test_offline_collect_contacts_nothing_and_reports_absent_providers(self):
        document = collector.collect(offline=True, clock=fixed_clock)
        by_provider = {r["provider"]: r for r in document["records"]}
        self.assertEqual(by_provider["neutrino"]["state"], "unavailable")
        self.assertIn("offline", by_provider["neutrino"]["reason"])
        for provider in ("nan", "jev-audio", "mflux"):
            record = by_provider[provider]
            self.assertEqual(record["state"], "unavailable", provider)
            self.assertTrue(record["reason"].startswith("no source"), provider)
            for group in adapters.GROUP_NAMES:
                self.assertNotIn(group, record)
                self.assertIn(group, record["absent"])
        omlx = by_provider["omlx"]
        self.assertEqual(omlx["state"], "out-of-scope")
        self.assertIsNone(omlx["endpoint"])
        for record in document["records"]:
            self.assertEqual(schema_validator.validate(record, self.schema), [],
                             record["provider"])
        self.assertEqual(document["summary"],
                         {"declared": 5, "available": 0,
                          "unavailable": 4, "out_of_scope": 1})
        self.assertEqual(collector.exit_status(document), 1)

    def test_exit_status_semantics(self):
        def doc(states):
            records = []
            for index, state in enumerate(states):
                records.append({"provider": "p%d" % index, "state": state})
            return {"records": records}

        self.assertEqual(collector.exit_status(doc(["available"])), 0)
        self.assertEqual(collector.exit_status(doc(["available", "out-of-scope"])), 0)
        self.assertEqual(collector.exit_status(doc(["available", "unavailable"])), 1)
        self.assertEqual(collector.exit_status(doc(["unavailable"])), 1)
        self.assertEqual(collector.exit_status(doc(["out-of-scope"])), 1)


class CliNoSecretsTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="non-omlx-cli-")
        self.home = Path(self.tmp) / "home"
        self.home.mkdir()
        omlx_dir = self.home / ".omlx"
        omlx_dir.mkdir()
        (omlx_dir / "settings.json").write_text(
            '{"auth": {"api_key": "sk-super-secret-sentinel"}}', encoding="utf-8")
        self.out_dir = Path(self.tmp) / "out"
        self.out_dir.mkdir()
        self.out_path = self.out_dir / "dashboard.html"

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_offline_cli_with_empty_home_reads_no_key_file_and_writes_only_out(self):
        env = os.environ.copy()
        env["HOME"] = str(self.home)
        env["TMPDIR"] = str(self.home)
        proc = subprocess.run(
            [sys.executable, str(COLLECTOR_PATH), "--json", "--offline",
             "--out", str(self.out_path)],
            capture_output=True, text=True, env=env, timeout=30,
        )
        self.assertEqual(proc.returncode, 1, proc.stderr)
        document = json.loads(proc.stdout)
        self.assertEqual(document["schema"], "local-model-stats/v1")
        self.assertEqual(len(document["records"]), 5)
        dumped = proc.stdout
        self.assertNotIn("sk-super-secret-sentinel", dumped)
        self.assertNotIn("sk-super-secret-sentinel", proc.stderr)
        self.assertTrue(self.out_path.is_file())
        html = self.out_path.read_text(encoding="utf-8")
        self.assertNotIn("sk-super-secret-sentinel", html)
        self.assertNotIn("needs api key", html)
        # Only the pre-existing .omlx dir under HOME: no stray scratch writes.
        self.assertEqual(sorted(p.name for p in self.home.iterdir()), [".omlx"])

    def test_out_write_failure_exits_2(self):
        env = os.environ.copy()
        env["HOME"] = str(self.home)
        env["TMPDIR"] = str(self.home)
        missing_dir_file = Path(self.tmp) / "no-such-dir" / "dashboard.html"
        proc = subprocess.run(
            [sys.executable, str(COLLECTOR_PATH), "--json", "--offline",
             "--out", str(missing_dir_file)],
            capture_output=True, text=True, env=env, timeout=30,
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)


if __name__ == "__main__":
    unittest.main()
