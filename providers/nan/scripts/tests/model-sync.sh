#!/usr/bin/env bash
# Deterministic suite for the NaN model-list refresh: the launcher
# scripts/sync-models.sh, the helper it runs, and the daily launchd agent the
# installer writes under --wire-pi.
#
# What makes it deterministic and harmless:
#   - no network beyond a stub model list the kernel binds to a free loopback
#     port. It is killed by pid, answers at most 64 requests, and never dials
#     anything. The default URL is the vendor's, so the cases that exercise it
#     assert the URL guard in-process instead of dialling: the guard is a pure
#     decision that runs before a socket is opened, and the vendor is never
#     contacted by this suite;
#   - no real keychain. `security` is a stub on PATH that prints a fake key and
#     records the argv it was given, so the credential path is exercised without
#     reading ~/Library/Keychains;
#   - no real models.json. HOME, TMPDIR and the target all point inside one
#     `mktemp -d` directory, and the target is a fixture;
#   - no live launchd. `launchctl`, `curl` and `uname` are stubs that record
#     their arguments and pretend to succeed, so the installer's job path runs on
#     any host without bootstrapping, stopping or loading anything;
#   - `python3` is a shim on PATH that records the helper's argv and then execs
#     the real interpreter, which is how "the key never reaches argv" is proved
#     rather than assumed;
#   - the installer's own post-wire refresh is never a real vendor call: either
#     NAN_MODEL_SYNC_URL names a closed loopback port, so the installed launcher
#     refuses in a fraction of a second without dialling anything, or the staged
#     launcher is replaced by a stub that records its invocation and fails or
#     sleeps on demand.
#
# Usage: bash scripts/tests/model-sync.sh
#
# NAN_TEST_INSTALLER points the suite at another copy of the installer, which is
# how a change is shown failing against the code it replaces. Nothing in CI sets
# it; the default is this checkout's installer.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
LAUNCHER="$ROOT/scripts/sync-models.sh"
HELPER="$ROOT/scripts/sync_models.py"
INSTALLER="${NAN_TEST_INSTALLER:-$ROOT/scripts/install-gentle-shell.sh}"

TMP=$(mktemp -d) || exit 1
case "$TMP" in
    "$ROOT" | "$ROOT"/*)
        printf 'refusing to run: scratch dir %s is inside the repository\n' "$TMP" >&2
        exit 1
        ;;
esac

# The one stub server, so the EXIT trap can stop it by pid even when a test
# returns early; RELAY_PID is empty when no stub is running.
RELAY_PID=""
relay_stop() {
    if [ -n "$RELAY_PID" ]; then
        kill "$RELAY_PID" 2>/dev/null
        wait "$RELAY_PID" 2>/dev/null
        RELAY_PID=""
    fi
}

cleanup() {
    relay_stop
    case "$TMP" in
        */model-sync.*) rm -rf -- "$TMP" ;;
    esac
}
trap cleanup EXIT

# The helpers are run through the launcher, never imported; this only guarantees
# no __pycache__ is written next to the scratch fixtures.
export PYTHONDONTWRITEBYTECODE=1

PASS=0
FAIL=0
SKIP=0
FAILED=""

pass() {
    PASS=$((PASS + 1))
    printf 'ok   %s\n' "$1"
}

fail() {
    FAIL=$((FAIL + 1))
    FAILED="$FAILED $1"
    printf 'FAIL %s\n' "$1"
    printf '     %s\n' "${2:-}"
}

skip() {
    SKIP=$((SKIP + 1))
    printf 'skip %s\n' "$1"
}

# --- fixtures -------------------------------------------------------------

SCRATCH_HOME="$TMP/home"
SCRATCH_TMP="$TMP/scratch-temp"
mkdir -p "$SCRATCH_HOME" "$SCRATCH_TMP"

# The two fake credentials this suite proves are never exposed. They carry no
# vendor prefix on purpose: nothing here should look like a real key.
KEY_ENV="testkey-env-4f2a"
KEY_CHAIN="testkey-keychain-9c1b"

GATES_FIXTURE="$TMP/gates.json"
printf '{"limits": {"max_concurrent": 1}}\n' >"$GATES_FIXTURE"

case_dir() {
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    printf '%s\n' "$dir"
}

# The models.json fixture. Four-space indentation on purpose: every sync
# re-renders the file with two spaces, so each assertion here is about values and
# key order, never about the previous whitespace. `apiKey` is a hand-written
# Pi `!command` lookup: it is data this sync preserves and must never send.
models_fixture() {
    cat <<'JSON'
{
    "zetaTopLevel": {
        "keep": true,
        "nested": [1, 2, 3]
    },
    "providers": {
        "zeta-provider": {
            "name": "zeta",
            "baseUrl": "https://zeta.invalid/v1",
            "api": "openai-completions",
            "handWritten": {"order": ["keep", "me"]},
            "models": [{"id": "zeta-model", "name": "Zeta Model", "reasoning": true}]
        },
        "nan": {
            "name": "NaN.builders",
            "baseUrl": "https://api.nan.builders/v1",
            "api": "openai-completions",
            "timeoutMs": 60000,
            "apiKey": "!echo never-send-me",
            "models": [
                {
                    "id": "nan-model-a",
                    "name": "NaN Model A",
                    "reasoning": true,
                    "cost": {"input": 3, "output": 15},
                    "contextWindow": 200000,
                    "maxTokens": 8192,
                    "input": ["text", "image"],
                    "handWritten": {"keep": ["me"]}
                },
                {"id": "nan-model-b", "name": "NaN Model B", "reasoning": false, "input": ["text"]}
            ]
        },
        "alpha-provider": {
            "name": "alpha",
            "api": "anthropic-messages",
            "models": [{"id": "alpha-model"}]
        }
    },
    "agents": {"nan-docs": {"model": "nan/nan-model-a", "thinking": "low"}},
    "alphaTopLevel": "last"
}
JSON
}

# fresh_case <name>: a case directory holding the fixture as models.json plus a
# pristine copy beside it. Prints the path of models.json.
fresh_case() {
    local dir
    dir=$(case_dir "$1")
    models_fixture >"$dir/models.json"
    cp "$dir/models.json" "$dir/original.json"
    printf '%s\n' "$dir/models.json"
}

# The curation fixture for the enrichment cases. One nan model the user already
# curated: `name` and `contextWindow` are present and the vendor contradicts
# both, `cost` and `handWritten` are fields no discovery knows, and `input`,
# `maxTokens` and `reasoning` are absent, which is exactly the state an entry the
# refresh itself once auto-created is left in. Nothing else is in the document,
# so every field of that entry is attributable to this rule.
sparse_curation_fixture() {
    cat <<'JSON'
{
    "providers": {
        "nan": {
            "name": "NaN.builders",
            "baseUrl": "https://api.nan.builders/v1",
            "api": "openai-completions",
            "models": [
                {
                    "id": "nan-model-a",
                    "name": "NaN Model A",
                    "contextWindow": 200000,
                    "cost": {"input": 3, "output": 15},
                    "handWritten": {"keep": ["me"]}
                }
            ]
        }
    }
}
JSON
}

fresh_sparse_case() {
    local dir
    dir=$(case_dir "$1")
    sparse_curation_fixture >"$dir/models.json"
    cp "$dir/models.json" "$dir/original.json"
    printf '%s\n' "$dir/models.json"
}

# The same case for the one field a hand-written entry can omit: nan-model-a
# carries nothing but its id and the two fields no discovery knows, so `name` is
# the only description the entry lacks. The vendor publishes a display_name for
# this id, which is what the fill must take; nothing the entry does state is
# contradicted by that record.
id_only_curation_fixture() {
    cat <<'JSON'
{
    "providers": {
        "nan": {
            "name": "NaN.builders",
            "baseUrl": "https://api.nan.builders/v1",
            "api": "openai-completions",
            "models": [
                {
                    "id": "nan-model-a",
                    "cost": {"input": 3, "output": 15},
                    "handWritten": {"keep": ["me"]}
                }
            ]
        }
    }
}
JSON
}

fresh_id_only_case() {
    local dir
    dir=$(case_dir "$1")
    id_only_curation_fixture >"$dir/models.json"
    cp "$dir/models.json" "$dir/original.json"
    printf '%s\n' "$dir/models.json"
}

file_hash() {
    shasum -a 1 "$1" | cut -d' ' -f1
}

file_mode() {
    stat -f '%Lp' "$1" 2>/dev/null || stat -c '%a' "$1"
}

backups_of() {
    find "$(dirname "$1")" -maxdepth 1 -name "$(basename "$1").bak.*" | sort
}

# --- stubs on PATH --------------------------------------------------------

REAL_PYTHON3="$(command -v python3)" || exit 1
STUB="$TMP/stub"
mkdir -p "$STUB"

# The keychain. It prints a fake key when one is configured, records the argv it
# was given (which must never carry the key), and fails like `security` does
# when the item is missing.
cat >"$STUB/security" <<'SH'
#!/usr/bin/env bash
printf 'security %s\n' "$*" >>"${FAKE_LOG:-/dev/null}"
if [ -z "${FAKE_KEYCHAIN_KEY:-}" ]; then
    printf 'security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.\n' >&2
    exit 44
fi
printf '%s\n' "$FAKE_KEYCHAIN_KEY"
SH
chmod +x "$STUB/security"

# The interpreter shim: it records the helper's argv and hands over to the real
# python3, so "no key in argv" is observed instead of assumed.
cat >"$STUB/python3" <<SH
#!/usr/bin/env bash
printf 'python3 %s\n' "\$*" >>"\${FAKE_LOG:-/dev/null}"
exec "$REAL_PYTHON3" "\$@"
SH
chmod +x "$STUB/python3"

# The machine-touching commands the installer would run, and `uname`, so the
# macOS guard is satisfied on any host and the launchd code path is the one
# under test everywhere.
for name in launchctl curl; do
    cat >"$STUB/$name" <<SH
#!/usr/bin/env bash
printf '$name %s\n' "\$*" >>"\${FAKE_LOG:-/dev/null}"
exit 0
SH
    chmod +x "$STUB/$name"
done
cat >"$STUB/uname" <<'SH'
#!/usr/bin/env bash
printf 'Darwin\n'
SH
chmod +x "$STUB/uname"

# --- the loopback model-list stub ----------------------------------------

cat >"$TMP/relay.py" <<'PY'
"""A bounded loopback model list: one file header, at most 64 requests."""
import hashlib
import http.server
import sys

BODY, PORT_FILE, AUTH_LOG, STATUS_FILE = sys.argv[1:5]
MAX_REQUESTS = 64
MAX_BODY = 64 * 1024
served = 0


def read_bytes(path, limit=MAX_BODY):
    with open(path, "rb") as handle:
        return handle.read(limit)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        global served
        served += 1
        if served > MAX_REQUESTS:
            self.send_response(503)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if not self.path.startswith("/v1/models"):
            self.send_error(404, "not the model list")
            return
        # Only a digest of the Authorization header reaches the disk: the key
        # itself is never written anywhere by this suite.
        header = self.headers.get("Authorization", "")
        with open(AUTH_LOG, "a", encoding="utf-8") as handle:
            handle.write(hashlib.sha256(header.encode()).hexdigest() + "\n")
        body = read_bytes(BODY)
        status = int(read_bytes(STATUS_FILE, 16).strip() or b"200")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
with open(PORT_FILE, "w", encoding="utf-8") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
PY

# The stub's own state: the body it answers with, the status it answers with and
# the digest of the Authorization header it received.
RELAY_DIR=""
RELAY_URL=""

set_relay_body() {
    printf '%s' "$1" >"$RELAY_DIR/body.json"
}

set_relay_status() {
    printf '%s\n' "$1" >"$RELAY_DIR/status"
}

relay_start() {
    local name="$1" i=0
    relay_stop
    RELAY_DIR="$TMP/relay-$name"
    mkdir -p "$RELAY_DIR"
    set_relay_body '{"object": "list", "data": []}'
    set_relay_status 200
    : >"$RELAY_DIR/auth.log"
    "$REAL_PYTHON3" "$TMP/relay.py" \
        "$RELAY_DIR/body.json" "$RELAY_DIR/port" "$RELAY_DIR/auth.log" "$RELAY_DIR/status" &
    RELAY_PID=$!
    while [ ! -s "$RELAY_DIR/port" ] && [ "$i" -lt 400 ]; do
        i=$((i + 1))
        sleep 0.01
    done
    if [ ! -s "$RELAY_DIR/port" ]; then
        printf 'the loopback stub did not start\n' >&2
        exit 1
    fi
    RELAY_URL="http://127.0.0.1:$(cat "$RELAY_DIR/port")/v1/models"
}

relay_digest() {
    cat "$RELAY_DIR/auth.log"
}

bearer_digest() {
    "$REAL_PYTHON3" -c 'import hashlib, sys
print(hashlib.sha256(("Bearer " + sys.argv[1]).encode()).hexdigest())' "$1"
}

# --- the launcher under test ---------------------------------------------

# The credential sources are globals so each test says which one it exercises.
SYNC_KEY="$KEY_ENV"
KEYCHAIN_KEY="$KEY_CHAIN"

# run_sync <dir> <target> <url> [flags...]: the launcher in an environment of
# this suite's choosing, with HOME, TMPDIR, PATH and the credential sources all
# pointing inside the scratch directory.
run_sync() {
    local dir="$1" target="$2" url="$3"
    shift 3
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        FAKE_LOG="$dir/stub.log" \
        FAKE_KEYCHAIN_KEY="$KEYCHAIN_KEY" \
        NAN_API_KEY="$SYNC_KEY" \
        bash "$LAUNCHER" --models "$target" --url "$url" "$@"
}

# reset_keys: back to the default pair after a test changed them.
reset_keys() {
    SYNC_KEY="$KEY_ENV"
    KEYCHAIN_KEY="$KEY_CHAIN"
}

# --- discovery bodies -----------------------------------------------------

discovery_ab() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-model-a", "name": "NaN Model A from the endpoint"},
  {"id": "nan-model-b", "name": "NaN Model B from the endpoint"},
  {"id": "nan-model-c", "name": "NaN Model C"}
]}
JSON
}

discovery_ac() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-model-a", "name": "NaN Model A from the endpoint"},
  {"id": "nan-model-c", "name": "NaN Model C"}
]}
JSON
}

# A discovery in the shape the vendor endpoint really serves, carrying the four
# entries the derivation must tell apart:
#   - nan-model-a: the curated contradiction case. A model the fixture already
#     curates, with vendor values that contradict every curated one (a renamed
#     display name, a larger context, a one-token output cap, no vision, no
#     reasoning). The user's entry wins.
#   - nan-vendor-full: every field the vendor publishes, vision, audio and
#     reasoning included. The vendor's numbers contradict max_input_tokens and
#     context_window on purpose, so the precedence is observable.
#   - nan-vendor-quiet: the capability booleans stated as false, which is a fact
#     and not a capability.
#   - nan-vendor-min: nothing but id, mode and the envelope fields, which is
#     what most entries look like.
discovery_described() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-model-a", "display_name": "Vendor Renamed A", "mode": "chat",
   "context_window": 999999, "max_input_tokens": 111111, "max_output_tokens": 1,
   "supports_vision": false, "supports_audio_input": true, "supports_reasoning": false,
   "supports_function_calling": true, "reasoning_effort_levels": ["low", "high"],
   "object": "model", "created": 1700000000, "owned_by": "nan"},
  {"id": "nan-vendor-full", "display_name": "Vendor Full", "mode": "chat",
   "context_window": 300000, "max_input_tokens": 262144, "max_output_tokens": 16000,
   "max_tokens_semantics": "max_output_tokens", "supports_vision": true,
   "supports_audio_input": true, "supports_reasoning": true,
   "supports_function_calling": true, "function_calling_endpoints": ["chat", "responses"],
   "reasoning_effort_levels": ["low", "medium", "high"],
   "supports_none_reasoning_effort": false, "supports_json_object": true,
   "supports_response_schema": true, "supports_tool_choice": true,
   "supports_parallel_function_calling": true, "supports_mid_conversation_system": false,
   "object": "model", "created": 1700000000, "owned_by": "nan"},
  {"id": "nan-vendor-quiet", "display_name": "Vendor Quiet", "mode": "chat",
   "supports_vision": false, "supports_audio_input": false, "supports_reasoning": false,
   "object": "model", "created": 1700000000, "owned_by": "nan"},
  {"id": "nan-vendor-min", "mode": "chat", "object": "model",
   "created": 1700000000, "owned_by": "nan"}
]}
JSON
}

# A discovery that states the three count fields in every shape that is not a
# count, one entry per shape, so a value that leaks through is attributable to
# that field alone. The count fields are context_window, max_input_tokens and
# max_output_tokens; each entry below states nothing else, so its derived entry
# is id and name unless the guard lets the value through:
#   - nan-count-bool-context, nan-count-bool-input, nan-count-bool-output: a JSON
#     true, which Python reads as an int, in one count field each;
#   - nan-count-negative: a negative integer in context_window and in
#     max_output_tokens, with no max_input_tokens to fall back to;
#   - nan-count-zero: zero, which is an integer but not a positive one;
#   - nan-count-float: a fractional number in both;
#   - nan-count-string: the same numbers spelled as strings;
#   - nan-count-positive: the positive integers the derivation must still
#     publish;
#   - nan-count-fallback: a rejected context_window followed by a positive
#     max_input_tokens, plus a rejected max_output_tokens, so both the fallback
#     and the rejection are observable in one entry.
discovery_counts() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-count-bool-context", "mode": "chat", "context_window": true},
  {"id": "nan-count-bool-input", "mode": "chat", "max_input_tokens": true},
  {"id": "nan-count-bool-output", "mode": "chat", "max_output_tokens": true},
  {"id": "nan-count-negative", "mode": "chat",
   "context_window": -300000, "max_output_tokens": -1},
  {"id": "nan-count-zero", "mode": "chat", "context_window": 0, "max_output_tokens": 0},
  {"id": "nan-count-float", "mode": "chat",
   "context_window": 128000.5, "max_output_tokens": 8192.0},
  {"id": "nan-count-string", "mode": "chat",
   "context_window": "300000", "max_output_tokens": "16000"},
  {"id": "nan-count-positive", "mode": "chat",
   "context_window": 300000, "max_output_tokens": 16000},
  {"id": "nan-count-fallback", "mode": "chat",
   "context_window": -1, "max_input_tokens": 262144, "max_output_tokens": 0}
]}
JSON
}

# The vendor entry for the model the sparse fixture curates, beside one model the
# fixture does not have. Every value stated for nan-model-a contradicts the
# curated one -- a renamed display name, a larger context, vision and reasoning
# where the entry says nothing -- and the three fields the curated entry omits
# are stated, so "keep the present, fill the absent" is observable in one run
# next to nan-vendor-new, which proves a new entry is still derived from the same
# mapping.
discovery_enrich() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-model-a", "display_name": "Vendor Renamed A", "mode": "chat",
   "context_window": 999999, "max_input_tokens": 111111, "max_output_tokens": 128000,
   "supports_vision": true, "supports_audio_input": true,
   "supports_reasoning": true, "supports_function_calling": true,
   "reasoning_effort_levels": ["low", "high"], "object": "model",
   "created": 1700000000, "owned_by": "nan"},
  {"id": "nan-vendor-new", "display_name": "Vendor New", "mode": "chat",
   "context_window": 1000000, "max_output_tokens": 128000,
   "supports_vision": true, "supports_reasoning": true, "object": "model",
   "created": 1700000000, "owned_by": "nan"}
]}
JSON
}

# The curated model described as thinly as the vendor can: nothing but id, mode
# and the envelope fields. There is no vendor value to fill anything with, so a
# curated entry must come out exactly as it went in.
discovery_enrich_thin() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-model-a", "mode": "chat", "object": "model",
   "created": 1700000000, "owned_by": "nan"}
]}
JSON
}

# The models endpoint also serves non-chat endpoints: embedding, rerank, TTS,
# STT, image and video generation. providers.nan.models is a chat catalog, so the
# refresh must drop them whether the endpoint marks them with a non-chat mode or
# they carry a documented non-chat id and state no mode at all. Only the chat
# model may survive into the synced catalog.
discovery_nonchat() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "deepseek-v4-flash", "display_name": "DeepSeek V4 Flash", "mode": "chat"},
  {"id": "qwen3-embedding", "display_name": "Qwen3 Embedding", "mode": "embedding"},
  {"id": "kokoro", "display_name": "Kokoro TTS"},
  {"id": "minimax-h3", "display_name": "MiniMax H3", "mode": "video_generation"}
]}
JSON
}

# A discovery that exercises max_tokens_semantics and the conservative floor for
# an unstated window:
#   - nan-sem-total: the vendor states the output counts inside the window, so
#     the usable input window is 1000000 - 128000 = 872000;
#   - nan-sem-input-total: the same rule over the max_input_tokens fallback;
#   - nan-sem-absent: the same numbers with no semantics field, which keeps the
#     stated window unchanged;
#   - nan-sem-other: a semantics value that is not "total" keeps it unchanged;
#   - nan-sem-nonstring: a non-string semantics value never triggers the rule;
#   - nan-sem-clamp: a total whose subtraction would fall below the stated output
#     is clamped to the output, never lower;
#   - nan-floor: no positive number at all, so both floor values apply;
#   - nan-window-only: a stated window with no stated output keeps the window and
#     only the output gets the floor.
discovery_semantics() {
    cat <<'JSON'
{"object": "list", "data": [
  {"id": "nan-sem-total", "mode": "chat",
   "context_window": 1000000, "max_input_tokens": 1000000, "max_output_tokens": 128000,
   "max_tokens_semantics": "total"},
  {"id": "nan-sem-input-total", "mode": "chat",
   "max_input_tokens": 1000000, "max_output_tokens": 128000,
   "max_tokens_semantics": "total"},
  {"id": "nan-sem-absent", "mode": "chat",
   "context_window": 1000000, "max_output_tokens": 128000},
  {"id": "nan-sem-other", "mode": "chat",
   "context_window": 1000000, "max_output_tokens": 128000,
   "max_tokens_semantics": "max_output_tokens"},
  {"id": "nan-sem-nonstring", "mode": "chat",
   "context_window": 1000000, "max_output_tokens": 128000,
   "max_tokens_semantics": true},
  {"id": "nan-sem-clamp", "mode": "chat",
   "context_window": 10000, "max_output_tokens": 20000,
   "max_tokens_semantics": "total"},
  {"id": "nan-floor", "mode": "chat"},
  {"id": "nan-window-only", "mode": "chat", "context_window": 64000}
]}
JSON
}

# --- assertions -----------------------------------------------------------

test_other_providers_and_key_order_are_unchanged() {
    local target dir code
    target=$(fresh_case order)
    dir=$(dirname "$target")
    relay_start order
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: other providers and the file's key order are unchanged" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))

assert list(data) == list(before), list(data)
assert list(data["providers"]) == ["zeta-provider", "nan", "alpha-provider"], list(
    data["providers"]
)
for name in ("zeta-provider", "alpha-provider"):
    assert data["providers"][name] == before["providers"][name], name
assert data["zetaTopLevel"] == before["zetaTopLevel"], data["zetaTopLevel"]
assert data["agents"] == before["agents"], data["agents"]
assert data["alphaTopLevel"] == "last", data["alphaTopLevel"]
nan = data["providers"]["nan"]
assert list(nan) == list(before["providers"]["nan"]), list(nan)
assert nan["apiKey"] == "!echo never-send-me", nan["apiKey"]
assert nan["baseUrl"] == "https://api.nan.builders/v1", nan["baseUrl"]
PY
    then
        pass "sync: other providers and the file's key order are unchanged"
    else
        fail "sync: other providers and the file's key order are unchanged" \
            "$(cat "$target")"
    fi
}

test_curated_model_fields_survive() {
    local target dir code
    target=$(fresh_case curated)
    dir=$(dirname "$target")
    relay_start curated
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: curated model fields survive an unchanged relay" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))
now = {entry["id"]: entry for entry in data["providers"]["nan"]["models"]}
was = {entry["id"]: entry for entry in before["providers"]["nan"]["models"]}

# A model the relay still serves is the user's entry, character for character,
# including its own key order and the fields nothing discovers. The one exception
# is a number the entry omits and the vendor does not state: it gains the
# conservative floor, which is the same mapping a new model uses.
for identifier in ("nan-model-a", "nan-model-b"):
    assert now[identifier]["contextWindow"] == was[identifier].get("contextWindow", 128000), identifier
    assert now[identifier]["maxTokens"] == was[identifier].get("maxTokens", 4096), identifier
    for field in was[identifier]:
        assert now[identifier][field] == was[identifier][field], (identifier, field)
assert list(now["nan-model-a"]) == list(was["nan-model-a"]), list(now["nan-model-a"])
assert list(now["nan-model-b"]) == list(was["nan-model-b"]) + [
    "contextWindow",
    "maxTokens",
], list(now["nan-model-b"])
assert now["nan-model-a"]["contextWindow"] == 200000
assert now["nan-model-a"]["cost"] == {"input": 3, "output": 15}
assert now["nan-model-a"]["handWritten"] == {"keep": ["me"]}
assert now["nan-model-a"]["name"] == "NaN Model A", now["nan-model-a"]["name"]
# The list is the relay's order, and the model it added carries id, name and the
# conservative floor for the two numbers the vendor did not state.
assert [entry["id"] for entry in data["providers"]["nan"]["models"]] == [
    "nan-model-a",
    "nan-model-b",
    "nan-model-c",
], [entry["id"] for entry in data["providers"]["nan"]["models"]]
assert now["nan-model-c"] == {
    "id": "nan-model-c",
    "name": "NaN Model C",
    "contextWindow": 128000,
    "maxTokens": 4096,
}, now["nan-model-c"]
PY
    then
        pass "sync: curated model fields survive an unchanged relay"
    else
        fail "sync: curated model fields survive an unchanged relay" "$(cat "$target")"
    fi
}

test_added_and_removed_models_follow_the_relay() {
    local target dir code
    target=$(fresh_case add-remove)
    dir=$(dirname "$target")
    relay_start add-remove
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out1" 2>"$dir/err1"
    # The relay retires nan-model-b and keeps a and c.
    set_relay_body "$(discovery_ac)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out2" 2>"$dir/err2"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: added and removed models follow the relay" \
            "exit $code: $(cat "$dir/err2")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

nan = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]
assert [entry["id"] for entry in nan["models"]] == ["nan-model-a", "nan-model-c"], nan["models"]
assert nan["models"][0]["reasoning"] is True, nan["models"][0]
PY
    then
        fail "sync: added and removed models follow the relay" "$(cat "$target")"
    elif ! grep -qF 'removed: nan-model-b' "$dir/out2"; then
        fail "sync: added and removed models follow the relay" \
            "the retirement was not reported: $(cat "$dir/out2")"
    elif ! grep -qF 'added:   nan-model-c' "$dir/out1"; then
        fail "sync: added and removed models follow the relay" \
            "the addition was not reported: $(cat "$dir/out1")"
    else
        pass "sync: added and removed models follow the relay"
    fi
}

test_described_metadata_derives_only_stated_fields() {
    local name="sync: a fully described vendor model derives only fields the vendor states"
    local target dir code after_first after_second
    target=$(fresh_case described-full)
    dir=$(dirname "$target")
    relay_start described-full
    set_relay_body "$(discovery_described)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out1" 2>"$dir/err1"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err1")"
        return
    fi
    after_first=$(file_hash "$target")
    # A derived entry is a function of the vendor entry, so the second run has
    # nothing left to write.
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out2" 2>"$dir/err2"
    code=$?
    after_second=$(file_hash "$target")
    if [ "$code" -ne 0 ]; then
        fail "$name" "the second run exited $code: $(cat "$dir/err2")"
    elif [ "$after_first" != "$after_second" ]; then
        fail "$name" "the second run rewrote the file"
    elif ! grep -q 'unchanged' "$dir/out2"; then
        fail "$name" "the second run did not report the no-op: $(cat "$dir/out2")"
    elif ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# Exactly these fields, from exactly these vendor values, and nothing else.
full = by_id["nan-vendor-full"]
assert full == {
    "id": "nan-vendor-full",
    "name": "Vendor Full",
    "input": ["text", "image"],
    "contextWindow": 300000,
    "maxTokens": 16000,
    "reasoning": True,
}, full
assert set(full) <= {"id", "name", "input", "contextWindow", "maxTokens", "reasoning"}, full
# context_window wins over max_input_tokens, and maxTokens comes from the
# vendor's own output cap, not from the input window.
assert full["contextWindow"] != 262144, full["contextWindow"]
assert full["maxTokens"] != 300000, full["maxTokens"]
# No cost, no mode, no tool flag, no endpoint list: Pi has no field for them.
for absent in ("cost", "mode", "api", "owned_by", "created", "object",
               "function_calling_endpoints", "supports_function_calling",
               "supports_json_object", "supports_response_schema",
               "supports_tool_choice", "supports_parallel_function_calling",
               "supports_mid_conversation_system", "supports_none_reasoning_effort",
               "reasoning_effort_levels", "max_tokens_semantics"):
    assert absent not in full, (absent, full)
# Pi's input vocabulary is text and image; the vendor's audio flag has no Pi
# field and must not be turned into one.
assert "audio" not in full["input"], full["input"]
assert models[0]["id"] == "nan-model-a", models[0]
assert [entry["id"] for entry in models] == [
    "nan-model-a",
    "nan-vendor-full",
    "nan-vendor-quiet",
    "nan-vendor-min",
], [entry["id"] for entry in models]
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_absent_metadata_stays_absent() {
    local name="sync: absent vendor metadata is not guessed and an explicit false is not a capability"
    local target dir code
    target=$(fresh_case described-sparse)
    dir=$(dirname "$target")
    relay_start described-sparse
    set_relay_body "$(discovery_described)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# An entry that states nothing but its id and mode is added with id and
# name, and the conservative floor for the two unstated numbers.
minimal = by_id["nan-vendor-min"]
assert minimal == {
    "id": "nan-vendor-min",
    "name": "nan-vendor-min",
    "contextWindow": 128000,
    "maxTokens": 4096,
}, minimal

# The same entry states its capabilities as false. That is a fact, so text-only
# input and no reasoning are recorded; with no stated numbers the conservative
# floor is the only numbers it carries.
quiet = by_id["nan-vendor-quiet"]
assert quiet == {
    "id": "nan-vendor-quiet",
    "name": "Vendor Quiet",
    "input": ["text"],
    "contextWindow": 128000,
    "maxTokens": 4096,
    "reasoning": False,
}, quiet
assert "cost" not in quiet, quiet
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_stated_counts_reject_a_non_integer() {
    local name="sync: a stated count that is not a positive integer is never published"
    local target dir code
    target=$(fresh_case counts-rejected)
    dir=$(dirname "$target")
    relay_start counts-rejected
    set_relay_body "$(discovery_counts)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# A JSON true is an int to Python and a count to nobody: each count field the
# vendor states as one is rejected, so the entry carries only id, name and the
# conservative floor for both numbers.
for identifier in (
    "nan-count-bool-context",
    "nan-count-bool-input",
    "nan-count-bool-output",
):
    rejected = by_id[identifier]
    assert rejected == {
        "id": identifier,
        "name": identifier,
        "contextWindow": 128000,
        "maxTokens": 4096,
    }, (identifier, rejected)
    assert set(rejected) == {"id", "name", "contextWindow", "maxTokens"}, (
        identifier,
        set(rejected),
    )

# A negative integer, zero, a fractional number and a number spelled as a string
# are not a count either, so the floor applies to both numbers.
for identifier in (
    "nan-count-negative",
    "nan-count-zero",
    "nan-count-float",
    "nan-count-string",
):
    rejected = by_id[identifier]
    assert rejected == {
        "id": identifier,
        "name": identifier,
        "contextWindow": 128000,
        "maxTokens": 4096,
    }, (identifier, rejected)
    assert set(rejected) == {"id", "name", "contextWindow", "maxTokens"}, (
        identifier,
        set(rejected),
    )
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_stated_counts_accept_a_positive_integer() {
    local name="sync: a stated positive integer count is still derived, and a rejected one falls through"
    local target dir code
    target=$(fresh_case counts-accepted)
    dir=$(dirname "$target")
    relay_start counts-accepted
    set_relay_body "$(discovery_counts)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# A positive integer is the one shape the derivation publishes, and it is a
# number, never a boolean and never a string.
positive = by_id["nan-count-positive"]
assert positive == {
    "id": "nan-count-positive",
    "name": "nan-count-positive",
    "contextWindow": 300000,
    "maxTokens": 16000,
}, positive
assert set(positive) == {"id", "name", "contextWindow", "maxTokens"}, set(positive)
assert positive["contextWindow"] is not True and positive["contextWindow"] != "300000", positive
assert positive["maxTokens"] is not True and positive["maxTokens"] != "16000", positive

# A rejected context_window does not swallow the next field the vendor states,
# and a rejected max_output_tokens falls to the conservative floor.
fallback = by_id["nan-count-fallback"]
assert fallback == {
    "id": "nan-count-fallback",
    "name": "nan-count-fallback",
    "contextWindow": 262144,
    "maxTokens": 4096,
}, fallback
assert set(fallback) == {"id", "name", "contextWindow", "maxTokens"}, set(fallback)
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_max_tokens_semantics_total_reduces_the_context_window() {
    local name="sync: max_tokens_semantics total reduces the published contextWindow by the stated output"
    local target dir code
    target=$(fresh_case semantics-total)
    dir=$(dirname "$target")
    relay_start semantics-total
    set_relay_body "$(discovery_semantics)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# "total" means max_tokens counts inside the window: 1000000 - 128000.
total = by_id["nan-sem-total"]
assert total["contextWindow"] == 872000, total
assert total["maxTokens"] == 128000, total

# The same rule applies over the max_input_tokens fallback.
fallback = by_id["nan-sem-input-total"]
assert fallback["contextWindow"] == 872000, fallback
assert fallback["maxTokens"] == 128000, fallback

# Absent, another string, or a non-string value keeps today's stated window.
for identifier in ("nan-sem-absent", "nan-sem-other", "nan-sem-nonstring"):
    entry = by_id[identifier]
    assert entry["contextWindow"] == 1000000, (identifier, entry)
    assert entry["maxTokens"] == 128000, (identifier, entry)

# The subtraction never yields a window below the stated max output.
clamped = by_id["nan-sem-clamp"]
assert clamped["contextWindow"] == 20000, clamped
assert clamped["maxTokens"] == 20000, clamped
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_an_unstated_window_gets_the_conservative_floor() {
    local name="sync: an unstated window gets the conservative floor and a stated one is never overridden"
    local target dir code
    target=$(fresh_case semantics-floor)
    dir=$(dirname "$target")
    relay_start semantics-floor
    set_relay_body "$(discovery_semantics)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}

# No positive number stated anywhere: the floor for both window and output.
floor = by_id["nan-floor"]
assert floor["contextWindow"] == 128000, floor
assert floor["maxTokens"] == 4096, floor

# A stated window survives untouched and only its missing output takes the floor.
window_only = by_id["nan-window-only"]
assert window_only["contextWindow"] == 64000, window_only
assert window_only["maxTokens"] == 4096, window_only
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_vendor_metadata_never_overwrites_a_curated_entry() {
    local name="sync: vendor metadata never overwrites a curated entry"
    local target dir code
    target=$(fresh_case described-curated)
    dir=$(dirname "$target")
    relay_start described-curated
    set_relay_body "$(discovery_described)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

now = {
    entry["id"]: entry
    for entry in json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
}
before = {
    entry["id"]: entry
    for entry in json.load(open(sys.argv[2], encoding="utf-8"))["providers"]["nan"]["models"]
}

curated_now, curated_was = now["nan-model-a"], before["nan-model-a"]
# Character for character, in the user's own key order: the vendor entry for
# this id contradicts every curated value and changes none of them.
assert curated_now == curated_was, (curated_now, curated_was)
assert list(curated_now) == list(curated_was), list(curated_now)
assert curated_now["name"] == "NaN Model A", curated_now["name"]
assert curated_now["contextWindow"] == 200000, curated_now["contextWindow"]
assert curated_now["maxTokens"] == 8192, curated_now["maxTokens"]
assert curated_now["reasoning"] is True, curated_now["reasoning"]
assert curated_now["input"] == ["text", "image"], curated_now["input"]
assert curated_now["cost"] == {"input": 3, "output": 15}, curated_now["cost"]
assert curated_now["handWritten"] == {"keep": ["me"]}, curated_now["handWritten"]
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_an_existing_entry_keeps_its_curated_fields_and_gains_the_absent_ones() {
    local name="sync: an existing entry keeps its curated fields and gains the absent ones"
    local target dir code
    target=$(fresh_sparse_case enrich-filled)
    dir=$(dirname "$target")
    relay_start enrich-filled
    set_relay_body "$(discovery_enrich)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))
models = data["providers"]["nan"]["models"]
by_id = {entry["id"]: entry for entry in models}
curated = by_id["nan-model-a"]
was = {entry["id"]: entry for entry in before["providers"]["nan"]["models"]}["nan-model-a"]

# Every curated value survives, whatever the vendor says about that model.
assert curated["name"] == "NaN Model A", curated
assert curated["contextWindow"] == 200000, curated
assert curated["cost"] == {"input": 3, "output": 15}, curated
assert curated["handWritten"] == {"keep": ["me"]}, curated

# The absent fields are filled from the same mapping a new model uses, from the
# values the vendor states for this id.
assert curated["input"] == ["text", "image"], curated
assert curated["maxTokens"] == 128000, curated
assert curated["reasoning"] is True, curated

# The user's key order survives and the filled fields follow it in the mapping's
# own order: the entry is enriched in place, never rebuilt or reordered.
assert list(curated) == [
    "id",
    "name",
    "contextWindow",
    "cost",
    "handWritten",
    "input",
    "maxTokens",
    "reasoning",
], list(curated)
# The curated part is the entry it was, field for field.
for field in ("id", "name", "contextWindow", "cost", "handWritten"):
    assert curated[field] == was[field], field

# Nothing the vendor has no Pi field for is added by the enrichment either.
for absent in (
    "mode",
    "owned_by",
    "created",
    "object",
    "reasoning_effort_levels",
    "supports_function_calling",
    "supports_audio_input",
    "api",
):
    assert absent not in curated, (absent, curated)

# A brand-new entry still gets the derived fields from that same mapping.
assert by_id["nan-vendor-new"] == {
    "id": "nan-vendor-new",
    "name": "Vendor New",
    "input": ["text", "image"],
    "contextWindow": 1000000,
    "maxTokens": 128000,
    "reasoning": True,
}, by_id["nan-vendor-new"]
assert [entry["id"] for entry in models] == ["nan-model-a", "nan-vendor-new"], [
    entry["id"] for entry in models
]

# The file's own key order is untouched by the fill.
assert list(data) == list(before), list(data)
assert list(data["providers"]) == ["nan"], list(data["providers"])
assert list(data["providers"]["nan"]) == list(before["providers"]["nan"]), list(
    data["providers"]["nan"]
)
PY
    then
        fail "$name" "$(cat "$target")"
    elif ! grep -qF 'sync-models: updated' "$dir/out"; then
        fail "$name" "the real run did not report the write: $(cat "$dir/out")"
    elif ! grep -qF 'filled:  nan-model-a' "$dir/out"; then
        fail "$name" "the real run does not name the entry it filled: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# The same rule, on an entry that states no name at all. `name` is the first
# element of ENRICHABLE_FIELDS and the one a hand-written {"id": ...} entry
# always lacks, so this is the only case that can show the fill reaching it: the
# thin discovery only proves a present name is never replaced. The fixture keeps
# `cost` and `handWritten`, which no discovery states, so "fill the name, keep
# everything the entry already says" is observable in one entry.
test_an_existing_entry_without_a_name_gains_the_vendor_display_name() {
    local name="sync: an entry that omits name gains the vendor display name and keeps its other fields"
    local target dir code
    target=$(fresh_id_only_case enrich-name)
    dir=$(dirname "$target")
    relay_start enrich-name
    set_relay_body "$(discovery_enrich)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))
by_id = {entry["id"]: entry for entry in data["providers"]["nan"]["models"]}
was = {entry["id"]: entry for entry in before["providers"]["nan"]["models"]}
entry, before_entry = by_id["nan-model-a"], was["nan-model-a"]

# The entry began with no name at all, so the fill is the only way it gains one,
# and it is the vendor's display_name -- not the id, and not the vendor record's
# own name field.
assert "name" not in before_entry, before_entry
assert entry["name"] == "Vendor Renamed A", entry["name"]

# Every field the entry did state is the user's and survives the fill untouched.
assert entry["cost"] == {"input": 3, "output": 15}, entry
assert entry["handWritten"] == {"keep": ["me"]}, entry
for field in ("id", "cost", "handWritten"):
    assert entry[field] == before_entry[field], field

# The fill is in place and appends in ENRICHABLE_FIELDS order, so the curated
# keys keep their positions and the name lands first among the filled ones.
assert list(entry) == [
    "id",
    "cost",
    "handWritten",
    "name",
    "input",
    "contextWindow",
    "maxTokens",
    "reasoning",
], list(entry)

# The other absent fields come from that same vendor record, exactly as in the
# curated case, so the name is filled by the same rule and not by a special case.
assert entry["input"] == ["text", "image"], entry
assert entry["contextWindow"] == 999999, entry
assert entry["maxTokens"] == 128000, entry
assert entry["reasoning"] is True, entry

# A filled entry is still an existing model: only the model the file did not have
# is added, and the list keeps the discovery's order.
assert [item["id"] for item in data["providers"]["nan"]["models"]] == [
    "nan-model-a",
    "nan-vendor-new",
], [item["id"] for item in data["providers"]["nan"]["models"]]
PY
    then
        fail "$name" "$(cat "$target")"
    elif ! grep -qF 'filled:  nan-model-a' "$dir/out"; then
        fail "$name" "the run report does not name the entry it filled: $(cat "$dir/out")"
    elif grep -qF 'added:   nan-model-a' "$dir/out"; then
        fail "$name" "the filled entry was reported as added: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

test_an_existing_entry_the_vendor_does_not_describe_is_unchanged() {
    local name="sync: an existing entry the vendor does not describe gains only the conservative floor"
    local target dir code
    target=$(fresh_sparse_case enrich-thin)
    dir=$(dirname "$target")
    relay_start enrich-thin
    set_relay_body "$(discovery_enrich_thin)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))
models = data["providers"]["nan"]["models"]
was = before["providers"]["nan"]["models"]

# The vendor states no value for any of the fields the entry omits, so the only
# field it gains is the conservative output floor; nothing else is guessed.
assert len(models) == 1, models
assert models[0]["maxTokens"] == 4096, models[0]
assert list(models[0]) == list(was[0]) + ["maxTokens"], list(models[0])
assert set(models[0]) == {
    "id",
    "name",
    "contextWindow",
    "cost",
    "handWritten",
    "maxTokens",
}, set(models[0])
for field in ("id", "name", "contextWindow", "cost", "handWritten"):
    assert models[0][field] == was[0][field], field
for absent in ("input", "reasoning"):
    assert absent not in models[0], (absent, models[0])
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_repeated_enrichment_is_a_no_op_with_one_backup() {
    local name="sync: repeated enrichment is a byte-identical no-op with one backup"
    local target dir code after_first after_second backups
    target=$(fresh_sparse_case enrich-repeat)
    dir=$(dirname "$target")
    relay_start enrich-repeat
    set_relay_body "$(discovery_enrich)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out1" 2>"$dir/err1"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "the first run exited $code: $(cat "$dir/err1")"
        return
    fi
    after_first=$(file_hash "$target")
    # The fill is a function of the entry and the vendor record, so a second run
    # finds every field present and has nothing left to write.
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out2" 2>"$dir/err2"
    code=$?
    after_second=$(file_hash "$target")
    backups="$(backups_of "$target")"
    if [ "$code" -ne 0 ]; then
        fail "$name" "the second run exited $code: $(cat "$dir/err2")"
    elif [ "$after_first" != "$after_second" ]; then
        fail "$name" "the second run rewrote the file"
    elif [ "$(printf '%s\n' "$backups" | grep -c .)" != "1" ]; then
        fail "$name" "expected one backup, found: $backups"
    elif ! grep -q 'unchanged' "$dir/out2"; then
        fail "$name" "the second run did not report the no-op: $(cat "$dir/out2")"
    elif [ "$(file_hash "$(printf '%s\n' "$backups" | head -1)")" != "$(file_hash "$dir/original.json")" ]; then
        fail "$name" "the backup is not the file from before the first run"
    elif ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

curated = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"][0]
# Enriched exactly once: the filled fields are there, in one place each.
assert list(curated) == [
    "id",
    "name",
    "contextWindow",
    "cost",
    "handWritten",
    "input",
    "maxTokens",
    "reasoning",
], list(curated)
assert curated["maxTokens"] == 128000, curated
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

test_dry_run_reports_the_enrichment_and_writes_nothing() {
    local name="sync: --dry-run reports the enrichment it would write and writes nothing"
    local target dir code before
    target=$(fresh_sparse_case enrich-dry-run)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start enrich-dry-run
    set_relay_body "$(discovery_enrich)"
    run_sync "$dir" "$target" "$RELAY_URL" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "$name" "the file was modified"
    elif [ -n "$(backups_of "$target")" ]; then
        fail "$name" "a backup was created: $(backups_of "$target")"
    elif ! grep -q 'dry-run' "$dir/out"; then
        fail "$name" "plan: $(cat "$dir/out")"
    elif ! grep -qF 'would change' "$dir/out"; then
        fail "$name" "the plan does not say it would change: $(cat "$dir/out")"
    elif ! grep -qF 'filled:  nan-model-a' "$dir/out"; then
        fail "$name" "the plan does not name the entry it would fill: $(cat "$dir/out")"
    elif ! grep -qF 'added:   nan-vendor-new' "$dir/out"; then
        fail "$name" "the plan does not name the entry it would add: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# check_refusal <name> <dir> <target> <before-hash> <needle>: the shared shape of
# every discovery refusal: non-zero exit, byte-identical file, no backup, the
# reason on stderr, no traceback.
check_refusal() {
    local name="$1" dir="$2" target="$3" before="$4" needle="$5" code="$6"
    if [ "$code" -eq 0 ]; then
        fail "$name" "exited 0"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "$name" "the file was rewritten"
    elif [ -n "$(backups_of "$target")" ]; then
        fail "$name" "a backup was created: $(backups_of "$target")"
    elif grep -q 'Traceback' "$dir/err"; then
        fail "$name" "a Python traceback escaped: $(cat "$dir/err")"
    elif ! grep -qF -- "$needle" "$dir/err"; then
        fail "$name" "the refusal does not say why: $(cat "$dir/err")"
    elif ! grep -qF -- "$target was not modified" "$dir/err"; then
        fail "$name" "the refusal does not say the file is untouched: $(cat "$dir/err")"
    else
        pass "$name"
    fi
}

test_empty_discovery_is_refused() {
    local target dir code before
    target=$(fresh_case empty)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start empty
    set_relay_body '{"object": "list", "data": []}'
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    check_refusal "sync: an empty discovery is refused byte-identically" \
        "$dir" "$target" "$before" 'refusing to empty providers.nan.models' "$code"
}

test_malformed_discovery_is_refused() {
    local target dir code before
    target=$(fresh_case malformed)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start malformed
    set_relay_body '{ this is not json'
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    check_refusal "sync: a malformed discovery is refused byte-identically" \
        "$dir" "$target" "$before" 'not valid JSON' "$code"
}

test_failing_discovery_is_refused() {
    local target dir code before
    target=$(fresh_case failing)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start failing
    set_relay_body "$(discovery_ab)"
    set_relay_status 500
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    check_refusal "sync: a failing discovery is refused byte-identically" \
        "$dir" "$target" "$before" 'HTTP 500' "$code"
}

test_dry_run_writes_nothing() {
    local target dir code before
    target=$(fresh_case dry-run)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start dry-run
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: --dry-run reports the plan and writes nothing" \
            "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "sync: --dry-run reports the plan and writes nothing" "the file was modified"
    elif [ -n "$(backups_of "$target")" ]; then
        fail "sync: --dry-run reports the plan and writes nothing" "a backup was created"
    elif ! grep -q 'dry-run' "$dir/out"; then
        fail "sync: --dry-run reports the plan and writes nothing" "plan: $(cat "$dir/out")"
    elif ! grep -qF 'would change' "$dir/out"; then
        fail "sync: --dry-run reports the plan and writes nothing" \
            "the plan does not say it would change: $(cat "$dir/out")"
    else
        pass "sync: --dry-run reports the plan and writes nothing"
    fi
}

test_repeated_sync_is_a_no_op_with_one_backup() {
    local target dir code after_first after_second backups
    target=$(fresh_case repeat)
    dir=$(dirname "$target")
    relay_start repeat
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out1" 2>"$dir/err1"
    after_first=$(file_hash "$target")
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out2" 2>"$dir/err2"
    code=$?
    after_second=$(file_hash "$target")
    backups="$(backups_of "$target")"
    if [ "$code" -ne 0 ]; then
        fail "sync: a repeated sync is a no-op with one backup" "exit $code: $(cat "$dir/err2")"
    elif [ "$after_first" != "$after_second" ]; then
        fail "sync: a repeated sync is a no-op with one backup" "the second run rewrote the file"
    elif [ "$(printf '%s\n' "$backups" | grep -c .)" != "1" ]; then
        fail "sync: a repeated sync is a no-op with one backup" \
            "expected one backup, found: $backups"
    elif ! grep -q 'unchanged' "$dir/out2"; then
        fail "sync: a repeated sync is a no-op with one backup" \
            "the second run did not report the no-op: $(cat "$dir/out2")"
    elif [ "$(file_hash "$(printf '%s\n' "$backups" | head -1)")" != "$(file_hash "$dir/original.json")" ]; then
        fail "sync: a repeated sync is a no-op with one backup" \
            "the backup is not the file from before the first run"
    else
        pass "sync: a repeated sync is a no-op with one backup"
    fi
}

test_mode_is_preserved() {
    local target dir code mode
    target=$(fresh_case mode)
    dir=$(dirname "$target")
    chmod 640 "$target"
    relay_start mode
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    mode=$(file_mode "$target")
    if [ "$code" -ne 0 ]; then
        fail "sync: the file mode is preserved" "exit $code: $(cat "$dir/err")"
    elif [ "$mode" != "640" ]; then
        fail "sync: the file mode is preserved" "the rewritten file has mode $mode, expected 640"
    else
        pass "sync: the file mode is preserved"
    fi
}

test_an_unknown_non_loopback_url_is_refused() {
    local target dir code before
    target=$(fresh_case unknown-host)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start unknown-host
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "http://198.51.100.7:8083/v1/models" >"$dir/out" 2>"$dir/err"
    code=$?
    check_refusal "sync: an unknown non-loopback URL is refused before connecting" \
        "$dir" "$target" "$before" 'the known NaN models endpoint' "$code"
    if [ "$(file_hash "$target")" != "$before" ]; then
        printf '     the fixture was modified\n'
    fi
}

# The URL guard is a pure decision taken before any socket is opened, so it is
# exercised in-process: the known endpoint and a loopback host are accepted, the
# vendor is never contacted, and nothing outside those two shapes gets through.
test_the_known_models_endpoint_is_allowed() {
    local name="sync: the known NaN models endpoint and loopback are the only hosts accepted"
    if "$REAL_PYTHON3" - "$HELPER" >"$TMP/guard.out" 2>"$TMP/guard.err" <<'PY'
import importlib.util
import os
import sys

spec = importlib.util.spec_from_file_location("sync_models_guard", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

KNOWN = "https://api.nan.builders/v1/models"
assert module.DEFAULT_MODEL_LIST_URL == KNOWN, module.DEFAULT_MODEL_LIST_URL
assert module.check_relay_url(KNOWN).netloc == "api.nan.builders"
assert module.check_relay_url("http://127.0.0.1:9/v1/models").hostname == "127.0.0.1"
assert module.check_relay_url("http://localhost/v1/models").hostname == "localhost"

refused = [
    # the right vendor, the wrong route
    "https://api.nan.builders/v1/chat/completions",
    # the right vendor, a port nobody declared
    "https://api.nan.builders:8443/v1/models",
    # the right vendor, the wrong scheme
    "http://api.nan.builders/v1/models",
    # a look-alike host
    "https://api.nan.builders.evil.test/v1/models",
    # a query or a fragment riding along
    "https://api.nan.builders/v1/models?proxy=1",
    "https://api.nan.builders/v1/models#frag",
    # userinfo hidden in the authority
    "https://user:pw@api.nan.builders/v1/models",
    # some other remote host entirely
    "http://198.51.100.7:8083/v1/models",
]
for url in refused:
    try:
        module.check_relay_url(url)
    except module.Refusal:
        continue
    raise AssertionError("the guard accepted %s" % url)

# The test-only escape names one exact URL; it never degrades into "any remote
# host is fine".
os.environ[module.ALLOW_URL_ENV_VAR] = "https://stub.invalid/v1/models"
override = module.allowed_url_override()
assert module.check_relay_url("https://stub.invalid/v1/models", override).netloc == "stub.invalid"
for url in ("https://other.invalid/v1/models", "https://stub.invalid/v1/other"):
    try:
        module.check_relay_url(url, override)
    except module.Refusal:
        continue
    raise AssertionError("the override accepted %s" % url)
# An override that cannot even be read widens nothing: it is treated as absent.
try:
    module.check_relay_url("https://stub.invalid/v1/models", "http://[::1")
except module.Refusal:
    pass
else:
    raise AssertionError("an unreadable override was accepted as a permission")
del os.environ[module.ALLOW_URL_ENV_VAR]
PY
    then
        pass "$name"
    else
        fail "$name" "$(cat "$TMP/guard.err")"
    fi
}

# The launcher's own default, observed rather than grepped: the real launcher is
# staged unmodified beside a helper that only reports the argv it was given, so
# no sync runs and nothing is dialled.
test_the_default_url_is_the_known_models_endpoint() {
    local name="launcher: the default URL is the known NaN models endpoint"
    local stage="$TMP/default-url" dir recorded override code
    mkdir -p "$stage/scripts" || {
        fail "$name" "the launcher could not be staged"
        return
    }
    cp "$LAUNCHER" "$stage/scripts/sync-models.sh" || {
        fail "$name" "the launcher could not be staged"
        return
    }
    cat >"$stage/scripts/sync_models.py" <<'PY'
import sys

sys.stdout.write(" ".join(sys.argv[1:]))
PY
    dir=$(case_dir default-url)
    recorded=$(bash "$stage/scripts/sync-models.sh" --models "$dir/models.json" 2>"$dir/err")
    code=$?
    override=$(env NAN_MODEL_SYNC_URL="http://127.0.0.1:9/v1/models" \
        bash "$stage/scripts/sync-models.sh" --models "$dir/models.json" 2>"$dir/err2")
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif ! grep -qF -- '--url https://api.nan.builders/v1/models' <<<"$recorded"; then
        fail "$name" "the default URL is not the known endpoint: $recorded"
    elif ! grep -qF -- '--url http://127.0.0.1:9/v1/models' <<<"$override"; then
        fail "$name" "NAN_MODEL_SYNC_URL no longer overrides the default: $override"
    else
        pass "$name"
    fi
}

test_env_key_is_used_and_the_keychain_is_not_read() {
    local target dir code
    target=$(fresh_case env-key)
    dir=$(dirname "$target")
    relay_start env-key
    set_relay_body "$(discovery_ab)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: NAN_API_KEY is used and the keychain is not read" \
            "exit $code: $(cat "$dir/err")"
    elif [ "$(relay_digest)" != "$(bearer_digest "$KEY_ENV")" ]; then
        fail "sync: NAN_API_KEY is used and the keychain is not read" \
            "the relay did not receive the env key"
    elif grep -q '^security ' "$dir/stub.log" 2>/dev/null; then
        fail "sync: NAN_API_KEY is used and the keychain is not read" \
            "security was called: $(cat "$dir/stub.log")"
    else
        pass "sync: NAN_API_KEY is used and the keychain is not read"
    fi
}

test_keychain_is_the_fallback() {
    local target dir code
    target=$(fresh_case keychain)
    dir=$(dirname "$target")
    relay_start keychain
    set_relay_body "$(discovery_ab)"
    SYNC_KEY=""
    KEYCHAIN_KEY="$KEY_CHAIN"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    reset_keys
    if [ "$code" -ne 0 ]; then
        fail "sync: the keychain is the fallback" "exit $code: $(cat "$dir/err")"
    elif [ "$(relay_digest)" != "$(bearer_digest "$KEY_CHAIN")" ]; then
        fail "sync: the keychain is the fallback" "the relay did not receive the keychain key"
    elif ! grep -qx 'security find-generic-password -s NAN_KEY -w' "$dir/stub.log" 2>/dev/null; then
        fail "sync: the keychain is the fallback" \
            "the keychain lookup was not exactly 'security find-generic-password -s NAN_KEY -w': $(cat "$dir/stub.log" 2>/dev/null)"
    else
        pass "sync: the keychain is the fallback"
    fi
}

test_missing_key_is_refused_with_the_task_hint() {
    local target dir code before
    target=$(fresh_case no-key)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    relay_start no-key
    set_relay_body "$(discovery_ab)"
    SYNC_KEY=""
    KEYCHAIN_KEY=""
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    reset_keys
    check_refusal "sync: no key anywhere is refused with the nan:check hint" \
        "$dir" "$target" "$before" 'task -g nan:check' "$code"
}

# The credential assertion, in one place: the key is in none of the outputs, in
# no argv this suite can observe, in no file the run wrote, and in neither the
# installed script nor the plist the installer renders.
test_the_key_never_reaches_anywhere() {
    local target dir code out
    target=$(fresh_case secrets)
    dir=$(dirname "$target")
    relay_start secrets
    set_relay_body "$(discovery_ab)"

    SYNC_KEY="$KEY_ENV"
    KEYCHAIN_KEY="$KEY_CHAIN"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out-env" 2>"$dir/err-env"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "the env-key run failed: $(cat "$dir/err-env")"
        return
    fi
    # A second run through the keychain path, in the same case directory, so the
    # argv log of that path is observed too.
    SYNC_KEY=""
    KEYCHAIN_KEY="$KEY_CHAIN"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out-chain" 2>"$dir/err-chain"
    code=$?
    reset_keys
    if [ "$code" -ne 0 ]; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "the keychain run failed: $(cat "$dir/err-chain")"
        return
    fi

    leaked=""
    for out in "$dir/out-env" "$dir/err-env" "$dir/out-chain" "$dir/err-chain"; do
        if grep -qF -- "$KEY_ENV" "$out" || grep -qF -- "$KEY_CHAIN" "$out"; then
            leaked="$leaked $out"
        fi
    done
    argv_hit=""
    if grep -F -- "$KEY_ENV" "$dir/stub.log" >/dev/null 2>&1 \
        || grep -F -- "$KEY_CHAIN" "$dir/stub.log" >/dev/null 2>&1; then
        argv_hit="yes"
    fi
    written=""
    for out in "$target" "$dir/original.json"; do
        if grep -qF -- "$KEY_ENV" "$out" || grep -qF -- "$KEY_CHAIN" "$out"; then
            written="$written $out"
        fi
    done
    while IFS= read -r out; do
        [ -n "$out" ] || continue
        if [ -f "$out" ] && { grep -qF -- "$KEY_ENV" "$out" || grep -qF -- "$KEY_CHAIN" "$out"; }; then
            written="$written $out"
        fi
    done <<<"$(backups_of "$target")"

    if [ -n "$leaked" ]; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "a key appears in the captured output:$leaked"
    elif ! grep -q '^python3 ' "$dir/stub.log"; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "the argv of the helper was never observed"
    elif [ -n "$argv_hit" ]; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "a key appears in an argv: $(cat "$dir/stub.log")"
    elif ! grep -qx 'security find-generic-password -s NAN_KEY -w' "$dir/stub.log"; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "the keychain argv is not the fixed lookup this suite expects: $(cat "$dir/stub.log")"
    elif [ -n "$written" ]; then
        fail "sync: the key never reaches stdout, stderr, argv or a written file" \
            "a key was written to:$written"
    else
        pass "sync: the key never reaches stdout, stderr, argv or a written file"
    fi
}

test_allow_empty_is_an_opt_in() {
    local target dir code
    target=$(fresh_case allow-empty)
    dir=$(dirname "$target")
    relay_start allow-empty
    set_relay_body '{"object": "list", "data": []}'
    run_sync "$dir" "$target" "$RELAY_URL" --allow-empty >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: --allow-empty declines an empty list on purpose" \
            "exit $code: $(cat "$dir/err")"
    elif ! "$REAL_PYTHON3" -c 'import json, sys
models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
assert models == [], models' "$target" 2>"$dir/assert.err"; then
        fail "sync: --allow-empty declines an empty list on purpose" "$(cat "$dir/assert.err")"
    elif ! "$REAL_PYTHON3" -c 'import json, sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]
assert block["apiKey"] == "!echo never-send-me", block' "$target" 2>"$dir/assert2.err"; then
        fail "sync: --allow-empty declines an empty list on purpose" "$(cat "$dir/assert2.err")"
    else
        pass "sync: --allow-empty declines an empty list on purpose"
    fi
}

# The non-chat guard: the endpoint's own `mode` classifies an entry, and a
# documented non-chat id with no mode is dropped too. A non-chat id surfaced as a
# chat model is a model Pi's picker offers and the chat endpoint 404s on, so the
# synced catalog must carry the chat model and nothing else.
test_non_chat_endpoints_never_enter_the_chat_catalog() {
    local name="sync: non-chat endpoint ids never enter the chat catalog"
    local target dir code
    target=$(fresh_case non-chat)
    dir=$(dirname "$target")
    relay_start non-chat
    set_relay_body "$(discovery_nonchat)"
    run_sync "$dir" "$target" "$RELAY_URL" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$target" <<'PY'
import json
import sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["models"]
ids = [entry["id"] for entry in models]
# The chat model survives with its derived entry; every non-chat endpoint is
# dropped, whether the endpoint marked it with a mode or it carried a documented
# non-chat id and stated no mode.
assert ids == ["deepseek-v4-flash"], ids
assert models[0] == {
    "id": "deepseek-v4-flash",
    "name": "DeepSeek V4 Flash",
    "contextWindow": 128000,
    "maxTokens": 4096,
}, models[0]
PY
    then
        fail "$name" "$(cat "$target")"
    else
        pass "$name"
    fi
}

# --- the installer and the daily agent ------------------------------------

STAGE_NAN="$TMP/stage/providers/nan"

# The scripts under test are staged, unmodified, into a scratch checkout whose
# bin/nan-proxy is a fixture: the installer derives its root from its own path,
# and staging is how that is provided without writing inside this repository.
stage_checkout() {
    local missing="" path
    for path in "$INSTALLER" "$LAUNCHER" "$HELPER"; do
        [ -f "$path" ] || missing="$missing $path"
    done
    if [ -n "$missing" ]; then
        printf 'not staged, missing:%s\n' "$missing" >&2
        return 1
    fi
    mkdir -p "$STAGE_NAN/scripts" "$STAGE_NAN/bin" || return 1
    cp "$INSTALLER" "$STAGE_NAN/scripts/install-gentle-shell.sh" || return 1
    cp "$LAUNCHER" "$STAGE_NAN/scripts/sync-models.sh" || return 1
    cp "$HELPER" "$STAGE_NAN/scripts/sync_models.py" || return 1
    cat >"$STAGE_NAN/bin/nan-proxy" <<'SH'
#!/usr/bin/env bash
printf 'fake-relay: %s\n' "$*"
SH
    chmod +x "$STAGE_NAN/bin/nan-proxy"
}

install_run() {
    local dir="$1"
    shift
    local envs=(
        "HOME=$dir/home"
        "PATH=$STUB:$PATH"
        "TMPDIR=$SCRATCH_TMP"
        "PYTHONDONTWRITEBYTECODE=1"
        "FAKE_LOG=$dir/stub.log"
        "FAKE_KEYCHAIN_KEY=$KEYCHAIN_KEY"
        "FAKE_SYNC_STATUS=${INSTALL_SYNC_STATUS:-0}"
        "FAKE_SYNC_SLEEP=${INSTALL_SYNC_SLEEP:-0}"
        "NAN_API_KEY=$SYNC_KEY"
        "NAN_MODEL_SYNC_URL=${INSTALL_SYNC_URL:-http://127.0.0.1:1/v1/models}"
        "NAN_INSTALL_PREFIX=$dir/home/.local/bin"
        "NAN_GATES_PATH=$dir/home/configs/nan/gates.json"
    )
    if [ -n "${INSTALL_SYNC_TIMEOUT:-}" ]; then
        envs+=("NAN_SYNC_INSTALL_TIMEOUT=$INSTALL_SYNC_TIMEOUT")
    fi
    env -i "${envs[@]}" \
        bash "$STAGE_NAN/scripts/install-gentle-shell.sh" \
        --no-build --gates "$GATES_FIXTURE" "$@"
}

# The post-wire refresh, made observable: a stub launcher stands in for the
# installed copy, records its own path and arguments, and then behaves as the
# test asks. `exec sleep` matters: the bound must stop the process the installer
# started, not leave a sleeper behind. Staging the checkout again restores the
# real launcher for the cases that exercise it.
stage_stub_launcher() {
    cat >"$STAGE_NAN/scripts/sync-models.sh" <<'SH'
#!/usr/bin/env bash
printf 'sync %s: %s\n' "$0" "$*" >>"${FAKE_LOG:-/dev/null}"
if [ "${FAKE_SYNC_SLEEP:-0}" -gt 0 ]; then
    exec sleep "$FAKE_SYNC_SLEEP"
fi
exit "${FAKE_SYNC_STATUS:-0}"
SH
    chmod +x "$STAGE_NAN/scripts/sync-models.sh"
}

reset_install_env() {
    INSTALL_SYNC_URL=""
    INSTALL_SYNC_STATUS=""
    INSTALL_SYNC_SLEEP=""
    INSTALL_SYNC_TIMEOUT=""
}

# A case with the models.json the installer wires and the paths it writes, so
# every new assertion names one absolute path.
fresh_install_case() {
    local dir
    dir=$(case_dir "$1")
    mkdir -p "$dir/home/.gentle-shell/agent"
    models_fixture >"$dir/home/.gentle-shell/agent/models.json"
    printf '%s\n' "$dir"
}

test_the_daily_agent_runs_the_installed_script() {
    local dir code plist script models
    if ! stage_checkout >/dev/null 2>&1; then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "the checkout could not be staged; a file under test is missing"
        return
    fi
    dir=$(case_dir agent)
    mkdir -p "$dir/home/.gentle-shell/agent"
    models_fixture >"$dir/home/.gentle-shell/agent/models.json"
    models="$dir/home/.gentle-shell/agent/models.json"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist"
    script="$dir/home/.local/bin/nan-model-sync/sync-models.sh"
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "install exit $code: $(cat "$dir/err")"
        return
    fi
    if ! "$REAL_PYTHON3" - "$plist" "$script" "$models" <<'PY' 2>"$dir/plist.err"
import os
import plistlib
import sys

document = plistlib.load(open(sys.argv[1], "rb"))
script, models = sys.argv[2], sys.argv[3]
assert document["Label"] == "com.javitxy.nan-model-sync", document["Label"]
assert document["ProgramArguments"] == [
    script,
    "--models",
    models,
], document["ProgramArguments"]
# The refresh reads the known NaN models endpoint, which is the launcher's own
# default: the job carries no --url, so no rendered plist can name another host.
assert "--url" not in document["ProgramArguments"], document["ProgramArguments"]
assert document["StartCalendarInterval"] == {"Hour": 4, "Minute": 17}, document[
    "StartCalendarInterval"
]
# A credential would have to live here to reach the job: the installer writes no
# environment at all, and no argument carries one either.
assert "EnvironmentVariables" not in document, list(document)
assert os.path.isfile(script) and os.access(script, os.X_OK), script
assert os.path.isfile(os.path.join(os.path.dirname(script), "sync_models.py"))
PY
    then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "$(cat "$dir/plist.err")"
    elif ! grep -qF "installed the daily model refresh at $script" "$dir/out"; then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "the install did not report the refresh: $(cat "$dir/out")"
    elif ! grep -qF "daily at 04:17 local" "$dir/out"; then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "the install did not report the schedule: $(cat "$dir/out")"
    elif ! grep -qx "launchctl bootstrap gui/$(id -u) $plist" "$dir/stub.log"; then
        fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
            "the refresh job was not bootstrapped: $(cat "$dir/stub.log")"
    else
        found="$(grep -rlF -- "$KEY_ENV" "$dir" 2>/dev/null; grep -rlF -- "$KEY_CHAIN" "$dir" 2>/dev/null)"
        if [ -n "$found" ]; then
            fail "sync: the daily agent runs the installed script at 04:17 with no key in argv" \
                "a key reached: $found"
        else
            pass "sync: the daily agent runs the installed script at 04:17 with no key in argv"
        fi
    fi
}

test_a_rerun_keeps_the_owned_agent() {
    local dir code plist before
    if ! stage_checkout >/dev/null 2>&1; then
        fail "install: a re-run keeps the owned refresh agent byte-identical" \
            "the checkout could not be staged; a file under test is missing"
        return
    fi
    dir=$(case_dir agent-rerun)
    mkdir -p "$dir/home/.gentle-shell/agent"
    models_fixture >"$dir/home/.gentle-shell/agent/models.json"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist"
    install_run "$dir" --wire-pi >"$dir/out1" 2>"$dir/err1" || {
        fail "install: a re-run keeps the owned refresh agent byte-identical" \
            "the first install failed: $(cat "$dir/err1")"
        return
    }
    before=$(file_hash "$plist")
    install_run "$dir" --wire-pi >"$dir/out2" 2>"$dir/err2"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "install: a re-run keeps the owned refresh agent byte-identical" \
            "exit $code: $(cat "$dir/err2")"
    elif [ "$(file_hash "$plist")" != "$before" ]; then
        fail "install: a re-run keeps the owned refresh agent byte-identical" \
            "the plist was rewritten"
    elif ! grep -qF "kept the existing agent at $plist" "$dir/out2"; then
        fail "install: a re-run keeps the owned refresh agent byte-identical" \
            "the re-run did not report keeping it: $(cat "$dir/out2")"
    else
        pass "install: a re-run keeps the owned refresh agent byte-identical"
    fi
}

test_a_foreign_agent_is_refused() {
    local dir code plist before
    if ! stage_checkout >/dev/null 2>&1; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "the checkout could not be staged; a file under test is missing"
        return
    fi
    dir=$(case_dir agent-foreign)
    mkdir -p "$dir/home/.gentle-shell/agent" "$dir/home/Library/LaunchAgents"
    models_fixture >"$dir/home/.gentle-shell/agent/models.json"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist"
    cat >"$plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.javitxy.nan-model-sync</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/true</string>
    </array>
</dict>
</plist>
PLIST
    before=$(file_hash "$plist")
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$plist")" != "$before" ]; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "the foreign plist was rewritten"
    elif [ -e "$dir/home/.local/bin/nan-model-sync/sync-models.sh" ]; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "the refresh script was installed anyway"
    elif ! grep -q 'is not this installer' "$dir/err"; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "message: $(cat "$dir/err")"
    elif grep -q '^sync ' "$dir/stub.log" 2>/dev/null; then
        fail "install: a foreign refresh agent is refused and left byte-identical" \
            "the refused install ran a refresh anyway: $(cat "$dir/stub.log")"
    else
        pass "install: a foreign refresh agent is refused and left byte-identical"
    fi
}

# --- the refresh the install performs itself ------------------------------

# The post-wire refresh is a plan line in a dry run: nothing installed, nothing
# started, nothing run, and the line names the command and its bound.
test_the_dry_run_plans_the_post_wire_refresh() {
    local name="install --wire-pi --dry-run: plans the post-wire refresh and writes nothing"
    local dir code script models
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    dir=$(fresh_install_case plan-post-wire)
    script="$dir/home/.local/bin/nan-model-sync/sync-models.sh"
    models="$dir/home/.gentle-shell/agent/models.json"
    install_run "$dir" --wire-pi --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif [ -e "$script" ]; then
        fail "$name" "the plan installed the refresh script at $script"
    elif [ -e "$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist" ]; then
        fail "$name" "the plan wrote the refresh agent"
    elif grep -q '^sync ' "$dir/stub.log" 2>/dev/null; then
        fail "$name" "the plan ran a refresh: $(cat "$dir/stub.log")"
    elif ! grep -qF "would run the installed model refresh once after wiring (bash $script --models $models" "$dir/out"; then
        fail "$name" "the plan does not name the post-wire refresh: $(cat "$dir/out")"
    elif ! grep -qF 'bounded to 20s' "$dir/out"; then
        fail "$name" "the plan does not state the bound: $(cat "$dir/out")"
    elif ! grep -qF 'a failure leaves the wiring in place' "$dir/out"; then
        fail "$name" "the plan does not state the failure policy: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# A plain install is untouched by all of this: no refresh script, no agent, no
# run, and models.json keeps its bytes.
test_a_plain_install_runs_no_refresh() {
    local name="install without --wire-pi: no refresh, no agent, models.json untouched"
    local dir code before
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    dir=$(fresh_install_case plain-install)
    before=$(file_hash "$dir/home/.gentle-shell/agent/models.json")
    install_run "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif [ -e "$dir/home/.local/bin/nan-model-sync/sync-models.sh" ]; then
        fail "$name" "the refresh script was installed"
    elif [ -e "$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist" ]; then
        fail "$name" "the refresh agent was written"
    elif grep -q '^sync ' "$dir/stub.log" 2>/dev/null; then
        fail "$name" "a refresh ran: $(cat "$dir/stub.log")"
    elif [ "$(file_hash "$dir/home/.gentle-shell/agent/models.json")" != "$before" ]; then
        fail "$name" "models.json was modified"
    elif grep -qF 'model refresh' "$dir/out"; then
        fail "$name" "the plain install reports a refresh: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# One run, of the installed copy, before the agent is loaded: the catalog is
# correct at install time and models.json has one writer at a time.
test_the_install_runs_the_installed_refresh_once_after_wiring() {
    local name="install --wire-pi: runs the installed refresh exactly once, before loading the agent"
    local dir code script models calls sync_line bootstrap_line
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    stage_stub_launcher
    dir=$(fresh_install_case post-wire-once)
    script="$dir/home/.local/bin/nan-model-sync/sync-models.sh"
    models="$dir/home/.gentle-shell/agent/models.json"
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    calls=$(grep -c '^sync ' "$dir/stub.log" 2>/dev/null || true)
    sync_line=$(grep -n '^sync ' "$dir/stub.log" 2>/dev/null | head -1 | cut -d: -f1)
    bootstrap_line=$(grep -n "^launchctl bootstrap gui/$(id -u) $dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist" \
        "$dir/stub.log" 2>/dev/null | head -1 | cut -d: -f1)
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif [ "$calls" != "1" ]; then
        fail "$name" "the refresh ran $calls time(s): $(cat "$dir/stub.log" 2>/dev/null)"
    elif ! grep -qF "sync $script: --models $models" "$dir/stub.log"; then
        fail "$name" "the run does not name the installed copy and its target: $(cat "$dir/stub.log")"
    elif ! grep -qF 'refreshed providers.nan.models once from the vendor list' "$dir/out"; then
        fail "$name" "the install did not report the refresh: $(cat "$dir/out")"
    elif [ -z "$bootstrap_line" ]; then
        fail "$name" "the refresh agent was never bootstrapped: $(cat "$dir/stub.log")"
    elif [ -z "$sync_line" ] || [ "$sync_line" -gt "$bootstrap_line" ]; then
        fail "$name" "the refresh ran after the agent was loaded (sync at line ${sync_line:-?}, bootstrap at line $bootstrap_line)"
    elif ! "$REAL_PYTHON3" -c 'import json, sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]
assert block["baseUrl"] == sys.argv[2], block["baseUrl"]' \
        "$models" 'http://127.0.0.1:8083/v1' 2>"$dir/wired.err"; then
        fail "$name" "the provider is not wired to the relay: $(cat "$dir/wired.err")"
    else
        pass "$name"
    fi
}

# A refresh that cannot resolve the key or reach the endpoint is an obstacle,
# not a failed install: the wiring stays, the agent is still installed, and the
# message names the manual command.
test_a_failing_refresh_keeps_the_wiring_and_succeeds() {
    local name="install --wire-pi: a failing refresh keeps the wiring and exits 0 with a next step"
    local dir code script models missing="" needle
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    stage_stub_launcher
    dir=$(fresh_install_case post-wire-failure)
    script="$dir/home/.local/bin/nan-model-sync/sync-models.sh"
    models="$dir/home/.gentle-shell/agent/models.json"
    INSTALL_SYNC_STATUS=7
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    reset_install_env
    for needle in \
        'the model refresh exited 7' \
        'providers.nan.baseUrl stays at http://127.0.0.1:8083/v1' \
        "bash $script --dry-run" \
        'task -g nan:check' \
        'retries at 04:17 local and at its next launchd load'; do
        grep -qF -- "$needle" "$dir/err" || missing="$missing [$needle]"
    done
    if [ "$code" -ne 0 ]; then
        fail "$name" "a failing refresh failed the install: exit $code"
    elif [ -n "$missing" ]; then
        fail "$name" "the message is not actionable, missing:$missing; got: $(cat "$dir/err")"
    elif grep -qF 'refreshed providers.nan.models once' "$dir/out"; then
        fail "$name" "a failed refresh was reported as a success: $(cat "$dir/out")"
    elif ! grep -qx "launchctl bootstrap gui/$(id -u) $dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist" \
        "$dir/stub.log"; then
        fail "$name" "the refresh agent was not installed and started: $(cat "$dir/stub.log")"
    elif ! "$REAL_PYTHON3" -c 'import json, sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]
assert block["baseUrl"] == sys.argv[2], block["baseUrl"]
assert block["models"], block' "$models" 'http://127.0.0.1:8083/v1' 2>"$dir/wired.err"; then
        fail "$name" "the wiring was undone or the catalog was emptied: $(cat "$dir/wired.err")"
    else
        pass "$name"
    fi
}

# The bound is wall clock and it is the installer's: a launcher that never
# returns cannot hang the install.
test_the_post_wire_refresh_is_bounded() {
    local name="install --wire-pi: a refresh that hangs is stopped at the bound"
    local dir code started elapsed models
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    stage_stub_launcher
    dir=$(fresh_install_case post-wire-timeout)
    models="$dir/home/.gentle-shell/agent/models.json"
    INSTALL_SYNC_SLEEP=30
    INSTALL_SYNC_TIMEOUT=2
    started=$SECONDS
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    elapsed=$((SECONDS - started))
    reset_install_env
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code after ${elapsed}s: $(cat "$dir/err")"
    elif [ "$elapsed" -ge 15 ]; then
        fail "$name" "the install took ${elapsed}s, so the 2s bound did not hold"
    elif ! grep -qF 'did not finish within 2s and was stopped' "$dir/err"; then
        fail "$name" "the bound is not reported: $(cat "$dir/err")"
    elif ! grep -qF 'task -g nan:check' "$dir/err"; then
        fail "$name" "the timeout message carries no next step: $(cat "$dir/err")"
    elif ! grep -q '^sync ' "$dir/stub.log"; then
        fail "$name" "the refresh never started, so nothing was bounded: $(cat "$dir/stub.log" 2>/dev/null)"
    elif ! "$REAL_PYTHON3" -c 'import json, sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]
assert block["baseUrl"] == sys.argv[2], block["baseUrl"]' "$models" 'http://127.0.0.1:8083/v1' \
        2>"$dir/wired.err"; then
        fail "$name" "the wiring was undone: $(cat "$dir/wired.err")"
    else
        pass "$name"
    fi
}

# Both keys, on the generated plist: RunAtLoad is the refresh at launchd load,
# StartCalendarInterval the one at 04:17 local. Neither replaces the other.
test_the_generated_agent_refreshes_at_load_and_daily() {
    local name="install --wire-pi: the generated agent runs at load and daily at 04:17"
    local dir code script models plist
    if ! stage_checkout >/dev/null 2>&1; then
        fail "$name" "the checkout could not be staged; a file under test is missing"
        return
    fi
    stage_stub_launcher
    dir=$(fresh_install_case agent-at-load)
    script="$dir/home/.local/bin/nan-model-sync/sync-models.sh"
    models="$dir/home/.gentle-shell/agent/models.json"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-model-sync.plist"
    install_run "$dir" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$dir/err")"
    elif ! "$REAL_PYTHON3" - "$plist" "$script" "$models" <<'PY' 2>"$dir/plist.err"
import plistlib
import sys

document = plistlib.load(open(sys.argv[1], "rb"))
assert document["Label"] == "com.javitxy.nan-model-sync", document["Label"]
assert document["ProgramArguments"] == [sys.argv[2], "--models", sys.argv[3]], document[
    "ProgramArguments"
]
# The key that makes the load itself a refresh, and the key that makes it daily:
# both present, RunAtLoad true and the schedule untouched at 04:17.
assert document["RunAtLoad"] is True, document.get("RunAtLoad")
assert document["StartCalendarInterval"] == {"Hour": 4, "Minute": 17}, document[
    "StartCalendarInterval"
]
assert "EnvironmentVariables" not in document, list(document)
PY
    then
        fail "$name" "$(cat "$dir/plist.err")"
    elif ! grep -qF 'and at every launchd load' "$dir/out"; then
        fail "$name" "the install does not report the at-load refresh: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# --- help -----------------------------------------------------------------

test_help_documents_the_launcher() {
    local out code missing="" needle
    if [ ! -f "$LAUNCHER" ]; then
        fail "launcher --help: documents the flags and the two key sources" \
            "no launcher at $LAUNCHER"
        return
    fi
    out=$(bash "$LAUNCHER" --help 2>"$TMP/help.err")
    code=$?
    for needle in --dry-run --allow-empty --models --url \
        NAN_PI_MODELS_PATH NAN_MODEL_SYNC_URL NAN_API_KEY NAN_KEY 'nan:check'; do
        if ! grep -qF -- "$needle" <<<"$out"; then
            missing="$missing $needle"
        fi
    done
    if [ "$code" -ne 0 ]; then
        fail "launcher --help: documents the flags and the two key sources" \
            "exit $code: $(cat "$TMP/help.err")"
    elif [ -n "$missing" ]; then
        fail "launcher --help: documents the flags and the two key sources" "missing:$missing"
    elif grep -q 'set -uo pipefail' <<<"$out"; then
        fail "launcher --help: documents the flags and the two key sources" \
            "shell code leaked into --help"
    elif grep -qE '^[[:space:]]*(ROOT=|HERE=)' <<<"$out"; then
        fail "launcher --help: documents the flags and the two key sources" \
            "source lines leaked into --help"
    else
        pass "launcher --help: documents the flags and the two key sources"
    fi
}

# --- run ------------------------------------------------------------------

test_other_providers_and_key_order_are_unchanged
relay_stop
test_curated_model_fields_survive
relay_stop
test_added_and_removed_models_follow_the_relay
relay_stop
test_described_metadata_derives_only_stated_fields
relay_stop
test_absent_metadata_stays_absent
relay_stop
test_stated_counts_reject_a_non_integer
relay_stop
test_stated_counts_accept_a_positive_integer
relay_stop
test_max_tokens_semantics_total_reduces_the_context_window
relay_stop
test_an_unstated_window_gets_the_conservative_floor
relay_stop
test_vendor_metadata_never_overwrites_a_curated_entry
relay_stop
test_an_existing_entry_keeps_its_curated_fields_and_gains_the_absent_ones
relay_stop
test_an_existing_entry_without_a_name_gains_the_vendor_display_name
relay_stop
test_an_existing_entry_the_vendor_does_not_describe_is_unchanged
relay_stop
test_repeated_enrichment_is_a_no_op_with_one_backup
relay_stop
test_dry_run_reports_the_enrichment_and_writes_nothing
relay_stop
test_empty_discovery_is_refused
relay_stop
test_malformed_discovery_is_refused
relay_stop
test_failing_discovery_is_refused
relay_stop
test_dry_run_writes_nothing
relay_stop
test_repeated_sync_is_a_no_op_with_one_backup
relay_stop
test_mode_is_preserved
relay_stop
test_an_unknown_non_loopback_url_is_refused
relay_stop
test_the_known_models_endpoint_is_allowed
test_the_default_url_is_the_known_models_endpoint
test_env_key_is_used_and_the_keychain_is_not_read
relay_stop
test_keychain_is_the_fallback
relay_stop
test_missing_key_is_refused_with_the_task_hint
relay_stop
test_the_key_never_reaches_anywhere
relay_stop
test_allow_empty_is_an_opt_in
relay_stop
test_non_chat_endpoints_never_enter_the_chat_catalog
relay_stop
test_the_daily_agent_runs_the_installed_script
test_a_rerun_keeps_the_owned_agent
test_a_foreign_agent_is_refused
test_the_dry_run_plans_the_post_wire_refresh
test_a_plain_install_runs_no_refresh
test_the_install_runs_the_installed_refresh_once_after_wiring
test_a_failing_refresh_keeps_the_wiring_and_succeeds
test_the_post_wire_refresh_is_bounded
test_the_generated_agent_refreshes_at_load_and_daily
test_help_documents_the_launcher

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
