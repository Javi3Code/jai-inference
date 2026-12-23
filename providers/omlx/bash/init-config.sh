#!/usr/bin/env bash
# init-config.sh — create the machine-local config, outside any git repository.
#
# Convention: every component keeps its machine-specific settings in
#     ~/ai_suite/configs/<component>/env.json
# so secrets and host details never enter a repository. Plain JSON on purpose:
# jq, yq and python3 can all read it.
#
# Usage:
#     bash/init-config.sh [--dry-run] [--force]
#
# Environment:
#     OMLX_CONFIG_DIR   directory to write (default ~/ai_suite/configs/omlx)
#     OMLX_SETTINGS_PATH  OMLX settings used to fill the defaults
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN="${OMLX_BIN:-$ROOT/target/release/omlx-client}"
TARGET_DIR="${OMLX_CONFIG_DIR:-$HOME/ai_suite/configs/omlx}"
TARGET="$TARGET_DIR/env.json"
SETTINGS="${OMLX_SETTINGS_PATH:-$HOME/.omlx/settings.json}"
DRY_RUN=0
FORCE=0

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
}

for argument in "$@"; do
    case "$argument" in
        --dry-run) DRY_RUN=1 ;;
        --force) FORCE=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'init-config: unknown argument %s\n' "$argument" >&2
            exit 2
            ;;
    esac
done

if [ -e "$TARGET" ] && [ "$FORCE" -ne 1 ]; then
    printf 'init-config: %s already exists, left untouched (use --force to rewrite)\n' "$TARGET"
    exit 0
fi

# Every model id the server lists, one per line. Empty when the binary or the
# server is unavailable: the template then stays minimal, exactly as before.
detect_models() {
    [ -x "$BIN" ] || return 0
    "$BIN" models --json 2>/dev/null | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    raise SystemExit(0)
for model in data:
    if isinstance(model, dict) and model.get("id"):
        print(model["id"])
'
}

MODELS=$(detect_models)

render() {
    python3 - "$SETTINGS" "$MODELS" <<'PY'
import json
import sys

settings_path, models_arg = sys.argv[1], sys.argv[2]
model_ids = [line for line in models_arg.splitlines() if line.strip()]
base_url = "http://127.0.0.1:8000/v1"
scheduler = {}
try:
    with open(settings_path, encoding="utf-8") as handle:
        data = json.load(handle)
    server = data.get("server") or {}
    host = server.get("host") or "127.0.0.1"
    port = server.get("port") or 8000
    base_url = "http://%s:%s/v1" % (host, port)
    # A malformed scheduler value (present but not an object) must not crash
    # the template: the baseline never read the key, so it kept generating
    # from the same file.
    candidate = data.get("scheduler")
    if isinstance(candidate, dict):
        scheduler = candidate
except (OSError, ValueError):
    pass

config = {
    "base_url": base_url,
    # The key is not copied here: it is read where it already lives.
    "api_key_from": "~/.omlx/settings.json#/auth/api_key",
}
if model_ids:
    config["model"] = model_ids[0]

# Per-model limits (ODD omlx-per-model-limits T3, S2): dedicated systems the
# server lists — rerank, embeddings — get their own pool instead of sharing
# the LLM's, and the top-level pool mirrors the server's own scheduler bound
# when it states one. Nothing is templated when the server answers with no
# such model: the config stays byte-identical to a template without the key.
limits = {}
concurrency = scheduler.get("max_concurrent_requests")
if isinstance(concurrency, int) and not isinstance(concurrency, bool) and concurrency > 0:
    limits["max_concurrent"] = concurrency
# A model id whose name carries "rerank" or "embed" is treated as a dedicated
# system: the local OMLX ids follow that convention (Qwen3-Reranker-*,
# Qwen3-Embedding-*). The substring rule is deliberately broad; a host whose
# ids do not follow it edits limits.models by hand in the config file.
dedicated = [
    model_id
    for model_id in model_ids
    if "rerank" in model_id.lower() or "embed" in model_id.lower()
]
if dedicated:
    # Conservative dedicated-pool bounds: 2 concurrent keeps a rerank or
    # embeddings burst from starving the LLM pool while staying above one
    # client's serial usage, and 120 RPM is two minutes of a 60 RPM client —
    # generous for local batch calls. Both are tunable per host in the
    # config file; they are a starting shape, not a hard constraint.
    limits["models"] = {
        model_id: {"max_concurrent": 2, "max_requests_per_minute": 120}
        for model_id in dedicated
    }
if limits:
    config["limits"] = limits
print(json.dumps(config, indent=2, ensure_ascii=False))
PY
}

RENDERED=$(render) || {
    printf 'init-config: cannot build the configuration\n' >&2
    exit 1
}

if [ "$DRY_RUN" -eq 1 ]; then
    printf 'init-config: would write %s (0600):\n%s\n' "$TARGET" "$RENDERED"
    exit 0
fi

mkdir -p "$TARGET_DIR" || exit 1
chmod 700 "$TARGET_DIR" 2>/dev/null

umask 077
printf '%s\n' "$RENDERED" >"$TARGET" || exit 1
chmod 600 "$TARGET" 2>/dev/null

printf 'init-config: wrote %s (0600)\n' "$TARGET"
printf 'read it with: jq . %s\n' "$TARGET"
