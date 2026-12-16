#!/usr/bin/env bash
# scripts/model-registry.sh — one read-only view of the models the two local
# providers expose: omlx and nan.
#
# This is the cheapest form of the audit's "Model Registry" (S5): a single
# aggregation script, NOT a service. It only GETs /v1/models from hosts that
# may already be running; it never starts, stops, or probe-launches any model
# server, and it never reads, prints, or sends credentials.
#
# Usage:
#   scripts/model-registry.sh [--help]
#
# Output is tab-separated (awk -F'\t' friendly), one header row plus one row
# per model:
#
#   provider  model  context  capability
#
# A provider that is down, unreachable, or answers an error prints one
# "-- unavailable" row and the script continues with the next provider.
#
# Endpoints (override with environment variables):
#   OMLX_MODELS_URL          default http://127.0.0.1:8082/v1/models
#   NAN_MODELS_URL           default http://127.0.0.1:8083/v1/models
#   MODEL_REGISTRY_TIMEOUT   curl timeout in seconds (default 10)
#
# Why the omlx default is the proxy on :8082 and not the upstream on :8000:
# the upstream requires an API key, and this script never handles keys. The
# omlx-client proxy (default serve port, see providers/omlx/src/config.rs)
# serves the same catalog without one. Point OMLX_MODELS_URL at whatever
# endpoint you prefer; the nan default is the local nan relay.
#
# JSON parsing uses jq when available, else python3. Exit status: 0 when the
# view was printed (individual providers may be unavailable), 2 when curl or
# a JSON parser is missing.

set -euo pipefail

usage() {
  # Print the header comment block (lines 2+ until the first non-comment).
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
}

for arg in "$@"; do
  case "$arg" in
    --help|-h) usage; exit 0 ;;
    *) echo "unknown argument: $arg" >&2; usage >&2; exit 2 ;;
  esac
done

OMLX_MODELS_URL="${OMLX_MODELS_URL:-http://127.0.0.1:8082/v1/models}"
NAN_MODELS_URL="${NAN_MODELS_URL:-http://127.0.0.1:8083/v1/models}"
CURL_TIMEOUT="${MODEL_REGISTRY_TIMEOUT:-10}"

if ! command -v curl >/dev/null 2>&1; then
  echo "model-registry: curl is required but was not found" >&2
  exit 2
fi

JQ=""
PY=""
if command -v jq >/dev/null 2>&1; then
  JQ="$(command -v jq)"
elif command -v python3 >/dev/null 2>&1; then
  PY="$(command -v python3)"
else
  echo "model-registry: need jq or python3 to parse the models JSON" >&2
  exit 2
fi

parse_models() {
  # parse_models <json-body> -> TSV rows: model<TAB>context<TAB>capability
  # Reads the OpenAI-style list shape both providers answer with:
  #   {"object":"list","data":[{"id":..., "max_model_len"|context_window|
  #    "max_input_tokens":..., "model_type"|mode:...}, ...]}
  local body="$1"
  if [ -n "$JQ" ]; then
    printf '%s' "$body" | "$JQ" -r '
      .data[]?
      | [ (.id // "?"),
          ((.max_model_len // .context_window // .max_input_tokens // "-") | tostring),
          (.model_type // .mode // "-") ]
      | @tsv'
  else
    printf '%s' "$body" | "$PY" -c '
import json, sys
try:
    data = json.loads(sys.stdin.read())
except ValueError:
    sys.exit(1)
items = data.get("data") if isinstance(data, dict) else None
if not isinstance(items, list):
    sys.exit(1)
for m in items:
    if not isinstance(m, dict):
        continue
    ctx = "-"
    for key in ("max_model_len", "context_window", "max_input_tokens"):
        if m.get(key) is not None:
            ctx = m[key]
            break
    cap = m.get("model_type") or m.get("mode") or "-"
    print("%s\t%s\t%s" % (m.get("id", "?"), ctx, cap))
'
  fi
}

report_provider() {
  # report_provider <provider-name> <models-url>
  # Prints one row per model, or one "-- unavailable" row. Never fails the
  # script: every failure mode ends in an unavailable row and a clean return.
  local provider="$1" url="$2" raw code body
  if raw="$(curl -sS -m "$CURL_TIMEOUT" -w $'\n%{http_code}' "$url" 2>/dev/null)"; then
    code="${raw##*$'\n'}"
    body="${raw%$'\n'*}"
    if [ "$code" = "200" ] && [ -n "$body" ]; then
      if parse_models "$body" | while IFS=$'\t' read -r id ctx cap; do
        printf '%s\t%s\t%s\t%s\n' "$provider" "$id" "$ctx" "$cap"
      done; then
        return 0
      fi
      printf '%s\t-- unavailable: malformed JSON response (%s)\t-\t-\n' "$provider" "$url"
      return 0
    fi
    if [ "$code" = "200" ]; then
      printf '%s\t-- unavailable: empty response (%s)\t-\t-\n' "$provider" "$url"
    else
      printf '%s\t-- unavailable: HTTP %s (%s)\t-\t-\n' "$provider" "$code" "$url"
    fi
    return 0
  fi
  printf '%s\t-- unavailable: endpoint unreachable (%s)\t-\t-\n' "$provider" "$url"
  return 0
}

printf 'provider\tmodel\tcontext\tcapability\n'
report_provider omlx "$OMLX_MODELS_URL"
report_provider nan "$NAN_MODELS_URL"