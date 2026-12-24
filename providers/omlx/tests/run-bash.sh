#!/usr/bin/env bash
# Integration suite for the bash extension and the Pi models.json sync.
#
# Invoked by tests/run.sh with:  run-bash.sh <omlx-binary> <base-url>
# It reuses the fake upstream that run.sh already started.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN="${1:-$ROOT/target/release/omlx-client}"
BASE_URL="${2:-}"

TMP=$(mktemp -d) || exit 1
case "$TMP" in
    "$ROOT" | "$ROOT"/*)
        printf 'refusing to run: scratch dir %s is inside the repository\n' "$TMP" >&2
        exit 1
        ;;
esac
cleanup() {
    local pid
    # wait after kill so the shell reaps the fake itself: an unreaped child
    # prints a "Terminated" job-control notice into the suite output.
    for pid in $EMPTY_FAKE_PID $MODE_FAKE_PIDS; do
        [ -n "$pid" ] || continue
        kill "$pid" 2>/dev/null
        wait "$pid" 2>/dev/null
    done
    rm -rf "$TMP"
}
trap cleanup EXIT

PASS=0
FAIL=0
FAILED=""
EMPTY_FAKE_PID=""
MODE_FAKE_PIDS=""
MODE_FAKE_PORT=""
# The fake upstream's prefix, defined once.
PREFIX="/v1"

# ------------------------------------------------------ install isolation ---
# bash/install.sh reads and writes several paths that default under $HOME (the
# launchd agents directory, its logs, the request log, the client config) and
# restarts the live agent with launchctl. Every one of those paths points
# inside $TMP here and launchctl is a stub that only records its calls, so no
# install test can create or remove a file on the host or boot, bootstrap or
# kickstart the real agent.
HOME_REAL="$HOME"
LABEL="com.javitxy.omlx-client-serve"
PLIST_DIR="$TMP/launchd/LaunchAgents"
LOG_DIR="$TMP/logs"
REQUEST_LOG="$TMP/omlx-requests.jsonl"
CONFIG_DIR="$TMP/config/omlx"
CONFIG="$CONFIG_DIR/env.json"
SETTINGS_PATH="$TMP/none.json"
LAUNCHCTL_LOG="$TMP/launchctl.log"
STUB_DIR="$TMP/stub-bin"
mkdir -p "$PLIST_DIR" "$LOG_DIR" "$CONFIG_DIR" "$STUB_DIR" "$TMP/home-install"
# install.sh's canary starts `omlx-client serve` on a disposable port and waits
# for /healthz and /v1/models. That needs a resolvable config, so the isolated
# install script gets one that points at the fake upstream, never at the host
# config or the real model server on 8000.
cat >"$CONFIG" <<JSON
{
  "base_url": "$BASE_URL",
  "api_key": "testkey"
}
JSON
chmod 600 "$CONFIG"
cat >"$STUB_DIR/launchctl" <<'SH'
#!/usr/bin/env bash
# Records every launchctl call and never talks to launchd.
printf '%s\n' "$*" >>"${LAUNCHCTL_LOG:?}"
exit 0
SH
chmod +x "$STUB_DIR/launchctl"
: >"$LAUNCHCTL_LOG"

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

if [ -z "$BASE_URL" ]; then
    printf 'run-bash.sh: usage: run-bash.sh <binary> <base-url>\n' >&2
    exit 2
fi

test_bash_functions_defined() {
    if bash -c 'set -e
source "$1/bash/omlx.bash"
type omlx >/dev/null
type omlx-models >/dev/null
type omlx-chat >/dev/null
type omlx-sync >/dev/null
type omlx-health >/dev/null' _ "$ROOT" 2>"$TMP/err"; then
        pass "bash extension: functions are defined"
    else
        fail "bash extension: functions are defined" "$(cat "$TMP/err")"
    fi
}

test_bash_wrapper_uses_binary() {
    local out code
    out=$(env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" OMLX_BIN="$BIN" \
        bash -c 'source "$1/bash/omlx.bash"; omlx models' _ "$ROOT" 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "bash extension: omlx models delegates to the binary" "exit $code: $(cat "$TMP/err")"
    elif printf '%s' "$out" | grep -q 'fake-small'; then
        pass "bash extension: omlx models delegates to the binary"
    else
        fail "bash extension: omlx models delegates to the binary" "output: $out"
    fi
}

test_bash_health_ok() {
    local out code
    out=$(env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" OMLX_BIN="$BIN" \
        bash -c 'source "$1/bash/omlx.bash"; omlx-health' _ "$ROOT" 2>&1)
    code=$?
    if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -q 'reachable'; then
        pass "bash extension: omlx-health reports the server"
    else
        fail "bash extension: omlx-health reports the server" "exit $code: $out"
    fi
}

test_bash_sync_forwards_allow_empty() {
    local code
    if ! start_mode_fake nonchat; then
        fail "bash extension: omlx-sync forwards --allow-empty" "could not start the fake"
        return
    fi
    make_models_json
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash -c 'source "$1/bash/omlx.bash"; omlx-sync --allow-empty' _ "$ROOT" \
        >"$TMP/out" 2>"$TMP/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "bash extension: omlx-sync forwards --allow-empty" \
            "exit $code: $(cat "$TMP/err")"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["providers"]["omlx"]["models"] == [], data["providers"]["omlx"]["models"]' \
        "$TMP/pi/models.json" 2>"$TMP/assert.err"; then
        pass "bash extension: omlx-sync forwards --allow-empty"
    else
        fail "bash extension: omlx-sync forwards --allow-empty" "$(cat "$TMP/assert.err")"
    fi
}

make_models_json() {
    rm -rf "$TMP/pi"
    mkdir -p "$TMP/pi"
    cat >"$TMP/pi/models.json" <<'JSON'
{
  "providers": {
    "other-provider": {
      "name": "other-provider",
      "baseUrl": "https://example.invalid/v1",
      "api": "openai-completions",
      "models": [{"id": "some-model", "name": "Some Model"}]
    },
    "omlx": {
      "name": "oMLX (local)",
      "baseUrl": "http://127.0.0.1:9999/v1",
      "api": "openai-completions",
      "models": [{"id": "stale-model", "name": "stale"}]
    }
  },
  "review-risk": {"model": "other-provider/some-model"}
}
JSON
}

run_sync() {
    env OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" "$@"
}

test_sync_updates_provider() {
    local code
    make_models_json
    run_sync >"$TMP/sync.out" 2>"$TMP/sync.err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: rewrites the omlx provider only" "exit $code: $(cat "$TMP/sync.err")"
        return
    fi
    if python3 - "$TMP/pi/models.json" "$BASE_URL" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
providers = data["providers"]
ids = [m["id"] for m in providers["omlx"]["models"]]
assert ids == ["fake-small", "fake-vision"], ids
assert providers["omlx"]["baseUrl"] == sys.argv[2], providers["omlx"]["baseUrl"]
assert providers["omlx"]["api"] == "openai-completions"
assert "other-provider" in providers, "foreign provider dropped"
assert data["review-risk"]["model"] == "other-provider/some-model", "foreign keys dropped"
assert providers["omlx"]["models"][1]["input"] == ["text", "image"], "vision model input"
PY
    then
        pass "sync: rewrites the omlx provider only"
    else
        fail "sync: rewrites the omlx provider only" "$(cat "$TMP/pi/models.json")"
    fi
}

test_sync_is_idempotent() {
    local first second
    make_models_json
    run_sync >/dev/null 2>&1
    cp "$TMP/pi/models.json" "$TMP/pi/first.json"
    run_sync >/dev/null 2>&1
    first=$(shasum "$TMP/pi/first.json" | cut -d' ' -f1)
    second=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    if [ "$first" = "$second" ]; then
        pass "sync: second run is a no-op"
    else
        fail "sync: second run is a no-op" "file changed on second run"
    fi
}

test_sync_keeps_curated_names() {
    make_models_json
    python3 - "$TMP/pi/models.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["providers"]["omlx"]["models"] = [{"id": "fake-small", "name": "Mi nombre curado"}]
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY
    run_sync >/dev/null 2>&1
    if python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
models = {m["id"]: m for m in data["providers"]["omlx"]["models"]}
assert models["fake-small"]["name"] == "Mi nombre curado", models["fake-small"]' "$TMP/pi/models.json" 2>"$TMP/err"; then
        pass "sync: keeps curated names of surviving models"
    else
        fail "sync: keeps curated names of surviving models" "$(cat "$TMP/err")"
    fi
}

test_sync_reports_model_changes() {
    local out
    make_models_json
    out=$(run_sync 2>&1)
    if printf '%s' "$out" | grep -q 'added:.*fake-small' \
        && printf '%s' "$out" | grep -q 'added:.*fake-vision' \
        && printf '%s' "$out" | grep -q 'removed:.*stale-model'; then
        pass "sync: reports which models were added and removed"
    else
        fail "sync: reports which models were added and removed" "$out"
    fi
}

test_sync_creates_backup() {
    local count
    make_models_json
    run_sync >/dev/null 2>&1
    count=$(ls "$TMP"/pi/models.json.bak.* 2>/dev/null | wc -l | tr -d ' ')
    if [ "${count:-0}" -ge 1 ]; then
        pass "sync: keeps a backup of the previous file"
    else
        fail "sync: keeps a backup of the previous file" "no models.json.bak.* found"
    fi
}

test_sync_dry_run() {
    local before after
    make_models_json
    before=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    run_sync --dry-run >/dev/null 2>&1
    after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    if [ "$before" = "$after" ]; then
        pass "sync --dry-run: writes nothing"
    else
        fail "sync --dry-run: writes nothing" "file was modified"
    fi
}

test_sync_creates_missing_file() {
    local code
    rm -rf "$TMP/pi"
    mkdir -p "$TMP/pi"
    run_sync >/dev/null 2>"$TMP/sync.err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: creates models.json when missing" "exit $code: $(cat "$TMP/sync.err")"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
ids = [m["id"] for m in data["providers"]["omlx"]["models"]]
assert ids == ["fake-small", "fake-vision"], ids' "$TMP/pi/models.json" 2>"$TMP/sync.err"; then
        pass "sync: creates models.json when missing"
    else
        fail "sync: creates models.json when missing" "$(cat "$TMP/sync.err")"
    fi
}

test_sync_stderr_is_clean() {
    local code
    make_models_json
    run_sync >/dev/null 2>"$TMP/stderr.log"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: a successful run is silent on stderr" "exit $code: $(cat "$TMP/stderr.log")"
    elif [ -s "$TMP/stderr.log" ]; then
        fail "sync: a successful run is silent on stderr" "stderr: $(cat "$TMP/stderr.log")"
    else
        pass "sync: a successful run is silent on stderr"
    fi
}

test_sync_preserves_unknown_fields() {
    make_models_json
    python3 - "$TMP/pi/models.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["providers"]["omlx"]["timeoutMs"] = 30000
data["providers"]["omlx"]["models"] = [
    {"id": "fake-small", "name": "small", "extraTuning": {"kv": 4}}
]
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY
    run_sync >/dev/null 2>&1
    if python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
block = data["providers"]["omlx"]
assert block["timeoutMs"] == 30000, block
models = {m["id"]: m for m in block["models"]}
assert models["fake-small"]["extraTuning"] == {"kv": 4}, models["fake-small"]' "$TMP/pi/models.json" 2>"$TMP/err"; then
        pass "sync: unknown provider and model fields survive"
    else
        fail "sync: unknown provider and model fields survive" "$(cat "$TMP/err")"
    fi
}

start_empty_fake() {
    EMPTY_PORT=$(python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()')
    OMLX_FAKE_MODELS_MODE=empty python3 "$ROOT/tests/fake_omlx.py" "$EMPTY_PORT" >/dev/null 2>&1 &
    EMPTY_FAKE_PID=$!
    local i=0
    while [ "$i" -lt 100 ]; do
        if curl -s -o /dev/null -m 1 -H "Authorization: Bearer testkey" \
            "http://127.0.0.1:$EMPTY_PORT$PREFIX/models"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

# Starts a fake upstream serving one OMLX_FAKE_MODELS_MODE list and records its
# port in MODE_FAKE_PORT. The pid is added to MODE_FAKE_PIDS so cleanup kills it.
start_mode_fake() {
    MODE_FAKE_PORT=$(python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()')
    OMLX_FAKE_MODELS_MODE="$1" python3 "$ROOT/tests/fake_omlx.py" "$MODE_FAKE_PORT" >/dev/null 2>&1 &
    MODE_FAKE_PIDS="$MODE_FAKE_PIDS $!"
    local i=0
    while [ "$i" -lt 100 ]; do
        if curl -s -o /dev/null -m 1 -H "Authorization: Bearer testkey" \
            "http://127.0.0.1:$MODE_FAKE_PORT$PREFIX/models"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.05
    done
    return 1
}

test_sync_temp_cleanup_observed() {
    local shimdir="$TMP/shim" logfile="$TMP/mktemp.log" leftovers=0 path
    mkdir -p "$shimdir"
    cat >"$shimdir/mktemp" <<'SH'
#!/usr/bin/env bash
created=$(/usr/bin/mktemp "$@")
printf '%s\n' "$created" >>"$MKTEMP_LOG"
printf '%s\n' "$created"
SH
    chmod +x "$shimdir/mktemp"
    : >"$logfile"
    make_models_json

    env PATH="$shimdir:$PATH" MKTEMP_LOG="$logfile" OMLX_BASE_URL="$BASE_URL" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >/dev/null 2>&1

    env PATH="$shimdir:$PATH" MKTEMP_LOG="$logfile" OMLX_BASE_URL="http://127.0.0.1:1$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >/dev/null 2>&1

    if [ ! -s "$logfile" ]; then
        fail "sync: removes its scratch file on success and on failure" \
            "the mktemp shim never ran, the test proves nothing"
        return
    fi
    while read -r path; do
        if [ -n "$path" ] && [ -e "$path" ]; then
            leftovers=$((leftovers + 1))
        fi
    done <"$logfile"
    if [ "$leftovers" -eq 0 ]; then
        pass "sync: removes its scratch file on success and on failure"
    else
        fail "sync: removes its scratch file on success and on failure" \
            "$leftovers leftover(s): $(cat "$logfile")"
    fi
}

test_sync_rejected_target_is_untouched() {
    local before after code backups
    rm -rf "$TMP/pi"
    mkdir -p "$TMP/pi"
    printf '{ not json at all' >"$TMP/pi/models.json"
    before=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    run_sync >/dev/null 2>"$TMP/err"
    code=$?
    after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    backups=$(ls "$TMP"/pi/models.json.bak.* 2>/dev/null | wc -l | tr -d ' ')
    if [ "$code" -eq 0 ]; then
        fail "sync: refuses a target that is not JSON, and leaves it alone" "exited 0"
    elif [ "$before" != "$after" ]; then
        fail "sync: refuses a target that is not JSON, and leaves it alone" "target was modified"
    elif [ "${backups:-0}" -ne 0 ]; then
        fail "sync: refuses a target that is not JSON, and leaves it alone" "$backups backup(s) created"
    elif ! grep -q 'sync-models:' "$TMP/err"; then
        fail "sync: refuses a target that is not JSON, and leaves it alone" "no clear message: $(cat "$TMP/err")"
    else
        pass "sync: refuses a target that is not JSON, and leaves it alone"
    fi
}

test_sync_second_run_no_backup_churn() {
    local count hash_after
    make_models_json
    run_sync >/dev/null 2>&1
    run_sync >/dev/null 2>&1
    count=$(ls "$TMP"/pi/models.json.bak.* 2>/dev/null | wc -l | tr -d ' ')
    hash_after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    if [ "${count:-0}" -eq 1 ]; then
        pass "sync: a no-op run does not create another backup"
    else
        fail "sync: a no-op run does not create another backup" "$count backups"
    fi
    if [ -n "$hash_after" ]; then
        pass "sync: no-op run leaves the file readable"
    else
        fail "sync: no-op run leaves the file readable" "unreadable"
    fi
}

test_sync_empty_discovery_refuses() {
    local before after code
    if ! start_empty_fake; then
        fail "sync: refuses to empty the model list when discovery is empty" "could not start the empty fake"
        return
    fi
    make_models_json
    before=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    env OMLX_BASE_URL="http://127.0.0.1:$EMPTY_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >/dev/null 2>"$TMP/err"
    code=$?
    after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    kill "$EMPTY_FAKE_PID" 2>/dev/null
    wait "$EMPTY_FAKE_PID" 2>/dev/null
    EMPTY_FAKE_PID=""
    if [ "$code" -eq 0 ]; then
        fail "sync: refuses to empty the model list when discovery is empty" "exited 0"
    elif [ "$before" != "$after" ]; then
        fail "sync: refuses to empty the model list when discovery is empty" "models were wiped"
    elif ! grep -qi 'no models' "$TMP/err"; then
        fail "sync: refuses to empty the model list when discovery is empty" "message: $(cat "$TMP/err")"
    else
        pass "sync: refuses to empty the model list when discovery is empty"
    fi
}

test_sync_skips_non_chat_models() {
    local code
    if ! start_mode_fake mixed; then
        fail "sync: mirrors only chat-capable models and names the skipped ones" "could not start the fake"
        return
    fi
    make_models_json
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >"$TMP/out" 2>"$TMP/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: mirrors only chat-capable models and names the skipped ones" \
            "exit $code: $(cat "$TMP/err")"
        return
    fi
    if ! python3 -c 'import json,sys
models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["omlx"]["models"]
ids = [m["id"] for m in models]
assert ids == ["fake-small", "fake-vision", "fake-untyped"], ids
by_id = {m["id"]: m for m in models}
assert by_id["fake-vision"]["input"] == ["text", "image"], by_id["fake-vision"]
assert by_id["fake-small"]["input"] == ["text"], by_id["fake-small"]
assert by_id["fake-untyped"]["contextWindow"] == 4096, by_id["fake-untyped"]' \
        "$TMP/pi/models.json" 2>"$TMP/assert.err"; then
        fail "sync: mirrors only chat-capable models and names the skipped ones" \
            "$(cat "$TMP/assert.err"): $(cat "$TMP/pi/models.json")"
        return
    fi
    if ! grep -q 'skipped non-chat models:.*fake-tts (audio_tts)' "$TMP/out"; then
        fail "sync: mirrors only chat-capable models and names the skipped ones" \
            "stdout does not name the skipped model: $(cat "$TMP/out")"
    elif [ -s "$TMP/err" ]; then
        fail "sync: mirrors only chat-capable models and names the skipped ones" \
            "stderr: $(cat "$TMP/err")"
    else
        pass "sync: mirrors only chat-capable models and names the skipped ones"
    fi
}

test_sync_classifies_model_types() {
    local code
    if ! start_mode_fake types; then
        fail "sync: classifies every model_type case the same way" "could not start the fake"
        return
    fi
    make_models_json
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >"$TMP/out" 2>"$TMP/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: classifies every model_type case the same way" \
            "exit $code: $(cat "$TMP/err")"
        return
    fi
    if python3 - "$TMP/pi/models.json" "$TMP/out" <<'PY'
import json, sys

models = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["omlx"]["models"]
out = open(sys.argv[2], encoding="utf-8").read()
by_id = {model["id"]: model for model in models}

# Case-insensitive and whitespace-stripped llm/vlm are chat-capable.
vision = ["m-vlm-upper", "m-vlm-plain", "m-vlm-spaced"]
text_only = [
    "m-llm-upper", "m-llm-padded", "m-llm-plain",
    # A type that carries no information is kept: it cannot be classified.
    "m-emptytype", "m-blankspace", "m-nulltype", "m-numbertype", "m-notype",
]
excluded = ["m-tts-plain", "m-tts-mixed", "m-embedding"]
expected = set(vision) | set(text_only)
assert set(by_id) == expected, sorted(set(by_id) ^ expected)
for identifier in vision:
    assert by_id[identifier]["input"] == ["text", "image"], (identifier, by_id[identifier])
for identifier in text_only:
    assert by_id[identifier]["input"] == ["text"], (identifier, by_id[identifier])

skipped = [line for line in out.splitlines() if line.startswith("sync-models: skipped non-chat models:")]
assert len(skipped) == 1, out
line = skipped[0]
for identifier in excluded:
    assert identifier in line, (identifier, line)
for identifier in expected:
    assert identifier not in line, (identifier, line)
assert "audio_tts" in line and "embedding" in line, line
PY
    then
        pass "sync: classifies every model_type case the same way"
    else
        fail "sync: classifies every model_type case the same way" \
            "$(cat "$TMP/out"): $(cat "$TMP/pi/models.json")"
    fi
}

test_sync_skipped_removal_reported_once() {
    local code occurrences
    if ! start_mode_fake mixed; then
        fail "sync: a skipped model previously exported is reported once, as removed" \
            "could not start the fake"
        return
    fi
    make_models_json
    python3 - "$TMP/pi/models.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["providers"]["omlx"]["models"] = [
    {"id": "fake-tts", "name": "tts that used to be exported"},
    {"id": "stale-model", "name": "stale"},
]
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)
PY
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >"$TMP/out" 2>"$TMP/err"
    code=$?
    occurrences=$(grep -o 'fake-tts' "$TMP/out" | wc -l | tr -d ' ')
    if [ "$code" -ne 0 ]; then
        fail "sync: a skipped model previously exported is reported once, as removed" \
            "exit $code: $(cat "$TMP/err")"
    elif ! grep -q 'skipped non-chat models:.*fake-tts (audio_tts)' "$TMP/out"; then
        fail "sync: a skipped model previously exported is reported once, as removed" \
            "stdout does not name the skipped model: $(cat "$TMP/out")"
    elif ! grep -q 'removed:.*fake-tts' "$TMP/out"; then
        fail "sync: a skipped model previously exported is reported once, as removed" \
            "no removed line naming it: $(cat "$TMP/out")"
    elif [ "$occurrences" -ne 2 ]; then
        fail "sync: a skipped model previously exported is reported once, as removed" \
            "reported $occurrences time(s): $(cat "$TMP/out")"
    else
        pass "sync: a skipped model previously exported is reported once, as removed"
    fi
}

test_sync_all_non_chat_refuses() {
    local before after code
    if ! start_mode_fake nonchat; then
        fail "sync: refuses a discovery where every model is non-chat" "could not start the fake"
        return
    fi
    make_models_json
    before=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" >/dev/null 2>"$TMP/err"
    code=$?
    after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    if [ "$code" -eq 0 ]; then
        fail "sync: refuses a discovery where every model is non-chat" "exited 0"
    elif [ "$before" != "$after" ]; then
        fail "sync: refuses a discovery where every model is non-chat" "models were rewritten"
    elif ! grep -qi 'non-chat' "$TMP/err"; then
        fail "sync: refuses a discovery where every model is non-chat" \
            "message: $(cat "$TMP/err")"
    else
        pass "sync: refuses a discovery where every model is non-chat"
    fi
}

test_sync_allow_empty_forwarded() {
    local code
    if ! start_mode_fake nonchat; then
        fail "sync --allow-empty: writes the empty list on an all-non-chat discovery" \
            "could not start the fake"
        return
    fi
    make_models_json
    env OMLX_BASE_URL="http://127.0.0.1:$MODE_FAKE_PORT$PREFIX" OMLX_API_KEY="testkey" \
        OMLX_PI_MODELS_PATH="$TMP/pi/models.json" OMLX_BIN="$BIN" \
        bash "$ROOT/integrations/pi/sync-models.sh" --allow-empty \
        >"$TMP/out" 2>"$TMP/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync --allow-empty: writes the empty list on an all-non-chat discovery" \
            "exit $code: $(cat "$TMP/err")"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["providers"]["omlx"]["models"] == [], data["providers"]["omlx"]["models"]
assert "other-provider" in data["providers"], "foreign provider dropped"' \
        "$TMP/pi/models.json" 2>"$TMP/assert.err"; then
        if [ -s "$TMP/err" ]; then
            fail "sync --allow-empty: writes the empty list on an all-non-chat discovery" \
                "stderr: $(cat "$TMP/err")"
        else
            pass "sync --allow-empty: writes the empty list on an all-non-chat discovery"
        fi
    else
        fail "sync --allow-empty: writes the empty list on an all-non-chat discovery" \
            "$(cat "$TMP/assert.err")"
    fi
}

test_sync_help_documents_flags() {
    local code out
    out=$(bash "$ROOT/integrations/pi/sync-models.sh" --help 2>"$TMP/err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync --help: documents --dry-run and --allow-empty" "exit $code: $(cat "$TMP/err")"
    elif ! printf '%s' "$out" | grep -q -- '--dry-run'; then
        fail "sync --help: documents --dry-run and --allow-empty" "output: $out"
    elif ! printf '%s' "$out" | grep -q -- '--allow-empty'; then
        fail "sync --help: documents --dry-run and --allow-empty" "output: $out"
    else
        pass "sync --help: documents --dry-run and --allow-empty"
    fi
}

test_sync_preserves_file_mode() {
    local mode
    make_models_json
    chmod 644 "$TMP/pi/models.json"
    run_sync >/dev/null 2>&1
    mode=$(stat -f '%Lp' "$TMP/pi/models.json" 2>/dev/null || stat -c '%a' "$TMP/pi/models.json")
    if [ "$mode" = "644" ]; then
        pass "sync: keeps the file mode"
    else
        fail "sync: keeps the file mode" "mode is $mode"
    fi
}

test_sync_writes_through_symlink() {
    make_models_json
    mv "$TMP/pi/models.json" "$TMP/pi/real-models.json"
    ln -s "$TMP/pi/real-models.json" "$TMP/pi/models.json"
    run_sync >/dev/null 2>&1
    if [ -L "$TMP/pi/models.json" ] &&
        python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
ids = [m["id"] for m in data["providers"]["omlx"]["models"]]
assert ids == ["fake-small", "fake-vision"], ids' "$TMP/pi/real-models.json" 2>"$TMP/err"; then
        pass "sync: writes through a symlinked target, keeping the link"
    else
        fail "sync: writes through a symlinked target, keeping the link" "$(cat "$TMP/err")"
    fi
}

test_sync_backup_names_are_unique() {
    local count
    make_models_json
    run_sync >/dev/null 2>&1
    python3 -c 'import json,sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["providers"]["omlx"]["models"][0]["name"] = "changed once"
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)' "$TMP/pi/models.json"
    run_sync >/dev/null 2>&1
    python3 -c 'import json,sys
path = sys.argv[1]
data = json.load(open(path, encoding="utf-8"))
data["providers"]["omlx"]["models"][0]["name"] = "changed twice"
json.dump(data, open(path, "w", encoding="utf-8"), indent=2)' "$TMP/pi/models.json"
    run_sync >/dev/null 2>&1
    count=$(ls "$TMP"/pi/models.json.bak.* 2>/dev/null | wc -l | tr -d ' ')
    if [ "${count:-0}" -ge 3 ]; then
        pass "sync: every change gets its own backup"
    else
        fail "sync: every change gets its own backup" "$count backup(s) for 3 changes"
    fi
}

test_sync_backup_failure_is_clean() {
    local code before after
    make_models_json
    before=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    chmod 555 "$TMP/pi"
    run_sync >/dev/null 2>"$TMP/err"
    code=$?
    chmod 755 "$TMP/pi"
    after=$(shasum "$TMP/pi/models.json" | cut -d' ' -f1)
    if [ "$code" -eq 0 ]; then
        fail "sync: a failed backup aborts cleanly and keeps the data" "exited 0 without a backup"
    elif [ "$before" != "$after" ]; then
        fail "sync: a failed backup aborts cleanly and keeps the data" "target was modified"
    elif grep -q 'Traceback' "$TMP/err"; then
        fail "sync: a failed backup aborts cleanly and keeps the data" "raw traceback: $(cat "$TMP/err")"
    elif ! grep -q 'sync-models:' "$TMP/err"; then
        fail "sync: a failed backup aborts cleanly and keeps the data" "message: $(cat "$TMP/err")"
    else
        pass "sync: a failed backup aborts cleanly and keeps the data"
    fi
}

test_sync_unknown_argument() {
    local code
    make_models_json
    run_sync --nope >/dev/null 2>&1
    code=$?
    if [ "$code" -eq 2 ]; then
        pass "sync: unknown argument exits 2"
    else
        fail "sync: unknown argument exits 2" "exit $code"
    fi
}

# Every path bash/install.sh reads or writes that defaults under $HOME is
# redirected inside $TMP, and launchctl resolves to the recording stub first on
# PATH. $1 is the Gentle dir to expose, remaining arguments go to install.sh.
install_script() {
    local gentle="$1"
    shift
    env PATH="$STUB_DIR:$PATH" \
        HOME="$TMP/home-install" \
        OMLX_INSTALL_PREFIX="$TMP/bin" \
        OMLX_RC_FILE="$TMP/rc" \
        OMLX_GENTLE_DIR="$gentle" \
        OMLX_BIN="$BIN" \
        OMLX_CONFIG="$CONFIG" \
        OMLX_CONFIG_DIR="$CONFIG_DIR" \
        OMLX_SETTINGS_PATH="$SETTINGS_PATH" \
        OMLX_PLIST_DIR="$PLIST_DIR" \
        OMLX_LOG_DIR="$LOG_DIR" \
        OMLX_REQUEST_LOG="$REQUEST_LOG" \
        LAUNCHCTL_LOG="$LAUNCHCTL_LOG" \
        bash "$ROOT/bash/install.sh" --no-build "$@"
}

# Lists one directory's entries on one line, or <empty>. Never writes.
dir_listing() {
    local dir="$1" entry out=""
    if [ -d "$dir" ]; then
        for entry in "$dir"/*; do
            [ -e "$entry" ] || continue
            out="$out$(basename "$entry") "
        done
    fi
    printf '%s\n' "${out:-<empty>}"
}

# Read-only fingerprint of everything on the host the installer could touch:
# the real plist, config, request log and agent logs, the launchd agents
# directory listing, and the loaded job. Nothing here writes.
host_snapshot() {
    local path
    for path in \
        "$HOME_REAL/Library/LaunchAgents/$LABEL.plist" \
        "$HOME_REAL/omlx-requests.jsonl" \
        "$HOME_REAL/ai_suite/configs/omlx/env.json" \
        "$HOME_REAL/Library/Logs/omlx-client-serve.log" \
        "$HOME_REAL/Library/Logs/omlx-client-serve.err.log"; do
        if [ -e "$path" ]; then
            printf '%s present %s\n' "$path" \
                "$(stat -f '%m %z' "$path" 2>/dev/null || stat -c '%Y %s' "$path")"
        else
            printf '%s absent\n' "$path"
        fi
    done
    printf 'launchagents: %s\n' "$(dir_listing "$HOME_REAL/Library/LaunchAgents")"
    printf 'configs: %s\n' "$(dir_listing "$HOME_REAL/ai_suite/configs/omlx")"
    launchctl list 2>/dev/null | grep -F "$LABEL" || printf 'job: not-loaded\n'
}

run_install() {
    # A Gentle dir that never exists: these tests prove the binary and the rc
    # wiring without installing the subagent.
    install_script "$TMP/no-gentle-install" "$@"
}

make_gentle_dir() {
    rm -rf "$TMP/gentle"
    mkdir -p "$TMP/gentle/agent/agents"
    cat >"$TMP/gentle/agent/models.json" <<'JSON'
{
  "providers": {
    "omlx": {
      "baseUrl": "http://127.0.0.1:8000/v1",
      "api": "openai-completions",
      "models": [{"id": "fake-model", "name": "fake"}]
    }
  },
  "other-agent": {"model": "omlx/fake-model"}
}
JSON
}

run_gentle_install() {
    install_script "$TMP/gentle" "$@"
}

test_install_adds_doc_subagent() {
    make_gentle_dir
    if ! run_gentle_install >"$TMP/gi.txt" 2>&1; then
        fail "install: installs the doc subagent and routes it" "$(cat "$TMP/gi.txt")"
        return
    fi
    if [ ! -f "$TMP/gentle/agent/agents/omlx-docs.md" ]; then
        fail "install: installs the doc subagent and routes it" "agent file missing"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
entry = data.get("omlx-docs")
assert entry, "no routing entry"
assert entry["model"] == "omlx/fake-model", entry
assert entry["thinking"] == "low", entry
assert data["providers"]["omlx"]["models"][0]["id"] == "fake-model", "providers damaged"
assert data["other-agent"]["model"] == "omlx/fake-model", "other agents damaged"' "$TMP/gentle/agent/models.json" 2>"$TMP/err"; then
        pass "install: installs the doc subagent and routes it"
    else
        fail "install: installs the doc subagent and routes it" "$(cat "$TMP/err")"
    fi
}

test_install_subagent_is_idempotent() {
    local first second
    make_gentle_dir
    run_gentle_install >/dev/null 2>&1
    first=$(shasum "$TMP/gentle/agent/models.json" | cut -d' ' -f1)
    run_gentle_install >/dev/null 2>&1
    second=$(shasum "$TMP/gentle/agent/models.json" | cut -d' ' -f1)
    if [ "$first" = "$second" ]; then
        pass "install: a second run does not duplicate the subagent routing"
    else
        fail "install: a second run does not duplicate the subagent routing" "models.json changed"
    fi
}

test_uninstall_removes_subagent() {
    make_gentle_dir
    run_gentle_install >/dev/null 2>&1
    run_gentle_install --uninstall >/dev/null 2>&1
    if [ -f "$TMP/gentle/agent/agents/omlx-docs.md" ]; then
        fail "install --uninstall: removes the subagent and its routing" "agent file still there"
    elif python3 -c 'import json,sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert "omlx-docs" not in data, data.get("omlx-docs")
assert "providers" in data, "providers removed"
assert data["other-agent"]["model"] == "omlx/fake-model", "unrelated routing removed"' "$TMP/gentle/agent/models.json" 2>"$TMP/err"; then
        pass "install --uninstall: removes the subagent and its routing"
    else
        fail "install --uninstall: removes the subagent and its routing" "$(cat "$TMP/err")"
    fi
}

test_install_skips_missing_gentle() {
    rm -rf "$TMP/no-gentle"
    if install_script "$TMP/no-gentle" >"$TMP/ng.txt" 2>&1; then
        if grep -q 'skipped the omlx-docs subagent' "$TMP/ng.txt"; then
            pass "install: no Gentle install means the subagent is skipped, not invented"
        else
            fail "install: no Gentle install means the subagent is skipped, not invented" "$(cat "$TMP/ng.txt")"
        fi
    else
        fail "install: no Gentle install means the subagent is skipped, not invented" "install failed"
    fi
}

test_install_puts_binary_on_prefix() {
    if ! run_install >"$TMP/install.txt" 2>&1; then
        fail "install: copies the binary and wires the shell" "$(cat "$TMP/install.txt")"
        return
    fi
    if [ -x "$TMP/bin/omlx-client" ]; then
        pass "install: copies the binary and wires the shell"
    else
        fail "install: copies the binary and wires the shell" "$(ls -la "$TMP/bin" 2>/dev/null)"
    fi
}

test_install_is_idempotent() {
    local blocks
    run_install >/dev/null 2>&1
    run_install >/dev/null 2>&1
    blocks=$(grep -c '>>> omlx-client >>>' "$TMP/rc" 2>/dev/null || echo 0)
    if [ "${blocks:-0}" -eq 1 ]; then
        pass "install: a second run adds no duplicate rc block"
    else
        fail "install: a second run adds no duplicate rc block" "$blocks blocks"
    fi
}

test_install_dry_run_writes_nothing() {
    rm -rf "$TMP/bin" "$TMP/rc"
    run_install --dry-run >"$TMP/install-dry.txt" 2>&1
    if [ ! -e "$TMP/bin/omlx-client" ] && [ ! -e "$TMP/rc" ]; then
        pass "install --dry-run: writes nothing"
    else
        fail "install --dry-run: writes nothing" "$(cat "$TMP/install-dry.txt")"
    fi
}

test_uninstall_removes_both() {
    run_install >/dev/null 2>&1
    run_install --uninstall >/dev/null 2>&1
    if [ ! -e "$TMP/bin/omlx-client" ] && ! grep -q '>>> omlx-client >>>' "$TMP/rc" 2>/dev/null; then
        pass "install --uninstall: removes binary and rc block"
    else
        fail "install --uninstall: removes binary and rc block" "state: $(ls "$TMP/bin" 2>/dev/null)"
    fi
}

test_install_launchd_is_isolated() {
    local before after real_plist calls
    real_plist="$HOME_REAL/Library/LaunchAgents/$LABEL.plist"
    make_gentle_dir
    : >"$LAUNCHCTL_LOG"
    before=$(host_snapshot)

    if ! run_gentle_install >"$TMP/iso-install.txt" 2>&1; then
        fail "install: launchd and the HOME-defaulting paths stay inside the scratch dir" \
            "install failed: $(cat "$TMP/iso-install.txt")"
        return
    fi
    # A plain install manages no agent (the isolated plist dir is empty), so it
    # must not call launchctl at all.
    if [ -s "$LAUNCHCTL_LOG" ]; then
        fail "install: launchd and the HOME-defaulting paths stay inside the scratch dir" \
            "a plain install called launchctl: $(cat "$LAUNCHCTL_LOG")"
        return
    fi

    run_gentle_install --uninstall >"$TMP/iso-uninstall.txt" 2>&1
    after=$(host_snapshot)
    calls=$(cat "$LAUNCHCTL_LOG")
    if [ "$before" != "$after" ]; then
        fail "install: launchd and the HOME-defaulting paths stay inside the scratch dir" \
            "host state changed; before=[$before] after=[$after]"
    elif ! grep -qF "bootout gui/$UID/$LABEL" "$LAUNCHCTL_LOG"; then
        fail "install: launchd and the HOME-defaulting paths stay inside the scratch dir" \
            "the stub launchctl recorded no bootout of $LABEL: [$calls]"
    elif grep -qF "$real_plist" "$LAUNCHCTL_LOG" ||
        grep -qF "$HOME_REAL" "$LAUNCHCTL_LOG" ||
        grep -qF 'Library/LaunchAgents' "$LAUNCHCTL_LOG";
    then
        fail "install: launchd and the HOME-defaulting paths stay inside the scratch dir" \
            "the stub launchctl saw a real path: [$calls]"
    else
        pass "install: launchd and the HOME-defaulting paths stay inside the scratch dir"
    fi
}

# ------------------------------------------------- init-config per-model (T3) ---

# A stub `omlx-client` answering `models --json` with $1, so init-config.sh's
# detection runs without a real server.
init_config_models_stub() {
    printf '#!/usr/bin/env bash\ncat <<%s\n%s\n%s\n' "'JSON'" "$1" "JSON" >"$TMP/stub-bin/omlx-models-stub"
    chmod +x "$TMP/stub-bin/omlx-models-stub"
}

test_init_config_templates_per_model_limits() {
    local dir="$TMP/init-permodel" mode code
    rm -rf "$dir"
    init_config_models_stub '[{"id": "qwen4"}, {"id": "Qwen3-Reranker-0.6B"}, {"id": "Qwen3-Embedding-0.6B-4bit-DWQ"}]'
    printf '{"server": {"host": "127.0.0.1", "port": 8000}, "scheduler": {"max_concurrent_requests": 6}}' >"$TMP/settings-permodel.json"
    env OMLX_CONFIG_DIR="$dir" OMLX_BIN="$TMP/stub-bin/omlx-models-stub" \
        OMLX_SETTINGS_PATH="$TMP/settings-permodel.json" \
        bash "$ROOT/bash/init-config.sh" >"$TMP/init-permodel.txt" 2>&1
    code=$?
    mode=$(stat -f '%Lp' "$dir/env.json" 2>/dev/null || stat -c '%a' "$dir/env.json" 2>/dev/null)
    if [ "$code" -ne 0 ] || [ ! -f "$dir/env.json" ] || [ "$mode" != "600" ]; then
        fail "init-config: templates the per-model limits block" "exit $code mode $mode: $(cat "$TMP/init-permodel.txt")"
        return
    fi
    if python3 - "$dir/env.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
limits = data.get("limits") or {}
models = limits.get("models") or {}
assert limits.get("max_concurrent") == 6, limits
assert set(models) == {"Qwen3-Reranker-0.6B", "Qwen3-Embedding-0.6B-4bit-DWQ"}, models
for entry in models.values():
    assert entry == {"max_concurrent": 2, "max_requests_per_minute": 120}, entry
assert "qwen4" not in models, models
PY
    then
        pass "init-config: templates the per-model limits block"
    else
        fail "init-config: templates the per-model limits block" "$(cat "$dir/env.json")"
    fi
}

test_init_config_without_dedicated_models_keeps_shape() {
    local dir="$TMP/init-nodedicated"
    rm -rf "$dir"
    init_config_models_stub '[{"id": "qwen4"}]'
    printf '{"server": {"host": "127.0.0.1", "port": 8000}}' >"$TMP/settings-nodedicated.json"
    env OMLX_CONFIG_DIR="$dir" OMLX_BIN="$TMP/stub-bin/omlx-models-stub" \
        OMLX_SETTINGS_PATH="$TMP/settings-nodedicated.json" \
        bash "$ROOT/bash/init-config.sh" >"$TMP/init-nodedicated.txt" 2>&1
    if python3 - "$dir/env.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert "limits" not in data, data
assert data.get("model") == "qwen4", data
PY
    then
        pass "init-config: no dedicated models means no limits block (today's shape)"
    else
        fail "init-config: no dedicated models means no limits block (today's shape)" \
            "$(cat "$dir/env.json" 2>/dev/null) $(cat "$TMP/init-nodedicated.txt")"
    fi
}

test_init_config_limits_gate_independently() {
    local dir_a="$TMP/init-gate-a" dir_b="$TMP/init-gate-b"
    rm -rf "$dir_a" "$dir_b"
    # Dedicated models with no scheduler: models set, max_concurrent absent.
    init_config_models_stub '[{"id": "Qwen3-Reranker-0.6B"}]'
    printf '{"server": {"host": "127.0.0.1", "port": 8000}}' >"$TMP/settings-gate-a.json"
    env OMLX_CONFIG_DIR="$dir_a" OMLX_BIN="$TMP/stub-bin/omlx-models-stub" \
        OMLX_SETTINGS_PATH="$TMP/settings-gate-a.json" \
        bash "$ROOT/bash/init-config.sh" >/dev/null 2>&1
    # Scheduler concurrency with no dedicated models: max_concurrent set, models absent.
    init_config_models_stub '[{"id": "qwen4"}]'
    printf '{"server": {"host": "127.0.0.1", "port": 8000}, "scheduler": {"max_concurrent_requests": 6}}' >"$TMP/settings-gate-b.json"
    env OMLX_CONFIG_DIR="$dir_b" OMLX_BIN="$TMP/stub-bin/omlx-models-stub" \
        OMLX_SETTINGS_PATH="$TMP/settings-gate-b.json" \
        bash "$ROOT/bash/init-config.sh" >/dev/null 2>&1
    if python3 - "$dir_a/env.json" "$dir_b/env.json" <<'PY'
import json, sys
a = json.load(open(sys.argv[1], encoding="utf-8")).get("limits") or {}
b = json.load(open(sys.argv[2], encoding="utf-8")).get("limits") or {}
assert "models" in a and "max_concurrent" not in a, a
assert "max_concurrent" in b and b["max_concurrent"] == 6 and "models" not in b, b
PY
    then
        pass "init-config: the two limits sub-keys gate independently"
    else
        fail "init-config: the two limits sub-keys gate independently" \
            "a=$(cat "$dir_a/env.json" 2>/dev/null) b=$(cat "$dir_b/env.json" 2>/dev/null)"
    fi
}

test_install_puts_binary_on_prefix
test_install_adds_doc_subagent
test_install_subagent_is_idempotent
test_uninstall_removes_subagent
test_install_skips_missing_gentle
test_install_is_idempotent
test_install_dry_run_writes_nothing
test_uninstall_removes_both
test_install_launchd_is_isolated
test_init_config_templates_per_model_limits
test_init_config_without_dedicated_models_keeps_shape
test_init_config_limits_gate_independently
test_bash_functions_defined
test_bash_wrapper_uses_binary
test_bash_health_ok
test_bash_sync_forwards_allow_empty
test_sync_updates_provider
test_sync_is_idempotent
test_sync_keeps_curated_names
test_sync_creates_backup
test_sync_reports_model_changes
test_sync_dry_run
test_sync_creates_missing_file
test_sync_stderr_is_clean
test_sync_preserves_unknown_fields
test_sync_unknown_argument
test_sync_temp_cleanup_observed
test_sync_rejected_target_is_untouched
test_sync_second_run_no_backup_churn
test_sync_empty_discovery_refuses
test_sync_skips_non_chat_models
test_sync_classifies_model_types
test_sync_skipped_removal_reported_once
test_sync_all_non_chat_refuses
test_sync_allow_empty_forwarded
test_sync_help_documents_flags
test_sync_preserves_file_mode
test_sync_writes_through_symlink
test_sync_backup_names_are_unique
test_sync_backup_failure_is_clean

printf '%d passed, %d failed (bash extension suite)\n' "$PASS" "$FAIL"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
