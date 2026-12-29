#!/usr/bin/env python3
"""Static, self-contained HTML/text rendering for the non-OMLX dashboard.

Spanish copy, inline CSS only, no external reference of any kind (no link,
no script, no font, no image, no @import): the export reads only the
normalized local-model-stats/v1 document and writes one file. Absent groups
render as «sin datos» — never a zero placeholder — and a web-UI link is only
emitted for a live, available record (never a dead link).
"""

from __future__ import annotations

import html

import adapters

GROUP_LABELS = {
    "health": "Salud",
    "model": "Modelo",
    "memory": "Memoria",
    "spec": "Decodificación especulativa",
    "knobs": "Ajustes del runtime",
    "performance": "Rendimiento",
    "control": "Capa de control",
    "traffic": "Tráfico",
}

FIELD_LABELS = {
    "health": {
        "reachable": "Alcanzable",
        "status": "Estado",
        "version": "Versión",
        "uptime_s": "Uptime (s)",
        "pid": "PID",
        "port": "Puerto",
        "reason": "Motivo",
    },
    "model": {
        "model_id": "Modelo",
        "context_window": "Ventana de contexto (tokens)",
    },
    "memory": {
        "resident_gb": "Memoria residente (GB, runtime)",
        "rss_bytes": "RSS del host (bytes)",
    },
    "spec": {
        "spec_enabled": "Decodificación especulativa",
        "spec_label": "Etiqueta",
        "spec_mode": "Modo",
        "spec_tau": "Tau",
    },
    "knobs": {
        "kv_label": "KV",
        "max_seq": "Secuencia máxima",
    },
    "performance": {
        "decode_tok_s": "Decode (tok/s)",
        "prefill_s": "Prefill (s)",
        "samples": "Muestras",
    },
    "control": {},
    "traffic": {
        "requests": "Peticiones",
        "errors": "Errores",
        "error_rate": "Tasa de error",
        "p50_ms": "p50 (ms)",
        "p95_ms": "p95 (ms)",
        "last_request_at": "Última petición",
        "prompt_tokens": "Tokens de prompt",
        "completion_tokens": "Tokens de completion",
        "reasoning_tokens": "Tokens de razonamiento",
        "cached_tokens": "Tokens cacheados",
    },
}

CONTROL_SUBLABELS = {
    "limits": "Límites",
    "queue": "Cola",
    "ledger": "Ledger",
}

CONTROL_FIELD_LABELS = {
    "limits": {
        "max_concurrent": "Concurrencia máxima",
        "rpm_limit": "Límite RPM",
        "enforced": "Aplicado",
    },
    "queue": {
        "in_use": "En uso",
        "oldest_wait_ms": "Espera más antigua (ms)",
        "shed_total": "Descartadas",
        "timed_out_total": "Tiempos agotados",
    },
    "ledger": {
        "mode": "Modo",
        "ceiling": "Techo",
        "live_leases": "Leases vivas",
    },
}

CSS = """
:root {
  color-scheme: light dark;
  --bg: #f5f5f2;
  --fg: #1c1c1a;
  --muted: #5f5f59;
  --card: #ffffff;
  --border: #d8d8d2;
  --accent: #2f6f4f;
  --warn: #8a5a00;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #111312;
    --fg: #e8e8e3;
    --muted: #9b9b94;
    --card: #1a1d1b;
    --border: #2d322e;
    --accent: #7fc49a;
    --warn: #d9a54a;
  }
}
* { box-sizing: border-box; }
body {
  margin: 0;
  padding: 24px;
  background: var(--bg);
  color: var(--fg);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto,
    Helvetica, Arial, sans-serif;
  font-size: 14px;
  line-height: 1.45;
  font-variant-numeric: tabular-nums;
}
header.page, footer.page { max-width: 1400px; margin: 0 auto 16px; }
h1 { font-size: 20px; margin: 0 0 6px; }
.totals { font-size: 15px; font-weight: 600; margin: 0 0 4px; }
.sub { color: var(--muted); margin: 0; }
main {
  max-width: 1400px;
  margin: 0 auto;
  display: grid;
  gap: 16px;
  grid-template-columns: repeat(auto-fill, minmax(380px, 1fr));
  align-items: start;
}
.card {
  background: var(--card);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 14px 16px;
}
.card-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 6px;
}
.card-head h2 { font-size: 16px; margin: 0; }
.identity { color: var(--muted); font-weight: 400; font-size: 12px; }
.badge {
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  padding: 2px 7px;
  border-radius: 999px;
  border: 1px solid var(--border);
  white-space: nowrap;
}
.badge-available { color: var(--accent); border-color: var(--accent); }
.badge-unavailable { color: var(--warn); border-color: var(--warn); }
.badge-out-of-scope { color: var(--muted); }
.meta, .provenance, .reason { color: var(--muted); font-size: 12px; }
.meta, .state-line, .link-line { margin: 4px 0; }
.state-line { color: var(--warn); }
.group { border-top: 1px solid var(--border); padding: 8px 0 4px; }
.group h3 { font-size: 12px; text-transform: uppercase; letter-spacing: 0.05em;
  color: var(--muted); margin: 0 0 4px; }
.group table { width: 100%; border-collapse: collapse; }
.group th {
  text-align: left;
  font-weight: 400;
  color: var(--muted);
  padding: 2px 8px 2px 0;
  vertical-align: top;
  white-space: nowrap;
}
.group td { padding: 2px 0; word-break: break-word; }
.absent { margin: 0; color: var(--muted); font-style: italic; }
code {
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
}
a { color: var(--accent); }
"""


def state_label(record):
    """Human badge text (Spanish) and css suffix for a record state."""
    state = record.get("state")
    if state == "available":
        return ("disponible", "available")
    if state == "out-of-scope":
        return ("fuera de alcance", "out-of-scope")
    reason = str(record.get("reason", ""))
    if reason.startswith("no source") or reason.startswith("offline"):
        return ("sin datos", "unavailable")
    return ("no responde", "unavailable")


def totals_line(summary):
    return "Disponibles: %d · Sin datos: %d · Fuera de alcance: %d · Declarados: %d" % (
        int(summary.get("available", 0)),
        int(summary.get("unavailable", 0)),
        int(summary.get("out_of_scope", 0)),
        int(summary.get("declared", 0)),
    )


def _summarize(records):
    summary = {"declared": len(records), "available": 0,
               "unavailable": 0, "out_of_scope": 0}
    for record in records:
        state = record.get("state")
        if state == "available":
            summary["available"] += 1
        elif state == "unavailable":
            summary["unavailable"] += 1
        elif state == "out-of-scope":
            summary["out_of_scope"] += 1
    return summary


def field_label(group, key):
    label = FIELD_LABELS.get(group, {}).get(key)
    if label:
        return label
    if group == "control" and "." in key:
        sub, subkey = key.split(".", 1)
        sublabel = CONTROL_SUBLABELS.get(sub, sub)
        subfield = CONTROL_FIELD_LABELS.get(sub, {}).get(subkey, subkey)
        return "%s · %s" % (sublabel, subfield)
    return key


def _iter_rows(group, data):
    for key, value in data.items():
        if key in ("source", "observed_at"):
            continue
        if isinstance(value, dict):
            for subkey, subvalue in value.items():
                yield ("%s.%s" % (key, subkey), subvalue)
        else:
            yield (key, value)


def format_value(group, key, value):
    if isinstance(value, bool):
        return "sí" if value else "no"
    if key == "rss_bytes" and isinstance(value, int):
        return "%s B (%.2f GiB)" % (format(value, ","), value / (1024 ** 3))
    if isinstance(value, float):
        text = ("%.4f" % value).rstrip("0").rstrip(".")
        return text or "0"
    if isinstance(value, int):
        return str(value)
    if value is None:
        return "sin datos"
    return adapters.redact_sensitive(str(value))


def source_label(source):
    if isinstance(source, dict):
        return ", ".join("%s=%s" % (key, value) for key, value in source.items())
    if source is None:
        return "sin datos"
    return str(source)


def _render_group(record, group, absent):
    group_label = GROUP_LABELS[group]
    escaped_label = html.escape(group_label)
    if group in record and isinstance(record[group], dict):
        data = record[group]
        rows = []
        for key, value in _iter_rows(group, data):
            rows.append(
                "<tr><th>%s</th><td>%s</td></tr>"
                % (
                    html.escape(field_label(group, key)),
                    html.escape(format_value(group, key.split(".", 1)[-1], value)),
                )
            )
        provenance = "fuente: %s · observado: %s" % (
            source_label(data.get("source")),
            data.get("observed_at", "sin datos"),
        )
        return (
            '<section class="group" data-group="%s"><h3>%s</h3>'
            "<table>%s</table>"
            '<p class="provenance">%s</p></section>'
            % (group, escaped_label, "".join(rows), html.escape(provenance))
        )
    reason = adapters.redact_sensitive(str(absent.get(group, "no source")))
    return (
        '<section class="group group-absent" data-group="%s"><h3>%s</h3>'
        '<p class="absent">sin datos <span class="reason">(%s)</span></p>'
        "</section>" % (group, escaped_label, html.escape(reason))
    )


def render_card(record):
    provider = str(record.get("provider", "?"))
    identity = record.get("model_identity")
    label, css = state_label(record)
    parts = []
    parts.append(
        '<section class="card" data-provider="%s" data-state="%s">'
        % (
            html.escape(provider, quote=True),
            html.escape(str(record.get("state", "")), quote=True),
        )
    )
    title = html.escape(provider)
    if identity:
        title += ' <span class="identity">%s</span>' % html.escape(str(identity))
    parts.append(
        '<header class="card-head"><h2>%s</h2><span class="badge badge-%s">%s</span></header>'
        % (title, css, html.escape(label))
    )

    meta_parts = []
    if record.get("runtime"):
        meta_parts.append("runtime: %s" % html.escape(str(record["runtime"])))
    if record.get("execution_kind"):
        meta_parts.append("ejecución: %s" % html.escape(str(record["execution_kind"])))
    if record.get("endpoint"):
        meta_parts.append("endpoint: <code>%s</code>" % html.escape(str(record["endpoint"])))
    if record.get("last_seen"):
        meta_parts.append("visto: %s" % html.escape(str(record["last_seen"])))
    if meta_parts:
        parts.append('<p class="meta">%s</p>' % " · ".join(meta_parts))

    if record.get("state") != "available":
        reason = adapters.redact_sensitive(str(record.get("reason", "sin datos")))
        parts.append(
            '<p class="state-line">%s: <code>%s</code></p>'
            % (html.escape(label), html.escape(reason))
        )
    elif record.get("web_ui"):
        parts.append(
            '<p class="link-line"><a href="%s">Abrir la interfaz web del runtime</a></p>'
            % html.escape(str(record["web_ui"]), quote=True)
        )

    absent = record.get("absent") or {}
    groups_html = [
        _render_group(record, group, absent) for group in adapters.GROUP_NAMES
    ]
    parts.append('<div class="groups">%s</div>' % "".join(groups_html))
    parts.append("</section>")
    return "\n".join(parts)


def render_html(document):
    """Render the whole document as one self-contained static HTML page."""
    records = document.get("records", [])
    generated_at = str(document.get("generated_at", ""))
    schema_id = str(document.get("schema", adapters.SCHEMA_ID))
    summary = document.get("summary") or _summarize(records)

    parts = [
        "<!DOCTYPE html>",
        '<html lang="es">',
        "<head>",
        '<meta charset="utf-8">',
        '<meta name="viewport" content="width=device-width, initial-scale=1">',
        "<title>JAI · Modelos locales no-OMLX</title>",
        "<style>%s</style>" % CSS,
        "</head>",
        "<body>",
        '<header class="page">',
        "<h1>Modelos locales no-OMLX</h1>",
        '<p class="totals" id="totals">%s</p>' % html.escape(totals_line(summary)),
        (
            '<p class="sub">Vista de solo lectura · nunca contacta OMLX ni lee claves'
            " · esquema <code>%s</code> · generado <time>%s</time></p>"
            % (html.escape(schema_id), html.escape(generated_at))
        ),
        "</header>",
        "<main>",
    ]
    for record in records:
        parts.append(render_card(record))
    parts.append("</main>")
    parts.append(
        '<footer class="page"><p class="provenance">Generado por '
        "<code>scripts/non-omlx-dashboard/collector.py</code> — regenerar en "
        "cada ejecución; ningún servicio ni puerto nuevo.</p></footer>"
    )
    parts.append("</body>")
    parts.append("</html>")
    return "\n".join(parts) + "\n"


def render_text(document):
    """Plain-text summary (default stdout form when --json is not given)."""
    records = document.get("records", [])
    schema_id = str(document.get("schema", adapters.SCHEMA_ID))
    summary = document.get("summary") or _summarize(records)
    lines = [
        "Modelos locales no-OMLX — %s — generado %s"
        % (schema_id, document.get("generated_at", "")),
        totals_line(summary),
        "",
    ]
    for record in records:
        label, _ = state_label(record)
        header = "[%s] %s" % (label, record.get("provider", "?"))
        if record.get("model_identity"):
            header += " · %s" % record["model_identity"]
        if record.get("endpoint"):
            header += " · %s" % record["endpoint"]
        lines.append(header)
        if record.get("state") != "available" and record.get("reason"):
            lines.append("  motivo: %s" % record["reason"])
        absent = record.get("absent") or {}
        for group in adapters.GROUP_NAMES:
            if group in record and isinstance(record[group], dict):
                data = record[group]
                rendered = []
                for key, value in _iter_rows(group, data):
                    rendered.append(
                        "%s=%s"
                        % (key, format_value(group, key.split(".", 1)[-1], value))
                    )
                lines.append(
                    "  %s: %s (fuente: %s)"
                    % (GROUP_LABELS[group].lower(), " · ".join(rendered),
                       source_label(data.get("source")))
                )
            elif record.get("state") != "available":
                continue
            else:
                lines.append(
                    "  %s: sin datos (%s)"
                    % (GROUP_LABELS[group].lower(), absent.get(group, "no source"))
                )
        lines.append("")
    return "\n".join(lines).rstrip("\n") + "\n"
