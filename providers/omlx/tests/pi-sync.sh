#!/usr/bin/env bash
# Deterministic suite for the Pi / Gentle adapter:
# integrations/pi/sync-models.sh and integrations/pi/merge_models.py.
#
# What makes it deterministic: no omlx binary, no server and no network. The
# model list arrives from a stub `$OMLX_BIN` that prints a fixture, which is the
# documented injection point of sync-models.sh. Everything the adapter can
# touch lives under one scratch directory created by `mktemp -d`; HOME and
# OMLX_SETTINGS_PATH point inside it, so no run can reach
# ~/.gentle-shell/agent/models.json or ~/.omlx/settings.json.
#
# The last three tests import merge_models.py in-process, because "the write is
# atomic" and "a failure leaves the original intact" cannot be provoked through
# file permissions: those patch os.replace/os.fsync for one call each.
#
# Usage: bash tests/pi-sync.sh
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SYNC="$ROOT/integrations/pi/sync-models.sh"
MERGER="$ROOT/integrations/pi/merge_models.py"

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

# merge_models.py is imported in-process below; never leave a __pycache__ in the
# repository.
export PYTHONDONTWRITEBYTECODE=1

PASS=0
FAIL=0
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

# --- fixtures -------------------------------------------------------------

BASE_URL="http://127.0.0.1:8000/v1"
SCRATCH_HOME="$TMP/home"
# sync-models.sh creates its discovery file with mktemp; pointing TMPDIR at a
# known directory is how the tests prove a message never names that file.
SCRATCH_TMP="$TMP/scratch-temp"
mkdir -p "$TMP/bin" "$SCRATCH_HOME" "$SCRATCH_TMP"

# A stub of `omlx-client models --json`: prints the fixture the running test
# selected. Same exit code, same stdout contract, no server behind it.
cat >"$TMP/bin/omlx-client-stub" <<'SH'
#!/usr/bin/env bash
if [ -n "${STUB_MODELS_FILE:-}" ]; then
    cat "$STUB_MODELS_FILE"
fi
SH
# A stub that fails the discovery, like a binary that cannot reach the server.
cat >"$TMP/bin/omlx-client-failing" <<'SH'
#!/usr/bin/env bash
printf 'omlx-client: connection refused\n' >&2
exit 3
SH
chmod +x "$TMP/bin/omlx-client-stub" "$TMP/bin/omlx-client-failing"
STUB_BIN="$TMP/bin/omlx-client-stub"
FAILING_BIN="$TMP/bin/omlx-client-failing"

CHAT_DISCOVERY="$TMP/discovery-chat.json"
cat >"$CHAT_DISCOVERY" <<'JSON'
[
  {"id": "curated-model", "model_type": "llm", "max_model_len": 4096},
  {"id": "vision-model", "model_type": "vlm", "max_model_len": 8192},
  {"id": "new-model", "model_type": "llm"}
]
JSON

EMPTY_DISCOVERY="$TMP/discovery-empty.json"
printf '[]\n' >"$EMPTY_DISCOVERY"

NON_CHAT_DISCOVERY="$TMP/discovery-non-chat.json"
cat >"$NON_CHAT_DISCOVERY" <<'JSON'
[
  {"id": "tts-model", "model_type": "audio_tts"},
  {"id": "embed-model", "model_type": "embedding"}
]
JSON

BROKEN_DISCOVERY="$TMP/discovery-broken.json"
printf '[{"id": "truncated"' >"$BROKEN_DISCOVERY"

SILENT_DISCOVERY="$TMP/discovery-silent.json"
: >"$SILENT_DISCOVERY"

OBJECT_DISCOVERY="$TMP/discovery-object.json"
printf '{"models": []}\n' >"$OBJECT_DISCOVERY"

# The models.json fixture. Four-space indentation on purpose: the sync re-renders
# the file with two spaces, so every assertion here is about values and key
# order, never about the previous whitespace.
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
        "omlx": {
            "name": "oMLX (local)",
            "baseUrl": "http://127.0.0.1:9999/v1",
            "api": "openai-completions",
            "timeoutMs": 30000,
            "apiKey": "!echo hand-written-key-lookup",
            "models": [
                {"id": "curated-model", "name": "Mi nombre curado", "reasoning": true},
                {"id": "stale-model", "reasoning": false}
            ]
        },
        "alpha-provider": {
            "name": "alpha",
            "api": "anthropic-messages",
            "models": [{"id": "alpha-model"}]
        }
    },
    "agents": {"omlx-docs": {"model": "omlx/curated-model", "thinking": "low"}},
    "alphaTopLevel": "last"
}
JSON
}

# fresh_case <name>: a case directory with the fixture as models.json and a
# pristine copy beside it. Prints the path of models.json.
fresh_case() {
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    models_fixture >"$dir/models.json"
    cp "$dir/models.json" "$dir/original.json"
    printf '%s\n' "$dir/models.json"
}

run_sync() {
    # run_sync <target> [flags...]
    local target="$1"
    shift
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        STUB_MODELS_FILE="${DISCOVERY:-$CHAT_DISCOVERY}" \
        OMLX_BASE_URL="$BASE_URL" \
        OMLX_SETTINGS_PATH="$SCRATCH_HOME/settings.json" \
        OMLX_PI_MODELS_PATH="$target" \
        OMLX_BIN="${SYNC_BIN:-$STUB_BIN}" \
        bash "$SYNC" "$@"
}

file_hash() {
    shasum -a 1 "$1" | cut -d' ' -f1
}

file_mode() {
    stat -f '%Lp' "$1" 2>/dev/null || stat -c '%a' "$1"
}

backup_count() {
    local dir
    dir=$(dirname "$1")
    ls "$dir"/models.json.bak.* 2>/dev/null | wc -l | tr -d ' '
}

# --- isolation ------------------------------------------------------------

test_other_providers_keep_values_and_key_order() {
    local target dir code
    target=$(fresh_case isolation)
    dir=$(dirname "$target")
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: other providers keep their values and key order" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if python3 - "$target" "$dir/original.json" "$BASE_URL" <<'PY'
import json
import sys

target, original, base_url = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.load(open(target, encoding="utf-8"))
before = json.load(open(original, encoding="utf-8"))

# Top-level order and every key the sync does not own survive untouched.
assert list(data) == list(before), list(data)
assert data["zetaTopLevel"] == before["zetaTopLevel"], data["zetaTopLevel"]
assert data["alphaTopLevel"] == "last", data["alphaTopLevel"]
assert data["agents"] == before["agents"], data["agents"]

# Provider order is preserved and the foreign providers are byte-for-byte equal
# in value, including fields this adapter has never heard of.
assert list(data["providers"]) == ["zeta-provider", "omlx", "alpha-provider"], list(
    data["providers"]
)
for name in ("zeta-provider", "alpha-provider"):
    assert data["providers"][name] == before["providers"][name], name

# Fields inside the omlx block that the sync does not manage are carried over.
omlx = data["providers"]["omlx"]
assert omlx["timeoutMs"] == 30000, omlx
assert omlx["apiKey"] == "!echo hand-written-key-lookup", omlx
assert omlx["name"] == "oMLX (local)", omlx
assert omlx["baseUrl"] == base_url, omlx["baseUrl"]
PY
    then
        pass "sync: other providers keep their values and key order"
    else
        fail "sync: other providers keep their values and key order" "$(cat "$target")"
    fi
}

test_omlx_block_mirrors_served_models() {
    local target dir code
    target=$(fresh_case block)
    dir=$(dirname "$target")
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync: the omlx block keeps curated fields and mirrors the served models" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if python3 - "$target" "$dir/out" <<'PY'
import json
import sys

target, out = sys.argv[1], sys.argv[2]
block = json.load(open(target, encoding="utf-8"))["providers"]["omlx"]
models = block["models"]

assert [model["id"] for model in models] == ["curated-model", "vision-model", "new-model"], [
    model["id"] for model in models
]

# A surviving model keeps the fields the user curated, and its position.
curated = models[0]
assert curated["name"] == "Mi nombre curado", curated
assert curated["reasoning"] is True, curated
assert curated["input"] == ["text"], curated
assert curated["contextWindow"] == 4096, curated
assert curated["maxTokens"] == 4096, curated

vision = models[1]
assert vision["input"] == ["text", "image"], vision
assert vision["maxTokens"] == 8192, vision

# A model the server publishes without a length gets no invented context window.
new = models[2]
assert "contextWindow" not in new, new
assert new["cost"] == {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}, new

# The block keeps its own key order: only the values the sync owns move.
assert list(block)[:5] == ["name", "baseUrl", "api", "timeoutMs", "apiKey"], list(block)
assert list(block)[-1] == "models", list(block)

# The plan is reported, and the dropped stale entry is named.
text = open(out, encoding="utf-8").read()
assert "added:" in text and "vision-model" in text and "new-model" in text, text
assert "removed:" in text and "stale-model" in text, text
PY
    then
        pass "sync: the omlx block keeps curated fields and mirrors the served models"
    else
        fail "sync: the omlx block keeps curated fields and mirrors the served models" \
            "$(cat "$target")"
    fi
}

# --- idempotence and backup ----------------------------------------------

test_repeated_sync_is_idempotent() {
    local target dir first code backups
    target=$(fresh_case repeat)
    dir=$(dirname "$target")
    run_sync "$target" >"$dir/out1" 2>"$dir/err1"
    first=$(file_hash "$target")
    run_sync "$target" >"$dir/out2" 2>"$dir/err2"
    code=$?
    backups=$(backup_count "$target")
    if [ "$code" -ne 0 ]; then
        fail "sync: a repeated sync is a byte-identical no-op" "exit $code: $(cat "$dir/err2")"
    elif [ "$first" != "$(file_hash "$target")" ]; then
        fail "sync: a repeated sync is a byte-identical no-op" "the file changed on the second run"
    elif [ "${backups:-0}" -ne 1 ]; then
        fail "sync: a repeated sync is a byte-identical no-op" \
            "$backups backup(s) after two runs, expected 1"
    elif ! grep -q 'unchanged' "$dir/out2"; then
        fail "sync: a repeated sync is a byte-identical no-op" "second run did not report no change"
    else
        pass "sync: a repeated sync is a byte-identical no-op"
    fi
}

test_backup_holds_previous_bytes_and_keeps_mode() {
    local target dir backups backup code mode
    target=$(fresh_case backup)
    dir=$(dirname "$target")
    chmod 640 "$target"
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    backups=$(backup_count "$target")
    mode=$(file_mode "$target")
    if [ "$code" -ne 0 ]; then
        fail "sync: the backup holds the previous bytes and the mode is kept" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ "${backups:-0}" -ne 1 ]; then
        fail "sync: the backup holds the previous bytes and the mode is kept" \
            "$backups backup(s), expected exactly 1"
        return
    fi
    backup=$(ls "$dir"/models.json.bak.* | head -1)
    if [ "$(file_hash "$backup")" != "$(file_hash "$dir/original.json")" ]; then
        fail "sync: the backup holds the previous bytes and the mode is kept" \
            "the backup is not the previous file"
    elif [ "$mode" != "640" ]; then
        fail "sync: the backup holds the previous bytes and the mode is kept" "mode is $mode"
    else
        pass "sync: the backup holds the previous bytes and the mode is kept"
    fi
}

test_dry_run_writes_nothing() {
    local target dir code backups
    target=$(fresh_case dry-run)
    dir=$(dirname "$target")
    run_sync "$target" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    backups=$(backup_count "$target")
    if [ "$code" -ne 0 ]; then
        fail "sync --dry-run: reports the plan and writes nothing" "exit $code: $(cat "$dir/err")"
    elif [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
        fail "sync --dry-run: reports the plan and writes nothing" "the file was modified"
    elif [ "${backups:-0}" -ne 0 ]; then
        fail "sync --dry-run: reports the plan and writes nothing" "a backup was created"
    elif ! grep -q 'would change' "$dir/out"; then
        fail "sync --dry-run: reports the plan and writes nothing" "plan: $(cat "$dir/out")"
    else
        pass "sync --dry-run: reports the plan and writes nothing"
    fi
}

# --- empty and unusable discovery ----------------------------------------

test_empty_discovery_is_refused() {
    local target dir code before after backups
    target=$(fresh_case empty-refused)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    DISCOVERY="$EMPTY_DISCOVERY" run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    after=$(file_hash "$target")
    backups=$(backup_count "$target")
    if [ "$code" -eq 0 ]; then
        fail "sync: an empty discovery is refused and nothing is written" "exited 0"
    elif [ "$before" != "$after" ]; then
        fail "sync: an empty discovery is refused and nothing is written" "the file was modified"
    elif [ "${backups:-0}" -ne 0 ]; then
        fail "sync: an empty discovery is refused and nothing is written" \
            "$backups backup(s) created"
    elif ! grep -qi 'no models' "$dir/err"; then
        fail "sync: an empty discovery is refused and nothing is written" \
            "message: $(cat "$dir/err")"
    else
        pass "sync: an empty discovery is refused and nothing is written"
    fi
}

test_allow_empty_accepts_an_empty_discovery() {
    local target dir code
    target=$(fresh_case empty-allowed)
    dir=$(dirname "$target")
    DISCOVERY="$EMPTY_DISCOVERY" run_sync "$target" --allow-empty >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "sync --allow-empty: accepts an empty discovery" "exit $code: $(cat "$dir/err")"
        return
    fi
    if python3 - "$target" "$dir/original.json" <<'PY'
import json
import sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
before = json.load(open(sys.argv[2], encoding="utf-8"))
block = data["providers"]["omlx"]
assert block["models"] == [], block["models"]
# The rest of the block, and every other provider, still survives the write.
assert block["api"] == "openai-completions", block
assert block["apiKey"] == "!echo hand-written-key-lookup", block
assert data["providers"]["zeta-provider"] == before["providers"]["zeta-provider"]
assert data["providers"]["alpha-provider"] == before["providers"]["alpha-provider"]
assert data["agents"] == before["agents"]
PY
    then
        pass "sync --allow-empty: accepts an empty discovery"
    else
        fail "sync --allow-empty: accepts an empty discovery" "$(cat "$target")"
    fi
}

test_all_non_chat_discovery_is_refused_then_allowed() {
    local target dir code before after
    target=$(fresh_case non-chat)
    dir=$(dirname "$target")
    before=$(file_hash "$target")
    DISCOVERY="$NON_CHAT_DISCOVERY" run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    after=$(file_hash "$target")
    if [ "$code" -eq 0 ]; then
        fail "sync: an all-non-chat discovery is refused, and --allow-empty accepts it" \
            "exited 0 without --allow-empty"
        return
    fi
    if [ "$before" != "$after" ]; then
        fail "sync: an all-non-chat discovery is refused, and --allow-empty accepts it" \
            "the file was modified"
        return
    fi
    if ! grep -qi 'non-chat' "$dir/err"; then
        fail "sync: an all-non-chat discovery is refused, and --allow-empty accepts it" \
            "message: $(cat "$dir/err")"
        return
    fi
    DISCOVERY="$NON_CHAT_DISCOVERY" run_sync "$target" --allow-empty >"$dir/out2" 2>"$dir/err2"
    if [ "$?" -ne 0 ]; then
        fail "sync: an all-non-chat discovery is refused, and --allow-empty accepts it" \
            "--allow-empty exit: $(cat "$dir/err2")"
    elif ! python3 -c 'import json,sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["omlx"]
assert block["models"] == [], block["models"]' "$target" 2>/dev/null; then
        fail "sync: an all-non-chat discovery is refused, and --allow-empty accepts it" \
            "$(cat "$target")"
    else
        pass "sync: an all-non-chat discovery is refused, and --allow-empty accepts it"
    fi
}

test_unusable_discovery_is_refused() {
    local target dir code fixture name
    target=$(fresh_case unusable)
    dir=$(dirname "$target")
    for name in broken silent object; do
        case "$name" in
            broken) fixture="$BROKEN_DISCOVERY" ;;
            silent) fixture="$SILENT_DISCOVERY" ;;
            object) fixture="$OBJECT_DISCOVERY" ;;
        esac
        DISCOVERY="$fixture" run_sync "$target" >"$dir/out-$name" 2>"$dir/err-$name"
        code=$?
        if [ "$code" -eq 0 ]; then
            fail "sync: a $name model list is refused, nothing is written" "exited 0"
            return
        fi
        if [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
            fail "sync: a $name model list is refused, nothing is written" "the file was modified"
            return
        fi
        if grep -q 'Traceback' "$dir/err-$name"; then
            fail "sync: a $name model list is refused, nothing is written" \
                "a Python traceback escaped: $(cat "$dir/err-$name")"
            return
        fi
        if ! grep -q "model list from the server" "$dir/err-$name"; then
            fail "sync: a $name model list is refused, nothing is written" \
                "the message does not name the server's list: $(cat "$dir/err-$name")"
            return
        fi
        if grep -q "$SCRATCH_TMP" "$dir/err-$name"; then
            fail "sync: a $name model list is refused, nothing is written" \
                "the message names the scratch discovery file: $(cat "$dir/err-$name")"
            return
        fi
    done
    DISCOVERY="$SILENT_DISCOVERY" run_sync "$target" --allow-empty >"$dir/out-ae" 2>"$dir/err-ae"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "sync: a $name model list is refused, nothing is written" \
            "--allow-empty accepted a silent model list"
    elif grep -q -- '--allow-empty' "$dir/err-ae"; then
        fail "sync: a $name model list is refused, nothing is written" \
            "the message suggests --allow-empty for a malfunction: $(cat "$dir/err-ae")"
    else
        pass "sync: a broken, silent or non-array model list is refused, nothing is written"
    fi
}

test_failing_model_listing_is_refused() {
    local target dir code backups
    target=$(fresh_case listing-failed)
    dir=$(dirname "$target")
    SYNC_BIN="$FAILING_BIN" run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    backups=$(backup_count "$target")
    if [ "$code" -eq 0 ]; then
        fail "sync: a failing model listing leaves the file intact" "exited 0"
    elif [ "$(file_hash "$target")" != "$(file_hash "$dir/original.json")" ]; then
        fail "sync: a failing model listing leaves the file intact" "the file was modified"
    elif [ "${backups:-0}" -ne 0 ]; then
        fail "sync: a failing model listing leaves the file intact" "a backup was created"
    elif ! grep -q 'cannot list models' "$dir/err"; then
        fail "sync: a failing model listing leaves the file intact" "message: $(cat "$dir/err")"
    else
        pass "sync: a failing model listing leaves the file intact"
    fi
}

# --- refusing a models.json it must not rewrite --------------------------

test_malformed_models_json_is_refused() {
    local target dir code before backups
    target=$(fresh_case malformed)
    dir=$(dirname "$target")
    printf '{ not json at all' >"$target"
    before=$(file_hash "$target")
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    backups=$(backup_count "$target")
    if [ "$code" -eq 0 ]; then
        fail "sync: a malformed models.json is refused and left byte-identical" "exited 0"
    elif [ "$(file_hash "$target")" != "$before" ]; then
        fail "sync: a malformed models.json is refused and left byte-identical" \
            "the file was rewritten"
    elif [ "${backups:-0}" -ne 0 ]; then
        fail "sync: a malformed models.json is refused and left byte-identical" \
            "a backup was created"
    elif ! grep -q 'sync-models:' "$dir/err" || grep -q 'Traceback' "$dir/err"; then
        fail "sync: a malformed models.json is refused and left byte-identical" \
            "message: $(cat "$dir/err")"
    else
        pass "sync: a malformed models.json is refused and left byte-identical"
    fi
}

test_non_object_documents_are_refused() {
    local target dir code payload
    for payload in '[]' '{"providers": [1, 2]}'; do
        case "$payload" in
            '[]') target=$(fresh_case top-level-array) ;;
            *) target=$(fresh_case providers-array) ;;
        esac
        dir=$(dirname "$target")
        printf '%s' "$payload" >"$target"
        local before
        before=$(file_hash "$target")
        run_sync "$target" >"$dir/out" 2>"$dir/err"
        code=$?
        if [ "$code" -eq 0 ]; then
            fail "sync: a non-object document is refused and left byte-identical" \
                "exited 0 for $payload"
            return
        fi
        if [ "$(file_hash "$target")" != "$before" ]; then
            fail "sync: a non-object document is refused and left byte-identical" \
                "the file was rewritten for $payload"
            return
        fi
        if grep -q 'Traceback' "$dir/err"; then
            fail "sync: a non-object document is refused and left byte-identical" \
                "a Python traceback escaped: $(cat "$dir/err")"
            return
        fi
    done
    pass "sync: a non-object document is refused and left byte-identical"
}

test_non_object_omlx_block_is_refused() {
    local target dir code payload
    for payload in '"hand-written"' '[1, 2]' '42'; do
        target=$(fresh_case omlx-not-an-object)
        dir=$(dirname "$target")
        printf '{"providers": {"omlx": %s, "other": {"name": "o", "models": [{"id": "om"}]}}}' \
            "$payload" >"$target"
        local before
        before=$(file_hash "$target")
        run_sync "$target" >"$dir/out" 2>"$dir/err"
        code=$?
        if [ "$code" -eq 0 ]; then
            fail "sync: a non-object providers.omlx is refused instead of replaced" \
                "exited 0 and rewrote it for $payload"
            return
        fi
        if [ "$(file_hash "$target")" != "$before" ]; then
            fail "sync: a non-object providers.omlx is refused instead of replaced" \
                "the file was rewritten for $payload"
            return
        fi
        if ! grep -q 'providers.omlx' "$dir/err" || grep -q 'Traceback' "$dir/err"; then
            fail "sync: a non-object providers.omlx is refused instead of replaced" \
                "message: $(cat "$dir/err")"
            return
        fi
    done
    # null carries no data, so it keeps meaning "no block yet".
    target=$(fresh_case omlx-null)
    dir=$(dirname "$target")
    printf '{"providers": {"omlx": null}}' >"$target"
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    if [ "$?" -ne 0 ]; then
        fail "sync: a non-object providers.omlx is refused instead of replaced" \
            "providers.omlx = null was refused: $(cat "$dir/err")"
    elif ! python3 -c 'import json,sys
block = json.load(open(sys.argv[1], encoding="utf-8"))["providers"]["omlx"]
assert isinstance(block, dict) and [m["id"] for m in block["models"]] == ["curated-model", "vision-model", "new-model"], block' "$target" 2>/dev/null; then
        fail "sync: a non-object providers.omlx is refused instead of replaced" \
            "providers.omlx = null did not get a block: $(cat "$target")"
    else
        pass "sync: a non-object providers.omlx is refused instead of replaced"
    fi
}

test_unreadable_target_is_refused_cleanly() {
    local target dir code
    if [ "$(id -u)" -eq 0 ]; then
        pass "sync: an unreadable target is refused without a traceback (skipped: running as root)"
        return
    fi
    target=$(fresh_case unreadable)
    dir=$(dirname "$target")
    chmod 000 "$target"
    run_sync "$target" >"$dir/out" 2>"$dir/err"
    code=$?
    chmod 644 "$target"
    if [ "$code" -eq 0 ]; then
        fail "sync: an unreadable target is refused without a traceback" "exited 0"
    elif grep -q 'Traceback' "$dir/err"; then
        fail "sync: an unreadable target is refused without a traceback" \
            "a Python traceback escaped: $(cat "$dir/err")"
    elif ! grep -q 'cannot be read' "$dir/err"; then
        fail "sync: an unreadable target is refused without a traceback" \
            "message: $(cat "$dir/err")"
    else
        pass "sync: an unreadable target is refused without a traceback"
    fi
}

# --- help ----------------------------------------------------------------

test_help_documents_the_contract() {
    local out code
    out=$(bash "$SYNC" --help 2>"$TMP/help.err")
    code=$?
    local missing=""
    local needle
    for needle in --dry-run --allow-empty OMLX_PI_MODELS_PATH OMLX_BIN \
        'Single-server invariant' 'atomic'; do
        if ! printf '%s' "$out" | grep -q -- "$needle"; then
            missing="$missing $needle"
        fi
    done
    if [ "$code" -ne 0 ]; then
        fail "sync --help: prints the whole header and no shell code" \
            "exit $code: $(cat "$TMP/help.err")"
    elif [ -n "$missing" ]; then
        fail "sync --help: prints the whole header and no shell code" "missing:$missing"
    elif printf '%s' "$out" | grep -q 'set -uo pipefail'; then
        fail "sync --help: prints the whole header and no shell code" "shell code leaked into --help"
    else
        pass "sync --help: prints the whole header and no shell code"
    fi
}

# --- the write itself ----------------------------------------------------

test_atomic_write_uses_the_target_directory() {
    local dir
    dir="$TMP/case-atomic"
    mkdir -p "$dir"
    if python3 - "$MERGER" "$dir" <<'PY'
import importlib.util
import json
import os
import sys

merger_path, workdir = sys.argv[1], sys.argv[2]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("merge_models", merger_path)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

target = os.path.join(workdir, "models.json")
with open(target, "w", encoding="utf-8") as handle:
    handle.write('{"providers": {}}\n')
os.chmod(target, 0o640)

seen = {}
real_mkstemp = module.tempfile.mkstemp
real_replace = module.os.replace


def spy_mkstemp(*args, **kwargs):
    descriptor, temporary = real_mkstemp(*args, **kwargs)
    seen["temporary"] = temporary
    return descriptor, temporary


def spy_replace(source, destination):
    seen["replace"] = (source, destination)
    return real_replace(source, destination)


module.tempfile.mkstemp = spy_mkstemp
module.os.replace = spy_replace
try:
    module.write_atomic(target, '{"providers": {"omlx": {}}}\n', 0o640)
finally:
    module.tempfile.mkstemp = real_mkstemp
    module.os.replace = real_replace

# The bytes land in a temporary file beside the target and are renamed into
# place: a rename inside one directory is the step that cannot be half done.
assert os.path.dirname(seen["temporary"]) == workdir, seen
source, destination = seen["replace"]
assert os.path.dirname(source) == workdir, seen
assert destination == target, seen
assert not os.path.exists(seen["temporary"]), seen

data = json.load(open(target, encoding="utf-8"))
assert data == {"providers": {"omlx": {}}}, data
assert oct(os.stat(target).st_mode & 0o777) == oct(0o640), oct(os.stat(target).st_mode)
assert not [name for name in os.listdir(workdir) if name.startswith(".models.")], os.listdir(
    workdir
)
PY
    then
        pass "merger: the temporary file is written beside the target and renamed into place"
    else
        fail "merger: the temporary file is written beside the target and renamed into place" \
            "in-process check failed"
    fi
}

test_a_failed_write_leaves_the_original_intact() {
    local dir
    dir="$TMP/case-failed-write"
    mkdir -p "$dir"
    if python3 - "$MERGER" "$dir" <<'PY'
import importlib.util
import os
import sys

merger_path, workdir = sys.argv[1], sys.argv[2]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("merge_models", merger_path)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

target = os.path.join(workdir, "models.json")
original = '{"providers": {"other": {"models": [{"id": "om"}]}}}\n'
rendered = '{"providers": {"other": {"models": [{"id": "om"}]}, "omlx": {}}}\n'


def leftovers():
    return [name for name in os.listdir(workdir) if name.startswith(".models.")]


def reset():
    with open(target, "w", encoding="utf-8") as handle:
        handle.write(original)


def boom(*args, **kwargs):
    raise OSError(28, "No space left on device")


# Failure while the bytes are being flushed: the temporary file exists, the
# target has not been touched, and the temporary file is removed.
reset()
real_fsync = module.os.fsync
module.os.fsync = boom
try:
    try:
        module.write_atomic(target, rendered, None)
    except OSError:
        pass
    else:
        raise AssertionError("write_atomic did not raise on a failing fsync")
finally:
    module.os.fsync = real_fsync

assert open(target, encoding="utf-8").read() == original, open(target, encoding="utf-8").read()
assert leftovers() == [], leftovers()

# Failure at the rename: the complete new file was written, and the target still
# holds the previous document.
reset()
real_replace = module.os.replace
module.os.replace = boom
try:
    try:
        module.write_atomic(target, rendered, None)
    except OSError:
        pass
    else:
        raise AssertionError("write_atomic did not raise on a failing rename")
finally:
    module.os.replace = real_replace

assert open(target, encoding="utf-8").read() == original, open(target, encoding="utf-8").read()
assert leftovers() == [], leftovers()
PY
    then
        pass "merger: a write or rename failure leaves the original intact and no temporary behind"
    else
        fail "merger: a write or rename failure leaves the original intact and no temporary behind" \
            "in-process check failed"
    fi
}

test_merger_refuses_an_unreadable_target() {
    local dir
    dir="$TMP/case-refuse-read"
    mkdir -p "$dir/models.json"
    if python3 - "$MERGER" "$dir" <<'PY'
import contextlib
import importlib.util
import io
import os
import sys

merger_path, workdir = sys.argv[1], sys.argv[2]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("merge_models", merger_path)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

# A directory where the file should be: reading it raises OSError, which must
# become the documented refusal and not an uncaught traceback.
err = io.StringIO()
try:
    with contextlib.redirect_stderr(err):
        module.load_target(os.path.join(workdir, "models.json"))
except SystemExit as exc:
    assert exc.code == 1, exc.code
else:
    raise AssertionError("load_target accepted a directory")
message = err.getvalue()
assert "cannot be read" in message, message
assert "Traceback" not in message, message
PY
    then
        pass "merger: an unreadable target becomes a refusal, not a traceback"
    else
        fail "merger: an unreadable target becomes a refusal, not a traceback" \
            "in-process check failed"
    fi
}

# --- run -----------------------------------------------------------------

test_other_providers_keep_values_and_key_order
test_omlx_block_mirrors_served_models
test_repeated_sync_is_idempotent
test_backup_holds_previous_bytes_and_keeps_mode
test_dry_run_writes_nothing
test_empty_discovery_is_refused
test_allow_empty_accepts_an_empty_discovery
test_all_non_chat_discovery_is_refused_then_allowed
test_unusable_discovery_is_refused
test_failing_model_listing_is_refused
test_malformed_models_json_is_refused
test_non_object_documents_are_refused
test_non_object_omlx_block_is_refused
test_unreadable_target_is_refused_cleanly
test_help_documents_the_contract
test_atomic_write_uses_the_target_directory
test_a_failed_write_leaves_the_original_intact
test_merger_refuses_an_unreadable_target

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
