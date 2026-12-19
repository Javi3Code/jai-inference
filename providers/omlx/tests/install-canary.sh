#!/usr/bin/env bash
# Deterministic suite for the canary upgrade path of bash/install.sh
# (S1-S7 of odd/tasks/omlx-canary-upgrade.md).
#
# What makes it deterministic: no cargo, no real omlx-client, no vendor traffic
# and no arbitrary sleep anywhere.
#
#   - the candidate artifact is a stub script, injected through OMLX_BUILD_BIN,
#     which records `serve --port N` and then stays alive like a server;
#   - `curl` is a stub on PATH. It answers a canary port 2xx only when the
#     candidate itself has recorded that port, so a passing canary is proof the
#     candidate started, and a failing one never depends on timing. It answers
#     the served port 2xx only while the served binary still carries the marker
#     the test calls good, which is how "the new build does not come up" is
#     modelled without a real server;
#   - `launchctl` is a stub that records bootout/bootstrap, and `lsof` is a stub
#     that reports no listener, so the first canary port is always free;
#   - OMLX_VERIFY_DELAY=0 makes the bounded retry loops instant, so nothing waits
#     for a timeout to expire.
#
# Every path the installer can write lives under one scratch directory created
# by `mktemp -d`, with HOME pointing inside it: no run can reach ~/.local/bin,
# ~/Library/LaunchAgents or ~/ai_suite/configs, and the omlx model server on
# port 8000 is never started, reached or reconfigured.
#
# Usage: bash tests/install-canary.sh
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
INSTALL="$ROOT/bash/install.sh"
LABEL="com.javitxy.omlx-client-serve"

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

SCRATCH_HOME="$TMP/home"
PREFIX="$TMP/prefix"
PLIST="$SCRATCH_HOME/Library/LaunchAgents/$LABEL.plist"
CONFIG="$SCRATCH_HOME/configs/omlx/env.json"
SERVED="$PREFIX/omlx-client"
ARTIFACT="$TMP/artifact"
CURL_LOG="$TMP/curl.log"
LAUNCHCTL_LOG="$TMP/launchctl.log"
ARTIFACT_LOG="$TMP/artifact.log"
CARGO_LOG="$TMP/cargo.log"
export CURL_LOG LAUNCHCTL_LOG ARTIFACT_LOG CARGO_LOG

CANARY_PORT=18911
SERVE_PORT=18099
OLD_BINARY="#!/bin/sh
# the binary before the upgrade
printf 'old\n'
"
# The marker the stub curl looks for on the served path: it is what tells the
# served binary the one that answers.
CANDIDATE_MARKER="the candidate the upgrade installs"
OLD_MARKER="the binary before the upgrade"

mkdir -p "$TMP/bin" "$SCRATCH_HOME/configs/omlx" "$SCRATCH_HOME/Library/LaunchAgents" "$PREFIX"

# The candidate artifact. It records its arguments, and `serve` keeps it alive
# like a listening server; any other argument exits non-zero so a wrong flag can
# never look like a passing canary. A canary on 8000 or 8082 is refused outright:
# those are the model server and the served proxy, never disposable. The comment
# below is the marker the stub curl uses: the served path carries it only after
# this artifact has been installed.
cat >"$ARTIFACT" <<SH
#!/usr/bin/env bash
# $CANDIDATE_MARKER
printf '%s\\n' "\$*" >>"\$ARTIFACT_LOG"
if [ "\${1:-}" != "serve" ]; then
    printf 'stub artifact: unsupported subcommand %s\\n' "\${1:-}" >&2
    exit 2
fi
port=""
while [ \$# -gt 0 ]; do
    case "\$1" in
        --port)
            shift
            port="\${1:-}"
            ;;
    esac
    shift
done
case "\$port" in
    8000 | 8082 | "")
        printf 'stub artifact: refusing port %s\\n' "\${port:-none}" >&2
        exit 3
        ;;
esac
exec sleep 30
SH
chmod +x "$ARTIFACT"

# `curl -fsS -o /dev/null --max-time N URL`: the last http:// argument is the URL.
# Exit 0 means "2xx", so a stubbed success is a real 2xx for the caller.
cat >"$TMP/bin/curl" <<'SH'
#!/usr/bin/env bash
url=""
for arg in "$@"; do
    case "$arg" in
        http://*) url="$arg" ;;
    esac
done
printf '%s\n' "$url" >>"$CURL_LOG"
if [ -z "$url" ]; then
    printf 'stub curl: no URL in the arguments\n' >&2
    exit 2
fi
hostport="${url#http://}"
hostport="${hostport%%/*}"
port="${hostport##*:}"
# The served port answers only while the served binary is the one the test calls
# good: that is what "the new build does not come up" looks like.
if [ "$port" = "${STUB_SERVE_PORT:-}" ]; then
    if [ -n "${STUB_SERVICE_OK:-}" ] \
        && grep -qsF -- "$STUB_SERVICE_OK" "${STUB_SERVED:-}"; then
        exit 0
    fi
    exit 22
fi
# A canary port answers only when the candidate recorded starting there.
if [ "${STUB_CANDIDATE_SILENT:-0}" = "1" ]; then
    exit 7
fi
if grep -qsF -- "serve --port $port" "${ARTIFACT_LOG:-/nonexistent}"; then
    exit 0
fi
exit 7
SH

# `launchctl`: bootout/bootstrap are recorded and succeed.
cat >"$TMP/bin/launchctl" <<'SH'
#!/usr/bin/env bash
printf 'launchctl %s\n' "$*" >>"$LAUNCHCTL_LOG"
exit 0
SH

# `lsof`: nothing listens on any port, so the first canary port is free.
cat >"$TMP/bin/lsof" <<'SH'
#!/usr/bin/env bash
exit 1
SH

# `cargo`: records every invocation and succeeds without building. A test that
# expects the build step to run proves it by the recorded line; a test that
# expects the existing binary to be reused proves it by an empty log.
cat >"$TMP/bin/cargo" <<'SH'
#!/usr/bin/env bash
printf 'cargo %s\n' "$*" >>"$CARGO_LOG"
exit 0
SH

chmod +x "$TMP/bin/curl" "$TMP/bin/launchctl" "$TMP/bin/lsof" "$TMP/bin/cargo"

# A client config, so the served port comes from serve.port exactly as it does
# for a real install. Only the port is ever read by the installer.
cat >"$CONFIG" <<'JSON'
{
  "base_url": "http://127.0.0.1:8000/v1",
  "serve": {"port": 18099}
}
JSON

# put_served <content>: the binary that is served before the upgrade starts.
put_served() {
    printf '%s' "$1" >"$SERVED"
    chmod 755 "$SERVED"
}

# What the next run believes: the artifact path, whether the candidate ever
# records starting, and the marker that tells the stub curl the served binary is
# the one that answers. reset_run restores the defaults.
BUILD_BIN="$ARTIFACT"
CANDIDATE_SILENT=0
SERVICE_OK=""

# run_install [ARGS...]: install.sh with an isolated HOME, the stub artifact and
# the stub tools, against the scratch prefix. `env` keeps the run's knobs local:
# nothing here is inherited from the caller's shell.
run_install() {
    env \
        HOME="$SCRATCH_HOME" \
        PATH="$TMP/bin:$PATH" \
        OMLX_INSTALL_PREFIX="$PREFIX" \
        OMLX_RC_FILE="$SCRATCH_HOME/.zshrc" \
        OMLX_GENTLE_DIR="$SCRATCH_HOME/.gentle-shell" \
        OMLX_CONFIG="$CONFIG" \
        OMLX_PLIST_DIR="$SCRATCH_HOME/Library/LaunchAgents" \
        OMLX_LOG_DIR="$SCRATCH_HOME/Library/Logs" \
        OMLX_REQUEST_LOG="$SCRATCH_HOME/omlx-requests.jsonl" \
        OMLX_BUILD_BIN="$BUILD_BIN" \
        OMLX_CANARY_PORT="$CANARY_PORT" \
        OMLX_VERIFY_ATTEMPTS="40" \
        OMLX_VERIFY_DELAY="0" \
        STUB_SERVE_PORT="$SERVE_PORT" \
        STUB_SERVED="$SERVED" \
        STUB_SERVICE_OK="$SERVICE_OK" \
        STUB_CANDIDATE_SILENT="$CANDIDATE_SILENT" \
        bash "$INSTALL" "$@"
}

# reset_run: a clean log set and a fresh served binary before each test.
reset_run() {
    : >"$CURL_LOG"
    : >"$LAUNCHCTL_LOG"
    : >"$ARTIFACT_LOG"
    rm -rf "$SCRATCH_HOME/.zshrc" "$SCRATCH_HOME/Library/LaunchAgents" \
        "$SCRATCH_HOME/Library/Logs" "$SCRATCH_HOME/.gentle-shell"
    mkdir -p "$SCRATCH_HOME/Library/LaunchAgents"
    rm -f "$PREFIX/.omlx-client.previous" "$PREFIX/.omlx-client.new"
    put_served "$OLD_BINARY"
    # The artifact starts every run fresh (newer than any repo source), so the
    # freshness check reuses it; the stale tests set an old mtime themselves.
    touch "$ARTIFACT"
    BUILD_BIN="$ARTIFACT"
    CANDIDATE_SILENT=0
    SERVICE_OK="$CANDIDATE_MARKER"
}

# leftovers <dir>: the rollback copy or the staged file, when either is still
# there. Prints nothing when the directory is clean.
leftovers() {
    local path found=""
    for path in "$1/.omlx-client.previous" "$1/.omlx-client.new"; do
        if [ -e "$path" ]; then
            found="$found${path##*/} "
        fi
    done
    printf '%s\n' "$found"
}

sha_of() {
    shasum -a 256 "$1" | awk '{print $1}'
}

inode_of() {
    stat -f '%i' "$1"
}

contains() {
    local file="$1" needle="$2"
    grep -qF -- "$needle" "$file"
}

# --- tests ----------------------------------------------------------------

# S2, S4, S5: a passing canary, a new-vnode replacement, a restart and a verified
# service. The served port is not overridden, so this also proves it is read from
# serve.port in the client config.
test_canary_passes_and_replaces_through_a_new_vnode() {
    local out="$TMP/out1" err="$TMP/err1" code before_sha before_inode
    reset_run
    before_sha="$(sha_of "$SERVED")"
    before_inode="$(inode_of "$SERVED")"

    run_install --launchd >"$out" 2>"$err"
    code=$?

    if [ "$code" -ne 0 ]; then
        fail "canary: a passing canary installs the candidate" \
            "exit $code: $(cat "$err")"
        return
    fi
    if contains "$out" "canary passed: the candidate answered /healthz and /v1/models on port $CANARY_PORT"; then
        pass "canary: a passing canary installs the candidate"
    else
        fail "canary: a passing canary installs the candidate" "output: $(cat "$out")"
    fi

    # S2: both endpoints on the disposable port, then the process is stopped.
    if contains "$CURL_LOG" ":$CANARY_PORT/healthz" \
        && contains "$CURL_LOG" ":$CANARY_PORT/v1/models"; then
        pass "canary: it asks GET /healthz and GET /v1/models on the disposable port"
    else
        fail "canary: it asks GET /healthz and GET /v1/models on the disposable port" \
            "curl log: $(cat "$CURL_LOG")"
    fi
    if grep -qE ':(8000|8082)/' "$CURL_LOG"; then
        fail "canary: the canary port is never 8000 or 8082" "$(cat "$CURL_LOG")"
    else
        pass "canary: the canary port is never 8000 or 8082"
    fi

    # S4: new content, and a new vnode (the inode of the served path changed).
    if [ "$(sha_of "$SERVED")" != "$before_sha" ] \
        && contains "$SERVED" "$CANDIDATE_MARKER"; then
        pass "upgrade: the served path holds the candidate"
    else
        fail "upgrade: the served path holds the candidate" "sha $before_sha -> $(sha_of "$SERVED")"
    fi
    if [ "$(inode_of "$SERVED")" != "$before_inode" ]; then
        pass "upgrade: the served path got a new vnode"
    else
        fail "upgrade: the served path got a new vnode" "inode stayed $before_inode"
    fi
    if [ ! -e "$PREFIX/.omlx-client.previous" ] && [ ! -e "$PREFIX/.omlx-client.new" ]; then
        pass "upgrade: no rollback copy or staged file is left behind"
    else
        fail "upgrade: no rollback copy or staged file is left behind" \
            "$(ls -a "$PREFIX")"
    fi

    # S5: bootout + bootstrap, never kickstart; the service is verified on the
    # port the client config declares.
    if contains "$LAUNCHCTL_LOG" "launchctl bootout gui/" \
        && contains "$LAUNCHCTL_LOG" "launchctl bootstrap gui/" \
        && ! contains "$LAUNCHCTL_LOG" "kickstart"; then
        pass "restart: bootout then bootstrap, never kickstart"
    else
        fail "restart: bootout then bootstrap, never kickstart" "$(cat "$LAUNCHCTL_LOG")"
    fi
    if contains "$CURL_LOG" ":$SERVE_PORT/healthz" \
        && contains "$out" "the upgraded service answers /healthz on port $SERVE_PORT"; then
        pass "verify: the upgraded service is checked on serve.port from the config"
    else
        fail "verify: the upgraded service is checked on serve.port from the config" \
            "curl log: $(cat "$CURL_LOG"), output: $(cat "$out")"
    fi
}

# S2: a candidate that starts but never answers must fail closed, before the
# served binary is replaced.
test_canary_that_never_answers_leaves_the_served_binary_alone() {
    local out="$TMP/out2" err="$TMP/err2" code before_sha
    reset_run
    before_sha="$(sha_of "$SERVED")"

    CANDIDATE_SILENT=1
    run_install --launchd >"$out" 2>"$err"
    code=$?

    if [ "$code" -ne 0 ]; then
        pass "canary: a canary that never answers fails the install"
    else
        fail "canary: a canary that never answers fails the install" "exit 0"
        return
    fi
    if contains "$err" "canary failed" && contains "$err" "port $CANARY_PORT"; then
        pass "canary: the failure names the canary and its port"
    else
        fail "canary: the failure names the canary and its port" "$(cat "$err")"
    fi
    if [ "$(sha_of "$SERVED")" = "$before_sha" ] && [ ! -e "$PREFIX/.omlx-client.previous" ]; then
        pass "canary: the served binary was neither replaced nor copied"
    else
        fail "canary: the served binary was neither replaced nor copied" "$(ls -a "$PREFIX")"
    fi
    if [ ! -s "$LAUNCHCTL_LOG" ] && ! contains "$CURL_LOG" ":$SERVE_PORT/"; then
        pass "canary: no agent was restarted and the service was not probed"
    else
        fail "canary: no agent was restarted and the service was not probed" \
            "launchctl: $(cat "$LAUNCHCTL_LOG"), curl: $(cat "$CURL_LOG")"
    fi
}

# S3: a missing or non-executable artifact is refused before anything touches the
# served binary. This is the incident: a redeploy removed it, the copy failed and
# the proxy stayed down.
test_missing_artifact_fails_closed() {
    local out="$TMP/out3" err="$TMP/err3" code before_sha path missing
    local absent="$TMP/absent-artifact"
    local notexec="$TMP/not-executable-artifact"
    printf 'x\n' >"$notexec"
    chmod 644 "$notexec"

    for missing in absent notexec; do
        case "$missing" in
            absent) path="$absent" ;;
            *) path="$notexec" ;;
        esac
        reset_run
        before_sha="$(sha_of "$SERVED")"
        BUILD_BIN="$path"
        run_install --no-build >"$out" 2>"$err"
        code=$?
        if [ "$code" -ne 0 ]; then
            pass "preflight: a $missing artifact fails the install"
        else
            fail "preflight: a $missing artifact fails the install" "exit 0"
            continue
        fi
        if contains "$err" "preflight failed" && contains "$err" "$path"; then
            pass "preflight: the $missing artifact is named"
        else
            fail "preflight: the $missing artifact is named" "$(cat "$err")"
        fi
        if [ "$(sha_of "$SERVED")" = "$before_sha" ] && [ ! -e "$PREFIX/.omlx-client.previous" ]; then
            pass "preflight: the served binary is untouched ($missing artifact)"
        else
            fail "preflight: the served binary is untouched ($missing artifact)" "$(ls -a "$PREFIX")"
        fi
        if [ ! -s "$LAUNCHCTL_LOG" ] && [ ! -s "$CURL_LOG" ]; then
            pass "preflight: nothing was restarted and no endpoint was probed ($missing artifact)"
        else
            fail "preflight: nothing was restarted and no endpoint was probed ($missing artifact)" \
                "launchctl: $(cat "$LAUNCHCTL_LOG"), curl: $(cat "$CURL_LOG")"
        fi
    done
}

# S5: the upgraded service does not answer, so the previous binary comes back by
# the same mv rule, the agent restarts again, the restored service is verified,
# and the install exits non-zero naming the rollback.
test_post_deploy_failure_rolls_back() {
    local out="$TMP/out4" err="$TMP/err4" code before_sha bootstraps
    reset_run
    before_sha="$(sha_of "$SERVED")"

    # The served port answers only while the old binary is in place: the
    # upgrade itself is what breaks it.
    SERVICE_OK="$OLD_MARKER"
    run_install --launchd >"$out" 2>"$err"
    code=$?

    if [ "$code" -ne 0 ]; then
        pass "rollback: a dead upgraded service fails the install"
    else
        fail "rollback: a dead upgraded service fails the install" "exit 0"
        return
    fi
    if contains "$err" "rollback"; then
        pass "rollback: the failure names the rollback"
    else
        fail "rollback: the failure names the rollback" "$(cat "$err")"
    fi
    if [ "$(sha_of "$SERVED")" = "$before_sha" ]; then
        pass "rollback: the previous binary is served again"
    else
        fail "rollback: the previous binary is served again" "$(cat "$SERVED")"
    fi
    bootstraps="$(grep -c 'launchctl bootstrap' "$LAUNCHCTL_LOG" || true)"
    if [ "$bootstraps" = "2" ] && ! contains "$LAUNCHCTL_LOG" "kickstart"; then
        pass "rollback: the agent is restarted again after the restore"
    else
        fail "rollback: the agent is restarted again after the restore" \
            "$bootstraps bootstrap(s): $(cat "$LAUNCHCTL_LOG")"
    fi
    if contains "$err" "the restored service answers /healthz on port $SERVE_PORT"; then
        pass "rollback: the restored service is verified"
    else
        fail "rollback: the restored service is verified" "$(cat "$err")"
    fi
    if [ -z "$(leftovers "$PREFIX")" ]; then
        pass "rollback: no stale copy is left in the prefix"
    else
        fail "rollback: no stale copy is left in the prefix" "$(ls -a "$PREFIX")"
    fi
}

# S6: --no-canary skips S2 only, says so, and keeps the rest.
test_no_canary_skips_only_the_canary() {
    local out="$TMP/out5" err="$TMP/err5" code
    reset_run

    CANDIDATE_SILENT=1
    run_install --no-canary --launchd >"$out" 2>"$err"
    code=$?

    if [ "$code" -eq 0 ]; then
        pass "no-canary: the install succeeds even though the canary would fail"
    else
        fail "no-canary: the install succeeds even though the canary would fail" \
            "exit $code: $(cat "$err")"
        return
    fi
    if contains "$out" "--no-canary: skipped the canary"; then
        pass "no-canary: it says the canary was skipped"
    else
        fail "no-canary: it says the canary was skipped" "$(cat "$out")"
    fi
    if ! contains "$CURL_LOG" ":$CANARY_PORT/"; then
        pass "no-canary: the disposable port is never probed"
    else
        fail "no-canary: the disposable port is never probed" "$(cat "$CURL_LOG")"
    fi
    if contains "$SERVED" "$CANDIDATE_MARKER" \
        && contains "$CURL_LOG" ":$SERVE_PORT/healthz"; then
        pass "no-canary: the replacement and the post-deploy check still run"
    else
        fail "no-canary: the replacement and the post-deploy check still run" \
            "output: $(cat "$out"), curl: $(cat "$CURL_LOG")"
    fi
}

# S6: --dry-run prints the whole plan, including the canary and the rollback, and
# changes nothing.
test_dry_run_prints_the_plan_and_changes_nothing() {
    local out="$TMP/out6" err="$TMP/err6" code before_sha
    reset_run
    before_sha="$(sha_of "$SERVED")"

    run_install --dry-run --launchd >"$out" 2>"$err"
    code=$?

    if [ "$code" -eq 0 ]; then
        pass "dry-run: the plan exits 0"
    else
        fail "dry-run: the plan exits 0" "exit $code: $(cat "$err")"
        return
    fi
    if contains "$out" "would start $ARTIFACT on the first free port from $CANARY_PORT"; then
        pass "dry-run: the plan names the canary"
    else
        fail "dry-run: the plan names the canary" "$(cat "$out")"
    fi
    if contains "$out" "would write $PREFIX/.omlx-client.new and mv it onto $PREFIX/omlx-client"; then
        pass "dry-run: the plan names the temporary file and the mv"
    else
        fail "dry-run: the plan names the temporary file and the mv" "$(cat "$out")"
    fi
    if contains "$out" "would restart the launchd agent $LABEL" \
        && contains "$out" "would verify GET http://127.0.0.1:$SERVE_PORT/healthz"; then
        pass "dry-run: the plan names the restart and the verification"
    else
        fail "dry-run: the plan names the restart and the verification" "$(cat "$out")"
    fi
    if contains "$out" "on failure: restore $PREFIX/.omlx-client.previous"; then
        pass "dry-run: the plan names the rollback"
    else
        fail "dry-run: the plan names the rollback" "$(cat "$out")"
    fi

    if [ "$(sha_of "$SERVED")" = "$before_sha" ] \
        && [ -z "$(leftovers "$PREFIX")" ]; then
        pass "dry-run: the served binary and the prefix are unchanged"
    else
        fail "dry-run: the served binary and the prefix are unchanged" "$(ls -a "$PREFIX")"
    fi
    if [ ! -e "$PLIST" ] && [ -z "$(cat "$LAUNCHCTL_LOG" "$CURL_LOG" "$ARTIFACT_LOG")" ]; then
        pass "dry-run: no agent, no probe and no candidate process"
    else
        fail "dry-run: no agent, no probe and no candidate process" \
            "plist: $(ls -a "$(dirname "$PLIST")"), launchctl: $(cat "$LAUNCHCTL_LOG")"
    fi
}

# The two flags are documented where an operator looks for them.
test_help_documents_the_new_flags() {
    local out="$TMP/out7" code
    bash "$INSTALL" --help >"$out" 2>&1
    code=$?
    if [ "$code" -eq 0 ] && contains "$out" "--no-canary" && contains "$out" "--dry-run"; then
        pass "help: --help documents --dry-run and --no-canary"
    else
        fail "help: --help documents --dry-run and --no-canary" "exit $code: $(cat "$out")"
    fi
    if contains "$out" "OMLX_BUILD_BIN"; then
        pass "help: --help documents the artifact injection point"
    else
        fail "help: --help documents the artifact injection point" "$(cat "$out")"
    fi
}

# PRESERVE: the uninstall path still removes the binary and stops the agent, and
# an unknown argument is still refused.
test_uninstall_and_unknown_argument_still_work() {
    local out="$TMP/out8" err="$TMP/err8" code
    reset_run
    run_install --launchd >"$TMP/out8a" 2>&1
    run_install --uninstall >"$out" 2>"$err"
    code=$?
    if [ "$code" -eq 0 ] && [ ! -e "$SERVED" ] \
        && contains "$LAUNCHCTL_LOG" "launchctl bootout gui/"; then
        pass "uninstall: the binary is removed and the agent is stopped"
    else
        fail "uninstall: the binary is removed and the agent is stopped" \
            "exit $code: $(cat "$err")"
    fi

    reset_run
    run_install --bogus >"$out" 2>"$err"
    code=$?
    if [ "$code" -eq 2 ] && contains "$err" "unknown argument --bogus"; then
        pass "arguments: an unknown flag is still refused with exit 2"
    else
        fail "arguments: an unknown flag is still refused with exit 2" \
            "exit $code: $(cat "$err")"
    fi
}

# S9: --no-build is the explicit opt-out: even a stale candidate is reused and
# cargo never runs.
test_no_build_reuses_a_stale_candidate() {
    local out="$TMP/out9" err="$TMP/err9" code
    reset_run
    : >"$CARGO_LOG"
    touch -t 202001010000 "$ARTIFACT"

    run_install --no-build --no-canary >"$out" 2>"$err"
    code=$?

    if [ "$code" -eq 0 ]; then
        pass "freshness: --no-build reuses a stale candidate and succeeds"
    else
        fail "freshness: --no-build reuses a stale candidate and succeeds" \
            "exit $code: $(cat "$err")"
    fi
    if [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: --no-build never runs cargo"
    else
        fail "freshness: --no-build never runs cargo" "$(cat "$CARGO_LOG")"
    fi
    if contains "$SERVED" "$CANDIDATE_MARKER"; then
        pass "freshness: --no-build still installs the candidate"
    else
        fail "freshness: --no-build still installs the candidate" "$(cat "$SERVED")"
    fi
}

# S9: a candidate older than the sources it links must trigger the rebuild —
# the live defect deployed a stale release binary over changed crates.
test_stale_candidate_triggers_a_rebuild() {
    local out="$TMP/out10" err="$TMP/err10" code
    reset_run
    : >"$CARGO_LOG"
    touch -t 202001010000 "$ARTIFACT"

    run_install --no-canary >"$out" 2>"$err"
    code=$?

    if [ "$code" -eq 0 ]; then
        pass "freshness: a stale candidate rebuilds and the install completes"
    else
        fail "freshness: a stale candidate rebuilds and the install completes" \
            "exit $code: $(cat "$err")"
    fi
    if contains "$out" "workspace sources are newer than $ARTIFACT" \
        && contains "$out" "building (cargo build --release)"; then
        pass "freshness: it names the stale candidate and rebuilds"
    else
        fail "freshness: it names the stale candidate and rebuilds" "$(cat "$out")"
    fi
    if contains "$CARGO_LOG" "build --release --manifest-path $ROOT/Cargo.toml"; then
        pass "freshness: cargo build --release actually ran"
    else
        fail "freshness: cargo build --release actually ran" "$(cat "$CARGO_LOG")"
    fi
    if contains "$SERVED" "$CANDIDATE_MARKER"; then
        pass "freshness: the rebuilt candidate is the one served"
    else
        fail "freshness: the rebuilt candidate is the one served" "$(cat "$SERVED")"
    fi
}

# S9: the dry-run plan shows the rebuild decision without running cargo.
test_stale_candidate_in_dry_run_would_rebuild() {
    local out="$TMP/out11" code
    reset_run
    : >"$CARGO_LOG"
    touch -t 202001010000 "$ARTIFACT"

    run_install --dry-run >"$out" 2>&1
    code=$?

    if [ "$code" -eq 0 ] && contains "$out" "workspace sources are newer than $ARTIFACT" \
        && contains "$out" "would build with cargo build --release"; then
        pass "freshness: dry-run names the stale candidate and would rebuild"
    else
        fail "freshness: dry-run names the stale candidate and would rebuild" \
            "exit $code: $(cat "$out")"
    fi
    if [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: dry-run never runs cargo"
    else
        fail "freshness: dry-run never runs cargo" "$(cat "$CARGO_LOG")"
    fi
}

# PRESERVE: a fresh candidate is still reused with "binary already built" and
# cargo never runs — the historical behavior the freshness check must not break.
test_fresh_candidate_is_reused_without_cargo() {
    local out="$TMP/out12" code
    reset_run
    : >"$CARGO_LOG"

    run_install --dry-run >"$out" 2>&1
    code=$?

    if [ "$code" -eq 0 ] && contains "$out" "binary already built"; then
        pass "freshness: a fresh candidate is reused as before"
    else
        fail "freshness: a fresh candidate is reused as before" \
            "exit $code: $(cat "$out")"
    fi
    if [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: a fresh candidate never runs cargo"
    else
        fail "freshness: a fresh candidate never runs cargo" "$(cat "$CARGO_LOG")"
    fi
}

# --- freshness surface (S12) -----------------------------------------------

# make_fake_checkout <parent>: a minimal checkout under <parent>/checkout whose
# Cargo.toml path-depends on <parent>/dep. Every file the fake checkout links is
# dated 2020, so the fresh candidate (touched now by reset_run) is fresh there by
# construction. The copied installer lets the freshness tests point the scanner at
# these roots without touching the real repository.
make_fake_checkout() {
    local parent="$1" fake="$1/checkout"
    mkdir -p "$fake/bash" "$fake/src" "$fake/assets" "$parent/dep/src"
    cp "$INSTALL" "$fake/bash/install.sh"
    cat >"$fake/Cargo.toml" <<'TOML'
[package]
name = "omlx-client"
version = "0.1.0"

[dependencies]
rate-limiter-adapter = { path = "../dep" }
TOML
    printf 'fn main() {}\n' >"$fake/src/main.rs"
    printf 'pub fn lib() {}\n' >"$parent/dep/src/lib.rs"
    printf '[package]\nname = "rate-limiter-adapter"\nversion = "0.1.0"\n' >"$parent/dep/Cargo.toml"
    printf 'asset\n' >"$fake/assets/config.txt"
    touch -t 202001010000 "$fake/bash/install.sh" "$fake/Cargo.toml" \
        "$fake/src/main.rs" "$fake/assets/config.txt" \
        "$parent/dep/Cargo.toml" "$parent/dep/src/lib.rs"
    printf '%s\n' "$fake"
}

# run_fake_install <fake_root> [ARGS...]: install.sh inside a fake checkout, with
# the same isolated environment run_install uses.
run_fake_install() {
    local fake="$1"; shift
    env \
        HOME="$SCRATCH_HOME" \
        PATH="$TMP/bin:$PATH" \
        OMLX_INSTALL_PREFIX="$PREFIX" \
        OMLX_RC_FILE="$SCRATCH_HOME/.zshrc" \
        OMLX_GENTLE_DIR="$SCRATCH_HOME/.gentle-shell" \
        OMLX_CONFIG="$CONFIG" \
        OMLX_PLIST_DIR="$SCRATCH_HOME/Library/LaunchAgents" \
        OMLX_LOG_DIR="$SCRATCH_HOME/Library/Logs" \
        OMLX_REQUEST_LOG="$SCRATCH_HOME/omlx-requests.jsonl" \
        OMLX_BUILD_BIN="$BUILD_BIN" \
        OMLX_CANARY_PORT="$CANARY_PORT" \
        OMLX_VERIFY_ATTEMPTS="40" \
        OMLX_VERIFY_DELAY="0" \
        STUB_SERVE_PORT="$SERVE_PORT" \
        STUB_SERVED="$SERVED" \
        STUB_SERVICE_OK="$SERVICE_OK" \
        STUB_CANDIDATE_SILENT="$CANDIDATE_SILENT" \
        bash "$fake/bash/install.sh" "$@"
}

# S12: the freshness scan covers every file under the linked roots, not only
# *.rs and Cargo.toml — a non-source asset edited after the candidate must
# trigger the rebuild, and a fresh candidate over an all-old tree is still
# reused without cargo.
test_non_source_file_newer_than_the_candidate_triggers_a_rebuild() {
    local out="$TMP/out13" out2="$TMP/out13b" err="$TMP/err13" code fake
    reset_run
    : >"$CARGO_LOG"
    fake="$(make_fake_checkout "$TMP/fresh-a")"

    run_fake_install "$fake" --dry-run >"$out" 2>"$err"
    code=$?
    if [ "$code" -eq 0 ] && contains "$out" "binary already built" && [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: a fresh candidate is reused over an all-old fake checkout"
    else
        fail "freshness: a fresh candidate is reused over an all-old fake checkout" \
            "exit $code: $(cat "$err") $(cat "$out")"
        return
    fi

    # Neither .rs nor Cargo.toml: under the old *.rs-only scan this edit was
    # invisible and the stale candidate would have shipped.
    touch "$fake/assets/notes.md"
    run_fake_install "$fake" --dry-run >"$out2" 2>"$err"
    code=$?
    if [ "$code" -eq 0 ] && contains "$out2" "workspace sources are newer than $ARTIFACT" \
        && contains "$out2" "would build with cargo build --release"; then
        pass "freshness: a non-.rs/non-Cargo.toml file newer than the candidate rebuilds"
    else
        fail "freshness: a non-.rs/non-Cargo.toml file newer than the candidate rebuilds" \
            "exit $code: $(cat "$err") $(cat "$out2")"
    fi
    if [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: the dry-run rebuild decision never runs cargo"
    else
        fail "freshness: the dry-run rebuild decision never runs cargo" "$(cat "$CARGO_LOG")"
    fi
}

# S12: find -newer is strict, so a source edited within the same second as the
# candidate build was missed. A source whose mtime is not older than the
# candidate (>=) counts as stale.
test_same_second_source_edit_triggers_a_rebuild() {
    local out="$TMP/out14" err="$TMP/err14" code fake ts
    reset_run
    : >"$CARGO_LOG"
    fake="$(make_fake_checkout "$TMP/fresh-b")"

    # Pin one source to the candidate's exact second (find -newer compares
    # strictly, so only a >= comparison can see it).
    ts="$(date -r "$ARTIFACT" +%Y%m%d%H%M.%S)"
    touch -t "$ts" "$fake/src/main.rs"

    run_fake_install "$fake" --dry-run >"$out" 2>"$err"
    code=$?
    if [ "$code" -eq 0 ] && contains "$out" "workspace sources are newer than $ARTIFACT" \
        && contains "$out" "would build with cargo build --release"; then
        pass "freshness: a source edited in the candidate's own second counts as stale"
    else
        fail "freshness: a source edited in the candidate's own second counts as stale" \
            "exit $code: $(cat "$err") $(cat "$out")"
    fi
    if [ ! -s "$CARGO_LOG" ]; then
        pass "freshness: the same-second dry-run decision never runs cargo"
    else
        fail "freshness: the same-second dry-run decision never runs cargo" "$(cat "$CARGO_LOG")"
    fi
}

# --- run ------------------------------------------------------------------

test_canary_passes_and_replaces_through_a_new_vnode
test_canary_that_never_answers_leaves_the_served_binary_alone
test_missing_artifact_fails_closed
test_post_deploy_failure_rolls_back
test_no_canary_skips_only_the_canary
test_dry_run_prints_the_plan_and_changes_nothing
test_help_documents_the_new_flags
test_uninstall_and_unknown_argument_still_work
test_no_build_reuses_a_stale_candidate
test_stale_candidate_triggers_a_rebuild
test_stale_candidate_in_dry_run_would_rebuild
test_fresh_candidate_is_reused_without_cargo
test_non_source_file_newer_than_the_candidate_triggers_a_rebuild
test_same_second_source_edit_triggers_a_rebuild

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
