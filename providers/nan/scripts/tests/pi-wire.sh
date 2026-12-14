#!/usr/bin/env bash
# Deterministic suite for the Pi wiring step of install-gentle-shell.sh:
# --wire-pi, --unwire-pi, --pi-only and the --dry-run of each.
#
# What makes it deterministic: no relay, no launchd, no network and no sleep.
# The wiring is the only thing under test, and it is reachable without an
# install through --pi-only, which skips the build, the binary, the gates
# artifact and the launchd job. Every file the step can touch lives under one
# scratch directory created by `mktemp -d`; HOME and NAN_PI_MODELS_PATH point
# inside it, so no run can reach ~/.gentle-shell/agent/models.json. The fixture
# carries a `!command` key lookup, never a credential: the point of these tests
# is that the block's other values survive, not what one of them contains.
#
# Usage: bash scripts/tests/pi-wire.sh
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
INSTALLER="$ROOT/scripts/install-gentle-shell.sh"

TMP=$(mktemp -d) || exit 1
case "$TMP" in
    "$ROOT" | "$ROOT"/*)
        printf 'refusing to run: scratch dir %s is inside the repository\n' "$TMP" >&2
        exit 1
        ;;
esac
cleanup() {
    rm -rf -- "$TMP"
}
trap cleanup EXIT

# The Python helpers are run through the installer, never imported; this only
# guarantees no __pycache__ is written next to the scratch fixtures.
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

# The relay URL this installer serves, and the value the fixture starts with:
# what a user who installed the relay but never ran --wire-pi still has.
RELAY="http://127.0.0.1:8083/v1"
PREVIOUS="https://api.nan.builders/v1"
OTHER_EDIT="https://elsewhere.invalid/v1"

SCRATCH_HOME="$TMP/home"
SCRATCH_TMP="$TMP/scratch-temp"
mkdir -p "$SCRATCH_HOME" "$SCRATCH_TMP"
GATES_FIXTURE="$TMP/gates.json"
printf '{"limits": {"max_concurrent": 1}}\n' >"$GATES_FIXTURE"

# The models.json fixture. Four-space indentation on purpose: the wiring
# re-renders the file with two spaces, so every assertion here is about values
# and key order, never about the previous whitespace.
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
            "apiKey": "!echo hand-written-key-lookup",
            "models": [
                {"id": "nan-model-a", "name": "NaN Model A", "reasoning": true},
                {"id": "nan-model-b", "reasoning": false}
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
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    models_fixture >"$dir/models.json"
    cp "$dir/models.json" "$dir/original.json"
    printf '%s\n' "$dir/models.json"
}

# run_pi <target> <flags...>: the installer confined to the Pi step. HOME,
# TMPDIR and the models path all point inside the scratch directory, and
# nothing is inherited from the caller's environment.
run_pi() {
    local target="$1"
    shift
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        NAN_GENTLE_DIR="$SCRATCH_HOME/.gentle-shell" \
        NAN_PI_MODELS_PATH="$target" \
        bash "$INSTALLER" --pi-only "$@"
}

file_hash() {
    shasum -a 1 "$1" | cut -d' ' -f1
}

file_mode() {
    stat -f '%Lp' "$1" 2>/dev/null || stat -c '%a' "$1"
}

backup_of() {
    printf '%s.nan-wire.bak\n' "$1"
}

# --- wiring ---------------------------------------------------------------

test_other_providers_keep_values_and_key_order() {
    local target dir code
    target=$(fresh_case wiring)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: other providers keep their values and key order" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if python3 - "$target" "$dir/original.json" "$RELAY" <<'PY'
import json
import sys

target, original, relay = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.load(open(target, encoding="utf-8"))
before = json.load(open(original, encoding="utf-8"))

# Top-level order and every key the wiring does not own survive untouched.
assert list(data) == list(before), list(data)
assert data["zetaTopLevel"] == before["zetaTopLevel"], data["zetaTopLevel"]
assert data["alphaTopLevel"] == "last", data["alphaTopLevel"]
assert data["agents"] == before["agents"], data["agents"]

# Provider order is preserved and the foreign providers are equal in value,
# including fields the installer has never heard of.
assert list(data["providers"]) == ["zeta-provider", "nan", "alpha-provider"], list(
    data["providers"]
)
for name in ("zeta-provider", "alpha-provider"):
    assert data["providers"][name] == before["providers"][name], name

# Only baseUrl moves. The block keeps its other values, its fourteen-odd
# fields, its model list and its own key order.
nan = data["providers"]["nan"]
assert nan["baseUrl"] == relay, nan["baseUrl"]
assert nan["name"] == "NaN.builders", nan
assert nan["api"] == "openai-completions", nan
assert nan["timeoutMs"] == 60000, nan
assert nan["apiKey"] == "!echo hand-written-key-lookup", nan
assert nan["models"] == before["providers"]["nan"]["models"], nan["models"]
assert list(nan) == ["name", "baseUrl", "api", "timeoutMs", "apiKey", "models"], list(nan)
PY
    then
        pass "wire-pi: other providers keep their values and key order"
    else
        fail "wire-pi: other providers keep their values and key order" "$(cat "$target")"
    fi
}

test_base_url_is_rewritten_and_reported() {
    local target dir code out
    target=$(fresh_case report)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    out=$(cat "$dir/out")
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: reports the rewrite of providers.nan.baseUrl" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF -- "$RELAY" <<<"$out"; then
        fail "wire-pi: reports the rewrite of providers.nan.baseUrl" \
            "the relay URL is missing from: $out"
    elif ! grep -qF -- "$target" <<<"$out"; then
        fail "wire-pi: reports the rewrite of providers.nan.baseUrl" \
            "the file path is missing from: $out"
    elif ! grep -q 'providers.nan' <<<"$out"; then
        fail "wire-pi: reports the rewrite of providers.nan.baseUrl" \
            "the provider is not named in: $out"
    else
        pass "wire-pi: reports the rewrite of providers.nan.baseUrl"
    fi
}

test_repeated_wire_is_idempotent() {
    local target dir first second code
    target=$(fresh_case repeat)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi >"$dir/out1" 2>"$dir/err1"
    first=$(file_hash "$target")
    run_pi "$target" --wire-pi >"$dir/out2" 2>"$dir/err2"
    code=$?
    second=$(file_hash "$target")
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: a repeated run is a byte-identical no-op" "exit $code: $(cat "$dir/err2")"
    elif [ "$first" != "$second" ]; then
        fail "wire-pi: a repeated run is a byte-identical no-op" "the file changed on the second run"
    elif [ ! -f "$(backup_of "$target")" ]; then
        fail "wire-pi: a repeated run is a byte-identical no-op" "no backup after the first run"
    elif ! grep -q 'already points' "$dir/out2"; then
        fail "wire-pi: a repeated run is a byte-identical no-op" \
            "the second run did not report the no-op: $(cat "$dir/out2")"
    else
        pass "wire-pi: a repeated run is a byte-identical no-op"
    fi
}

test_backup_holds_previous_bytes_and_keeps_mode() {
    local target dir code backup mode backup_mode
    target=$(fresh_case backup)
    dir=$(dirname "$target")
    chmod 640 "$target"
    run_pi "$target" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: the backup holds the previous bytes and the mode is kept" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    backup=$(backup_of "$target")
    if [ ! -f "$backup" ]; then
        fail "wire-pi: the backup holds the previous bytes and the mode is kept" \
            "no backup at $backup"
        return
    fi
    mode=$(file_mode "$target")
    backup_mode=$(file_mode "$backup")
    if [ "$(file_hash "$backup")" != "$(file_hash "$dir/original.json")" ]; then
        fail "wire-pi: the backup holds the previous bytes and the mode is kept" \
            "the backup is not the previous file"
    elif [ "$mode" != "640" ]; then
        fail "wire-pi: the backup holds the previous bytes and the mode is kept" \
            "the rewritten file has mode $mode, expected 640"
    elif [ "$backup_mode" != "640" ]; then
        fail "wire-pi: the backup holds the previous bytes and the mode is kept" \
            "the backup has mode $backup_mode, expected 640"
    else
        pass "wire-pi: the backup holds the previous bytes and the mode is kept"
    fi
}

test_wire_dry_run_writes_nothing() {
    local target dir code
    target=$(fresh_case dry-run-wire)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "wire-pi --dry-run: reports the plan and writes nothing" \
            "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
        fail "wire-pi --dry-run: reports the plan and writes nothing" "the file was modified"
    elif [ -e "$(backup_of "$target")" ]; then
        fail "wire-pi --dry-run: reports the plan and writes nothing" "a backup was created"
    elif ! grep -q 'would point' "$dir/out"; then
        fail "wire-pi --dry-run: reports the plan and writes nothing" \
            "plan: $(cat "$dir/out")"
    else
        pass "wire-pi --dry-run: reports the plan and writes nothing"
    fi
}

test_default_install_does_not_touch_models_json() {
    local target dir code before
    if [ "$(uname -s)" != "Darwin" ]; then
        skip "install with no flag: models.json is untouched (installer targets launchd)"
        return
    fi
    target=$(fresh_case default-install)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    # A default install with no wiring flag, planned against the fixture. The
    # models path is exported so a leak would show up as a change to the
    # fixture instead of being hidden behind the default location.
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        NAN_INSTALL_PREFIX="$SCRATCH_HOME/.local/bin" \
        NAN_GATES_PATH="$SCRATCH_HOME/configs/nan/gates.json" \
        NAN_GENTLE_DIR="$SCRATCH_HOME/.gentle-shell" \
        NAN_PI_MODELS_PATH="$target" \
        bash "$INSTALLER" --dry-run --gates "$GATES_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "install with no flag: models.json is untouched" "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "install with no flag: models.json is untouched" "the file was modified"
    elif [ -e "$(backup_of "$target")" ]; then
        fail "install with no flag: models.json is untouched" "a backup was created"
    elif grep -q 'providers\.nan' "$dir/out"; then
        fail "install with no flag: models.json is untouched" \
            "the plan mentions providers.nan: $(cat "$dir/out")"
    else
        pass "install with no flag: models.json is untouched"
    fi
}

# --- unwiring -------------------------------------------------------------

test_unwire_restores_the_previous_base_url() {
    local target dir code
    target=$(fresh_case unwire)
    dir=$(dirname "$target")
    chmod 640 "$target"
    run_pi "$target" --wire-pi >"$dir/out1" 2>"$dir/err1"
    run_pi "$target" --unwire-pi >"$dir/out2" 2>"$dir/err2"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "unwire-pi: restores the base URL recorded before wiring" \
            "exit $code: $(cat "$dir/err2")"
        return
    fi
    if python3 - "$target" "$dir/original.json" "$PREVIOUS" <<'PY'
import json
import sys

target, original, previous = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.load(open(target, encoding="utf-8"))
before = json.load(open(original, encoding="utf-8"))

assert data["providers"]["nan"]["baseUrl"] == previous, data["providers"]["nan"]["baseUrl"]
# Everything else is exactly what the fixture had: the restore is one value.
assert data["providers"]["nan"] == before["providers"]["nan"], data["providers"]["nan"]
assert list(data["providers"]) == ["zeta-provider", "nan", "alpha-provider"]
assert data["providers"]["zeta-provider"] == before["providers"]["zeta-provider"]
assert data["providers"]["alpha-provider"] == before["providers"]["alpha-provider"]
assert data["agents"] == before["agents"]
PY
    then
        if [ "$(file_mode "$target")" != "640" ]; then
            fail "unwire-pi: restores the base URL recorded before wiring" \
                "the restored file has mode $(file_mode "$target"), expected 640"
        elif [ ! -f "$(backup_of "$target")" ]; then
            fail "unwire-pi: restores the base URL recorded before wiring" \
                "the pre-wire backup was removed"
        elif ! grep -q 'restored' "$dir/out2"; then
            fail "unwire-pi: restores the base URL recorded before wiring" \
                "the restore was not reported: $(cat "$dir/out2")"
        else
            pass "unwire-pi: restores the base URL recorded before wiring"
        fi
    else
        fail "unwire-pi: restores the base URL recorded before wiring" "$(cat "$target")"
    fi
}

test_unwire_keeps_a_newer_user_edit() {
    local target dir code edited
    target=$(fresh_case newer-edit)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi >"$dir/out1" 2>"$dir/err1"
    # The user re-points the provider by hand after the wiring.
    python3 - "$target" "$OTHER_EDIT" <<'PY'
import json
import sys

path, value = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)
data["providers"]["nan"]["baseUrl"] = value
with open(path, "w", encoding="utf-8") as handle:
    json.dump(data, handle, indent=2)
    handle.write("\n")
PY
    edited=$(file_hash "$target")
    run_pi "$target" --unwire-pi >"$dir/out2" 2>"$dir/err2"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "unwire-pi: never overwrites a newer user edit" "exit $code: $(cat "$dir/err2")"
    elif [ "$(file_hash "$target")" != "$edited" ]; then
        fail "unwire-pi: never overwrites a newer user edit" \
            "the edited file was rewritten"
    elif ! python3 -c 'import json,sys
value = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["baseUrl"]
assert value == sys.argv[2], value' "$target" "$OTHER_EDIT" 2>"$dir/assert.err"; then
        fail "unwire-pi: never overwrites a newer user edit" "$(cat "$dir/assert.err")"
    elif ! grep -q 'left providers.nan.baseUrl alone' "$dir/out2"; then
        fail "unwire-pi: never overwrites a newer user edit" \
            "the no-op was not reported: $(cat "$dir/out2")"
    else
        pass "unwire-pi: never overwrites a newer user edit"
    fi
}

test_unwire_dry_run_writes_nothing() {
    local target dir code
    target=$(fresh_case dry-run-unwire)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi >"$dir/out1" 2>"$dir/err1"
    run_pi "$target" --unwire-pi --dry-run >"$dir/out2" 2>"$dir/err2"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "unwire-pi --dry-run: reports the plan and writes nothing" \
            "exit $code: $(cat "$dir/err2")"
    elif ! python3 -c 'import json,sys
value = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["baseUrl"]
assert value == sys.argv[2], value' "$target" "$RELAY" 2>"$dir/assert.err"; then
        fail "unwire-pi --dry-run: reports the plan and writes nothing" \
            "the file was modified: $(cat "$dir/assert.err")"
    elif ! grep -q 'would restore' "$dir/out2"; then
        fail "unwire-pi --dry-run: reports the plan and writes nothing" \
            "plan: $(cat "$dir/out2")"
    else
        pass "unwire-pi --dry-run: reports the plan and writes nothing"
    fi
}

test_unwire_leaves_an_unwired_file_alone() {
    local target dir code
    target=$(fresh_case unwired)
    dir=$(dirname "$target")
    run_pi "$target" --unwire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "unwire-pi: a file that never pointed at the relay is left alone" \
            "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
        fail "unwire-pi: a file that never pointed at the relay is left alone" \
            "the file was modified"
    elif ! grep -q 'left providers.nan.baseUrl alone' "$dir/out"; then
        fail "unwire-pi: a file that never pointed at the relay is left alone" \
            "output: $(cat "$dir/out")"
    else
        pass "unwire-pi: a file that never pointed at the relay is left alone"
    fi
}

test_unwire_without_a_backup_is_refused() {
    local target dir code before
    target=$(fresh_case no-backup)
    dir=$(dirname "$target")
    # The relay URL is there, but no backup records what it replaced: the
    # installer refuses to invent one.
    python3 - "$target" "$RELAY" <<'PY'
import json
import sys

path, value = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)
data["providers"]["nan"]["baseUrl"] = value
with open(path, "w", encoding="utf-8") as handle:
    json.dump(data, handle, indent=2)
    handle.write("\n")
PY
    before=$(file_hash "$target")
    run_pi "$target" --unwire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "unwire-pi: no pre-wire backup is a refusal, not a guess" "exited 0"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "unwire-pi: no pre-wire backup is a refusal, not a guess" "the file was modified"
    elif ! grep -q 'no pre-wire backup' "$dir/err"; then
        fail "unwire-pi: no pre-wire backup is a refusal, not a guess" \
            "message: $(cat "$dir/err")"
    elif grep -q 'Traceback' "$dir/err"; then
        fail "unwire-pi: no pre-wire backup is a refusal, not a guess" \
            "a Python traceback escaped: $(cat "$dir/err")"
    else
        pass "unwire-pi: no pre-wire backup is a refusal, not a guess"
    fi
}

# --- refusals -------------------------------------------------------------

test_malformed_models_json_is_refused() {
    local target dir code before
    target=$(fresh_case malformed)
    dir=$(dirname "$target")
    printf '{ not json at all' >"$target"
    before=$(file_hash "$target")
    run_pi "$target" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "wire-pi: a malformed models.json is refused and left byte-identical" "exited 0"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "wire-pi: a malformed models.json is refused and left byte-identical" \
            "the file was rewritten"
    elif [ -e "$(backup_of "$target")" ]; then
        fail "wire-pi: a malformed models.json is refused and left byte-identical" \
            "a backup was created"
    elif grep -q 'Traceback' "$dir/err"; then
        fail "wire-pi: a malformed models.json is refused and left byte-identical" \
            "a Python traceback escaped: $(cat "$dir/err")"
    elif ! grep -q 'not valid JSON' "$dir/err"; then
        fail "wire-pi: a malformed models.json is refused and left byte-identical" \
            "message: $(cat "$dir/err")"
    else
        pass "wire-pi: a malformed models.json is refused and left byte-identical"
    fi
}

test_an_unusable_document_is_refused() {
    local case_name payload target dir code before message
    for case_name in top-level-array providers-array no-nan-block nan-not-an-object; do
        case "$case_name" in
            top-level-array) payload='[]' ;;
            providers-array) payload='{"providers": [1, 2]}' ;;
            no-nan-block) payload='{"providers": {"other": {"name": "other", "models": [{"id": "om"}]}}}' ;;
            nan-not-an-object) payload='{"providers": {"nan": "hand-written", "other": {"name": "other"}}}' ;;
        esac
        target=$(fresh_case "$case_name")
        dir=$(dirname "$target")
        printf '%s\n' "$payload" >"$target"
        before=$(file_hash "$target")
        run_pi "$target" --wire-pi >"$dir/out" 2>"$dir/err"
        code=$?
        if [ "$code" -eq 0 ]; then
            fail "wire-pi: an unusable document is refused and left byte-identical" \
                "exited 0 for $case_name"
            return
        fi
        if [ "$(file_hash "$target")" != "$before" ]; then
            fail "wire-pi: an unusable document is refused and left byte-identical" \
                "the file was rewritten for $case_name"
            return
        fi
        if [ -e "$(backup_of "$target")" ]; then
            fail "wire-pi: an unusable document is refused and left byte-identical" \
                "a backup was created for $case_name"
            return
        fi
        if grep -q 'Traceback' "$dir/err"; then
            fail "wire-pi: an unusable document is refused and left byte-identical" \
                "a Python traceback escaped for $case_name: $(cat "$dir/err")"
            return
        fi
    done
    # The message names the reason, so a refusal is actionable.
    if grep -q 'no providers.nan block' "$TMP/case-no-nan-block/err" \
        && grep -q 'non-object providers.nan' "$TMP/case-nan-not-an-object/err" \
        && grep -q 'non-object providers key' "$TMP/case-providers-array/err" \
        && grep -q 'JSON object at the top level' "$TMP/case-top-level-array/err"; then
        pass "wire-pi: an unusable document is refused and left byte-identical"
    else
        message=$(cat "$TMP"/case-*/err 2>/dev/null)
        fail "wire-pi: an unusable document is refused and left byte-identical" \
            "the refusals do not name the reason: $message"
    fi
}

test_missing_models_json_is_refused() {
    local dir code
    dir="$TMP/case-missing"
    mkdir -p "$dir"
    run_pi "$dir/agent/models.json" --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "wire-pi: a missing models.json is refused, nothing is created" "exited 0"
    elif [ -e "$dir/agent/models.json" ]; then
        fail "wire-pi: a missing models.json is refused, nothing is created" \
            "the file was created"
    elif ! grep -q 'no models.json at' "$dir/err"; then
        fail "wire-pi: a missing models.json is refused, nothing is created" \
            "message: $(cat "$dir/err")"
    else
        pass "wire-pi: a missing models.json is refused, nothing is created"
    fi
}

test_the_relay_url_follows_listen() {
    local target dir code
    target=$(fresh_case listen)
    dir=$(dirname "$target")
    run_pi "$target" --wire-pi --listen 127.0.0.1:9999 >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: --listen decides the base URL it writes" \
            "exit $code: $(cat "$dir/err")"
    elif ! python3 -c 'import json,sys
value = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["baseUrl"]
assert value == sys.argv[2], value' "$target" "http://127.0.0.1:9999/v1" 2>"$dir/assert.err"; then
        fail "wire-pi: --listen decides the base URL it writes" "$(cat "$dir/assert.err")"
    elif ! run_pi "$target" --unwire-pi >"$dir/out2" 2>"$dir/err2"; then
        fail "wire-pi: --listen decides the base URL it writes" \
            "the unwire with the default --listen failed: $(cat "$dir/err2")"
    elif ! grep -q 'left providers.nan.baseUrl alone' "$dir/out2"; then
        fail "wire-pi: --listen decides the base URL it writes" \
            "the unwire with another --listen did not leave the file alone: $(cat "$dir/out2")"
    else
        pass "wire-pi: --listen decides the base URL it writes"
    fi
}

test_the_default_models_path_is_the_gentle_shell_agent_dir() {
    local dir code
    dir="$TMP/case-default-path"
    mkdir -p "$dir/.gentle-shell/agent"
    models_fixture >"$dir/.gentle-shell/agent/models.json"
    # No NAN_PI_MODELS_PATH: NAN_GENTLE_DIR alone must decide the path.
    env -i \
        HOME="$dir" \
        PATH="$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        NAN_GENTLE_DIR="$dir/.gentle-shell" \
        bash "$INSTALLER" --pi-only --wire-pi >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "wire-pi: NAN_GENTLE_DIR decides the default models path" \
            "exit $code: $(cat "$dir/err")"
    elif ! python3 -c 'import json,sys
value = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["nan"]["baseUrl"]
assert value == sys.argv[2], value' "$dir/.gentle-shell/agent/models.json" "$RELAY" \
        2>"$dir/assert.err"; then
        fail "wire-pi: NAN_GENTLE_DIR decides the default models path" \
            "$(cat "$dir/assert.err")"
    else
        pass "wire-pi: NAN_GENTLE_DIR decides the default models path"
    fi
}

test_flag_combinations_are_refused() {
    local target dir code name args
    target=$(fresh_case combos)
    dir=$(dirname "$target")
    for name in pi-only-alone both-directions uninstall-and-wire; do
        case "$name" in
            pi-only-alone) args=(--pi-only) ;;
            both-directions) args=(--pi-only --wire-pi --unwire-pi) ;;
            uninstall-and-wire) args=(--uninstall --wire-pi) ;;
        esac
        env -i \
            HOME="$SCRATCH_HOME" \
            PATH="$PATH" \
            TMPDIR="$SCRATCH_TMP" \
            PYTHONDONTWRITEBYTECODE=1 \
            NAN_PI_MODELS_PATH="$target" \
            bash "$INSTALLER" "${args[@]}" >"$dir/out-$name" 2>"$dir/err-$name"
        code=$?
        if [ "$code" -ne 2 ]; then
            fail "flags: an unusable combination exits 2" "$name exited $code"
            return
        fi
    done
    if [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
        fail "flags: an unusable combination exits 2" "the fixture was modified"
    elif ! grep -q -- '--wire-pi and --unwire-pi are mutually exclusive' "$dir/err-both-directions"; then
        fail "flags: an unusable combination exits 2" \
            "message: $(cat "$dir/err-both-directions")"
    else
        pass "flags: an unusable combination exits 2"
    fi
}

# --- help -----------------------------------------------------------------

test_help_documents_the_wiring() {
    local out code missing="" needle
    out=$(bash "$INSTALLER" --help 2>"$TMP/help.err")
    code=$?
    for needle in --wire-pi --unwire-pi --pi-only NAN_PI_MODELS_PATH NAN_GENTLE_DIR \
        'nan-wire.bak' 'providers.nan.baseUrl'; do
        if ! grep -qF -- "$needle" <<<"$out"; then
            missing="$missing $needle"
        fi
    done
    if [ "$code" -ne 0 ]; then
        fail "install --help: documents the wiring flags and prints no shell code" \
            "exit $code: $(cat "$TMP/help.err")"
    elif [ -n "$missing" ]; then
        fail "install --help: documents the wiring flags and prints no shell code" \
            "missing:$missing"
    elif grep -q 'set -euo pipefail' <<<"$out"; then
        fail "install --help: documents the wiring flags and prints no shell code" \
            "shell code leaked into --help"
    elif grep -qE '^[[:space:]]*(ROOT=|PREFIX=)' <<<"$out"; then
        fail "install --help: documents the wiring flags and prints no shell code" \
            "source lines leaked into --help"
    else
        pass "install --help: documents the wiring flags and prints no shell code"
    fi
}

# --- run ------------------------------------------------------------------

test_other_providers_keep_values_and_key_order
test_base_url_is_rewritten_and_reported
test_repeated_wire_is_idempotent
test_backup_holds_previous_bytes_and_keeps_mode
test_wire_dry_run_writes_nothing
test_default_install_does_not_touch_models_json
test_unwire_restores_the_previous_base_url
test_unwire_keeps_a_newer_user_edit
test_unwire_dry_run_writes_nothing
test_unwire_leaves_an_unwired_file_alone
test_unwire_without_a_backup_is_refused
test_malformed_models_json_is_refused
test_an_unusable_document_is_refused
test_missing_models_json_is_refused
test_the_relay_url_follows_listen
test_the_default_models_path_is_the_gentle_shell_agent_dir
test_flag_combinations_are_refused
test_help_documents_the_wiring

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
