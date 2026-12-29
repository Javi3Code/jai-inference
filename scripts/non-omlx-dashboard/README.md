# non-OMLX local-model dashboard

Read-only collector for the local models the host serves **outside OMLX**: it
emits the normalized `local-model-stats/v1` JSON document and a static,
self-contained HTML dashboard page. Stdlib-only Python 3, no dependency, no
server, no daemon, no new port — one script run by hand or from any scheduler,
regenerating one HTML file per run.

Backing task/spike document: `odd/tasks/non-omlx-model-dashboard.md`.

## Usage

```bash
# text summary + static HTML (default --out: <tmp>/jai-non-omlx-dashboard.html)
python3 scripts/non-omlx-dashboard/collector.py

# normalized JSON on stdout + explicit HTML path
python3 scripts/non-omlx-dashboard/collector.py --json --out /tmp/non-omlx-dashboard.html

# no network reads: every provider is reported unavailable
python3 scripts/non-omlx-dashboard/collector.py --json --offline
```

Flags: `--json` (JSON document on stdout), `--out PATH` (static HTML page;
the only path ever written), `--offline` (no network reads), `--timeout
SECONDS` (HTTP GET timeout, default 5 s). The written HTML path and size are
reported on stderr, so `--json` keeps stdout pure JSON.

## Exit status (state-dump signal contract)

| Code | Meaning |
| --- | --- |
| `0` | complete: every non-OMLX provider in the table is `available` |
| `1` | partial: at least one declared provider is `unavailable`/absent, or no source is reachable (the output is still produced) |
| `2` | unusable: bad invocation, or the HTML output could not be written |

## Declared providers (table-driven)

| Provider | Runtime | Execution kind | Endpoint | In this increment |
| --- | --- | --- | --- | --- |
| `neutrino` | Fermion (`Neutrino-2`) | `resident-openai-http` | `http://127.0.0.1:8010` | live read-only adapter: `GET /health` + `GET /v1/models` + host `ps -o rss=` |
| `nan` | `nan-proxy` | `resident-openai-http` | `http://127.0.0.1:8083` | declared seam — reported `unavailable`, reason `no source: ...` |
| `jev-audio` | `jev-tiny-mlx` | `one-shot-cli` | — | declared seam — `unavailable`, `no source: ...` |
| `mflux` | `mflux` | `one-shot-cli` | — | declared seam — `unavailable`, `no source: ...` |
| `omlx` | `omlx` | `resident-openai-http` | — | `out-of-scope`; OMLX (:8000) is auth-gated and **never contacted** |

## Normalized record — `local-model-stats/v1`

One record per model (never per request), defined by
`local-model-stats-v1.schema.json` and exercised by
`fixtures/sample-document.json`. Every record carries `schema`, `provider`,
`runtime`, `model_id`, `model_identity` (`<provider>+<model-id>`),
`execution_kind`, `endpoint`, `web_ui`, `state`
(`available` | `unavailable` | `out-of-scope`), optional `reason`,
`last_seen` and an `absent` map (group → `no source` reason).

Field groups (each present group carries `source` and `observed_at`):
`health`, `model`, `memory`, `spec`, `knobs`, `performance`, `control`,
`traffic`.

Binding rules:

- **Read-only**: HTTP `GET` only plus the host `ps` read; never a POST, never a
  chat/completion request, never start/stop/load/unload.
- **No secrets**: never contacts OMLX `:8000`, never reads a key file; a `401`
  reports exactly `needs api key`. Credential-shaped strings are scrubbed before
  rendering.
- **Absent-never-zero**: a stat the source cannot supply is omitted, never `0`;
  a group with no source is omitted and listed in `absent`. Today `control` and
  `traffic` have no source for Neutrino-2 (nothing meters `:8010`), so they are
  honestly absent and render as «sin datos».
- **Link, not scrape**: the runtime's own web UI (`http://127.0.0.1:8010/`) is
  rendered as a link only for an available record — never a dead link, never a
  DOM/API dependency.
- **Never routing** (ADR 0003/0004): the adapter chooses only what to read,
  never a model.

## Tests

```bash
python3 -m unittest discover -s scripts/non-omlx-dashboard -p 'test_*.py'
```

Stdlib `unittest` only; every HTTP case drives a local `http.server` stub (no
live server, no live model). Wired into `scripts/check.sh`'s `python`
component: fast mode compiles this directory, `JAI_ALLOW_HEAVY_CHECKS=1
scripts/check.sh python --full` runs this suite.

## Files

| File | Role |
| --- | --- |
| `collector.py` | CLI entry point: collect, JSON/text output, static HTML write, exit status |
| `adapters.py` | provider table + the Fermion/Neutrino-2 read-only adapter + seam adapters + record builder |
| `render.py` | self-contained static HTML (Spanish copy, inline CSS, dark/light) and text summary |
| `local-model-stats-v1.schema.json` | the normalized record schema (code-local fixture read by the tests) |
| `schema_validator.py` | minimal draft-07-subset validator (stdlib only) for that schema |
| `fixtures/sample-document.json` | deterministic fixture document used by the schema and HTML golden tests |
| `test_local_model_stats.py`, `test_fermion_adapter.py`, `test_html_export.py` | the stdlib `unittest` suites |

Removable: deleting this directory removes the whole view; nothing else in the
tree depends on it.
