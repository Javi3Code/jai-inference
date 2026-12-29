#!/usr/bin/env python3
"""Read-only collector for the non-OMLX local-model dashboard.

Stdlib only: one adapter per declared non-OMLX provider maps its read-only
source into the normalized local-model-stats/v1 record, prints the normalized
JSON document (--json) and/or a static self-contained HTML dashboard page
(--out). No server, no daemon, no port, no external dependency; it never sends
a chat/completion request, never contacts OMLX :8000 and never reads a key
file.

Usage:
  python3 scripts/non-omlx-dashboard/collector.py [--json] [--out PATH]
      [--offline] [--timeout SECONDS]

Exit status (state-dump signal contract):
  0  complete  — every non-OMLX provider in the table is available
  1  partial   — at least one declared provider is unavailable/absent, or no
                 source is reachable (the output is still produced)
  2  unusable  — bad invocation, or the HTML output could not be written

Output default: the text summary on stdout; the static HTML page is
regenerated on each run at --out PATH (default: the system temp directory,
jai-non-omlx-dashboard.html). Never writes any other path.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import adapters  # noqa: E402
import render  # noqa: E402

SCHEMA_ID = adapters.SCHEMA_ID
DEFAULT_HTML_NAME = "jai-non-omlx-dashboard.html"


def default_out_path():
    return os.path.join(tempfile.gettempdir(), DEFAULT_HTML_NAME)


def summarize(records):
    summary = {
        "declared": len(records),
        "available": 0,
        "unavailable": 0,
        "out_of_scope": 0,
    }
    for record in records:
        state = record.get("state")
        if state == "available":
            summary["available"] += 1
        elif state == "unavailable":
            summary["unavailable"] += 1
        elif state == "out-of-scope":
            summary["out_of_scope"] += 1
    return summary


def build_document(records, generated_at):
    return {
        "schema": SCHEMA_ID,
        "generated_at": generated_at,
        "records": list(records),
        "summary": summarize(records),
    }


def collect(providers=None, *, timeout=adapters.DEFAULT_TIMEOUT, offline=False,
            clock=adapters.utc_now):
    """Run one adapter per declared provider and return the document."""
    declarations = list(adapters.PROVIDERS if providers is None else providers)
    generated_at = clock()
    records = []
    for decl in declarations:
        if decl.adapter == "fermion":
            if offline:
                records.append(adapters.offline_record(decl, clock=clock))
            else:
                records.append(
                    adapters.probe_fermion(decl, timeout=timeout, clock=clock)
                )
        elif decl.adapter == "declared-seam":
            records.append(adapters.probe_seam(decl, clock=clock))
        elif decl.adapter == "out-of-scope":
            records.append(adapters.probe_out_of_scope(decl, clock=clock))
        else:
            records.append(
                adapters.unavailable_record(
                    decl, "no source: unknown adapter %r" % decl.adapter
                )
            )
    return build_document(records, generated_at)


def exit_status(document):
    """0 complete, 1 partial: every non-out-of-scope provider must be available."""
    relevant = [
        record for record in document.get("records", [])
        if record.get("state") != "out-of-scope"
    ]
    if not relevant:
        return 1
    if all(record.get("state") == "available" for record in relevant):
        return 0
    return 1


def build_parser():
    parser = argparse.ArgumentParser(
        prog="non-omlx-dashboard",
        description=(
            "Read-only dashboard collector for non-OMLX local models "
            "(normalized local-model-stats/v1 + static HTML)."
        ),
    )
    parser.add_argument(
        "--json", action="store_true",
        help="print the normalized local-model-stats/v1 document as JSON on stdout",
    )
    parser.add_argument(
        "--out", metavar="PATH", default=default_out_path(),
        help="write the self-contained static HTML dashboard to PATH "
             "(default: %(default)s)",
    )
    parser.add_argument(
        "--offline", action="store_true",
        help="make no network reads; every provider is reported unavailable",
    )
    parser.add_argument(
        "--timeout", type=float, default=adapters.DEFAULT_TIMEOUT,
        help="HTTP GET timeout in seconds (default: %(default)s)",
    )
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.timeout <= 0:
        print("non-omlx-dashboard: --timeout must be > 0", file=sys.stderr)
        return 2
    document = collect(timeout=args.timeout, offline=args.offline)
    try:
        page = render.render_html(document)
        with open(args.out, "w", encoding="utf-8") as handle:
            handle.write(page)
    except OSError as exc:
        print(
            "non-omlx-dashboard: cannot write %s: %s" % (args.out, exc),
            file=sys.stderr,
        )
        return 2
    print(
        "non-omlx-dashboard: wrote %s (%d bytes)"
        % (args.out, os.path.getsize(args.out)),
        file=sys.stderr,
    )
    if args.json:
        json.dump(document, sys.stdout, indent=2, ensure_ascii=False)
        sys.stdout.write("\n")
    else:
        sys.stdout.write(render.render_text(document))
    return exit_status(document)


if __name__ == "__main__":
    sys.exit(main())
