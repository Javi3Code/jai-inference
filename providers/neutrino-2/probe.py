#!/usr/bin/env python3
"""One-shot readiness probe for the Neutrino-2 local runtime profile.

T2 of `odd/tasks/local-provider-core.md` (S7, S8): this runner executes
the probe declared in `providers/neutrino-2/local-profile.json` against a
target base URL with a bounded timeout. It exits 0 only when BOTH hold:

  1. the runtime answers the declared probe path with the declared status
     (the resident `/health` endpoint, expected 200);
  2. the models list (`/v1/models`, the OpenAI-compatible listing the
     served endpoint documents) contains every declared model id.

ANTI-ROUTER (S7, ADR 0003): the core validates, identifies, probes and
admits — it never selects, substitutes or rewrites a model, endpoint or
parameter. A model id absent from the declared set is the named error
`model-absent`, never a fallback to whatever the runtime happens to list.
This runner is one-shot: it starts no resident process, no proxy, no
server, no daemon (S8), and it is not a model selector.

Stdlib only — no third-party dependency, matching the repo's portable
python suites.

Usage:
    probe.py [--base-url URL] [--profile PATH] [--timeout SECONDS]

  --base-url   target base URL (default: the declaration's entry host +
                port, loopback default 127.0.0.1)
  --profile    the declaration file (default: local-profile.json beside
                this script)
  --timeout    per-request bound in seconds (default: 5); a timeout ends
                the run with the named reason `unreachable`

Output contract (pinned by tests/test_probe.py):
  success          exit 0, stdout `PROBE OK identity=<provider>+<model-id> ...`
  any probe failure exit 1, stdout `PROBE FAIL reason=<name> detail=<...>`

Named failure reasons: `unreachable` (connect refused, timeout, or any
transport error), `unexpected-status` (a probed path answered a status
other than the declared one — including a 3xx redirect, which is never
followed), `model-absent` (a declared model id is not
listed — S7 named error, never a fallback), `invalid-payload` (the models
list is not the documented `{"object": "list", "data": [...]}` shape),
`invalid-profile` (the declaration is missing, unreadable or not a
resident-server profile).
"""

import argparse
import json
import socket
import sys
import urllib.error
import urllib.request
from pathlib import Path

PROVIDER_DIR = Path(__file__).resolve().parent
DEFAULT_PROFILE = PROVIDER_DIR / "local-profile.json"
# The OpenAI-compatible models listing every resident OpenAI-compatible
# server documents (registry row FermionResearch/Neutrino-2: GET
# /v1/models -> {"object": "list", "data": [...]}). Used when a model
# entry declares no per-model probe path override.
DEFAULT_MODELS_LIST_PATH = "/v1/models"
DEFAULT_TIMEOUT_SECONDS = 5.0

EXIT_OK = 0
EXIT_PROBE_FAILED = 1


def _fail(reason, detail):
    """End the run with a named reason — the S7 discipline: every
    rejection is named, never silent and never retried elsewhere."""
    sys.stdout.write("PROBE FAIL reason=%s detail=%s\n" % (reason, detail))
    raise SystemExit(EXIT_PROBE_FAILED)


def _load_profile(path):
    try:
        profile = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        _fail("invalid-profile",
              "cannot read declaration %s: %s" % (path, error))
    if not isinstance(profile, dict):
        _fail("invalid-profile", "declaration %s is not a JSON object"
              % (path))
    if profile.get("shape") != "resident-server":
        _fail("invalid-profile",
              "declaration %s has shape %r, expected resident-server"
              % (path, profile.get("shape")))
    return profile


def _base_url(profile, override):
    if override:
        return override.rstrip("/")
    entry = profile.get("entry") or {}
    host = entry.get("host") or "127.0.0.1"
    port = entry.get("port")
    if not isinstance(port, int):
        _fail("invalid-profile",
              "resident-server entry must declare an integer port")
    return "http://%s:%d" % (host, port)


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Never follow redirects (native review R3-RedirectFollowedAsHealthy /
    R4-RedirectBypassesDeclaredHealthStatus): the probe validates the
    declared path itself, so a 3xx answer on a declared path is reported
    to the caller as the named failure `unexpected-status` — the final
    status of a redirect chain is never presented as the declared path's
    answer, and the redirect target is never contacted."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


# Single opener for every probe request: default handlers minus redirect
# following (the _NoRedirectHandler subclass replaces the default
# HTTPRedirectHandler in build_opener).
_OPENER = urllib.request.build_opener(_NoRedirectHandler)


def _get(url, timeout):
    """GET `url` with a bounded timeout; return (status, body). Transport
    failures end the run with the named reason `unreachable` — the probe
    never retries against another endpoint (S7). Redirects are never
    followed: a 3xx answer surfaces as a real HTTP answer with status 3xx,
    which the caller reports as `unexpected-status` (R3/R4)."""
    request = urllib.request.Request(url, method="GET")
    try:
        with _OPENER.open(request, timeout=timeout) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        # A real HTTP answer with an unexpected status: the caller
        # reports it as `unexpected-status`, not as unreachable.
        return error.code, b""
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        _fail("unreachable", "%s: %s" % (url, error))


def _listed_model_ids(url, timeout):
    """Fetch the models list at `url` and return the set of listed ids.
    The documented shape is {"object": "list", "data": [{"id": ...}]};
    anything else is the named error `invalid-payload`."""
    status, body = _get(url, timeout)
    if status != 200:
        _fail("unexpected-status",
              "models list %s answered %d, expected 200" % (url, status))
    try:
        payload = json.loads(body.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as error:
        _fail("invalid-payload", "%s: body is not JSON: %s" % (url, error))
    data = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(data, list):
        _fail("invalid-payload",
              "%s: body is not the documented "
              '{"object": "list", "data": [...]} shape' % (url))
    return {item.get("id") for item in data if isinstance(item, dict)}


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="One-shot readiness probe for the Neutrino-2 local "
                    "runtime profile (no server, no proxy, no daemon).")
    parser.add_argument("--base-url", default=None,
                        help="target base URL (default: the declaration's "
                             "entry host + port)")
    parser.add_argument("--profile", default=str(DEFAULT_PROFILE),
                        help="the profile declaration file")
    parser.add_argument("--timeout", type=float,
                        default=DEFAULT_TIMEOUT_SECONDS,
                        help="per-request bound in seconds (default: %.1f)"
                             % DEFAULT_TIMEOUT_SECONDS)
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        parser.error("--timeout must be positive")

    profile = _load_profile(args.profile)
    base = _base_url(profile, args.base_url)

    # 1. Runtime health: the declared probe path must answer the
    #    declared status (S8: same-shaped health/probe across proxies).
    probe = profile.get("probe") or {}
    health_path = probe.get("path")
    expected_status = probe.get("expected_status")
    if not isinstance(health_path, str) or \
            not isinstance(expected_status, int):
        _fail("invalid-profile",
              "resident-server probe must declare {path, expected_status}")
    health_url = base + health_path
    status, _ = _get(health_url, args.timeout)
    if status != expected_status:
        _fail("unexpected-status",
              "health %s answered %d, expected %d"
              % (health_url, status, expected_status))

    # 2. Model presence: every declared model id must be listed — a
    #    missing id is the named error `model-absent`, never a fallback
    #    to another model (S7, ADR 0003).
    provider = profile.get("provider")
    identities = []
    for model in profile.get("models") or []:
        model_id = model.get("model_id") if isinstance(model, dict) else None
        if not isinstance(model_id, str) or not model_id:
            _fail("invalid-profile",
                  "every declared model must carry a model_id")
        models_path = (model.get("probe") or {}).get("health_path") \
            or DEFAULT_MODELS_LIST_PATH
        listed = _listed_model_ids(base + models_path, args.timeout)
        if model_id not in listed:
            _fail("model-absent",
                  "model %s is not listed at %s; no fallback (S7, ADR 0003)"
                  % (model_id, base + models_path))
        identities.append("%s+%s" % (provider, model_id))

    sys.stdout.write("PROBE OK identity=%s health=%s:%d\n"
                     % (",".join(identities), health_url, expected_status))
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())