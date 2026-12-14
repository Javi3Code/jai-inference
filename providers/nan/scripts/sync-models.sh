#!/usr/bin/env bash
# sync-models.sh — refresh `providers.nan.models` in Pi's models.json from the
# documented NaN models endpoint. The same design as the omlx provider's
# integrations/pi/sync-models.sh: a manual command that a launchd agent runs once
# a day, with no credential anywhere near it.
#
# The list is read from https://api.nan.builders/v1/models directly, with the
# keychain key, not through the local relay: the same call through the relay's
# /v1/models hop reproducibly answers HTTP 400 from the vendor while a direct
# call with the same key answers 200.
#
# Usage:
#     bash scripts/sync-models.sh [--dry-run] [--allow-empty] [--models PATH] [--url URL]
#
#     --dry-run      report the plan and write nothing
#     --allow-empty  write an empty model list when the endpoint reports zero
#                    models; without it that case is refused
#     --models PATH  the models.json to update (default: $NAN_PI_MODELS_PATH, then
#                    ~/.gentle-shell/agent/models.json)
#     --url URL      the model list (default: $NAN_MODEL_SYNC_URL, then
#                    https://api.nan.builders/v1/models). Only a loopback host
#                    or exactly that known NaN models endpoint is accepted;
#                    every other host is refused before a socket is opened.
#     -h, --help     this help
#
# The credential is never an argument and never a value from models.json:
#     NAN_API_KEY   used when it is set in the environment;
#     otherwise     security find-generic-password -s NAN_KEY -w
# With neither source holding a key the helper refuses and names
# `task -g nan:check`. The key is read by the helper in-process, sent as the
# Authorization header to the known NaN models endpoint, and never printed,
# logged, persisted or placed in an argv. The block's own `apiKey` field is data
# the merge preserves untouched; it is never read as a credential, and a
# `!command` lookup there is neither read nor executed.
#
# Every refusal leaves the target byte-identical: the helper validates the whole
# document before it opens anything for writing, writes atomically with the
# original mode, backs the previous file up once, and skips a byte-identical
# result. This script starts no server and talks to nothing but the endpoint its
# URL guard accepts.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
HELPER="$HERE/sync_models.py"
DRY_RUN=0
ALLOW_EMPTY=0
MODELS="${NAN_PI_MODELS_PATH:-$HOME/.gentle-shell/agent/models.json}"
URL="${NAN_MODEL_SYNC_URL:-https://api.nan.builders/v1/models}"

# The header comment above `set` is the documentation: deriving the range keeps
# --help whole when the header grows and keeps shell code out of it.
usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --allow-empty)
            ALLOW_EMPTY=1
            shift
            ;;
        --models)
            if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
                printf 'sync-models: --models needs a file\n' >&2
                exit 2
            fi
            MODELS="$2"
            shift 2
            ;;
        --models=*)
            if [ -z "${1#--models=}" ]; then
                printf 'sync-models: --models needs a file\n' >&2
                exit 2
            fi
            MODELS="${1#--models=}"
            shift
            ;;
        --url)
            if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
                printf 'sync-models: --url needs an address\n' >&2
                exit 2
            fi
            URL="$2"
            shift 2
            ;;
        --url=*)
            if [ -z "${1#--url=}" ]; then
                printf 'sync-models: --url needs an address\n' >&2
                exit 2
            fi
            URL="${1#--url=}"
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'sync-models: unknown argument %s\n' "$1" >&2
            exit 2
            ;;
    esac
done

if [ ! -f "$HELPER" ]; then
    printf 'sync-models: no helper at %s; reinstall it with %s --wire-pi\n' \
        "$HELPER" "$(dirname "$HERE")/../scripts/install-gentle-shell.sh" >&2
    exit 1
fi

arguments=(--target "$MODELS" --url "$URL")
if [ "$DRY_RUN" -eq 1 ]; then
    arguments+=(--dry-run)
fi
if [ "$ALLOW_EMPTY" -eq 1 ]; then
    arguments+=(--allow-empty)
fi

# The environment is inherited, never rebuilt: NAN_API_KEY and PATH (for the
# keychain lookup) are how the helper receives a credential. Nothing in this
# script reads, prints or forwards a key, and none is ever an argument.
python3 "$HELPER" "${arguments[@]}"
status=$?
if [ "$status" -ne 0 ]; then
    # The helper refuses before it opens the file for writing, so any failure
    # leaves the user's file exactly as it was. Say so: a refusal and a
    # half-finished write are otherwise indistinguishable.
    printf 'sync-models: %s was not modified\n' "$MODELS" >&2
fi
exit "$status"
