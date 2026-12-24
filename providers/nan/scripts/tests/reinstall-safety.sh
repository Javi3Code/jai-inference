#!/usr/bin/env bash
# Deterministic suite for the reinstall safety of install-gentle-shell.sh
# (S8): the fine canary, the atomic binary swap that keeps the previous
# version, and the bootout-then-bootstrap restart that never leaves the port
# closed nor the old binary silently running.
#
# What makes it deterministic and harmless:
#   - no live launchd, no real relay, no network. `launchctl` is a stateful
#     mock: bootout unloads the job (a no-op when it is not loaded), a
#     bootstrap over a still-loaded job fails with the exact error the
#     2026-12-19 live reinstall showed ("Bootstrap failed: 5: Input/output
#     error"), and a bootstrap of an unloaded job loads it and records the
#     plist path it loaded. `curl` is a pattern-aware stub and `uname`
#     pretends to be Darwin, so no run can touch a real job or endpoint.
#   - the candidate binary is a staged fixture that prints a version marker
#     (and optionally records its argv), so "which binary is installed and
#     running" is observable byte for byte.
#   - no build and no sleep: every path the installer can touch lives under
#     one `mktemp -d` directory that HOME points into, so the real
#     ~/.local/bin, ~/Library/LaunchAgents and configs are never read or
#     written.
#   - the canary handshake is synchronous, never sleep-based luck: the
#     candidate writes its argv atomically (temp file + rename, so the file
#     appears only complete), and with FAKE_CURL_CANARY_ACK set the curl stub
#     refuses /healthz while that file does not exist — exactly the proof a
#     real relay gives it: the candidate cannot "answer" /healthz before it has
#     run. The installer's SIGTERM after a passed poll therefore can never race
#     the candidate's write.
#
# Usage: bash scripts/tests/reinstall-safety.sh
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

# The Python helpers are run through the scripts under test, never imported;
# this only guarantees no __pycache__ is written next to the scratch fixtures.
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

# --- fixtures -------------------------------------------------------------

SCRATCH_TMP="$TMP/scratch-temp"
mkdir -p "$SCRATCH_TMP"

GATES_FIXTURE="$TMP/gates.json"
printf '{"limits": {}, "providers": [{"id": "nan"}]}\n' >"$GATES_FIXTURE"

LIMITS_FIXTURE="$TMP/limits.json"
printf '{"maxConcurrent": 7, "requestsPerMinute": 60}\n' >"$LIMITS_FIXTURE"

LABEL="com.javitxy.nan-proxy"
PLIST_NAME="$LABEL.plist"
RELAY_LISTEN="127.0.0.1:8083"

# Three stubs on PATH: the stateful launchd mock, the pattern-aware curl and
# `uname`, so the installer's macOS guard is satisfied on any host.
STUB="$TMP/stub"
mkdir -p "$STUB"

cat >"$STUB/launchctl" <<'SH'
#!/usr/bin/env bash
# Stateful launchd mock: bootout unloads the job (a no-op when it is not
# loaded), bootstrap over a loaded job fails with the error the live reinstall
# showed, bootstrap of an unloaded job loads it and records the plist path.
# FAKE_LAUNCHCTL_BOOTSTRAP_FAIL makes every bootstrap fail, loaded or not.
printf 'launchctl %s\n' "$*" >>"${FAKE_LOG:?}"
state_dir="${FAKE_LAUNCHCTL_STATE:?}"
mkdir -p "$state_dir" 2>/dev/null || true
command_name="${1:-}"
case "$command_name" in
    bootout)
        target="${2:-}"
        label="${target##*/}"
        rm -f "$state_dir/$label.state" "$state_dir/$label.plist"
        exit 0
        ;;
    bootstrap)
        plist="${3:-}"
        label="$(basename -- "$plist" .plist)"
        if [ -n "${FAKE_LAUNCHCTL_BOOTSTRAP_FAIL:-}" ] || [ -f "$state_dir/$label.state" ]; then
            printf 'Bootstrap failed: 5: Input/output error\n' >&2
            exit 5
        fi
        : >"$state_dir/$label.state"
        printf '%s\n' "$plist" >"$state_dir/$label.plist"
        exit 0
        ;;
    print)
        target="${2:-}"
        label="${target##*/}"
        [ -f "$state_dir/$label.state" ] || exit 113
        exit 0
        ;;
    *)
        exit 0
        ;;
esac
SH
chmod +x "$STUB/launchctl"

cat >"$STUB/curl" <<'SH'
#!/usr/bin/env bash
# Pattern-aware curl mock: every call is recorded; a call whose arguments
# contain FAKE_CURL_FAIL_PATTERN fails — the first FAKE_CURL_FAIL_FIRST of
# them, or all of them when FAKE_CURL_FAIL_FIRST is unset or empty.
# With FAKE_CURL_CANARY_ACK set, a /healthz call fails while that ack file does
# not exist: the candidate acks by writing it atomically, so the installer can
# only pass the canary once the candidate has run and completed the write — the
# same proof a real relay's /healthz gives, and what keeps the installer's
# kill-after-pass from racing the candidate's write.
printf 'curl %s\n' "$*" >>"${FAKE_LOG:?}"
ack="${FAKE_CURL_CANARY_ACK:-}"
if [ -n "$ack" ] && [[ $* == */healthz* ]] && [ ! -f "$ack" ]; then
    exit 1
fi
pattern="${FAKE_CURL_FAIL_PATTERN:-}"
if [ -n "$pattern" ] && [[ $* == *"$pattern"* ]]; then
    first="${FAKE_CURL_FAIL_FIRST:-}"
    counter="${FAKE_LOG}.curl-fail"
    count=$(cat "$counter" 2>/dev/null || printf '0\n')
    count=$((count + 1))
    printf '%s\n' "$count" >"$counter"
    if [ -z "$first" ] || [ "$count" -le "$first" ]; then
        exit 1
    fi
fi
exit 0
SH
chmod +x "$STUB/curl"

cat >"$STUB/uname" <<'SH'
#!/usr/bin/env bash
printf 'Darwin\n'
SH
chmod +x "$STUB/uname"

# The scripts under test are staged, unmodified, into a scratch checkout: the
# installer derives its root from its own path and needs an executable
# bin/nan-proxy there, and staging is how the fixture candidate is provided
# without writing inside this repository.
STAGE_NAN="$TMP/stage/providers/nan"
mkdir -p "$STAGE_NAN/scripts" "$STAGE_NAN/bin"
cp "$INSTALLER" "$STAGE_NAN/scripts/install-gentle-shell.sh"
STAGED_INSTALLER="$STAGE_NAN/scripts/install-gentle-shell.sh"

# fixture_relay <marker>: the candidate binary of one version. The installed
# copy is this script verbatim, so the marker names the installed version; the
# optional FAKE_CANARY_ARGV_LOG records the argv the canary ran it with. The
# record is written atomically (temp file + rename): the file appears only
# complete, which is what lets the curl stub's ack gate (see the stub above)
# promise the installer's kill-after-pass never races this write.
fixture_relay() {
    local marker="$1"
    cat >"$STAGE_NAN/bin/nan-proxy" <<SH
#!/usr/bin/env bash
if [ -n "\${FAKE_CANARY_ARGV_LOG:-}" ]; then
    tmp="\$FAKE_CANARY_ARGV_LOG.tmp.\$\$"
    printf '%s\n' "\$@" >"\$tmp"
    mv -f "\$tmp" "\$FAKE_CANARY_ARGV_LOG"
fi
printf '%s\n' '$marker'
SH
    chmod +x "$STAGE_NAN/bin/nan-proxy"
}

case_dir() {
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    printf '%s\n' "$dir"
}

# install_case <case-dir> [env NAME=VAL]... [-- <installer args...>]: a full
# install against the scratch checkout with the stubs on PATH and every path
# under the case directory. Env assignments come first; installer arguments
# come after the `--` separator.
install_case() {
    local dir="$1"
    shift
    local envs=() args=() arg mode=env
    for arg in "$@"; do
        case "$arg" in
            --) mode=args ;;
            *)
                if [ "$mode" = env ]; then
                    envs+=("$arg")
                else
                    args+=("$arg")
                fi
                ;;
        esac
    done
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        PYTHONDONTWRITEBYTECODE=1 \
        FAKE_LOG="$dir/stub.log" \
        FAKE_LAUNCHCTL_STATE="$dir/launchctl-state" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        "${envs[@]+"${envs[@]}"}" \
        bash "$STAGED_INSTALLER" --no-build --gates "$GATES_FIXTURE" "${args[@]+"${args[@]}"}"
}

installed_bin() { printf '%s\n' "$1/home/.local/bin/nan-proxy"; }
case_plist() { printf '%s\n' "$1/home/Library/LaunchAgents/$PLIST_NAME"; }
job_loaded() { [ -f "$1/launchctl-state/$LABEL.state" ]; }

stub_count() {
    local log="$1" prefix="$2"
    if [ -f "$log" ]; then grep -c "^$prefix" "$log"; else printf '0\n'; fi
}

# --- the tests ------------------------------------------------------------

# (a) Reinstall over an already-loaded job succeeds and the job ends running
# the new binary: bootout-then-bootstrap (never bootstrap over the loaded
# job), the candidate canaried against the artifacts this install places, and
# the previous binary kept beside itself for the rollback.
test_reinstall_over_a_loaded_job_succeeds_and_runs_the_new_binary() {
    local dir code plist bin bootout_line bootstrap_line loaded canary_port canary_listen
    dir=$(case_dir reinstall-loaded)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "reinstall over a loaded job: the first install succeeds" \
            "exit $code"
        return
    fi
    if ! job_loaded "$dir"; then
        fail "reinstall over a loaded job: the first install succeeds" \
            "the job was not loaded after the first install"
        return
    fi
    # The reinstall: a new candidate over the loaded job, with --limits so the
    # canary must run the candidate against the override too. The ack gate ties
    # the canary's pass to the candidate's completed atomic argv write, so the
    # argv assertions below read a file that provably exists by then.
    fixture_relay "relay-version-two"
    mv "$dir/stub.log" "$dir/stub-v1.log"
    install_case "$dir" \
        FAKE_CANARY_ARGV_LOG="$dir/canary.argv" \
        FAKE_CURL_CANARY_ACK="$dir/canary.argv" \
        -- --limits "$LIMITS_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    plist=$(case_plist "$dir")
    bin=$(installed_bin "$dir")
    if [ "$code" -ne 0 ]; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ ! -f "$bin" ] || ! grep -qF "'relay-version-two'" "$bin"; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "the installed binary is not the new candidate: $(cat "$bin" 2>/dev/null)"
        return
    fi
    if [ ! -f "$bin.prev" ] || ! grep -qF "'relay-version-one'" "$bin.prev"; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "the previous binary was not kept for the rollback"
        return
    fi
    bootout_line=$(grep -n '^launchctl bootout' "$dir/stub.log" | head -1 | cut -d: -f1)
    bootstrap_line=$(grep -n '^launchctl bootstrap' "$dir/stub.log" | head -1 | cut -d: -f1)
    if [ -z "$bootout_line" ] || [ -z "$bootstrap_line" ] || [ "$bootout_line" -ge "$bootstrap_line" ]; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "the restart is not bootout-then-bootstrap: $(cat "$dir/stub.log")"
        return
    fi
    if ! job_loaded "$dir"; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "the job is not loaded after the reinstall"
        return
    fi
    loaded=$(cat "$dir/launchctl-state/$LABEL.plist" 2>/dev/null)
    if [ "$loaded" != "$plist" ]; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "the loaded job is not $plist: ${loaded:-<none>}"
        return
    fi
    if [ "$(stub_count "$dir/stub.log" curl)" -lt 1 ]; then
        fail "reinstall over a loaded job: it succeeds and the job ends running the new binary" \
            "healthz was never polled: $(cat "$dir/stub.log")"
        return
    fi
    # The canary ran the candidate against the artifacts this install places:
    # the gates and the limits override, on a spare loopback port of its own.
    canary_port=$(sed -nE 's/.*booting the candidate on 127\.0\.0\.1:([0-9]+).*/\1/p' "$dir/out" | head -1)
    if [ ! -f "$dir/canary.argv" ]; then
        fail "reinstall over a loaded job: the canary runs the candidate before the swap" \
            "the canary never ran the candidate"
        return
    fi
    if [ "$(sed -n 1p "$dir/canary.argv")" != "--gates" ] \
        || [ "$(sed -n 2p "$dir/canary.argv")" != "$GATES_FIXTURE" ] \
        || [ "$(sed -n 3p "$dir/canary.argv")" != "--limits" ] \
        || [ "$(sed -n 4p "$dir/canary.argv")" != "$LIMITS_FIXTURE" ] \
        || [ "$(sed -n 5p "$dir/canary.argv")" != "--listen" ]; then
        fail "reinstall over a loaded job: the canary runs the candidate before the swap" \
            "the canary did not run the candidate against the installed artifacts: $(cat "$dir/canary.argv")"
        return
    fi
    canary_listen=$(sed -n 6p "$dir/canary.argv")
    case "$canary_listen" in
        127.0.0.1:[0-9]*) ;;
        *)
            fail "reinstall over a loaded job: the canary runs the candidate before the swap" \
                "the canary listened on $canary_listen, not a loopback port"
            return
            ;;
    esac
    if [ "$canary_listen" = "127.0.0.1:8083" ]; then
        fail "reinstall over a loaded job: the canary runs the candidate before the swap" \
            "the canary fought the live job for its address"
        return
    fi
    if [ -z "$canary_port" ] || ! grep -qF "http://127.0.0.1:$canary_port/healthz" "$dir/stub.log"; then
        fail "reinstall over a loaded job: the canary runs the candidate before the swap" \
            "the canary port $canary_port was never polled: $(cat "$dir/stub.log")"
        return
    fi
    pass "reinstall over a loaded job: it succeeds and the job ends running the new binary"
}

# (b) A new job that fails /healthz triggers the rollback and the previous
# version answers again: the previous binary and plist are restored, the job
# is restarted, /healthz answers, and the install still exits failing.
test_a_new_job_that_fails_healthz_rolls_back_and_the_previous_version_answers() {
    local dir code bin bootouts bootstraps health_polled
    dir=$(case_dir rollback)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "healthz failure: the rollback restores the previous version" \
            "the first install failed: $(cat "$dir/v1.err" 2>/dev/null)"
        return
    fi
    cp "$(case_plist "$dir")" "$dir/plist-v1"
    fixture_relay "relay-version-two"
    mv "$dir/stub.log" "$dir/stub-v1.log"
    # The new job never answers: the first three healthz polls on the job's
    # address fail (the bounded budget), the rollback's poll answers.
    install_case "$dir" \
        NAN_INSTALL_HEALTH_ATTEMPTS=3 \
        FAKE_CURL_FAIL_PATTERN=':8083/healthz' \
        FAKE_CURL_FAIL_FIRST=3 >"$dir/out" 2>"$dir/err"
    code=$?
    bin=$(installed_bin "$dir")
    if [ "$code" -eq 0 ]; then
        fail "healthz failure: the rollback restores the previous version" \
            "a job that never answered /healthz passed silently"
        return
    fi
    if ! grep -qF "did not answer /healthz" "$dir/err"; then
        fail "healthz failure: the rollback restores the previous version" \
            "the failure does not name the cause: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "previous version answers /healthz again" "$dir/err"; then
        fail "healthz failure: the rollback restores the previous version" \
            "the rollback success is not reported: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "'relay-version-one'" "$bin"; then
        fail "healthz failure: the rollback restores the previous version" \
            "the previous binary was not restored: $(cat "$bin" 2>/dev/null)"
        return
    fi
    if ! cmp -s "$(case_plist "$dir")" "$dir/plist-v1"; then
        fail "healthz failure: the rollback restores the previous version" \
            "the previous plist was not restored"
        return
    fi
    if [ -e "$bin.prev" ]; then
        fail "healthz failure: the rollback restores the previous version" \
            "the rollback backups were left behind instead of consumed"
        return
    fi
    bootouts=$(stub_count "$dir/stub.log" 'launchctl bootout')
    bootstraps=$(stub_count "$dir/stub.log" 'launchctl bootstrap')
    if [ "$bootouts" != "2" ] || [ "$bootstraps" != "2" ]; then
        fail "healthz failure: the rollback restores the previous version" \
            "expected two restarts (the failed job and the rollback), got $bootouts bootouts / $bootstraps bootstraps: $(cat "$dir/stub.log")"
        return
    fi
    health_polled=$(grep -cF ':8083/healthz' "$dir/stub.log")
    if [ "$health_polled" != "4" ]; then
        fail "healthz failure: the rollback restores the previous version" \
            "expected three failed polls plus the rollback's answering poll, got $health_polled: $(cat "$dir/stub.log")"
        return
    fi
    if ! job_loaded "$dir"; then
        fail "healthz failure: the rollback restores the previous version" \
            "the rolled-back job is not loaded"
        return
    fi
    pass "healthz failure: the rollback restores the previous version and the port answers again"
}

# (c) The canary runs before the live binary is replaced: a candidate that
# cannot answer /healthz never touches the installation — the previous binary
# and plist stay byte-identical, no rollback backup is even made, and the job
# is not restarted.
test_the_canary_runs_before_the_live_binary_is_replaced() {
    local dir code bin canary_port polls
    dir=$(case_dir canary-before-replace)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the first install failed"
        return
    fi
    cp "$(case_plist "$dir")" "$dir/plist-v1"
    fixture_relay "relay-version-two"
    mv "$dir/stub.log" "$dir/stub-v1.log"
    # Every /healthz poll fails: the canary exhausts its bounded budget on the
    # candidate's spare port and aborts before any replacement.
    install_case "$dir" \
        NAN_INSTALL_CANARY_ATTEMPTS=2 \
        FAKE_CURL_FAIL_PATTERN='/' >"$dir/out" 2>"$dir/err"
    code=$?
    bin=$(installed_bin "$dir")
    if [ "$code" -eq 0 ]; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "a candidate that never answered /healthz passed silently"
        return
    fi
    if ! grep -qF "canary failed" "$dir/err" || ! grep -qF "left untouched" "$dir/err"; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the refusal does not name the canary and the untouched installation: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "'relay-version-one'" "$bin"; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the live binary was replaced despite the failed canary: $(cat "$bin" 2>/dev/null)"
        return
    fi
    if ! cmp -s "$(case_plist "$dir")" "$dir/plist-v1"; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the plist was rewritten despite the failed canary"
        return
    fi
    if [ -e "$bin.prev" ]; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the swap started anyway: a rollback backup exists"
        return
    fi
    if grep -q '^launchctl ' "$dir/stub.log"; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the job was restarted despite the failed canary: $(cat "$dir/stub.log")"
        return
    fi
    canary_port=$(sed -nE 's/.*booting the candidate on 127\.0\.0\.1:([0-9]+).*/\1/p' "$dir/out" | head -1)
    if [ -z "$canary_port" ]; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the canary never named its spare port: $(cat "$dir/out")"
        return
    fi
    polls=$(grep -cF "http://127.0.0.1:$canary_port/healthz" "$dir/stub.log")
    if [ "$polls" != "2" ]; then
        fail "canary before the swap: a failed candidate leaves the installation untouched" \
            "the canary made $polls polls on its spare port, expected the bounded 2: $(cat "$dir/stub.log")"
        return
    fi
    pass "canary before the swap: a failed candidate leaves the binary, the plist and the job untouched"
}

# The order the contract promises, stated once more on a fresh install: the
# canary passes before the binary is installed, never after.
test_the_canary_precedes_the_binary_install() {
    local dir code canary_line installed_line
    dir=$(case_dir canary-order)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "canary order: the install succeeds" "exit $code: $(cat "$dir/err")"
        return
    fi
    canary_line=$(grep -n "the canary passed" "$dir/out" | head -1 | cut -d: -f1)
    installed_line=$(grep -nF "installed $(installed_bin "$dir")" "$dir/out" | head -1 | cut -d: -f1)
    if [ -z "$canary_line" ] || [ -z "$installed_line" ]; then
        fail "canary order: the canary passes before the binary is installed" \
            "a message is missing: canary=${canary_line:-<none>} installed=${installed_line:-<none>}"
        return
    fi
    if [ "$canary_line" -ge "$installed_line" ]; then
        fail "canary order: the canary passes before the binary is installed" \
            "the canary passed at line $canary_line, after the install at line $installed_line"
        return
    fi
    pass "canary order: the canary passes before the binary is installed"
}

# The dry run plans the canary and the rollback keep alongside every plan line
# it has always promised, and writes nothing.
test_dry_run_plans_the_canary_and_the_rollback_and_writes_nothing() {
    local dir code bin missing="" needle
    dir=$(case_dir dry-run)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir" -- --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    bin=$(installed_bin "$dir")
    if [ "$code" -ne 0 ]; then
        fail "dry run: the plan names the canary and the rollback and writes nothing" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    for needle in "would run the fine canary" \
        "would replace the binary at $bin" \
        "keep the previous binary, plist and limits copy for rollback" \
        "would restart the job with launchctl" \
        "would wait for http://$RELAY_LISTEN/healthz" \
        "dry run; nothing was written"; do
        if ! grep -qF -- "$needle" "$dir/out"; then
            missing="$missing [$needle]"
        fi
    done
    if [ -n "$missing" ]; then
        fail "dry run: the plan names the canary and the rollback and writes nothing" \
            "the plan is missing$missing: $(cat "$dir/out")"
        return
    fi
    if [ -e "$bin" ] || [ -e "$(case_plist "$dir")" ]; then
        fail "dry run: the plan names the canary and the rollback and writes nothing" \
            "something was written under the case home"
        return
    fi
    if [ "$(stub_count "$dir/stub.log" launchctl)" != "0" ] \
        || [ "$(stub_count "$dir/stub.log" curl)" != "0" ]; then
        fail "dry run: the plan names the canary and the rollback and writes nothing" \
            "a stub was called: $(cat "$dir/stub.log")"
        return
    fi
    pass "dry run: the plan names the canary and the rollback and writes nothing"
}

# (b, variant) a bootstrap that never succeeds — the live failure mode — fails
# loudly with bounded retries, and the previous version is still restored so
# the operator's next manual bootstrap loads what answered before.
test_a_bootstrap_that_never_succeeds_fails_loudly_and_restores_the_previous_version() {
    local dir code bin
    dir=$(case_dir bootstrap-fails)
    mkdir -p "$dir/home"
    fixture_relay "relay-version-one"
    install_case "$dir"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "the first install failed"
        return
    fi
    cp "$(case_plist "$dir")" "$dir/plist-v1"
    fixture_relay "relay-version-two"
    mv "$dir/stub.log" "$dir/stub-v1.log"
    install_case "$dir" FAKE_LAUNCHCTL_BOOTSTRAP_FAIL=1 >"$dir/out" 2>"$dir/err"
    code=$?
    bin=$(installed_bin "$dir")
    if [ "$code" -eq 0 ]; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "a restart that never succeeded passed silently"
        return
    fi
    if ! grep -qF "bootstrap failed" "$dir/err"; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "the failure does not name bootstrap: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "launchctl bootout gui/" "$dir/err"; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "the failure does not carry the manual restart: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "'relay-version-one'" "$bin"; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "the previous binary was not restored: $(cat "$bin" 2>/dev/null)"
        return
    fi
    if ! cmp -s "$(case_plist "$dir")" "$dir/plist-v1"; then
        fail "bootstrap failure: the previous version is restored and the failure is loud" \
            "the previous plist was not restored"
        return
    fi
    pass "bootstrap failure: bounded retries, a loud failure and the previous version restored"
}

# --- run ------------------------------------------------------------------

test_reinstall_over_a_loaded_job_succeeds_and_runs_the_new_binary
test_a_new_job_that_fails_healthz_rolls_back_and_the_previous_version_answers
test_the_canary_runs_before_the_live_binary_is_replaced
test_the_canary_precedes_the_binary_install
test_dry_run_plans_the_canary_and_the_rollback_and_writes_nothing
test_a_bootstrap_that_never_succeeds_fails_loudly_and_restores_the_previous_version

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]