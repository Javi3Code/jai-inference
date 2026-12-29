#!/usr/bin/env python3
"""Read-only provider adapters for the non-OMLX local-model dashboard.

Every adapter maps one declared non-OMLX provider's read-only source into the
same normalized local-model-stats/v1 record
(local-model-stats-v1.schema.json).

Binding rules (odd/tasks/non-omlx-model-dashboard.md S5/S7, invariants):
  * Read-only: HTTP GET only plus the host `ps -o rss=` read. Never a POST,
    never a chat/completion request, never start/stop/load/unload, never a
    daemon or port.
  * No secrets: never contacts OMLX :8000 and never reads any key file. A
    read source that answers 401 reports exactly "needs api key".
  * Absent-never-zero: a stat a source cannot supply is omitted, never 0.
    A group with no source is omitted and listed under `absent` with a
    "no source" reason.
  * No routing: an adapter only chooses what to read, never a model.
"""

from __future__ import annotations

import json
import re
import socket
import subprocess
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone

SCHEMA_ID = "local-model-stats/v1"
GROUP_NAMES = (
    "health",
    "model",
    "memory",
    "spec",
    "knobs",
    "performance",
    "control",
    "traffic",
)
SOURCE_TOKENS = ("runtime", "host", "control-layer", "traffic")
DEFAULT_TIMEOUT = 5.0

NEUTRINO_ENDPOINT = "http://127.0.0.1:8010"
NAN_ENDPOINT = "http://127.0.0.1:8083"
OMLX_OUT_OF_SCOPE_REASON = (
    "out of scope: non-OMLX view; OMLX (port 8000) is auth-gated and never contacted"
)


@dataclass(frozen=True)
class ProviderDecl:
    """One declared non-OMLX provider in the adapter table."""

    provider: str
    runtime: str
    execution_kind: str
    endpoint: str | None
    web_ui: str | None
    adapter: str
    reason: str | None = None


# Table-driven declarations: one live adapter today (Fermion/Neutrino-2) plus
# the declared seams for every other non-OMLX provider. Seams report
# "unavailable" with a "no source" reason, never zero; OMLX is out of scope
# and is never contacted.
PROVIDERS = (
    ProviderDecl(
        provider="neutrino",
        runtime="fermion",
        execution_kind="resident-openai-http",
        endpoint=NEUTRINO_ENDPOINT,
        web_ui=NEUTRINO_ENDPOINT + "/",
        adapter="fermion",
    ),
    ProviderDecl(
        provider="nan",
        runtime="nan-proxy",
        execution_kind="resident-openai-http",
        endpoint=NAN_ENDPOINT,
        web_ui=None,
        adapter="declared-seam",
        reason=("no source: adapter seam only; the nan Prometheus /metrics "
                "adapter lands with T5"),
    ),
    ProviderDecl(
        provider="jev-audio",
        runtime="jev-tiny-mlx",
        execution_kind="one-shot-cli",
        endpoint=None,
        web_ui=None,
        adapter="declared-seam",
        reason=("no source: one-shot CLI, no resident daemon; per-run receipts "
                "land with odd/tasks/media-one-shot-observability.md"),
    ),
    ProviderDecl(
        provider="mflux",
        runtime="mflux",
        execution_kind="one-shot-cli",
        endpoint=None,
        web_ui=None,
        adapter="declared-seam",
        reason=("no source: one-shot runs; run receipts land with "
                "odd/tasks/media-one-shot-observability.md"),
    ),
    ProviderDecl(
        provider="omlx",
        runtime="omlx",
        execution_kind="resident-openai-http",
        endpoint=None,
        web_ui=None,
        adapter="out-of-scope",
        reason=OMLX_OUT_OF_SCOPE_REASON,
    ),
)

_REDACT_PATTERNS = (
    re.compile(r"sk-[A-Za-z0-9._-]{8,}"),
    re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._-]{8,}"),
    re.compile(r"(?i)\b(api[_-]?key|access[_-]?token|token|secret|password)\s*[=:]\s*\S+"),
)


def utc_now():
    """Current UTC time as ISO-8601 (seconds precision, Z suffix)."""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def redact_sensitive(text):
    """Defense-in-depth scrub for credential-shaped substrings in rendered text."""
    redacted = text
    for pattern in _REDACT_PATTERNS:
        redacted = pattern.sub("[redactado]", redacted)
    return redacted


class ProbeError(Exception):
    """A read failed; .reason is the honest machine-readable reason."""

    def __init__(self, reason):
        super().__init__(reason)
        self.reason = reason


def _is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def http_get_json(url, timeout):
    """Read-only GET of a JSON endpoint. Never sends a body or a credential."""
    request = urllib.request.Request(
        url, headers={"Accept": "application/json"}, method="GET"
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            status = response.status
            body = response.read()
    except urllib.error.HTTPError as exc:
        try:
            exc.close()
        except Exception:
            pass
        if exc.code == 401:
            raise ProbeError("needs api key") from None
        raise ProbeError("HTTP %d" % exc.code) from None
    except (socket.timeout, TimeoutError):
        raise ProbeError("timeout") from None
    except urllib.error.URLError as exc:
        reason = exc.reason
        if isinstance(reason, (socket.timeout, TimeoutError)):
            raise ProbeError("timeout") from None
        raise ProbeError("endpoint unreachable: %s" % (reason,)) from None
    except OSError as exc:
        raise ProbeError("endpoint unreachable: %s" % (exc,)) from None
    if status != 200:
        raise ProbeError("HTTP %d" % status)
    try:
        return json.loads(body.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        raise ProbeError("malformed JSON response") from None


def host_rss_bytes(pid):
    """Host-observed RSS for pid via `ps -o rss=` (KiB in, bytes out)."""
    try:
        completed = subprocess.run(
            ["ps", "-o", "rss=", "-p", str(pid)],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    text = completed.stdout.strip()
    if completed.returncode != 0 or not text.isdigit():
        return None
    kib = int(text)
    if kib <= 0:
        return None
    return kib * 1024


def _group(source, observed_at, fields):
    group = {"source": source, "observed_at": observed_at}
    group.update(fields)
    return group


def make_record(
    decl,
    *,
    state,
    model_id=None,
    model_identity=None,
    reason=None,
    groups=None,
    absent=None,
    last_seen=None,
):
    """Build one normalized local-model-stats/v1 record."""
    record = {
        "schema": SCHEMA_ID,
        "provider": decl.provider,
        "runtime": decl.runtime,
        "model_id": model_id,
        "model_identity": model_identity,
        "execution_kind": decl.execution_kind,
        "endpoint": decl.endpoint,
        "web_ui": decl.web_ui,
        "state": state,
        "last_seen": last_seen,
    }
    if reason is not None:
        record["reason"] = reason
    groups = groups or {}
    absent = absent or {}
    absent_map = {}
    for group in GROUP_NAMES:
        if group in groups:
            record[group] = groups[group]
        else:
            absent_map[group] = absent.get(group, "no source")
    record["absent"] = absent_map
    return record


def unavailable_record(decl, reason, *, observed_at=None):
    """Honest unavailable row: every group absent with the given reason."""
    absent = {group: reason for group in GROUP_NAMES}
    return make_record(decl, state="unavailable", reason=reason, absent=absent)


def offline_record(decl, *, clock=utc_now):
    clock()
    reason = "offline: network read disabled (--offline)"
    return unavailable_record(decl, reason)


def probe_fermion(decl, *, timeout=DEFAULT_TIMEOUT, clock=utc_now):
    """Fermion/Neutrino-2 adapter: GET /health + GET /v1/models + host ps RSS."""
    observed_at = clock()
    try:
        health = http_get_json(decl.endpoint + "/health", timeout)
    except ProbeError as exc:
        return _fermion_unavailable(decl, exc.reason, observed_at)
    if not isinstance(health, dict):
        return _fermion_unavailable(decl, "malformed /health response", observed_at)

    groups = {}
    absent = {}

    health_fields = {}
    for key in ("status", "version"):
        value = health.get(key)
        if isinstance(value, str):
            health_fields[key] = value
    for key in ("pid", "port"):
        value = health.get(key)
        if _is_int(value):
            health_fields[key] = value
    uptime = health.get("uptime_s")
    if _is_number(uptime):
        health_fields["uptime_s"] = uptime
    # Canonical key order: source, observed_at, reachable, then fields.
    health_group = {"source": "runtime", "observed_at": observed_at, "reachable": True}
    health_group.update(health_fields)
    groups["health"] = health_group

    # Model facts from GET /v1/models; record-level identity falls back to
    # the runtime-reported model name in /health when the catalog read fails.
    model_id = health.get("model") if isinstance(health.get("model"), str) else None
    try:
        models = http_get_json(decl.endpoint + "/v1/models", timeout)
    except ProbeError as exc:
        absent["model"] = "no source: /v1/models read failed (%s)" % exc.reason
    else:
        item = None
        data = models.get("data") if isinstance(models, dict) else None
        if isinstance(data, list) and data and isinstance(data[0], dict):
            item = data[0]
        if item is None:
            absent["model"] = "no source: /v1/models returned no model row"
        else:
            model_fields = {}
            served_id = item.get("id")
            if isinstance(served_id, str):
                model_id = served_id
                model_fields["model_id"] = served_id
            context_window = item.get("context_window")
            if _is_int(context_window):
                model_fields["context_window"] = context_window
            if model_fields:
                groups["model"] = _group("runtime", observed_at, model_fields)
            else:
                absent["model"] = "no source: /v1/models carried no model facts"

    # Memory: runtime-reported resident_gb + host-observed rss_bytes for pid.
    memory_fields = {}
    memory_sources = {}
    resident_gb = health.get("resident_gb")
    if _is_number(resident_gb):
        memory_fields["resident_gb"] = resident_gb
        memory_sources["resident_gb"] = "runtime"
    pid = health.get("pid")
    if _is_int(pid):
        rss_bytes = host_rss_bytes(pid)
        if rss_bytes is not None:
            memory_fields["rss_bytes"] = rss_bytes
            memory_sources["rss_bytes"] = "host"
    if memory_fields:
        if len(memory_sources) > 1:
            source = memory_sources
        else:
            source = next(iter(memory_sources.values()))
        groups["memory"] = _group(source, observed_at, memory_fields)
    else:
        absent["memory"] = "no source: no resident_gb in /health and no host RSS"

    # Speculative decoding state: /health + recent-response metadata.
    spec_fields = {}
    if isinstance(health.get("spec_enabled"), bool):
        spec_fields["spec_enabled"] = health["spec_enabled"]
    if isinstance(health.get("spec_label"), str):
        spec_fields["spec_label"] = health["spec_label"]
    if _is_number(health.get("last_spec_tau")):
        spec_fields["spec_tau"] = health["last_spec_tau"]
    if spec_fields:
        groups["spec"] = _group("runtime", observed_at, spec_fields)
    else:
        absent["spec"] = "no source: no speculative-decoding state in /health"

    # Other runtime knobs.
    knob_fields = {}
    if isinstance(health.get("kv_label"), str):
        knob_fields["kv_label"] = health["kv_label"]
    if _is_int(health.get("max_seq")):
        knob_fields["max_seq"] = health["max_seq"]
    if knob_fields:
        groups["knobs"] = _group("runtime", observed_at, knob_fields)
    else:
        absent["knobs"] = "no source: no runtime knobs in /health"

    # Recent-response performance metadata (never a synthetic request).
    perf_fields = {}
    if _is_number(health.get("last_decode_tok_s")):
        perf_fields["decode_tok_s"] = health["last_decode_tok_s"]
    if _is_number(health.get("last_prefill_s")):
        perf_fields["prefill_s"] = health["last_prefill_s"]
    if _is_int(health.get("last_samples")):
        perf_fields["samples"] = health["last_samples"]
    if perf_fields:
        groups["performance"] = _group("runtime", observed_at, perf_fields)
    else:
        absent["performance"] = "no source: no recent-response metadata in /health"

    absent["control"] = (
        "no source: no control-layer proxy fronts neutrino on %s" % decl.endpoint
    )
    absent["traffic"] = "no source: no durable per-request record for neutrino"

    identity = "%s+%s" % (decl.provider, model_id) if model_id else None
    return make_record(
        decl,
        state="available",
        model_id=model_id,
        model_identity=identity,
        groups=groups,
        absent=absent,
        last_seen=observed_at,
    )


def _fermion_unavailable(decl, reason, observed_at):
    health_group = {
        "source": "runtime",
        "observed_at": observed_at,
        "reachable": False,
        "reason": reason,
    }
    absent = {group: "no source: provider unavailable" for group in GROUP_NAMES}
    return make_record(
        decl,
        state="unavailable",
        reason=reason,
        groups={"health": health_group},
        absent=absent,
    )


def probe_seam(decl, *, clock=utc_now):
    """Declared future-provider seam: reported unavailable, never zero."""
    clock()
    reason = decl.reason or "no source: adapter seam only"
    return unavailable_record(decl, reason)


def probe_out_of_scope(decl, *, clock=utc_now):
    """OMLX is out of scope for this non-OMLX view and is never contacted."""
    clock()
    reason = decl.reason or OMLX_OUT_OF_SCOPE_REASON
    absent = {group: "out of scope: never contacted" for group in GROUP_NAMES}
    return make_record(decl, state="out-of-scope", reason=reason, absent=absent)
