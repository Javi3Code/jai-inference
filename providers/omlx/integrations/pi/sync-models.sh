#!/usr/bin/env bash
# sync-models.sh — Pi / Gentle adapter: keep the `omlx` provider block in Pi's
# models.json honest. This is the only part of the project that knows about Pi;
# the omlx binary itself works with any OpenAI-compatible client.
#
# Reads the models the local server is actually serving (via `omlx models --json`)
# and rewrites only the `providers.omlx` entry: other providers keep their values
# and key order, and fields this script does not know about are carried over. The
# file itself is re-rendered with two-space indentation. The previous file is
# backed up, the write is atomic, and the original mode is kept.
#
# Usage:
#     bash integrations/pi/sync-models.sh [--dry-run] [--allow-empty]
#
#     --dry-run      report the plan and write nothing
#     --allow-empty  write an empty model list when the server reports no usable
#                    chat model; without it that case is refused, like an empty
#                    discovery
#
# Only chat-capable models reach the file: an upstream `model_type` of `llm` or
# `vlm` is mirrored, an entry with no usable type is kept, and every other model
# is reported on stdout and skipped.
#
# Any failure leaves the file untouched: a models.json that is not a JSON object,
# a non-object `providers` or `providers.omlx`, an unreadable file and an unusable
# model list are refused rather than rewritten, and the refusal says so. A silent
# `omlx models --json` is a malfunction, not an empty catalog, so --allow-empty
# does not cover it.
#
# Environment:
#     OMLX_PI_MODELS_PATH   file to update (default ~/.gentle-shell/agent/models.json)
#     OMLX_BIN              omlx binary (default: this checkout's release build)
#     OMLX_BASE_URL         base URL to record (default: derived from ~/.omlx/settings.json)
#     OMLX_SETTINGS_PATH    settings file used for that derivation
# Single-server invariant (ADR 0003): this host runs exactly ONE model server —
# the native, launchd-supervised job `sh.brew.omlx` on :8000. Never start a
# second `omlx serve` / `omlx-server`: not on another port, not for one task,
# not with a `model_dir` override — it shares ~/.omlx (settings, model registry,
# SSD cache directory) with the native job and splits unified memory against it.
# `omlx-client serve` on :8082 is a loopback forwarder to :8000, not a server.
# This script starts no server; it only reads models and rewrites models.json.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
MERGER="$ROOT/integrations/pi/merge_models.py"
DRY_RUN=0
ALLOW_EMPTY=0

# Scratch file shared with the EXIT trap: it must outlive main(), because a
# `local` would already be unwound when the trap runs under `set -u`.
DISCOVERED_TMP=""

cleanup() {
    if [ -n "$DISCOVERED_TMP" ] && [ -f "$DISCOVERED_TMP" ]; then
        rm -f "$DISCOVERED_TMP"
    fi
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

usage() {
    # The header comment above `set` is the documentation. Deriving the range
    # instead of hardcoding line numbers keeps --help whole when the header
    # grows, and keeps shell code out of it.
    sed -n '2,/^[^#]/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

for argument in "$@"; do
    case "$argument" in
        --dry-run)
            DRY_RUN=1
            ;;
        --allow-empty)
            ALLOW_EMPTY=1
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'sync-models: unknown argument %s\n' "$argument" >&2
            exit 2
            ;;
    esac
done

settings_file() {
    printf '%s\n' "${OMLX_SETTINGS_PATH:-$HOME/.omlx/settings.json}"
}

resolve_bin() {
    if [ -n "${OMLX_BIN:-}" ]; then
        printf '%s\n' "$OMLX_BIN"
        return 0
    fi
    local candidate
    for candidate in "$ROOT/target/release/omlx-client" "$ROOT/target/debug/omlx-client"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    command -v omlx-client 2>/dev/null
}

resolve_base_url() {
    if [ -n "${OMLX_BASE_URL:-}" ]; then
        printf '%s\n' "${OMLX_BASE_URL%/}"
        return 0
    fi
    python3 - "$(settings_file)" <<'PY'
import json
import sys

path = sys.argv[1]
try:
    with open(path, encoding="utf-8") as handle:
        data = json.load(handle)
except OSError as exc:
    sys.stderr.write("sync-models: cannot read %s: %s\n" % (path, exc))
    raise SystemExit(1)
except ValueError as exc:
    sys.stderr.write("sync-models: %s is not valid JSON: %s\n" % (path, exc))
    raise SystemExit(1)

server = data.get("server") or {}
host = server.get("host") or "127.0.0.1"
port = server.get("port") or 8000
print("http://%s:%s/v1" % (host, port))
PY
}

warn_if_duplicate_server() {
    # Cheap, dependency-free duplicate check (ADR 0003): warn when more than one
    # `omlx-server` process runs. pgrep ships with macOS; no match or no pgrep
    # simply means no warning — the sync itself never starts a server.
    local count
    count=$(pgrep -f 'omlx-server' 2>/dev/null | wc -l | tr -d ' ')
    if [ "${count:-0}" -gt 1 ] 2>/dev/null; then
        printf 'sync-models: warning: %s omlx-server processes running; this host allows exactly one model server (ADR 0003)\n' "$count" >&2
    fi
}

main() {
    local bin base_url target status
    warn_if_duplicate_server
    bin=$(resolve_bin)
    if [ -z "$bin" ]; then
        printf 'sync-models: no omlx-client binary. Build it: cargo build --release --manifest-path %s/Cargo.toml\n' \
            "$ROOT/Cargo.toml" >&2
        return 127
    fi

    base_url=$(resolve_base_url) || return 1
    target="${OMLX_PI_MODELS_PATH:-$HOME/.gentle-shell/agent/models.json}"

    DISCOVERED_TMP=$(mktemp) || return 1
    if ! "$bin" models --json >"$DISCOVERED_TMP" 2>/dev/null; then
        printf 'sync-models: cannot list models from %s (is OMLX running?)\n' "$base_url" >&2
        return 1
    fi

    local python_args
    python_args=(--target "$target" --models "$DISCOVERED_TMP" --base-url "$base_url")
    if [ "$DRY_RUN" = "1" ]; then
        python_args+=(--dry-run)
    fi
    if [ "$ALLOW_EMPTY" = "1" ]; then
        python_args+=(--allow-empty)
    fi

    python3 "$MERGER" "${python_args[@]}"
    status=$?
    if [ "$status" -ne 0 ]; then
        # The merger refuses before it opens anything for writing, so any
        # failure leaves the user's file exactly as it was. Say so: the caller
        # cannot tell a refusal from a half-finished write otherwise.
        printf 'sync-models: %s was not modified\n' "$target" >&2
        return "$status"
    fi
    return 0
}

main "$@"
