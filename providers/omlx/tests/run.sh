#!/usr/bin/env bash
# Integration suite for the omlx CLI and the bash extension.
# Runs against tests/fake_omlx.py, never against a real OMLX server.
# Bash 3.2 compatible (macOS /bin/bash): no associative arrays, no mapfile.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# The release binary lives either beside the crate (a standalone checkout) or in
# the repository target directory (the usual workspace build). OMLX_TEST_BIN
# names one directly and always wins.
CRATE_BIN="$ROOT/target/release/omlx-client"
WORKSPACE_BIN="$ROOT/../../target/release/omlx-client"
resolve_bin() {
    local candidate
    if [ -n "${OMLX_TEST_BIN:-}" ]; then
        printf '%s\n' "$OMLX_TEST_BIN"
        return 0
    fi
    for candidate in "$CRATE_BIN" "$WORKSPACE_BIN"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    # Nothing found: name the crate path, the failure message lists both tried.
    printf '%s\n' "$CRATE_BIN"
}
BIN="$(resolve_bin)"
FAKE="$ROOT/tests/fake_omlx.py"

# Scratch lives outside the repository so it can never enter the diff.
TMP=$(mktemp -d) || exit 1
case "$TMP" in
    "$ROOT" | "$ROOT"/*)
        printf 'refusing to run: scratch dir %s is inside the repository\n' "$TMP" >&2
        exit 1
        ;;
esac

# The suite must never read this machine's real config (~/ai_suite/configs/omlx).
export HOME="$TMP/home-suite"
mkdir -p "$HOME"

# The fake upstream's prefix. One place, so the suite never assumes /v1
# implicitly; tests/run.sh's path tests exercise other prefixes on purpose.
PREFIX="/v1"

PASS=0
FAIL=0
FAILED=""

FAKE_PID=""
EXTRA_PID=""
DELAYED_PID=""
STREAMING_PID=""
PROXY_PID=""
E2E_DUMMY_PIDS=""
E2E_FAKE_PID=""

cleanup() {
    [ -n "$E2E_FAKE_PID" ] && kill "$E2E_FAKE_PID" 2>/dev/null
    [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null
    [ -n "$DELAYED_PID" ] && kill "$DELAYED_PID" 2>/dev/null
    [ -n "$STREAMING_PID" ] && kill "$STREAMING_PID" 2>/dev/null
    [ -n "$EXTRA_PID" ] && kill "$EXTRA_PID" 2>/dev/null
    [ -n "$FAKE_PID" ] && kill "$FAKE_PID" 2>/dev/null
    # shellcheck disable=SC2086 # space-separated pid list on purpose
    [ -n "$E2E_DUMMY_PIDS" ] && kill $E2E_DUMMY_PIDS 2>/dev/null
    rm -rf "$TMP"
}
trap cleanup EXIT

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

free_port() {
    python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()'
}

start_fake() {
    FAKE_PORT=$(free_port)
    export OMLX_FAKE_API_KEY="testkey"
    export OMLX_FAKE_AUTH_LOG="$TMP/auth.log"
    # Every request body is recorded here; tests assert what the client sends.
    export OMLX_FAKE_BODY_LOG="$TMP/body.json"
    : >"$TMP/auth.log"
    python3 "$FAKE" "$FAKE_PORT" >"$TMP/fake.out" 2>"$TMP/fake.err" &
    FAKE_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 -H "Authorization: Bearer $OMLX_FAKE_API_KEY" \
            "http://127.0.0.1:$FAKE_PORT$PREFIX/models"; then
            : >"$TMP/auth.log"
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

# Shared environment for every CLI invocation: config comes from the environment.
cli() {
    env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" "$BIN" "$@"
}

# ---------------------------------------------------------------- harness ---

test_binary_exists() {
    if [ -x "$BIN" ]; then
        pass "binary exists at $BIN"
    else
        fail "binary exists at $BIN" \
            "missing; tried $CRATE_BIN and $WORKSPACE_BIN (or set OMLX_TEST_BIN); run: cargo build --release"
    fi
}

start_extra_fake() {
    # $1 = api prefix, $2 = models path, $3 = chat path (empty = derive from prefix)
    EXTRA_PORT=$(free_port)
    env OMLX_FAKE_API_PREFIX="${1:-/v1}" \
        OMLX_FAKE_MODELS_PATH="${2:-}" \
        OMLX_FAKE_CHAT_PATH="${3:-}" \
        python3 "$FAKE" "$EXTRA_PORT" >"$TMP/extra-fake.out" 2>&1 &
    EXTRA_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 "http://127.0.0.1:$EXTRA_PORT/"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

test_custom_api_prefix() {
    local url out code i
    if ! start_extra_fake "/openai/v2"; then
        fail "paths: works under a base path other than $PREFIX" "could not start the fake"
        return
    fi
    url="http://127.0.0.1:$EXTRA_PORT/openai/v2"

    if env OMLX_BASE_URL="$url" OMLX_API_KEY="testkey" "$BIN" models --json 2>"$TMP/err" | grep -q 'fake-small'; then
        pass "paths: models works under a base path other than $PREFIX"
    else
        fail "paths: models works under a base path other than $PREFIX" "$(cat "$TMP/err")"
    fi

    out=$(env OMLX_BASE_URL="$url" OMLX_API_KEY="testkey" "$BIN" chat --no-stream "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -eq 0 ] && [ "$out" = "Hola, mundo|ping" ]; then
        pass "paths: chat works under a base path other than $PREFIX"
    else
        fail "paths: chat works under a base path other than $PREFIX" "exit $code: $out $(cat "$TMP/err")"
    fi

    kill "$EXTRA_PID" 2>/dev/null
    EXTRA_PID=""
}

test_custom_endpoint_paths() {
    local url fixture out code
    if ! start_extra_fake "" "/catalog" "/complete"; then
        fail "paths: endpoint names come from the config file" "could not start the fake"
        return
    fi
    url="http://127.0.0.1:$EXTRA_PORT"
    fixture="$TMP/env-paths.json"
    python3 - "$fixture" "$url" <<'PY2'
import json, sys
path, base_url = sys.argv[1], sys.argv[2]
json.dump({
    "base_url": base_url,
    "api_key": "testkey",
    "paths": {"models": "/catalog", "chat": "/complete"},
}, open(path, "w", encoding="utf-8"), indent=2)
PY2

    if env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" models --json 2>"$TMP/err" | grep -q 'fake-small'; then
        pass "paths: models honours a custom endpoint name"
    else
        fail "paths: models honours a custom endpoint name" "$(cat "$TMP/err")"
    fi

    out=$(env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" chat --no-stream "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -eq 0 ] && [ "$out" = "Hola, mundo|ping" ]; then
        pass "paths: chat honours a custom endpoint name"
    else
        fail "paths: chat honours a custom endpoint name" "exit $code: $out $(cat "$TMP/err")"
    fi

    kill "$EXTRA_PID" 2>/dev/null
    EXTRA_PID=""
}

# ---------------------------------------------------------------- config ---

test_config_from_env_and_settings() {
    local home out code
    home="$TMP/home-settings"
    mkdir -p "$home/.omlx"
    cat >"$home/.omlx/settings.json" <<JSON
{"server":{"host":"127.0.0.1","port":$FAKE_PORT},"auth":{"api_key":"testkey"}}
JSON
    out=$(env -u OMLX_BASE_URL -u OMLX_API_KEY HOME="$home" "$BIN" models --json 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "config: settings.json is discovered under \$HOME" "exit $code: $(cat "$TMP/err")"
    elif printf '%s' "$out" | grep -q 'fake-small'; then
        pass "config: settings.json is discovered under \$HOME"
    else
        fail "config: settings.json is discovered under \$HOME" "no model id in output: $out"
    fi
}

test_config_missing_reports_how_to_configure() {
    local home code err
    home="$TMP/home-empty"
    mkdir -p "$home"
    err=$(env -u OMLX_BASE_URL -u OMLX_API_KEY -u OMLX_SETTINGS_PATH HOME="$home" \
        "$BIN" models 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "config: missing settings fails with guidance" "exited 0"
    elif printf '%s' "$err" | grep -q 'settings.json' &&
        printf '%s' "$err" | grep -q 'OMLX_BASE_URL'; then
        pass "config: missing settings fails with guidance"
    else
        fail "config: missing settings fails with guidance" "stderr was: $err"
    fi
}

test_config_malformed_settings_is_named() {
    local home code err
    home="$TMP/home-broken"
    mkdir -p "$home/.omlx"
    printf '{ broken json' >"$home/.omlx/settings.json"
    err=$(env -u OMLX_BASE_URL -u OMLX_API_KEY -u OMLX_SETTINGS_PATH HOME="$home" \
        "$BIN" models 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "config: a malformed settings.json is reported as malformed" "exited 0"
    elif printf '%s' "$err" | grep -qi 'json'; then
        pass "config: a malformed settings.json is reported as malformed"
    else
        fail "config: a malformed settings.json is reported as malformed" "stderr was: $err"
    fi
}

test_chat_sends_reasoning_and_sampling() {
    local body="$TMP/body.json" code
    env OMLX_FAKE_BODY_LOG="$body" OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" \
        "$BIN" chat --no-stream --no-thinking --reasoning-effort high --thinking-budget 64 \
        --max-tokens 5 --temperature 0.2 --top-p 0.9 --top-k 10 --seed 7 --stop END "ping" \
        >/dev/null 2>"$TMP/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "chat: exposes reasoning and sampling flags" "exit $code: $(cat "$TMP/err")"
        return
    fi
    if python3 - "$body" <<'PY2'
import json, sys
sent = json.load(open(sys.argv[1], encoding="utf-8"))
expected = {
    "enable_thinking": False,
    "reasoning_effort": "high",
    "thinking_budget": 64,
    "max_tokens": 5,
    "temperature": 0.2,
    "top_p": 0.9,
    "top_k": 10,
    "seed": 7,
    "stop": ["END"],
}
for key, want in expected.items():
    got = sent.get(key)
    assert got == want, "%s: sent %r, want %r" % (key, got, want)
PY2
    then
        pass "chat: exposes reasoning and sampling flags"
    else
        fail "chat: exposes reasoning and sampling flags" "$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1])))' "$body" 2>/dev/null | head -c 300)"
    fi
}

test_chat_stats_reports_usage() {
    local out err code
    out=$(env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" "$BIN" chat --no-stream --stats "ping" 2>"$TMP/stats.err")
    code=$?
    err=$(cat "$TMP/stats.err")
    if [ "$code" -ne 0 ]; then
        fail "chat --stats: reports tokens, cache, speed and ttft" "exit $code: $err"
    elif [ "$out" != "Hola, mundo|ping" ]; then
        fail "chat --stats: reports tokens and speed" "stdout changed: $out"
    elif ! printf '%s' "$err" | grep -q '14 prompt' || ! printf '%s' "$err" | grep -q '149.3 tok/s' \
        || ! printf '%s' "$err" | grep -q '12 cached (86%)'; then
        fail "chat --stats: reports tokens and speed" "stderr: $err"
    else
        pass "chat --stats: reports tokens, cache, speed and ttft"
    fi
}

test_chat_stats_asks_for_usage_when_streaming() {
    local body="$TMP/body.json" err
    env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" \
        "$BIN" chat --stats "ping" >/dev/null 2>"$TMP/stats-stream.err"
    err=$(cat "$TMP/stats-stream.err")
    if python3 -c 'import json,sys
sent = json.load(open(sys.argv[1], encoding="utf-8"))
assert sent.get("stream") is True, sent.get("stream")
assert (sent.get("stream_options") or {}).get("include_usage") is True, sent.get("stream_options")' "$body" 2>"$TMP/err"; then
        if printf '%s' "$err" | grep -q 'tok/s'; then
            pass "chat --stats: pide usage en streaming y lo reporta"
        else
            fail "chat --stats: pide usage en streaming y lo reporta" "stderr: $err"
        fi
    else
        fail "chat --stats: pide usage en streaming y lo reporta" "$(cat "$TMP/err")"
    fi
}

test_chat_rejects_bad_values() {
    local code err
    err=$(env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" "$BIN" chat --max-tokens abc "ping" 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "chat: rejects a non-numeric flag value" "exited 0"
    elif printf '%s' "$err" | grep -q 'max-tokens'; then
        pass "chat: rejects a non-numeric flag value"
    else
        fail "chat: rejects a non-numeric flag value" "stderr: $err"
    fi
}

# ---------------------------------------------------------------- models ---

test_models_table() {
    local out code
    out=$(cli models 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "models: lists upstream models" "exit $code: $(cat "$TMP/err")"
    elif printf '%s' "$out" | grep -q 'fake-small' &&
        printf '%s' "$out" | grep -q 'fake-vision'; then
        pass "models: lists upstream models"
    else
        fail "models: lists upstream models" "output: $out"
    fi
}

test_models_json() {
    local out code
    out=$(cli models --json 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "models --json: valid JSON with ids" "exit $code: $(cat "$TMP/err")"
        return
    fi
    if printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
ids = [m["id"] for m in data]
assert ids == ["fake-small", "fake-vision"], ids' 2>"$TMP/json.err"; then
        pass "models --json: valid JSON with ids"
    else
        fail "models --json: valid JSON with ids" "$(cat "$TMP/json.err") :: $out"
    fi
}

test_models_unauthorized() {
    local err code
    err=$(env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="wrong" "$BIN" models 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "models: upstream 401 surfaces as failure" "exited 0"
    elif printf '%s' "$err" | grep -q '401'; then
        pass "models: upstream 401 surfaces as failure"
    else
        fail "models: upstream 401 surfaces as failure" "stderr was: $err"
    fi
}

test_stats_prints_counters() {
    local out
    out=$(cli stats 2>&1)
    if printf '%s' "$out" | grep -q '83' && printf '%s' "$out" | grep -q '164.5 tok/s' \
        && printf '%s' "$out" | grep -q '97.6%'; then
        pass "stats: prints requests, throughput and cache hit rate"
    else
        fail "stats: prints requests, throughput and cache hit rate" "$out"
    fi
}

test_stats_json_includes_usage() {
    local out
    out=$(cli stats --json --usage 2>&1)
    if printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["stats"]["total_requests"] == 83, data["stats"]
assert data["usage"]["totals"]["requests"] == 92, data["usage"]' 2>"$TMP/err"; then
        pass "stats --json --usage: both payloads"
    else
        fail "stats --json --usage: both payloads" "$(cat "$TMP/err") :: $out"
    fi
}

test_stats_range_window() {
    local out
    out=$(cli stats --range 7d 2>&1)
    if printf '%s' "$out" | grep -q 'usage (7d)' && printf '%s' "$out" | grep -q 'cached    2654995 (97%)'; then
        pass "stats --range: asks for a window the server accepts, cache included"
    else
        fail "stats --range: asks for a window the server accepts, cache included" "$out"
    fi
}

test_stats_rejects_unknown_range() {
    local err code
    err=$(cli stats --range week 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "stats --range: rejects a window the server does not accept" "exited 0"
    elif printf '%s' "$err" | grep -q 'valid:' && printf '%s' "$err" | grep -q '30d'; then
        pass "stats --range: rejects a window the server does not accept"
    else
        fail "stats --range: rejects a window the server does not accept" "$err"
    fi
}

test_stats_model_filter() {
    local out
    out=$(cli stats --model fake-small 2>&1)
    if printf '%s' "$out" | grep -q 'usage (today) · model fake-small'; then
        pass "stats --model: restricts the usage summary"
    else
        fail "stats --model: restricts the usage summary" "$out"
    fi
}

test_stats_unknown_flag() {
    local code err
    err=$(cli stats --nope 2>&1 >/dev/null)
    code=$?
    if [ "$code" -ne 0 ] && printf '%s' "$err" | grep -q 'nope'; then
        pass "stats: rejects an unknown flag"
    else
        fail "stats: rejects an unknown flag" "exit $code: $err"
    fi
}

test_doctor_reports_healthy() {
    local out code
    out=$(cli doctor 2>&1)
    code=$?
    if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -q 'everything checks out'; then
        pass "doctor: a working setup passes"
    else
        fail "doctor: a working setup passes" "exit $code: $out"
    fi
}

test_doctor_fails_when_server_is_down() {
    local out code
    out=$(env OMLX_BASE_URL="http://127.0.0.1:1$PREFIX" OMLX_API_KEY="testkey" "$BIN" doctor 2>&1)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "doctor: an unreachable server fails loudly" "exited 0"
    elif printf '%s' "$out" | grep -q 'FAIL.*server' && printf '%s' "$out" | grep -q 'next:'; then
        pass "doctor: an unreachable server fails loudly"
    else
        fail "doctor: an unreachable server fails loudly" "$out"
    fi
}

test_doctor_json_is_machine_readable() {
    if cli doctor --json 2>/dev/null | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["ok"] is True, data
names = [c["name"] for c in data["checks"]]
assert "config" in names and "server" in names and "pi" in names, names' 2>"$TMP/err"; then
        pass "doctor --json: machine-readable checks"
    else
        fail "doctor --json: machine-readable checks" "$(cat "$TMP/err")"
    fi
}

# ------------------------------------------- doctor: config integrity (S7) ---

# A settings fixture with the documented values, written under the scratch dir.
# Extra `section.key=value` pairs override them; a `[...]` value is a list.
write_settings_fixture() {
    local home="$1"
    shift
    mkdir -p "$home/.omlx"
    python3 - "$home/.omlx/settings.json" "$home" "$@" <<'PY4'
import json
import sys

path, home, pairs = sys.argv[1], sys.argv[2], sys.argv[3:]
data = {
    "server": {"host": "127.0.0.1", "port": 8000},
    "model": {"model_dirs": [home + "/.omlx/models"]},
    "memory": {"memory_guard_tier": "balanced"},
    "auth": {"api_key": "test-not-a-real-key"},
}
for pair in pairs:
    key, _, value = pair.partition("=")
    parts = key.split(".")
    node = data
    for part in parts[:-1]:
        node = node.setdefault(part, {})
    if value.startswith("[") and value.endswith("]"):
        node[parts[-1]] = [item for item in value[1:-1].split(",") if item]
    elif value.isdigit():
        node[parts[-1]] = int(value)
    else:
        node[parts[-1]] = value
with open(path, "w", encoding="utf-8") as handle:
    json.dump(data, handle, indent=2)
PY4
}

# Run doctor against a fixture HOME, so the settings.json it inspects is the
# fixture and the real ~/.omlx is never read or written. The fake upstream keeps
# the other checks green, which isolates the integrity verdict under test.
run_doctor_home() {
    local home="$1"
    shift
    env -u OMLX_CONFIG -u OMLX_SETTINGS_PATH HOME="$home" \
        OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" "$BIN" doctor "$@"
}

# Assert one integrity entry: its status, plus every substring the finding must
# carry (key, current value, documented value) and its one-line fix.
doctor_check_is() {
    python3 - "$@" <<'PY5'
import json
import sys

data, name, status, needles = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4:]
entry = [c for c in data["checks"] if c["name"] == name]
assert len(entry) == 1, data["checks"]
entry = entry[0]
assert entry["status"] == status, entry
for needle in needles:
    assert needle in entry["detail"], (needle, entry)
if status != "ok":
    assert entry["next"], entry
PY5
}

test_doctor_settings_documented_values_pass() {
    local home="$TMP/home-doctor-ok" out code
    write_settings_fixture "$home"
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "doctor: documented settings values pass" "exit $code: $(cat "$TMP/err") :: $out"
    elif doctor_check_is "$out" port ok 8000 &&
        doctor_check_is "$out" model_dirs ok "~/.omlx/models" &&
        doctor_check_is "$out" "guard tier" ok balanced &&
        doctor_json_shape_is "$out" &&
        ! printf '%s' "$out" | grep -q 'test-not-a-real-key'; then
        pass "doctor: documented settings values pass"
    else
        fail "doctor: documented settings values pass" "$out"
    fi
}

test_doctor_detects_port_drift() {
    local home="$TMP/home-doctor-port" out code text
    write_settings_fixture "$home" server.port=8823
    cp "$home/.omlx/settings.json" "$TMP/doctor-port-before.json"
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    text=$(run_doctor_home "$home" 2>&1)
    if [ "$code" -ne 1 ]; then
        fail "doctor: a drifted server.port is a FAIL" "exit $code: $(cat "$TMP/err") :: $out"
    elif ! doctor_check_is "$out" port FAIL "server.port: 8823" "documented: 8000"; then
        fail "doctor: a drifted server.port is a FAIL" "check entry wrong: $out"
    elif ! printf '%s' "$text" | grep -q 'server.port: 8823 (documented: 8000)' ||
        ! printf '%s' "$text" | grep -q 'next:'; then
        fail "doctor: a drifted server.port is a FAIL" "human output has no key, value, documented value or fix: $text"
    elif ! cmp -s "$TMP/doctor-port-before.json" "$home/.omlx/settings.json"; then
        fail "doctor: a drifted server.port is a FAIL" "doctor rewrote the settings file"
    else
        pass "doctor: a drifted server.port is a FAIL"
    fi
}

test_doctor_detects_tmp_model_dir() {
    local home="$TMP/home-doctor-dirs" out code
    write_settings_fixture "$home" 'model.model_dirs=[/private/tmp/voxagent-models]'
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 1 ]; then
        fail "doctor: a /private/tmp model_dirs entry is a FAIL" "exit $code: $(cat "$TMP/err") :: $out"
    elif ! doctor_check_is "$out" model_dirs FAIL "model.model_dirs" "/private/tmp/voxagent-models" "~/.omlx/models"; then
        fail "doctor: a /private/tmp model_dirs entry is a FAIL" "check entry wrong: $out"
    else
        pass "doctor: a /private/tmp model_dirs entry is a FAIL"
    fi
}

test_doctor_detects_guard_tier_drift() {
    local home="$TMP/home-doctor-tier" out code
    write_settings_fixture "$home" memory.memory_guard_tier=aggressive
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 1 ]; then
        fail "doctor: a drifted memory_guard_tier is a FAIL" "exit $code: $(cat "$TMP/err") :: $out"
    elif ! doctor_check_is "$out" "guard tier" FAIL "memory_guard_tier: aggressive" "documented: balanced"; then
        fail "doctor: a drifted memory_guard_tier is a FAIL" "check entry wrong: $out"
    else
        pass "doctor: a drifted memory_guard_tier is a FAIL"
    fi
}

# The host this suite runs on may or may not have the one real server up: add a
# dummy only when pgrep finds nothing, exactly like the e2e preflight tests.
doctor_ensure_one_server_process() {
    if ! pgrep -f omlx-server >/dev/null 2>&1; then
        printf '#!/bin/sh\nsleep 60\n' >"$TMP/omlx-server"
        chmod +x "$TMP/omlx-server"
        "$TMP/omlx-server" &
        E2E_DUMMY_PIDS="$E2E_DUMMY_PIDS $!"
        sleep 0.2 # let exec settle so pgrep sees the new argv
    fi
}

test_doctor_process_count() {
    local home="$TMP/home-doctor-pids" out code count pid d1 d2
    write_settings_fixture "$home"
    # One server is ok and named; the fixture HOME keeps the settings out of it.
    doctor_ensure_one_server_process
    count=$(pgrep -f omlx-server | grep -c .)
    pid=$(pgrep -f omlx-server | head -1)
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    if [ "$count" -ne 1 ]; then
        fail "doctor: one omlx-server process is ok and named" \
            "this host has $count omlx-server processes; the check needs exactly one"
    elif [ "$code" -ne 0 ]; then
        fail "doctor: one omlx-server process is ok and named" "exit $code: $(cat "$TMP/err") :: $out"
    elif ! doctor_check_is "$out" processes ok "pid $pid"; then
        fail "doctor: one omlx-server process is ok and named" "check entry wrong: $out"
    else
        pass "doctor: one omlx-server process is ok and named"
    fi

    # Two dummy processes named omlx-server: they never bind or serve anything,
    # they only make the process count 2+, the condition under test.
    printf '#!/bin/sh\nsleep 60\n' >"$TMP/omlx-server"
    chmod +x "$TMP/omlx-server"
    "$TMP/omlx-server" &
    d1=$!
    "$TMP/omlx-server" &
    d2=$!
    E2E_DUMMY_PIDS="$E2E_DUMMY_PIDS $d1 $d2"
    sleep 0.2 # let exec settle so pgrep sees the two new argvs
    out=$(run_doctor_home "$home" --json 2>"$TMP/err")
    code=$?
    kill "$d1" "$d2" 2>/dev/null
    if [ "$code" -ne 1 ]; then
        fail "doctor: more than one omlx-server process is a FAIL naming every pid" \
            "exit $code: $(cat "$TMP/err") :: $out"
    elif ! doctor_check_is "$out" processes FAIL "pid $d1" "pid $d2"; then
        fail "doctor: more than one omlx-server process is a FAIL naming every pid" "check entry wrong: $out"
    else
        pass "doctor: more than one omlx-server process is a FAIL naming every pid"
    fi
}

# The pre-existing JSON contract: one object, one entry per check, the same
# four keys per entry, and every check the earlier doctor already printed.
doctor_json_shape_is() {
    python3 - "$1" <<'PY6'
import json
import sys

data = json.loads(sys.argv[1])
assert set(data) == {"ok", "checks"}, sorted(data)
names = [c["name"] for c in data["checks"]]
for name in ("config", "api key", "server", "model", "paths", "pi"):
    assert names.count(name) >= 1, names
for check in data["checks"]:
    assert set(check) == {"name", "status", "detail", "next"}, sorted(check)
    assert check["status"] in ("ok", "warn", "FAIL"), check
    assert check["detail"], check
PY6
}

test_models_status_json_object() {
    local out
    out=$(cli models --status --json 2>"$TMP/err")
    if printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["device"]["chip_name"] == "M5", data["device"]
assert data["model_count"] == 2, data
assert data["loaded_count"] == 1, data
assert isinstance(data["final_ceiling"], (int, float)), data
assert isinstance(data["current_model_memory"], (int, float)), data
by_id = {m["id"]: m for m in data["models"]}
assert by_id["fake-small"]["loaded"] is True, by_id["fake-small"]
assert by_id["fake-small"]["pinned"] is True, by_id["fake-small"]
assert by_id["fake-vision"]["loaded"] is False, by_id["fake-vision"]
s7 = {"id", "loaded", "is_loading", "pinned", "estimated_size",
      "resident_estimated_size", "actual_size"}
for model in data["models"]:
    assert set(model) <= s7 and "id" in model, model
' 2>"$TMP/status.err"; then
        pass "models --status --json: one object with device, counts and S7 model rows"
    else
        fail "models --status --json: one object with device, counts and S7 model rows" "$(cat "$TMP/status.err") :: $out"
    fi
}

test_models_status_human_lines() {
    local out
    out=$(cli models --status 2>"$TMP/err")
    if printf '%s' "$out" | grep -q 'fake-small' && printf '%s' "$out" | grep -q '2.0 GB / 2.1 GB resident · pinned' \
        && printf '%s' "$out" | grep -q 'fake-vision' \
        && printf '%s' "$out" | grep -q 'M5 Max · 128 GB · 40 GPU cores' \
        && printf '%s' "$out" | grep -q 'resident 74.4 GB of ceiling 121.7 GB'; then
        pass "models --status: one line per model, device line and memory line"
    else
        fail "models --status: one line per model, device line and memory line" "$out $(cat "$TMP/err")"
    fi
}

test_models_status_old_server_hint() {
    local port old_pid err code i=0
    port=$(free_port)
    env OMLX_FAKE_API_KEY="testkey" OMLX_FAKE_NO_STATUS=1 \
        python3 "$FAKE" "$port" >"$TMP/old-fake.out" 2>&1 &
    old_pid=$!
    while [ "$i" -lt 200 ]; do
        curl -s -o /dev/null -m 1 "http://127.0.0.1:$port/" && break
        i=$((i + 1))
        sleep 0.05
    done
    err=$(env OMLX_BASE_URL="http://127.0.0.1:$port/v1" OMLX_API_KEY="testkey" "$BIN" models --status 2>&1 >/dev/null)
    code=$?
    kill "$old_pid" 2>/dev/null
    if [ "$code" -ne 0 ] && printf '%s' "$err" | grep -q '404' \
        && printf '%s' "$err" | grep -q '0.8+' && printf '%s' "$err" | grep -q 'admin'; then
        pass "models --status: an older server (404) fails with the admin-endpoint hint"
    else
        fail "models --status: an older server (404) fails with the admin-endpoint hint" "exit $code: $err"
    fi
}



test_chat_reads_prompt_from_stdin() {
    local out code
    out=$(printf 'ping' | cli chat --no-stream 2>"$TMP/err")
    code=$?
    if [ "$code" -eq 0 ] && [ "$out" = "Hola, mundo|ping" ]; then
        pass "chat: reads the prompt from stdin when there are no words"
    else
        fail "chat: reads the prompt from stdin when there are no words" "exit $code: $out $(cat "$TMP/err")"
    fi
}

test_chat_dash_reads_stdin() {
    local out
    out=$(printf 'ping' | cli chat --no-stream - 2>/dev/null)
    if [ "$out" = "Hola, mundo|ping" ]; then
        pass "chat: '-' means stdin explicitly"
    else
        fail "chat: '-' means stdin explicitly" "$out"
    fi
}

test_chat_envelope_is_one_object() {
    local out
    out=$(cli chat --envelope "ping" 2>"$TMP/err")
    if printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["text"] == "Hola, mundo|ping", data["text"]
assert data["model"] == "fake-small", data["model"]
assert data["usage"]["completion_tokens"] == 8, data["usage"]' 2>"$TMP/err"; then
        pass "chat --envelope: one JSON object with text, model and usage"
    else
        fail "chat --envelope: one JSON object with text, model and usage" "$(cat "$TMP/err") :: $out"
    fi
}

test_chat_system_file() {
    local body="$TMP/body.json" prompt_file="$TMP/system.txt"
    printf 'eres breve' >"$prompt_file"
    env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" \
        "$BIN" chat --no-stream --system-file "$prompt_file" "ping" >/dev/null 2>"$TMP/err"
    if python3 -c 'import json,sys
sent = json.load(open(sys.argv[1], encoding="utf-8"))
messages = sent["messages"]
assert messages[0]["role"] == "system", messages[0]
assert messages[0]["content"] == "eres breve", messages[0]' "$body" 2>"$TMP/err"; then
        pass "chat --system-file: the file becomes the system prompt"
    else
        fail "chat --system-file: the file becomes the system prompt" "$(cat "$TMP/err")"
    fi
}

test_setup_writes_the_chosen_model() {
    local fixture="$TMP/env-setup.json" code
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    env OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" setup --model fake-vision --yes >"$TMP/setup.txt" 2>&1
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "setup: writes the chosen default model" "$(cat "$TMP/setup.txt")"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["model"] == "fake-vision", data.get("model")
assert data["base_url"] == sys.argv[2], data["base_url"]
assert data["api_key"] == "testkey", "other keys must survive"' "$fixture" "$BASE_URL" 2>"$TMP/err"; then
        pass "setup: writes the chosen default model"
    else
        fail "setup: writes the chosen default model" "$(cat "$TMP/err")"
    fi
}

test_setup_dry_run_writes_nothing() {
    local fixture="$TMP/env-setup-dry.json" before after
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    before=$(shasum "$fixture" | cut -d' ' -f1)
    env OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" setup --model fake-small --dry-run >/dev/null 2>&1
    after=$(shasum "$fixture" | cut -d' ' -f1)
    if [ "$before" = "$after" ]; then
        pass "setup --dry-run: writes nothing"
    else
        fail "setup --dry-run: writes nothing" "the config changed"
    fi
}

test_setup_rejects_unknown_model() {
    local fixture="$TMP/env-setup-bad.json" err
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    err=$(env OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" setup --model nope --yes 2>&1 >/dev/null)
    if printf '%s' "$err" | grep -q 'not served' && printf '%s' "$err" | grep -q 'fake-small'; then
        pass "setup: an unknown model fails and lists what is served"
    else
        fail "setup: an unknown model fails and lists what is served" "$err"
    fi
}

# ------------------------------------------------- serve: the rate-limited proxy ---

# The proxy is back: forwarding + limits + /healthz. These tests drive the real
# binary against the fake upstream and assert observable effects only: status
# codes, bodies, auth headers the upstream sees, and blocking behaviour.

start_proxy() {
    # $1 = config fixture; remaining args go to `serve`; starts the proxy on a
    # free port and waits for /healthz.
    local fixture="$1"
    shift
    PROXY_PORT=$(free_port)
    env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" serve --port "$PROXY_PORT" "$@" >"$TMP/proxy.out" 2>"$TMP/proxy.err" &
    PROXY_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 "http://127.0.0.1:$PROXY_PORT/healthz"; then
            return 0
        fi
        kill -0 "$PROXY_PID" 2>/dev/null || return 1
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

stop_proxy() {
    [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null
    wait "$PROXY_PID" 2>/dev/null
    PROXY_PID=""
}

start_delayed_fake() {
    # $1 = chat delay in seconds; a slow upstream so a proxy slot stays held.
    DELAYED_PORT=$(free_port)
    env OMLX_FAKE_API_KEY="testkey" OMLX_FAKE_CHAT_DELAY="$1" \
        python3 "$FAKE" "$DELAYED_PORT" >"$TMP/delayed-fake.out" 2>&1 &
    DELAYED_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 "http://127.0.0.1:$DELAYED_PORT/"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

stop_delayed_fake() {
    [ -n "$DELAYED_PID" ] && kill "$DELAYED_PID" 2>/dev/null
    wait "$DELAYED_PID" 2>/dev/null
    DELAYED_PID=""
}

start_streaming_fake() {
    # $1 = first-byte delay in seconds, $2 = inter-chunk delay in seconds:
    # a slow-drip SSE upstream so TTFT and tok/s become observable.
    STREAMING_PORT=$(free_port)
    env OMLX_FAKE_API_KEY="testkey" \
        OMLX_FAKE_STREAM_FIRST_DELAY="$1" OMLX_FAKE_STREAM_CHUNK_DELAY="$2" \
        python3 "$FAKE" "$STREAMING_PORT" >"$TMP/streaming-fake.out" 2>&1 &
    STREAMING_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 "http://127.0.0.1:$STREAMING_PORT/"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

stop_streaming_fake() {
    [ -n "$STREAMING_PID" ] && kill "$STREAMING_PID" 2>/dev/null
    wait "$STREAMING_PID" 2>/dev/null
    STREAMING_PID=""
}

proxy_chat_post() {
    # $1 = proxy port, $2 = output file for the body; prints the HTTP status.
    curl -s -o "$2" -w '%{http_code}' -m 10 \
        -X POST -H 'Content-Type: application/json' \
        -d '{"model":"fake-small","messages":[{"role":"user","content":"ping"}]}' \
        "http://127.0.0.1:$1/v1/chat/completions"
}

proxy_stream_post() {
    # $1 = proxy port, $2 = output file for the body; a streaming chat POST,
    # prints the HTTP status.
    curl -s -o "$2" -w '%{http_code}' -m 15 \
        -X POST -H 'Content-Type: application/json' \
        -d '{"model":"fake-small","messages":[{"role":"user","content":"ping"}],"stream":true}' \
        "http://127.0.0.1:$1/v1/chat/completions"
}

proxy_chat_post_headers() {
    # $1 = proxy port, $2 = output file for the body, $3 = output file for the
    # response headers; prints the HTTP status. proxy_chat_post plus the
    # captured head, so tests can assert the backpressure headers.
    curl -s -o "$2" -D "$3" -w '%{http_code}' -m 10 \
        -X POST -H 'Content-Type: application/json' \
        -d '{"model":"fake-small","messages":[{"role":"user","content":"ping"}]}' \
        "http://127.0.0.1:$1/v1/chat/completions"
}

test_serve_usage_lists_the_subcommand() {
    local out
    out=$("$BIN" --help 2>&1)
    if printf '%s' "$out" | grep -q 'omlx-client serve'; then
        pass "serve: the usage line lists the subcommand"
    else
        fail "serve: the usage line lists the subcommand" "$out"
    fi
}

test_serve_healthz_without_upstream() {
    local fixture="$TMP/env-proxy-dead.json" body code
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:1/v1" api_key=testkey
    if ! start_proxy "$fixture"; then
        fail "serve: /healthz answers even when the upstream is down" "could not start the proxy: $(cat "$TMP/proxy.err")"
        return
    fi
    body=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/healthz")
    code=$?
    stop_proxy
    if [ "$code" -eq 0 ] && printf '%s' "$body" | python3 -c 'import json,sys
ok = json.load(sys.stdin)
assert ok["ok"] is True, ok' 2>/dev/null; then
        pass "serve: /healthz answers even when the upstream is down"
    else
        fail "serve: /healthz answers even when the upstream is down" "exit $code: $body"
    fi
}

test_serve_forwards_with_own_credentials() {
    local fixture="$TMP/env-proxy.json" body code
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if ! start_proxy "$fixture"; then
        fail "serve: forwards requests with the binary's own credentials" "could not start the proxy: $(cat "$TMP/proxy.err")"
        return
    fi
    # No Authorization header from the client at all: the proxy must supply its own.
    : >"$TMP/auth.log"
    body=$(curl -s -m 5 "http://127.0.0.1:$PROXY_PORT/v1/models")
    local models_ok=0
    printf '%s' "$body" | grep -q 'fake-small' || models_ok=1
    grep -q 'Bearer testkey' "$TMP/auth.log" || models_ok=1
    body=$(proxy_chat_post "$PROXY_PORT" "$TMP/proxy-chat.out")
    code=$?
    local chat_ok=0
    [ "$code" -eq 0 ] && [ "$body" = "200" ] || chat_ok=1
    grep -q 'Hola, mundo|ping' "$TMP/proxy-chat.out" 2>/dev/null || chat_ok=1
    stop_proxy
    if [ "$models_ok" -eq 0 ] && [ "$chat_ok" -eq 0 ]; then
        pass "serve: forwards requests with the binary's own credentials"
    else
        fail "serve: forwards requests with the binary's own credentials" \
            "models_ok=$models_ok chat_ok=$chat_ok status=$body auth=$(cat "$TMP/auth.log") chat_body=$(cat "$TMP/proxy-chat.out" 2>/dev/null)"
    fi
}

test_serve_backpressure_blocks_instead_of_failing() {
    local fixture="$TMP/env-proxy-bp.json" elapsed code1 code2
    if ! start_delayed_fake 1.0; then
        fail "serve: concurrent requests beyond max_concurrent block, not fail" "could not start the delayed fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$DELAYED_PORT/v1" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 1}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    if ! start_proxy "$fixture"; then
        fail "serve: concurrent requests beyond max_concurrent block, not fail" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_delayed_fake
        return
    fi
    # limits.max_concurrent is 1 and the upstream takes 1s per chat: the second
    # request must wait for the first, then both answer 200 (backpressure).
    local start end
    start=$(python3 -c 'import time; print(time.time())')
    proxy_chat_post "$PROXY_PORT" "$TMP/bp1.out" >"$TMP/bp1.code" &
    local p1=$!
    proxy_chat_post "$PROXY_PORT" "$TMP/bp2.out" >"$TMP/bp2.code" &
    local p2=$!
    wait "$p1"
    wait "$p2"
    end=$(python3 -c 'import time; print(time.time())')
    elapsed=$(python3 -c "print('%.2f' % ($end - $start))")
    code1=$(cat "$TMP/bp1.code")
    code2=$(cat "$TMP/bp2.code")
    stop_proxy
    stop_delayed_fake
    if [ "$code1" = "200" ] && [ "$code2" = "200" ] \
        && grep -q 'Hola, mundo|ping' "$TMP/bp1.out" && grep -q 'Hola, mundo|ping' "$TMP/bp2.out" \
        && python3 -c "import sys; sys.exit(0 if float('$elapsed') >= 0.8 else 1)"; then
        pass "serve: concurrent requests beyond max_concurrent block, not fail"
    else
        fail "serve: concurrent requests beyond max_concurrent block, not fail" \
            "codes=$code1/$code2 elapsed=${elapsed}s (want both 200 and >= 0.8s: backpressure, not 503)"
    fi
}

test_serve_backpressure_headers_report_queue_wait() {
    # Idea 6: backpressure headers. With max_concurrent 1 and a 1s upstream,
    # the request queued behind the held slot must carry X-Omlx-Queue-Wait-Ms
    # >= a positive threshold; the unqueued request carries 0; status codes
    # unchanged (200 once admitted). The occupancy hint rides along too.
    local fixture="$TMP/env-proxy-hdr.json" ok=0
    if ! start_delayed_fake 1.0; then
        fail "serve: backpressure headers report the queue wait" "could not start the delayed fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$DELAYED_PORT/v1" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 1}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    if ! start_proxy "$fixture"; then
        fail "serve: backpressure headers report the queue wait" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_delayed_fake
        return
    fi
    # The first request takes the only slot (the upstream sleeps 1s); 0.3s
    # later the second arrives and queues behind it.
    proxy_chat_post_headers "$PROXY_PORT" "$TMP/hdr1.out" "$TMP/hdr1.head" >"$TMP/hdr1.code" &
    local p1=$!
    sleep 0.3
    proxy_chat_post_headers "$PROXY_PORT" "$TMP/hdr2.out" "$TMP/hdr2.head" >"$TMP/hdr2.code" &
    local p2=$!
    wait "$p1"
    wait "$p2"
    stop_proxy
    stop_delayed_fake
    local code1 code2
    code1=$(cat "$TMP/hdr1.code")
    code2=$(cat "$TMP/hdr2.code")
    if [ "$code1" = "200" ] && [ "$code2" = "200" ] \
        && grep -q 'Hola, mundo|ping' "$TMP/hdr1.out" && grep -q 'Hola, mundo|ping' "$TMP/hdr2.out"; then
        if python3 - "$TMP/hdr1.head" "$TMP/hdr2.head" <<'PY2'
import re, sys

def headers_of(path):
    out = {}
    for line in open(path, encoding="utf-8", errors="replace"):
        if ":" in line:
            name, _, value = line.partition(":")
            out[name.strip().lower()] = value.strip()
    return out

first, second = headers_of(sys.argv[1]), headers_of(sys.argv[2])
wait1 = first.get("x-omlx-queue-wait-ms")
wait2 = second.get("x-omlx-queue-wait-ms")
assert wait1 == "0", "unqueued request must carry 0, got %r" % wait1
assert wait2 is not None and int(wait2) >= 500, "queued request wait was %r (want >= 500)" % wait2
for head in (first, second):
    assert re.fullmatch(r"\d+/1", head.get("x-omlx-limiter-in-use", "")), \
        "occupancy hint missing or malformed: %r" % head.get("x-omlx-limiter-in-use")
PY2
        then
            pass "serve: backpressure headers report the queue wait"
        else
            fail "serve: backpressure headers report the queue wait" \
                "h1=$(tr -d '\r' < "$TMP/hdr1.head" 2>/dev/null | tr '\n' ' ') h2=$(tr -d '\r' < "$TMP/hdr2.head" 2>/dev/null | tr '\n' ' ')"
        fi
    else
        fail "serve: backpressure headers report the queue wait" "codes=$code1/$code2"
    fi
}

test_serve_token_admission_blocks_and_refunds() {
    # Idea 1: token-aware admission (TPM reserve/settle). With a small
    # max_tokens_per_minute, a heavy request fills the one-minute budget;
    # a second request whose estimate exceeds the remaining budget blocks
    # (backpressure) until the first settles and refunds, then answers 200
    # with X-Omlx-Queue-Wait-Ms > 0 — far sooner than the raw 60s window
    # would allow. /stats shows the settled (refunded) reservation.
    local fixture="$TMP/env-proxy-tpm.json" ok=0
    if ! start_delayed_fake 1.0; then
        fail "serve: token admission blocks heavy requests and refunds on settle" "could not start the delayed fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$DELAYED_PORT/v1" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 16, "max_tokens_per_minute": 1600}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    if ! start_proxy "$fixture"; then
        fail "serve: token admission blocks heavy requests and refunds on settle" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_delayed_fake
        return
    fi
    # Bodies and their documented estimates (chars/4 + max_tokens) are
    # computed from the files themselves, so the assertions pin the
    # heuristic without hardcoding body sizes.
    python3 - "$TMP/tpm-body1.json" "$TMP/tpm-body2.json" <<'PY2'
import sys
heavy = '{"model":"fake-small","messages":[{"role":"user","content":"%s"}],"max_tokens":500}' % ("a" * 4000)
light = '{"model":"fake-small","messages":[{"role":"user","content":"%s"}],"max_tokens":200}' % ("b" * 400)
open(sys.argv[1], "w", encoding="utf-8").write(heavy)
open(sys.argv[2], "w", encoding="utf-8").write(light)
PY2
    # The heavy request takes ~1520 of the 1600-token budget; the light one
    # (~320) exceeds what remains and must queue until the heavy request
    # settles (~1s, the fake's chat delay) and refunds down to its real
    # usage. Without the refund it would wait for the 60s window to slide.
    local start end elapsed
    start=$(python3 -c 'import time; print(time.time())')
    curl -s -o "$TMP/tpm1.out" -D "$TMP/tpm1.head" -w '%{http_code}' -m 10 \
        -X POST -H 'Content-Type: application/json' --data-binary @"$TMP/tpm-body1.json" \
        "http://127.0.0.1:$PROXY_PORT/v1/chat/completions" >"$TMP/tpm1.code" &
    local p1=$!
    sleep 0.3
    curl -s -o "$TMP/tpm2.out" -D "$TMP/tpm2.head" -w '%{http_code}' -m 10 \
        -X POST -H 'Content-Type: application/json' --data-binary @"$TMP/tpm-body2.json" \
        "http://127.0.0.1:$PROXY_PORT/v1/chat/completions" >"$TMP/tpm2.code" &
    local p2=$!
    wait "$p1"
    wait "$p2"
    end=$(python3 -c 'import time; print(time.time())')
    elapsed=$(python3 -c "print('%.2f' % ($end - $start))")
    # After both settled: /stats must expose the refunded reservation.
    body=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/stats")
    stop_proxy
    stop_delayed_fake
    local code1 code2
    code1=$(cat "$TMP/tpm1.code")
    code2=$(cat "$TMP/tpm2.code")
    if [ "$code1" = "200" ] && [ "$code2" = "200" ] \
        && grep -q 'Hola, mundo' "$TMP/tpm1.out" && grep -q 'Hola, mundo' "$TMP/tpm2.out" \
        && python3 -c "import sys; sys.exit(0 if float('$elapsed') < 8.0 else 1)"; then
        if python3 - "$TMP/tpm1.head" "$TMP/tpm2.head" "$body" "$TMP/tpm-body1.json" "$TMP/tpm-body2.json" <<'PY2'
import json, sys

def headers_of(path):
    out = {}
    for line in open(path, encoding="utf-8", errors="replace"):
        if ":" in line:
            name, _, value = line.partition(":")
            out[name.strip().lower()] = value.strip()
    return out

heavy = open(sys.argv[4], encoding="utf-8").read()
light = open(sys.argv[5], encoding="utf-8").read()
est1 = len(heavy.encode()) // 4 + 500
est2 = len(light.encode()) // 4 + 200
# The scenario itself must hold under the documented heuristic.
assert est1 <= 1600, "heavy request must fit the budget: %d" % est1
assert est2 > 1600 - est1, "light request must exceed the remaining budget: %d" % est2

first, second = headers_of(sys.argv[1]), headers_of(sys.argv[2])
wait1 = first.get("x-omlx-queue-wait-ms")
wait2 = second.get("x-omlx-queue-wait-ms")
assert wait1 == "0", "unqueued heavy request must carry 0, got %r" % wait1
assert wait2 is not None and int(wait2) >= 500, "queued request wait was %r (want >= 500)" % wait2

stats = json.loads(sys.argv[3])
tokens = stats.get("tokens")
assert tokens is not None, "stats must expose the token reservation: %r" % stats
assert tokens["max_tokens_per_minute"] == 1600, tokens
# Settled refunds: heavy charged est_prompt+8, light est_prompt+8 (the
# fake's usage block). Without the refund the window would still hold
# est1+est2 > 1600.
expected = len(heavy.encode()) // 4 + 8 + len(light.encode()) // 4 + 8
assert tokens["reserved"] == expected, "reserved %r, want %r (refund not applied?)" % (tokens["reserved"], expected)
assert tokens["reserved"] < est1 + est2, "reservation was not refunded"
PY2
        then
            pass "serve: token admission blocks heavy requests and refunds on settle"
        else
            fail "serve: token admission blocks heavy requests and refunds on settle" \
                "codes=$code1/$code2 elapsed=${elapsed}s h1=$(tr -d '\r' < "$TMP/tpm1.head" 2>/dev/null | tr '\n' ' ') h2=$(tr -d '\r' < "$TMP/tpm2.head" 2>/dev/null | tr '\n' ' ') stats=$body"
        fi
    else
        fail "serve: token admission blocks heavy requests and refunds on settle" \
            "codes=$code1/$code2 elapsed=${elapsed}s stats=$body"
    fi
}

test_serve_healthz_unthrottled_while_saturated() {
    local fixture="$TMP/env-proxy-sat.json" body code
    if ! start_delayed_fake 1.5; then
        fail "serve: /healthz answers without a slot while the limiter is saturated" "could not start the delayed fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$DELAYED_PORT/v1" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 1}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    if ! start_proxy "$fixture"; then
        fail "serve: /healthz answers without a slot while the limiter is saturated" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_delayed_fake
        return
    fi
    # Hold the only slot with a slow chat, then /healthz must still answer fast.
    proxy_chat_post "$PROXY_PORT" "$TMP/sat.out" >"$TMP/sat.code" &
    local p1=$!
    sleep 0.3
    body=$(curl -s -m 1 "http://127.0.0.1:$PROXY_PORT/healthz")
    code=$?
    wait "$p1" 2>/dev/null
    stop_proxy
    stop_delayed_fake
    if [ "$code" -eq 0 ] && printf '%s' "$body" | grep -q '"ok":true\|"ok": true'; then
        pass "serve: /healthz answers without a slot while the limiter is saturated"
    else
        fail "serve: /healthz answers without a slot while the limiter is saturated" "exit $code: $body"
    fi
}

test_serve_refuses_degenerate_config_at_startup() {
    local fixture="$TMP/env-proxy-zero.json" err code exited
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 0}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    # max_concurrent 0 is a degenerate limit: the limits layer refuses it at
    # construction and `serve` exits non-zero naming the offending key and its
    # accepted range, instead of starting a proxy that can never admit a
    # request (or hanging on the first one).
    PROXY_PORT=$(free_port)
    env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" serve --port "$PROXY_PORT" >"$TMP/zero.out" 2>"$TMP/zero.err" &
    PROXY_PID=$!
    # Bound the wait: a serve that hangs must fail this test after 10s instead of
    # parking the whole suite, and the pid is killed either way.
    exited=0
    local i=0
    while [ "$i" -lt 100 ]; do
        kill -0 "$PROXY_PID" 2>/dev/null || { exited=1; break; }
        i=$((i + 1))
        sleep 0.1
    done
    if [ "$exited" -ne 1 ]; then
        kill "$PROXY_PID" 2>/dev/null
        sleep 0.2
        kill -9 "$PROXY_PID" 2>/dev/null
        wait "$PROXY_PID" 2>/dev/null
        PROXY_PID=""
        fail "serve: refuses a degenerate config (max_concurrent 0) at startup" \
            "still running after 10s; killed instead of refusing the config"
        return
    fi
    wait "$PROXY_PID"
    code=$?
    PROXY_PID=""
    err=$(cat "$TMP/zero.err")
    local missing=0
    case "$err" in *max_concurrent*) ;; *) missing=1 ;; esac
    case "$err" in *"at least 1"*) ;; *) missing=1 ;; esac
    if [ "$code" -eq 0 ]; then
        fail "serve: refuses a degenerate config (max_concurrent 0) at startup" "exited 0"
    elif [ "$missing" -ne 0 ]; then
        fail "serve: refuses a degenerate config (max_concurrent 0) at startup" \
            "exit $code: $err"
    elif curl -s -o /dev/null -m 1 "http://127.0.0.1:$PROXY_PORT/healthz"; then
        fail "serve: refuses a degenerate config (max_concurrent 0) at startup" \
            "a proxy is still answering on port $PROXY_PORT"
    else
        pass "serve: refuses a degenerate config (max_concurrent 0) at startup"
    fi
}

test_serve_limits_env_beats_config_file() {
    local fixture="$TMP/env-proxy-limits.json" body code
    # The config file is degenerate (max_concurrent 0); the environment must
    # override it, or every request would 503.
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 0}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    PROXY_PORT=$(free_port)
    env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        OMLX_LIMITS_JSON='{"max_concurrent": 16}' \
        "$BIN" serve --port "$PROXY_PORT" >"$TMP/proxy.out" 2>"$TMP/proxy.err" &
    PROXY_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        curl -s -o /dev/null -m 1 "http://127.0.0.1:$PROXY_PORT/healthz" && break
        kill -0 "$PROXY_PID" 2>/dev/null || break
        i=$((i + 1))
        sleep 0.05
    done
    body=$(proxy_chat_post "$PROXY_PORT" "$TMP/env-limits.out")
    code=$?
    stop_proxy
    if [ "$code" -eq 0 ] && [ "$body" = "200" ] && grep -q 'Hola, mundo|ping' "$TMP/env-limits.out"; then
        pass "serve: OMLX_LIMITS_JSON env beats the config file limits"
    else
        fail "serve: OMLX_LIMITS_JSON env beats the config file limits" "status=$body body=$(cat "$TMP/env-limits.out" 2>/dev/null) err=$(cat "$TMP/proxy.err")"
    fi
}

test_serve_request_log_appends_one_line_per_request() {
    # Idea 3: --request-log appends one JSON line per forwarded request, with
    # the agreed keys and no body content.
    local fixture="$TMP/env-proxy-log.json" log="$TMP/requests.jsonl" body
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if ! start_proxy "$fixture" --request-log "$log"; then
        fail "serve: --request-log appends one JSON line per forwarded request" "could not start the proxy: $(cat "$TMP/proxy.err")"
        return
    fi
    body=$(proxy_chat_post "$PROXY_PORT" "$TMP/log1.out")
    local ok=0
    [ "$body" = "200" ] || ok=1
    python3 - "$log" <<'PY2' || ok=1
import json, sys
lines = [line for line in open(sys.argv[1], encoding="utf-8") if line.strip()]
assert len(lines) == 1, "want exactly 1 line, got %d" % len(lines)
row = json.loads(lines[0])
for key in ("ts", "model", "status", "wait_time_ms"):
    assert key in row, "missing key %s in %r" % (key, lines[0])
assert row["status"] == 200, row
assert row["model"] == "fake-small", row
assert isinstance(row["wait_time_ms"], int), row
# The upstream usage block rides the final chunk: best-effort tokens.
assert row.get("prompt_tokens") == 14, row
assert row.get("completion_tokens") == 8, row
# Never bodies, headers or credentials.
for secret in ("ping", "messages", "content", "testkey", "Authorization"):
    assert secret not in lines[0], "log leaked %r: %s" % (secret, lines[0])
PY2
    # A second request appends a second line; the first line is untouched.
    body=$(proxy_chat_post "$PROXY_PORT" "$TMP/log2.out")
    [ "$body" = "200" ] || ok=1
    python3 - "$log" <<'PY2' || ok=1
import json, sys
lines = [line for line in open(sys.argv[1], encoding="utf-8") if line.strip()]
assert len(lines) == 2, "want 2 lines after the second request, got %d" % len(lines)
for line in lines:
    row = json.loads(line)
    assert row["status"] == 200 and row["model"] == "fake-small", row
PY2
    stop_proxy
    if [ "$ok" -eq 0 ]; then
        pass "serve: --request-log appends one JSON line per forwarded request"
    else
        fail "serve: --request-log appends one JSON line per forwarded request" \
            "status=$body log=$(cat "$log" 2>/dev/null) err=$(cat "$TMP/proxy.err")"
    fi
}

test_serve_forwards_request_body_byte_for_byte() {
    # Idea 7: the cache-preserving invariant. The forwarded body must be the
    # client's bytes exactly — the proxy never rewrites history, so the OMLX
    # server's prefix cache stays intact. The fake upstream records what it
    # received; compare byte for byte.
    local fixture="$TMP/env-proxy-bytes.json" client_body="$TMP/client-body.json" body
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if ! start_proxy "$fixture"; then
        fail "serve: forwards the request body byte for byte (cache-preserving)" "could not start the proxy: $(cat "$TMP/proxy.err")"
        return
    fi
    # Non-trivial JSON: unicode, escaped quotes, backslash, control-ish
    # escapes, and a surrogate-pair emoji. %s keeps every backslash literal.
    printf '%s' '{"model":"fake-small","messages":[{"role":"user","content":"h\u00e9llo \"quoted\" \\ backslash \n\t \ud83d\ude00 \u2014 fin"}],"temperature":0.25}' >"$client_body"
    body=$(curl -s -o "$TMP/bytes.out" -w '%{http_code}' -m 10 \
        -X POST -H 'Content-Type: application/json' --data-binary @"$client_body" \
        "http://127.0.0.1:$PROXY_PORT/v1/chat/completions")
    stop_proxy
    local ok=0
    [ "$body" = "200" ] || ok=1
    cmp -s "$client_body" "$TMP/body.json" || ok=1
    python3 - "$TMP/bytes.out" <<'PY2' || ok=1
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
content = data["choices"][0]["message"]["content"]
expected = 'Hola, mundo|héllo "quoted" \\ backslash \n\t \U0001F600 — fin'
assert content == expected, repr(content)
PY2
    if [ "$ok" -eq 0 ]; then
        pass "serve: forwards the request body byte for byte (cache-preserving)"
    else
        fail "serve: forwards the request body byte for byte (cache-preserving)" \
            "status=$body sent=$(cat "$client_body") received=$(cat "$TMP/body.json" 2>/dev/null)"
    fi
}

test_serve_stats_reports_ttft_and_tok_s() {
    # Idea 2: observability. /stats answers locally with live aggregates;
    # after one streamed request with a delayed first byte it must report a
    # sane ttft_ms and a positive tok_s, and the counter must increment.
    local fixture="$TMP/env-proxy-stats.json" body code ok=0
    if ! start_streaming_fake 0.4 0.05; then
        fail "serve: /stats reports ttft_ms and tok_s after a streamed request" "could not start the streaming fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$STREAMING_PORT/v1" api_key=testkey
    if ! start_proxy "$fixture"; then
        fail "serve: /stats reports ttft_ms and tok_s after a streamed request" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_streaming_fake
        return
    fi
    # Empty window before any request; /healthz shape stays {"ok":true}.
    body=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/stats")
    printf '%s' "$body" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["requests_served"] == 0, data
assert data["errors"] == 0, data
assert data["window"]["count"] == 0, data
assert data["window"]["avg_ttft_ms"] is None, data
assert data["limiter"]["max_concurrent"] == 16, data' 2>/dev/null || ok=1
    healthz=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/healthz")
    printf '%s' "$healthz" | grep -q '"ok":true\|"ok": true' || ok=1
    # One streamed request: the fake delays the first byte 0.4s and dribbles.
    body=$(proxy_stream_post "$PROXY_PORT" "$TMP/stats-stream.out")
    [ "$body" = "200" ] || ok=1
    grep -q 'Hola' "$TMP/stats-stream.out" 2>/dev/null || ok=1
    body=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/stats")
    printf '%s' "$body" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["requests_served"] == 1, data
assert data["errors"] == 0, data
w = data["window"]
assert w["count"] == 1, data
assert w["avg_ttft_ms"] >= 300, data  # the fake holds the first byte 0.4s
assert w["avg_tok_s"] is not None and 0 < w["avg_tok_s"] < 100000, data' 2>/dev/null || ok=1
    # A non-streamed request still works and still counts.
    body=$(proxy_chat_post "$PROXY_PORT" "$TMP/stats-json.out")
    { [ "$body" = "200" ] && grep -q 'Hola, mundo|ping' "$TMP/stats-json.out"; } || ok=1
    body=$(curl -s -m 2 "http://127.0.0.1:$PROXY_PORT/stats")
    printf '%s' "$body" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["requests_served"] == 2, data
assert data["window"]["count"] == 2, data' 2>/dev/null || ok=1
    # /stats never exposes bodies or credentials.
    printf '%s' "$body" | grep -q 'ping\|testkey' && ok=1
    stop_proxy
    stop_streaming_fake
    if [ "$ok" -eq 0 ]; then
        pass "serve: /stats reports ttft_ms and tok_s after a streamed request"
    else
        fail "serve: /stats reports ttft_ms and tok_s after a streamed request" \
            "ok=$ok stats=$body err=$(cat "$TMP/proxy.err")"
    fi
}

test_serve_stats_answers_without_a_slot_while_saturated() {
    # /stats must not acquire a rate-limit lease: while the only slot is held
    # by a slow request, it still answers fast, with the limiter snapshot.
    local fixture="$TMP/env-proxy-stats-sat.json" body code
    if ! start_delayed_fake 1.5; then
        fail "serve: /stats answers without a slot while the limiter is saturated" "could not start the delayed fake"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$DELAYED_PORT/v1" api_key=testkey
    python3 - "$fixture" <<'PY2'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["limits"] = {"max_concurrent": 1}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    if ! start_proxy "$fixture"; then
        fail "serve: /stats answers without a slot while the limiter is saturated" "could not start the proxy: $(cat "$TMP/proxy.err")"
        stop_delayed_fake
        return
    fi
    # Hold the only slot with a slow chat, then /stats must still answer fast.
    proxy_chat_post "$PROXY_PORT" "$TMP/sat-stats.out" >"$TMP/sat-stats.code" &
    local p1=$!
    sleep 0.3
    body=$(curl -s -m 1 "http://127.0.0.1:$PROXY_PORT/stats")
    code=$?
    wait "$p1" 2>/dev/null
    stop_proxy
    stop_delayed_fake
    if [ "$code" -eq 0 ] && printf '%s' "$body" | python3 -c 'import json,sys
data = json.load(sys.stdin)
assert data["limiter"]["in_use"] >= 1, data
assert data["limiter"]["max_concurrent"] == 1, data' 2>/dev/null; then
        pass "serve: /stats answers without a slot while the limiter is saturated"
    else
        fail "serve: /stats answers without a slot while the limiter is saturated" "exit $code: $body"
    fi
}

test_doctor_proxies_when_configured() {
    local fixture="$TMP/env-proxy-doctor.json" out dead_port code
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if ! start_proxy "$fixture"; then
        fail "doctor: probes the proxy when the config names a serve port" "could not start the proxy: $(cat "$TMP/proxy.err")"
        return
    fi
    python3 - "$fixture" "$PROXY_PORT" <<'PY2'
import json, sys
path, port = sys.argv[1], sys.argv[2]
data = json.load(open(path, encoding="utf-8"))
data["serve"] = {"port": int(port)}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    out=$(env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" doctor --json 2>/dev/null)
    stop_proxy
    if printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
serve = [c for c in data["checks"] if c["name"] == "serve"]
assert len(serve) == 1, data["checks"]
assert serve[0]["status"] == "ok", serve[0]' 2>"$TMP/err"; then
        pass "doctor: probes the proxy when the config names a serve port"
    else
        fail "doctor: probes the proxy when the config names a serve port" "$(cat "$TMP/err") :: $out"
    fi

    # A dead port warns, never fails the run.
    dead_port=$(free_port)
    python3 - "$fixture" "$dead_port" <<'PY2'
import json, sys
path, port = sys.argv[1], sys.argv[2]
data = json.load(open(path, encoding="utf-8"))
data["serve"] = {"port": int(port)}
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY2
    out=$(env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" doctor --json 2>/dev/null)
    code=$?
    if [ "$code" -eq 0 ] && printf '%s' "$out" | python3 -c 'import json,sys
data = json.load(sys.stdin)
serve = [c for c in data["checks"] if c["name"] == "serve"]
assert len(serve) == 1, data["checks"]
assert serve[0]["status"] == "warn", serve[0]' 2>"$TMP/err"; then
        pass "doctor: a dead proxy port warns without failing the run"
    else
        fail "doctor: a dead proxy port warns without failing the run" "exit $code: $(cat "$TMP/err") :: $out"
    fi
}

# ------------------------------------------------------------------ chat ---

test_chat_streams_text() {
    local out code
    out=$(cli chat "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "chat: streams assistant text" "exit $code: $(cat "$TMP/err")"
    elif [ "$out" != "Hola, mundo" ]; then
        fail "chat: streams assistant text" "stdout was: $out"
    else
        pass "chat: streams assistant text"
    fi
}

test_chat_no_stream_forwards_body() {
    local out code
    out=$(cli chat --no-stream "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "chat --no-stream: single response, prompt forwarded" "exit $code: $(cat "$TMP/err")"
    elif [ "$out" != "Hola, mundo|ping" ]; then
        fail "chat --no-stream: single response, prompt forwarded" "stdout was: $out"
    else
        pass "chat --no-stream: single response, prompt forwarded"
    fi
}

test_chat_falls_back_when_upstream_ignores_stream() {
    local out code
    out=$(cli chat --model fake-json "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "chat: falls back when the upstream ignores stream" "exit $code: $(cat "$TMP/err")"
    elif [ "$out" != "Hola, mundo|ping" ]; then
        fail "chat: falls back when the upstream ignores stream" "stdout was: $out"
    else
        pass "chat: falls back when the upstream ignores stream"
    fi
}

test_chat_model_flag() {
    local out code
    out=$(cli chat --json --no-stream --model fake-vision "ping" 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "chat --json: exposes chosen model in raw response" "exit $code: $(cat "$TMP/err")"
    elif printf '%s' "$out" | grep -q 'fake-vision'; then
        pass "chat --json: exposes chosen model in raw response"
    else
        fail "chat --json: exposes chosen model in raw response" "output: $out"
    fi
}

# ------------------------------------------------- external config file ---

# Build a config fixture from key=value pairs; numeric values stay numbers.
write_config_fixture() {
    local path="$1"
    shift
    python3 - "$path" "$@" <<'PY2'
import json
import sys

path, pairs = sys.argv[1], sys.argv[2:]
data = {}
for pair in pairs:
    key, _, value = pair.partition("=")
    data[key] = int(value) if value.isdigit() else value
with open(path, "w", encoding="utf-8") as handle:
    json.dump(data, handle, indent=2)
PY2
}

test_config_file_is_used() {
    local fixture="$TMP/env-file.json" out err
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey model=fake-small
    out=$(env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" config --json 2>"$TMP/err")
    err=$(cat "$TMP/err")
    if [ -z "$out" ]; then
        fail "config: the external file supplies the settings" "$err"
        return
    fi
    if python3 -c 'import json,sys
data = json.loads(sys.argv[1])
assert data["config_file"] == sys.argv[2], data["config_file"]
assert data["base_url"] == sys.argv[3], data["base_url"]
assert data["base_url_source"] == sys.argv[2], data["base_url_source"]
assert data["api_key_present"] is True, data
assert data["model"] == "fake-small", data["model"]
assert "paths" in data, data' "$out" "$fixture" "$BASE_URL" 2>"$TMP/parse.err"; then
        if env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
            "$BIN" models --json 2>/dev/null | grep -q 'fake-small'; then
            pass "config: the external file supplies the settings"
        else
            fail "config: the external file supplies the settings" "models did not use the file"
        fi
    else
        fail "config: the external file supplies the settings" "$(cat "$TMP/parse.err")"
    fi
}

test_config_env_beats_file() {
    local fixture="$TMP/env-closed.json"
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:1/v1" api_key=wrongkey
    if env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" OMLX_CONFIG="$fixture" \
        "$BIN" models --json 2>"$TMP/err" | grep -q 'fake-small'; then
        pass "config: environment wins over the external file"
    else
        fail "config: environment wins over the external file" "$(cat "$TMP/err")"
    fi
}

test_config_api_key_from_pointer() {
    local fixture="$TMP/env-keyfrom.json" secret="$TMP/secret.json"
    printf '{"auth": {"api_key": "testkey"}, "unrelated": 1}\n' >"$secret"
    write_config_fixture "$fixture" "base_url=$BASE_URL" "api_key_from=$secret#/auth/api_key"
    if env -u OMLX_API_KEY OMLX_BASE_URL="$BASE_URL" OMLX_CONFIG="$fixture" \
        OMLX_SETTINGS_PATH="$TMP/none.json" "$BIN" models --json 2>"$TMP/err" | grep -q 'fake-small'; then
        pass "config: api_key_from reads the key where it already lives"
    else
        fail "config: api_key_from reads the key where it already lives" "$(cat "$TMP/err")"
    fi
}

test_config_redacts_key_by_default() {
    local fixture="$TMP/env-file.json"
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" OMLX_CONFIG="$fixture" \
        "$BIN" config --json >"$TMP/redacted.json" 2>/dev/null &&
        env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" OMLX_CONFIG="$fixture" \
            "$BIN" config --json --show-key >"$TMP/revealed.json" 2>/dev/null; then
        if python3 -c 'import json,sys
redacted = json.load(open(sys.argv[1]))
revealed = json.load(open(sys.argv[2]))
assert "api_key" not in redacted, "key leaked without --show-key"
assert revealed["api_key"] == "testkey"' "$TMP/redacted.json" "$TMP/revealed.json" 2>"$TMP/err"; then
            pass "config: the key is redacted unless --show-key"
        else
            fail "config: the key is redacted unless --show-key" "$(cat "$TMP/err")"
        fi
    else
        fail "config: the key is redacted unless --show-key" "omlx config failed"
    fi
}

test_config_malformed_file_is_named() {
    local fixture="$TMP/env-broken.json" err code
    printf '{ broken config' >"$fixture"
    err=$(env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" "$BIN" config --json 2>&1 >/dev/null)
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "config: a malformed external file is reported as malformed" "exited 0"
    elif printf '%s' "$err" | grep -qi 'json'; then
        pass "config: a malformed external file is reported as malformed"
    else
        fail "config: a malformed external file is reported as malformed" "stderr was: $err"
    fi
}

test_e2e_check_config_runs_without_server() {
    local fixture="$TMP/env-e2e.json"
    write_config_fixture "$fixture" "base_url=$BASE_URL" api_key=testkey
    if env OMLX_CONFIG="$fixture" OMLX_BIN="$BIN" OMLX_SETTINGS_PATH="$TMP/none.json" \
        bash "$ROOT/tests/e2e-real.sh" --check-config >"$TMP/e2e.txt" 2>&1; then
        if grep -q 'PASS config: api key resolved' "$TMP/e2e.txt"; then
            pass "e2e: --check-config valida la config sin server"
        else
            fail "e2e: --check-config valida la config sin server" "$(cat "$TMP/e2e.txt")"
        fi
    else
        fail "e2e: --check-config valida la config sin server" "$(cat "$TMP/e2e.txt")"
    fi
}

test_init_config_creates_private_file() {
    local dir="$TMP/cfgdir" target mode
    target="$dir/env.json"
    if ! env OMLX_CONFIG_DIR="$dir" OMLX_SETTINGS_PATH="$TMP/none.json" OMLX_BIN="$BIN" \
        bash "$ROOT/bash/init-config.sh" >"$TMP/init.txt" 2>&1; then
        fail "init-config: crea el archivo externo en 0600" "$(cat "$TMP/init.txt")"
        return
    fi
    mode=$(stat -f '%Lp' "$target" 2>/dev/null || stat -c '%a' "$target")
    if [ "$mode" != "600" ]; then
        fail "init-config: crea el archivo externo en 0600" "mode is $mode"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert "base_url" in data, data
assert "api_key_from" in data, "the key must be referenced, not copied"
assert "api_key" not in data, "the key must not be copied into the file"' "$target" 2>"$TMP/err"; then
        pass "init-config: crea el archivo externo en 0600"
    else
        fail "init-config: crea el archivo externo en 0600" "$(cat "$TMP/err")"
    fi
}

test_init_config_is_idempotent() {
    local dir="$TMP/cfgdir2" before after
    env OMLX_CONFIG_DIR="$dir" OMLX_SETTINGS_PATH="$TMP/none.json" OMLX_BIN="$BIN" \
        bash "$ROOT/bash/init-config.sh" >/dev/null 2>&1
    before=$(shasum "$dir/env.json" | cut -d' ' -f1)
    env OMLX_CONFIG_DIR="$dir" OMLX_SETTINGS_PATH="$TMP/none.json" OMLX_BIN="$BIN" \
        bash "$ROOT/bash/init-config.sh" >"$TMP/init2.txt" 2>&1
    after=$(shasum "$dir/env.json" | cut -d' ' -f1)
    if [ "$before" = "$after" ] && grep -q 'already exists' "$TMP/init2.txt"; then
        pass "init-config: no pisa una config existente"
    else
        fail "init-config: no pisa una config existente" "$(cat "$TMP/init2.txt")"
    fi
}

test_init_config_dry_run_writes_nothing() {
    local dir="$TMP/cfgdir3"
    if env OMLX_CONFIG_DIR="$dir" OMLX_SETTINGS_PATH="$TMP/none.json" OMLX_BIN="$BIN" \
        bash "$ROOT/bash/init-config.sh" --dry-run >"$TMP/init3.txt" 2>&1 &&
        [ ! -e "$dir/env.json" ]; then
        pass "init-config --dry-run: no escribe nada"
    else
        fail "init-config --dry-run: no escribe nada" "$(cat "$TMP/init3.txt")"
    fi
}

test_publish_check_detects_deny_terms() {
    local deny_present="$TMP/deny-present.txt" deny_absent="$TMP/deny-absent.txt" code
    printf 'omlx\n' >"$deny_present"
    # Generated, never written as a literal: a hardcoded "absent" term would end
    # up in this file, get committed, and then legitimately exist in the history.
    printf 'absent-%s-%s\n' "$$" "$RANDOM" >"$deny_absent"

    env OMLX_DENY_TERMS="$deny_present" bash "$ROOT/tests/publish-check.sh" --quiet \
        >"$TMP/pub-present.txt" 2>&1
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "publish-check: detecta un deny term presente en la historia" "salio 0"
    elif grep -q 'BLOCKER' "$TMP/pub-present.txt"; then
        pass "publish-check: detecta un deny term presente en la historia"
    else
        fail "publish-check: detecta un deny term presente en la historia" "$(cat "$TMP/pub-present.txt")"
    fi

    env OMLX_DENY_TERMS="$deny_absent" bash "$ROOT/tests/publish-check.sh" --quiet \
        >"$TMP/pub-absent.txt" 2>&1
    code=$?
    if [ "$code" -eq 0 ]; then
        pass "publish-check: no inventa blockers cuando el arbol esta limpio"
    else
        fail "publish-check: no inventa blockers cuando el arbol esta limpio" "$(cat "$TMP/pub-absent.txt")"
    fi
}

# publish-check must keep flagging a short credential and any value that merely
# starts with '!', while the Pi shell-lookup placeholder (`!echo ...`) and the
# short fixture values stay quiet. Each case runs against a throwaway git
# repository: publish-check resolves its root from its own location, so the
# copy checks only that scratch tree and the real repository never carries a
# secret-looking fixture.
publish_check_probe() {
    # $1 = scratch dir, $2 = apiKey value to commit, $3 = output file.
    local dir="$1" value="$2" out="$3"
    mkdir -p "$dir/tests"
    cp "$ROOT/tests/publish-check.sh" "$dir/tests/publish-check.sh"
    printf 'MIT\n' >"$dir/LICENSE"
    printf '# fixture\n' >"$dir/README.md"
    printf 'target/\n' >"$dir/.gitignore"
    python3 - "$dir/models.json" "$value" <<'PY2'
import json, sys
with open(sys.argv[1], "w", encoding="utf-8") as fh:
    json.dump({"providers": {"nan": {"apiKey": sys.argv[2]}}}, fh)
PY2
    git -C "$dir" init -q >/dev/null 2>&1
    git -C "$dir" add -A >/dev/null 2>&1
    git -C "$dir" -c commit.gpgsign=false -c user.name=fixture -c user.email=fixture@example.com \
        commit -qm fixture >/dev/null 2>&1
    env OMLX_DENY_TERMS="$TMP/deny-none.txt" bash "$dir/tests/publish-check.sh" \
        >"$out" 2>&1
}

test_publish_check_flags_short_and_bang_secrets() {
    local out code
    # A 7-character credential is a real secret: the floor must stay low.
    out="$TMP/pub-short.txt"
    publish_check_probe "$TMP/pub-short" "s3cr3t7" "$out"
    code=$?
    if [ "$code" -ne 0 ] && grep -q 'BLOCKER  a literal secret' "$out"; then
        pass "publish-check: flag a short credential"
    else
        fail "publish-check: flag a short credential" "exit $code: $(cat "$out")"
    fi

    # Starting with '!' is not enough to be a shell lookup.
    out="$TMP/pub-bang.txt"
    publish_check_probe "$TMP/pub-bang" "!K3yLookupSecret" "$out"
    code=$?
    if [ "$code" -ne 0 ] && grep -q 'BLOCKER  a literal secret' "$out"; then
        pass "publish-check: flag a value starting with ! that is not a shell lookup"
    else
        fail "publish-check: flag a value starting with ! that is not a shell lookup" \
            "exit $code: $(cat "$out")"
    fi

    # The shell-lookup placeholder and short fixture values stay quiet.
    out="$TMP/pub-shell.txt"
    publish_check_probe "$TMP/pub-shell" "!echo never-send-me" "$out"
    code=$?
    if [ "$code" -eq 0 ] && grep -q 'no literal secrets in the tracked tree' "$out" &&
        grep -q 'no literal secrets anywhere in the history' "$out"; then
        pass "publish-check: keep the shell-lookup placeholder quiet"
    else
        fail "publish-check: keep the shell-lookup placeholder quiet" \
            "exit $code: $(cat "$out")"
    fi

    out="$TMP/pub-fixture.txt"
    publish_check_probe "$TMP/pub-fixture" "local-key" "$out"
    code=$?
    if [ "$code" -eq 0 ] && grep -q 'no literal secrets in the tracked tree' "$out" &&
        grep -q 'no literal secrets anywhere in the history' "$out"; then
        pass "publish-check: keep the short fixture value quiet"
    else
        fail "publish-check: keep the short fixture value quiet" "exit $code: $(cat "$out")"
    fi
}

# ------------------------------------------------------------------ e2e ---

# A config whose base URL points where nothing listens: the "no server" path.
# The suite's HOME is already isolated, so this never reads the real config.
e2e_dead_fixture() {
    local fixture="$1"
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$(free_port)/v1" api_key=testkey
}

# Run `e2e` with a fixture config: stdout/stderr captured, exit code returned.
run_e2e() {
    local fixture="$1"
    shift
    env -u OMLX_BASE_URL -u OMLX_API_KEY OMLX_CONFIG="$fixture" OMLX_SETTINGS_PATH="$TMP/none.json" \
        "$BIN" e2e "$@" >"$TMP/e2e.out" 2>"$TMP/e2e.err"
}

test_e2e_usage_documents_flags_and_exit_codes() {
    local out
    out=$("$BIN" --help 2>&1)
    if ! printf '%s' "$out" | grep -q 'e2e \[--profile'; then
        fail "e2e: the top-level usage lists the subcommand" "$out"
        return
    fi
    out=$("$BIN" e2e --help 2>&1)
    if printf '%s' "$out" | grep -q -- '--require-server' &&
        printf '%s' "$out" | grep -q -- '--admission-tokens' &&
        printf '%s' "$out" | grep -q 'Exit codes'; then
        pass "e2e: the top-level usage lists the subcommand"
    else
        fail "e2e: the top-level usage lists the subcommand" "$out"
    fi
}

test_e2e_two_processes_exit_3() {
    local fixture="$TMP/env-e2e-two.json" out code d1 d2
    e2e_dead_fixture "$fixture"
    # Two dummy processes named omlx-server: they never bind or serve anything,
    # they only make the process count 2+, the condition under test.
    printf '#!/bin/sh\nsleep 60\n' >"$TMP/omlx-server"
    chmod +x "$TMP/omlx-server"
    "$TMP/omlx-server" &
    d1=$!
    "$TMP/omlx-server" &
    d2=$!
    E2E_DUMMY_PIDS="$E2E_DUMMY_PIDS $d1 $d2"
    sleep 0.2 # let exec settle so pgrep sees the new argv
    run_e2e "$fixture"
    code=$?
    kill "$d1" "$d2" 2>/dev/null
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 3 ]; then
        fail "e2e: two omlx-server processes exit 3" "exit $code: $out $(cat "$TMP/e2e.err")"
    elif ! printf '%s' "$out" | grep -q "pid $d1" || ! printf '%s' "$out" | grep -q "pid $d2"; then
        fail "e2e: two omlx-server processes exit 3" "pids not named: $out"
    else
        pass "e2e: two omlx-server processes exit 3"
    fi
}

test_e2e_no_server_exits_2() {
    local fixture="$TMP/env-e2e-dead.json" out code
    e2e_dead_fixture "$fixture"
    run_e2e "$fixture"
    code=$?
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 2 ]; then
        fail "e2e: nothing answering exits 2" "exit $code: $out $(cat "$TMP/e2e.err")"
    elif [ "$(printf '%s\n' "$out" | grep -c '^skip')" -ne 9 ] || ! printf '%s' "$out" | grep -q 'no server listening'; then
        fail "e2e: nothing answering exits 2" "bad output: $out"
    else
        pass "e2e: nothing answering exits 2"
    fi
}

test_e2e_require_server_exits_1() {
    local fixture="$TMP/env-e2e-req.json" out code
    e2e_dead_fixture "$fixture"
    run_e2e "$fixture" --require-server
    code=$?
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 1 ]; then
        fail "e2e --require-server: no server is a failure" "exit $code: $out $(cat "$TMP/e2e.err")"
    elif ! printf '%s' "$out" | grep -q 'require-server'; then
        fail "e2e --require-server: no server is a failure" "output: $out"
    else
        pass "e2e --require-server: no server is a failure"
    fi
}

test_e2e_json_is_one_object() {
    local fixture="$TMP/env-e2e-json.json" out code
    e2e_dead_fixture "$fixture"
    run_e2e "$fixture" --json --profile full --model fake-small
    code=$?
    out=$(cat "$TMP/e2e.out")
    if python3 - "$out" "$code" <<'PY'
import json, sys

data = json.loads(sys.argv[1])  # the whole stdout must be exactly one object
code = int(sys.argv[2])
assert isinstance(data, dict), type(data)
assert set(data) == {"ok", "server", "exit_code", "probes"}, sorted(data)
server = data["server"]
assert set(server) == {"base_url", "process_count", "ports"}, sorted(server)
assert server["base_url"].startswith("http://"), server["base_url"]
assert isinstance(server["process_count"], int) and server["process_count"] >= 0
assert isinstance(server["ports"], list), server["ports"]
assert data["exit_code"] == code, (data["exit_code"], code)
assert data["ok"] is (code == 0), data["ok"]
names = ["health", "models", "chat", "stream", "tools", "admission",
         "embeddings", "vision", "audio"]
assert [p["name"] for p in data["probes"]] == names, data["probes"]
# Nothing ran: every probe says why it did not run, the optional capabilities
# included, and none of them pretends to be unimplemented.
for probe in data["probes"]:
    assert set(probe) == {"name", "status", "reason"}, sorted(probe)
    assert probe["status"] == "skip", probe
    assert probe["reason"] == "not run: no server to probe", probe
PY
    then
        pass "e2e --json: one object with the result shape"
    else
        fail "e2e --json: one object with the result shape" "$(cat "$TMP/e2e.err") :: $out"
    fi
}

test_e2e_rejects_bad_profile() {
    local fixture="$TMP/env-e2e-profile.json" out err code
    e2e_dead_fixture "$fixture"
    run_e2e "$fixture" --profile huge
    code=$?
    out=$(cat "$TMP/e2e.out")
    err=$(cat "$TMP/e2e.err")
    if [ "$code" -ne 1 ]; then
        fail "e2e --profile: rejects an unknown profile" "exit $code: $out $err"
    elif ! printf '%s' "$err" | grep -q 'quick'; then
        fail "e2e --profile: rejects an unknown profile" "$err"
    else
        pass "e2e --profile: rejects an unknown profile"
    fi
}

# Probes only run when exactly one omlx-server process exists (S2). This host
# may or may not have the real server up: add a dummy only when pgrep finds
# nothing, so the count is exactly one either way.
e2e_ensure_single_server_process() {
    if ! pgrep -f omlx-server >/dev/null 2>&1; then
        printf '#!/bin/sh\nsleep 60\n' >"$TMP/omlx-server"
        chmod +x "$TMP/omlx-server"
        "$TMP/omlx-server" &
        E2E_DUMMY_PIDS="$E2E_DUMMY_PIDS $!"
        sleep 0.2 # let exec settle so pgrep sees the new argv
    fi
}

# The probe tests need a server whose answer is exactly right or exactly wrong
# in one documented way, so this fixture serves one mode at a time (see its
# docstring). It lives in $TMP, never in the tree.
write_e2e_fake() {
    [ -f "$TMP/e2e-fake.py" ] && return 0
    cat >"$TMP/e2e-fake.py" <<'PY3'
#!/usr/bin/env python3
"""Fake OMLX upstream for the `e2e` probe tests, one mode per answer shape.

  ok                everything the probes assert
  many-models       three loaded models (primary plus embeddings and audio)
  zero-models       nothing loaded
  pressure-soft     memory pressure soft
  no-pressure       the stats payload reports no pressure level
  chat-null         a non-streamed answer whose content is null
  chat-nousage      a non-streamed answer with no usage block
  stream-no-usage   a stream with content deltas but no final usage block
  stream-no-content a stream with the usage block and no content delta
  tools-absent      a plain text answer with finish_reason stop
  tools-malformed   a tool_calls entry whose arguments are not JSON
  admission-guard   a long prompt rejected by the prefill memory guard (HTTP 400)
  thinking-first    a thinking model reasons before it answers: reasoning frames,
                    and the content or the tool call only when the request
                    turned thinking off (the live-server failure when it did not);
                    a non-streamed answer that reasoned its budget away carries
                    no content and counts reasoning_tokens
  thinking-only     a thinking model that never stops reasoning: reasoning frames
                    and usage, and plain text for a tool request, whatever the
                    request asked for

Every chat request body is appended to OMLX_E2E_FAKE_BODY_LOG when it is set,
so a test can assert exactly what a probe sent.
"""
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODE = os.environ.get("OMLX_E2E_FAKE_MODE", "ok")
KEY = os.environ.get("OMLX_E2E_FAKE_KEY", "testkey")
PREFIX = "/v1"
VERSION = "0.8.6rc1"
PIECES = ["Hola", ", mun", "do"]
REASONING = ["The user just said", " something trivial", "."]
TOOL_NAME = "omlx_e2e_clock"
USAGE = {"prompt_tokens": 14, "completion_tokens": 8, "total_tokens": 22}
TOKENIZE_PATHS = (PREFIX + "/tokenize", "/tokenize")
GUARD_MESSAGE = ("oMLX prefill memory guard rejected this prompt "
                 "(KV+SDPA 2.24 MB; prefill limit 46.02 GB, below current 46.73 GB)")
# Only the admission probe sends a prompt this long; every other probe sends a
# handful of words, so the length is what tells the two apart.
ADMISSION_WORDS = 20


def prompt_words(request):
    return sum(len((m.get("content") or "").split()) for m in request.get("messages") or [])


def thinking_disabled(request):
    """Whether the request asked the model not to spend its budget on reasoning."""
    return request.get("enable_thinking") is False


def reasoned_out(request):
    """Whether this server reasons the whole budget away before answering."""
    if MODE == "thinking-only":
        return True
    return MODE == "thinking-first" and not thinking_disabled(request)


def log_request(request):
    """Record one chat request body, so a test can assert what the probe sent."""
    path = os.environ.get("OMLX_E2E_FAKE_BODY_LOG")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(request) + "\n")


def loaded_models():
    if MODE == "zero-models":
        return 0, []
    if MODE == "many-models":
        return 3, ["fake-small", "fake-embed", "fake-tts"]
    return 1, ["fake-small"]


def active_models():
    if MODE == "no-pressure":
        return {}
    level = "soft" if MODE == "pressure-soft" else "ok"
    return {"memory_pressure": {"pressure_level": level}}


def tool_calls():
    arguments = "no-es-json" if MODE == "tools-malformed" else json.dumps({"city": "Madrid"})
    return [{
        "id": "call_fixture_1",
        "type": "function",
        "function": {"name": TOOL_NAME, "arguments": arguments},
    }]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def _authorized(self):
        return self.headers.get("Authorization", "") == "Bearer " + KEY

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if not self._authorized():
            self._send_json(401, {"error": {"message": "invalid api key"}})
            return
        if path == "/api/status":
            count, _ = loaded_models()
            self._send_json(200, {"version": VERSION, "models_loaded": count})
            return
        if path == PREFIX + "/models":
            _, ids = loaded_models()
            self._send_json(200, {
                "object": "list",
                "data": [{"id": model, "object": "model"} for model in ids],
            })
            return
        if path == "/admin/api/stats":
            self._send_json(200, {"total_requests": 1, "active_models": active_models()})
            return
        self._send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        if not self._authorized():
            self._send_json(401, {"error": {"message": "invalid api key"}})
            return
        if path in TOKENIZE_PATHS:
            text = json.loads(raw or b"{}").get("text") or ""
            self._send_json(200, {"count": len(text.split())})
            return
        if path != PREFIX + "/chat/completions":
            self._send_json(404, {"error": {"message": "not found"}})
            return
        request = json.loads(raw or b"{}")
        log_request(request)
        if MODE == "admission-guard" and prompt_words(request) >= ADMISSION_WORDS:
            self._send_json(400, {"error": {"message": GUARD_MESSAGE}})
            return
        if request.get("stream"):
            include_usage = bool((request.get("stream_options") or {}).get("include_usage"))
            self._stream(include_usage, request)
            return
        self._send_json(200, self._completion(request))

    def _completion(self, request):
        message = {"role": "assistant", "content": "".join(PIECES)}
        finish = "stop"
        if MODE == "chat-null":
            message["content"] = None
        # A thinking model that reasoned its whole budget away answers a plain
        # request with no content and counts the reasoning tokens, exactly what
        # the live server did; the same model answers a tool request in plain
        # text because the call never forms.
        reasoned = reasoned_out(request)
        wants_tools = bool(request.get("tools")) and MODE != "tools-absent"
        if wants_tools and not reasoned:
            message = {"role": "assistant", "content": None, "tool_calls": tool_calls()}
            finish = "tool_calls"
        elif reasoned and not wants_tools:
            message = {"role": "assistant", "content": None}
            finish = "length"
        payload = {
            "id": "chatcmpl-fixture",
            "object": "chat.completion",
            "model": request.get("model") or "fake-small",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        }
        if MODE != "chat-nousage":
            payload["usage"] = dict(USAGE)
        if reasoned and not wants_tools:
            # The budget went to reasoning, so the counters say so.
            payload["usage"] = {
                "prompt_tokens": USAGE["prompt_tokens"],
                "completion_tokens": 16,
                "total_tokens": USAGE["prompt_tokens"] + 16,
                "completion_tokens_details": {"reasoning_tokens": 16},
            }
        # The admission probe reports the server's own prompt count, the reused
        # tokens and its TTFT, so an accepted big prompt looks like a real one.
        words = prompt_words(request)
        if words >= ADMISSION_WORDS and not request.get("tools"):
            payload["usage"] = {
                "prompt_tokens": words,
                "completion_tokens": 8,
                "total_tokens": words + 8,
                "prompt_tokens_details": {"cached_tokens": words // 2},
                "time_to_first_token": 0.33,
            }
        return payload

    def _stream(self, include_usage, request):
        events = []
        # A thinking model streams reasoning_content first; with a small budget
        # the answer never follows. reasoning_content is never a content delta.
        if MODE in ("thinking-first", "thinking-only"):
            for thought in REASONING:
                events.append({"choices": [{"index": 0, "delta": {"reasoning_content": thought}}]})
        if MODE != "stream-no-content" and not reasoned_out(request):
            for piece in PIECES:
                events.append({"choices": [{"index": 0, "delta": {"content": piece}}]})
        if include_usage and MODE != "stream-no-usage":
            events.append({"choices": [], "usage": dict(USAGE)})
        events.append("[DONE]")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        for event in events:
            line = "data: [DONE]\n\n" if event == "[DONE]" else "data: " + json.dumps(event) + "\n\n"
            payload = line.encode("utf-8")
            self.wfile.write(b"%x\r\n" % len(payload) + payload + b"\r\n")
            self.wfile.flush()
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
        self.close_connection = True


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    sys.stdout.write("%d\n" % server.server_address[1])
    sys.stdout.flush()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
PY3
}

start_e2e_fake() {
    # $1 = fixture mode; leaves the port in E2E_FAKE_PORT.
    write_e2e_fake
    E2E_FAKE_PORT=$(free_port)
    # Every chat request body is recorded here; the probe tests assert what the
    # client sent, so the log is truncated once per run.
    : >"$TMP/e2e-bodies.jsonl"
    env OMLX_E2E_FAKE_MODE="${1:-ok}" OMLX_E2E_FAKE_KEY=testkey \
        OMLX_E2E_FAKE_BODY_LOG="$TMP/e2e-bodies.jsonl" \
        python3 "$TMP/e2e-fake.py" "$E2E_FAKE_PORT" >"$TMP/e2e-fake.out" 2>&1 &
    E2E_FAKE_PID=$!
    local i=0
    while [ "$i" -lt 200 ]; do
        if curl -s -o /dev/null -m 1 -H 'Authorization: Bearer testkey' \
            "http://127.0.0.1:$E2E_FAKE_PORT/api/status"; then
            return 0
        fi
        kill -0 "$E2E_FAKE_PID" 2>/dev/null || return 1
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

stop_e2e_fake() {
    [ -n "$E2E_FAKE_PID" ] && kill "$E2E_FAKE_PID" 2>/dev/null
    wait "$E2E_FAKE_PID" 2>/dev/null
    E2E_FAKE_PID=""
}

# Run the whole suite against one fixture mode; the run lands in $TMP/e2e.out
# and its exit code in E2E_CODE. Extra arguments go straight to `e2e`; the
# extended profile is the default here so one mode can pin every probe.
e2e_in_mode() {
    local mode="$1" fixture
    shift
    e2e_ensure_single_server_process
    if ! start_e2e_fake "$mode"; then
        E2E_CODE=-1
        return 1
    fi
    fixture="$TMP/env-e2e-$mode.json"
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$E2E_FAKE_PORT/v1" \
        api_key=testkey model=fake-small
    run_e2e "$fixture" --json --profile full "$@"
    E2E_CODE=$?
    stop_e2e_fake
    return 0
}

# Assert the named probe's own entry: status plus every `|`-separated needle in
# its reason. Also pins the exit-code contract: a failed probe is 1, a pass 0.
e2e_probe_says() {
    python3 - "$TMP/e2e.out" "$E2E_CODE" "$1" "$2" "$3" <<'PY'
import json, sys

path, code, probe, want, needles = sys.argv[1:6]
code = int(code)
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)
entry = {p["name"]: p for p in data["probes"]}[probe]
assert entry["status"] == want, entry
for needle in [item for item in needles.split("|") if item]:
    assert needle in entry["reason"], "reason %r lacks %r" % (entry["reason"], needle)
assert data["ok"] is (code == 0), (data["ok"], code)
assert code == (1 if want == "fail" else 0), code
PY
}

# assert_probe <label> <fixture mode> <probe> <status> <needles> [extra e2e args...]
assert_probe() {
    local label="$1" mode="$2" probe="$3" want="$4" needles="$5"
    shift 5
    if ! e2e_in_mode "$mode" "$@"; then
        fail "$label" "could not start the e2e fixture in mode $mode: $(cat "$TMP/e2e-fake.out")"
        return
    fi
    if e2e_probe_says "$probe" "$want" "$needles" 2>"$TMP/probe.err"; then
        pass "$label"
    else
        fail "$label" "$(cat "$TMP/probe.err") :: $(cat "$TMP/e2e.out")"
    fi
}

# assert_suite <label> <fixture mode> <python body> [extra e2e args...]
# The body sees the parsed `data`, the `probes` map by name and `code`; it also
# pins the S4 result shape, so every suite assertion starts from a legal run.
assert_suite() {
    local label="$1" mode="$2" check="$3"
    shift 3
    if ! e2e_in_mode "$mode" "$@"; then
        fail "$label" "could not start the e2e fixture in mode $mode: $(cat "$TMP/e2e-fake.out")"
        return
    fi
    if python3 - "$TMP/e2e.out" "$E2E_CODE" "$check" <<'PY' 2>"$TMP/suite.err"
import json, sys

path, code, check = sys.argv[1], int(sys.argv[2]), sys.argv[3]
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)
assert set(data) == {"ok", "server", "exit_code", "probes"}, sorted(data)
assert data["ok"] is (code == 0), (data["ok"], code)
probes = {p["name"]: p for p in data["probes"]}
want = ["health", "models", "chat", "stream", "tools", "admission",
        "embeddings", "vision", "audio"]
assert [p["name"] for p in data["probes"]] == want, data["probes"]
for probe in data["probes"]:
    assert set(probe) == {"name", "status", "reason"}, probe
    assert probe["status"] in ("pass", "fail", "skip"), probe
exec(check)
PY
    then
        pass "$label"
    else
        fail "$label" "$(cat "$TMP/suite.err") :: $(cat "$TMP/e2e.out")"
    fi
}

test_e2e_health_verdict() {
    # S4.1: more than one loaded model is normal and only shows in the reason.
    assert_probe "e2e: health passes with three loaded models and pressure ok" \
        many-models health pass "0.8.6rc1|3 models loaded|memory pressure ok"
    assert_probe "e2e: health fails when memory pressure is soft" \
        pressure-soft health fail "memory pressure soft|admission is at risk"
    assert_probe "e2e: health fails with zero loaded models" \
        zero-models health fail "0 models loaded"
    assert_probe "e2e: health fails when no pressure level is reported" \
        no-pressure health fail "reported no memory pressure"
}

test_e2e_chat_probe_verdict() {
    assert_probe "e2e: chat passes with content and both usage counters" \
        ok chat pass "fake-small|14 prompt|8 completion"
    assert_probe "e2e: chat fails on null content" \
        chat-null chat fail "non-null content"
    assert_probe "e2e: chat fails without a usage block" \
        chat-nousage chat fail "usage.prompt_tokens|usage.completion_tokens"
    # A thinking server spends the whole max_tokens budget on reasoning and
    # answers with no content: the pass proves the request turned thinking off.
    assert_probe "e2e: chat passes when the thinking server is asked not to reason" \
        thinking-first chat pass "fake-small|14 prompt|8 completion"
    # The content assertion is not weakened by that: a server that only reasons
    # fails, and the reason reports the reasoning tokens it spent.
    assert_probe "e2e: chat fails when the server only reasons" \
        thinking-only chat fail "non-null content|reasoning_tokens"
}

test_e2e_stream_probe_verdict() {
    assert_probe "e2e: stream passes with deltas before the usage block" \
        ok stream pass "content deltas then usage|14 prompt|8 completion"
    assert_probe "e2e: stream fails without a final usage block" \
        stream-no-usage stream fail "no final usage block"
    assert_probe "e2e: stream fails without an incremental content delta" \
        stream-no-content stream fail "no content delta"
    # A server that reasons first still passes: reasoning frames are not content
    # deltas, and the content delta that follows them is what the probe needs.
    assert_probe "e2e: stream passes after reasoning frames when thinking is off" \
        thinking-first stream pass "content deltas then usage|14 prompt|8 completion"
    # The pass still requires a content delta: a server that only reasons fails
    # even though the request already asked for thinking to be off.
    assert_probe "e2e: stream fails when only reasoning frames arrive" \
        thinking-only stream fail "no content delta before the usage block"
}

test_e2e_tools_probe_verdict() {
    assert_probe "e2e: tools passes with a structured tool_calls entry" \
        ok tools pass "omlx_e2e_clock|finish_reason tool_calls|Madrid"
    assert_probe "e2e: tools fails when no tool_calls entry arrives" \
        tools-absent tools fail "finish_reason stop|no tool_calls entry"
    assert_probe "e2e: tools fails on malformed JSON arguments" \
        tools-malformed tools fail "no-es-json|not JSON"
    # With thinking off the call forms and the probe passes.
    assert_probe "e2e: tools passes when the request turns thinking off" \
        thinking-first tools pass "omlx_e2e_clock|finish_reason tool_calls|Madrid"
    # The live-server shape: a thinking server answers the tool request in plain
    # text, so the probe must fail instead of accepting it.
    assert_probe "e2e: tools fails when a thinking server answers in plain text" \
        thinking-only tools fail "finish_reason stop|no tool_calls entry"
}

test_e2e_probe_payloads_turn_thinking_off() {
    # A thinking model spends a small max_tokens budget on reasoning before any
    # answer, so every chat probe asks for thinking to be off, and each payload
    # stays exactly what the probe asserts.
    if ! e2e_in_mode thinking-first; then
        fail "e2e: every probe turns thinking off and the payloads stay exact" \
            "could not start the e2e fixture in mode thinking-first: $(cat "$TMP/e2e-fake.out")"
        return
    fi
    if python3 - "$TMP/e2e-bodies.jsonl" "$E2E_CODE" <<'PY' 2>"$TMP/bodies.err"
import json, sys

path, code = sys.argv[1], int(sys.argv[2])
assert code == 0, code
bodies = [json.loads(line) for line in open(path, encoding="utf-8") if line.strip()]
# The full profile, in spec order: chat, stream, tools, admission.
assert len(bodies) == 4, bodies
chat, stream, tools, admission = bodies
for name, body in (("chat", chat), ("stream", stream), ("tools", tools),
                   ("admission", admission)):
    assert body.get("enable_thinking") is False, (name, body)
# chat keeps its answer budget and its trivial prompt.
assert chat["max_tokens"] == 16, chat
assert chat["stream"] is False, chat
assert [m["content"] for m in chat["messages"]] == ["Reply with the single word ok"], chat
# Stream and tools need room for the answer they assert, not for reasoning.
assert stream["max_tokens"] == 128, stream
assert tools["max_tokens"] == 128, tools
assert stream["stream_options"] == {"include_usage": True}, stream
# The live server only calls the tool when the prompt asks for it outright, so
# the tool request names the city and asks for the tool.
assert [m["content"] for m in tools["messages"]] == [
    "What time is it in Madrid? Use the tool."], tools
assert tools["tool_choice"] == "auto", tools
assert tools["stream"] is False, tools
assert tools["tools"] == [{
    "type": "function",
    "function": {
        "name": "omlx_e2e_clock",
        "description": "Report the local time for one city.",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string", "description": "City name"}},
            "required": ["city"],
        },
    },
}], tools
PY
    then
        pass "e2e: every probe turns thinking off and the payloads stay exact"
    else
        fail "e2e: every probe turns thinking off and the payloads stay exact" \
            "$(cat "$TMP/bodies.err") :: $(cut -c1-400 "$TMP/e2e-bodies.jsonl")"
    fi
}

test_e2e_admission_probe_verdict() {
    # S4.6: the default 8000-token prompt is sized through /tokenize and the
    # accepted run reports its TTFT and the tokens the server reused.
    assert_probe "e2e: admission accepts the default 8000-token prompt" \
        ok admission pass "8000-token prompt|sized by /tokenize|ttft 0.33s|reused 4000 of 8000 tokens"
    # The size is configurable, and a smaller one changes both numbers.
    assert_probe "e2e: admission honours --admission-tokens" \
        ok admission pass "accepted the 60-token prompt|reused 30 of 60 tokens" \
        --admission-tokens 60
    # A guard rejection is a failure that quotes the guard's own numbers.
    assert_probe "e2e: admission quotes the guard numbers when the prompt is rejected" \
        admission-guard admission fail \
        "prefill memory guard rejected|KV+SDPA 2.24 MB|prefill limit 46.02 GB"
}

test_e2e_profiles_decide_which_probes_run() {
    # S5: quick is the default and runs the three cheap probes; everything
    # outside the profile is an honest skip that cannot affect ok or the code.
    assert_suite "e2e: the default quick profile runs three probes and skips the rest" \
        ok 'for name in ("health", "models", "chat"):
    assert probes[name]["status"] == "pass", probes[name]
for name in ("stream", "tools", "admission"):
    assert probes[name] == {"name": name, "status": "skip", "reason": "not in profile"}, probes[name]
assert code == 0, code' --profile quick
    assert_suite "e2e: the full profile runs every probe in spec order" \
        ok 'for name in ("health", "models", "chat", "stream", "tools", "admission"):
    assert probes[name]["status"] == "pass", probes[name]
assert code == 0, code'
    # Skips never turn a run red, and a failing probe still does.
    assert_suite "e2e: a skip does not change ok or the exit code" \
        pressure-soft 'assert probes["health"]["status"] == "fail", probes["health"]
assert probes["embeddings"]["status"] == "skip", probes["embeddings"]
assert code == 1, code' --profile quick
}

test_e2e_capability_skips_never_fail() {
    # S5: an optional capability nobody registered is a skip, never a failure.
    assert_suite "e2e: capabilities skip when no such model is registered" \
        ok 'for name in ("embeddings", "vision", "audio"):
    assert probes[name]["status"] == "skip", probes[name]
    assert probes[name]["reason"] == "no %s model registered" % name, probes[name]
assert code == 0, code'
    # Registered is reported by id, still a skip: the harness never loads a
    # model to test one.
    assert_suite "e2e: capabilities name a registered model and still skip" \
        many-models 'assert "fake-embed" in probes["embeddings"]["reason"], probes["embeddings"]
assert "fake-tts" in probes["audio"]["reason"], probes["audio"]
assert probes["vision"]["reason"] == "no vision model registered", probes["vision"]
for name in ("embeddings", "vision", "audio"):
    assert probes[name]["status"] == "skip", probes[name]
assert code == 0, code'
}

test_e2e_rejects_bad_admission_tokens() {
    local fixture="$TMP/env-e2e-tokens.json" err code
    e2e_dead_fixture "$fixture"
    run_e2e "$fixture" --profile full --admission-tokens zero
    code=$?
    err=$(cat "$TMP/e2e.err")
    if [ "$code" -ne 1 ]; then
        fail "e2e --admission-tokens: rejects a non-numeric size" "exit $code: $err"
    elif ! printf '%s' "$err" | grep -q -- '--admission-tokens'; then
        fail "e2e --admission-tokens: rejects a non-numeric size" "$err"
    else
        pass "e2e --admission-tokens: rejects a non-numeric size"
    fi
}

test_e2e_probes_pass_against_the_fake() {
    local fixture="$TMP/env-e2e-pass.json" out code
    e2e_ensure_single_server_process
    if ! start_e2e_fake ok; then
        fail "e2e: every probe passes and the capabilities skip" "could not start the fixture"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$E2E_FAKE_PORT/v1" \
        api_key=testkey model=fake-small
    run_e2e "$fixture" --profile full
    code=$?
    stop_e2e_fake
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 0 ]; then
        fail "e2e: every probe passes and the capabilities skip" \
            "exit $code: $out $(cat "$TMP/e2e.err")"
    elif [ "$(printf '%s\n' "$out" | grep -c '^pass')" -ne 6 ] ||
        ! printf '%s' "$out" | grep -q '^pass  health.*1 model loaded, memory pressure ok' ||
        ! printf '%s' "$out" | grep -q '^pass  models.*fake-small is served' ||
        ! printf '%s' "$out" | grep -q '^pass  admission.*8000-token prompt' ||
        [ "$(printf '%s\n' "$out" | grep -c '^skip')" -ne 3 ] ||
        ! printf '%s' "$out" | grep -q '^skip  embeddings' ||
        ! printf '%s' "$out" | grep -q '6 passed, 0 failed, 3 skipped' ||
        printf '%s' "$out" | grep -q 'testkey'; then
        fail "e2e: every probe passes and the capabilities skip" "bad output: $out"
    else
        pass "e2e: every probe passes and the capabilities skip"
    fi
}


test_e2e_probe_failure_exits_1() {
    local fixture="$TMP/env-e2e-probefail.json" out code
    e2e_ensure_single_server_process
    # Soft memory pressure and a --model that is not served: health and models
    # must fail, the run exits 1, and the JSON keeps the S4 shape.
    if ! start_e2e_fake pressure-soft; then
        fail "e2e: a failing probe exits 1" "could not start the fixture"
        return
    fi
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$E2E_FAKE_PORT/v1" \
        api_key=testkey model=fake-small
    run_e2e "$fixture" --json --model ghost
    code=$?
    stop_e2e_fake
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 1 ]; then
        fail "e2e: a failing probe exits 1" "exit $code: $out $(cat "$TMP/e2e.err")"
    elif ! printf '%s' "$out" | python3 -c 'import json, sys
data = json.loads(sys.argv[1])
assert data["exit_code"] == 1 and data["ok"] is False, data
probes = {p["name"]: p for p in data["probes"]}
for probe in data["probes"]:
    assert set(probe) == {"name", "status", "reason"}, probe
assert probes["health"]["status"] == "fail", probes["health"]
assert "memory pressure soft" in probes["health"]["reason"], probes["health"]
assert probes["models"]["status"] == "fail", probes["models"]
assert "ghost" in probes["models"]["reason"], probes["models"]
assert "fake-small" in probes["models"]["reason"], probes["models"]
# The default profile does not run admission, and says so.
assert probes["admission"] == {"name": "admission", "status": "skip", "reason": "not in profile"}, probes["admission"]' "$out" 2>"$TMP/probefail.err"; then
        fail "e2e: a failing probe exits 1" "$(cat "$TMP/probefail.err") :: $out"
    else
        pass "e2e: a failing probe exits 1"
    fi
}

test_e2e_health_names_an_unanswering_endpoint() {
    local fixture="$TMP/env-e2e-nostatus.json" out code port pid i=0
    e2e_ensure_single_server_process
    # An older server with neither /api/status nor /models/status: the probe
    # names the HTTP code it got instead of inventing a pass.
    port=$(free_port)
    env OMLX_FAKE_API_KEY="testkey" OMLX_FAKE_NO_STATUS=1 \
        python3 "$FAKE" "$port" >"$TMP/nostatus-fake.out" 2>&1 &
    pid=$!
    E2E_DUMMY_PIDS="$E2E_DUMMY_PIDS $pid"
    while [ "$i" -lt 200 ]; do
        curl -s -o /dev/null -m 1 "http://127.0.0.1:$port/" && break
        i=$((i + 1))
        sleep 0.05
    done
    write_config_fixture "$fixture" "base_url=http://127.0.0.1:$port/v1" api_key=testkey model=fake-small
    run_e2e "$fixture" --json
    code=$?
    kill "$pid" 2>/dev/null
    out=$(cat "$TMP/e2e.out")
    if [ "$code" -ne 1 ]; then
        fail "e2e: health names an unanswering status endpoint" "exit $code: $out $(cat "$TMP/e2e.err")"
    elif ! printf '%s' "$out" | python3 -c 'import json, sys
data = json.loads(sys.argv[1])
probes = {p["name"]: p for p in data["probes"]}
health = probes["health"]
assert health["status"] == "fail", health
assert "404" in health["reason"], health
assert "/models/status" in health["reason"], health' "$out" 2>"$TMP/nostatus.err"; then
        fail "e2e: health names an unanswering status endpoint" "$(cat "$TMP/nostatus.err") :: $out"
    else
        pass "e2e: health names an unanswering status endpoint"
    fi
}

# ------------------------------------------------------------------ main ---

printf '# omlx test suite\n'
test_binary_exists

if [ ! -x "$BIN" ]; then
    printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
    printf 'aborting: build the binary first (cargo build --release); tried %s and %s\n' \
        "$CRATE_BIN" "$WORKSPACE_BIN"
    exit 1
fi

if ! start_fake; then
    printf 'FAIL could not start the fake upstream: %s\n' "$(cat "$TMP/fake.err")"
    exit 1
fi
BASE_URL="http://127.0.0.1:$FAKE_PORT$PREFIX"
export BASE_URL

test_config_from_env_and_settings
test_custom_api_prefix
test_custom_endpoint_paths
test_config_missing_reports_how_to_configure
test_config_malformed_settings_is_named
test_config_file_is_used
test_config_env_beats_file
test_config_api_key_from_pointer
test_config_redacts_key_by_default
test_config_malformed_file_is_named
test_e2e_check_config_runs_without_server
test_init_config_creates_private_file
test_init_config_is_idempotent
test_init_config_dry_run_writes_nothing
test_publish_check_detects_deny_terms
test_publish_check_flags_short_and_bang_secrets
test_setup_writes_the_chosen_model
test_setup_dry_run_writes_nothing
test_setup_rejects_unknown_model
test_chat_reads_prompt_from_stdin
test_chat_dash_reads_stdin
test_chat_envelope_is_one_object
test_chat_system_file
test_models_table
test_models_json
test_models_unauthorized
test_stats_prints_counters
test_stats_range_window
test_stats_rejects_unknown_range
test_stats_model_filter
test_stats_json_includes_usage
test_stats_unknown_flag
test_models_status_json_object
test_models_status_human_lines
test_models_status_old_server_hint
test_doctor_reports_healthy
test_doctor_fails_when_server_is_down
test_doctor_json_is_machine_readable
test_doctor_settings_documented_values_pass
test_doctor_detects_port_drift
test_doctor_detects_tmp_model_dir
test_doctor_detects_guard_tier_drift
test_doctor_process_count
test_chat_streams_text
test_chat_no_stream_forwards_body
test_chat_falls_back_when_upstream_ignores_stream
test_chat_model_flag
test_chat_sends_reasoning_and_sampling
test_chat_stats_reports_usage
test_chat_stats_asks_for_usage_when_streaming
test_chat_rejects_bad_values
test_serve_usage_lists_the_subcommand
test_serve_healthz_without_upstream
test_serve_forwards_with_own_credentials
test_serve_backpressure_blocks_instead_of_failing
test_serve_backpressure_headers_report_queue_wait
test_serve_token_admission_blocks_and_refunds
test_serve_healthz_unthrottled_while_saturated
test_serve_refuses_degenerate_config_at_startup
test_serve_limits_env_beats_config_file
test_serve_request_log_appends_one_line_per_request
test_serve_forwards_request_body_byte_for_byte
test_serve_stats_reports_ttft_and_tok_s
test_serve_stats_answers_without_a_slot_while_saturated
test_doctor_proxies_when_configured
test_e2e_usage_documents_flags_and_exit_codes
test_e2e_two_processes_exit_3
test_e2e_no_server_exits_2
test_e2e_require_server_exits_1
test_e2e_json_is_one_object
test_e2e_rejects_bad_profile
test_e2e_probes_pass_against_the_fake
test_e2e_probe_failure_exits_1
test_e2e_health_verdict
test_e2e_chat_probe_verdict
test_e2e_stream_probe_verdict
test_e2e_tools_probe_verdict
test_e2e_probe_payloads_turn_thinking_off
test_e2e_admission_probe_verdict
test_e2e_profiles_decide_which_probes_run
test_e2e_capability_skips_never_fail
test_e2e_rejects_bad_admission_tokens
test_e2e_health_names_an_unanswering_endpoint


# The extension suite lives beside the CLI suite and is optional on its own.
if [ -f "$ROOT/tests/run-bash.sh" ]; then
    if bash "$ROOT/tests/run-bash.sh" "$BIN" "$BASE_URL"; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        FAILED="$FAILED bash-extension-suite"
    fi
fi

# The Pi models.json suite needs neither the binary nor the fake upstream: it
# stubs the model list and runs in its own scratch directory, so it also runs on
# its own with `bash tests/pi-sync.sh`.
if [ -f "$ROOT/tests/pi-sync.sh" ]; then
    if bash "$ROOT/tests/pi-sync.sh"; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        FAILED="$FAILED pi-sync-suite"
    fi
fi

# The canary upgrade suite needs neither the binary nor a server: install.sh runs
# against stub tools in its own scratch directory, so it also runs on its own
# with `bash tests/install-canary.sh`.
if [ -f "$ROOT/tests/install-canary.sh" ]; then
    if bash "$ROOT/tests/install-canary.sh"; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        FAILED="$FAILED install-canary-suite"
    fi
fi

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
