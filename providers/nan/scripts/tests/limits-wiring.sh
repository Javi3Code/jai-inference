#!/usr/bin/env bash
# Deterministic suite for the --limits wiring of the relay: the foreground
# launcher, the launchd job the installer writes, and the copy the job runs with.
#
# What makes it deterministic and harmless:
#   - no network, no sleep, no real service. `launchctl`, `curl` and `uname` are
#     stubs that record their arguments into a scratch log and pretend to
#     succeed, so no run in here can boot out a real launchd job or reach a
#     vendor endpoint;
#   - no build. Both scripts are staged into a scratch checkout whose
#     bin/nan-proxy is a fixture that prints the argv it receives, which is how
#     the exact command line the relay would get is observed without a relay;
#   - every path either writer can touch lives under one `mktemp -d` directory
#     that HOME points into, so the real ~/ai_suite, ~/.local/bin and
#     ~/Library/LaunchAgents are never read or written.
#
# Usage: bash scripts/tests/limits-wiring.sh
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
INSTALLER="$ROOT/scripts/install-gentle-shell.sh"
START="$ROOT/scripts/start.sh"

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

skip() {
    SKIP=$((SKIP + 1))
    printf 'skip %s\n' "$1"
}

# --- fixtures -------------------------------------------------------------

SCRATCH_HOME="$TMP/home"
SCRATCH_TMP="$TMP/scratch-temp"
mkdir -p "$SCRATCH_HOME" "$SCRATCH_TMP"

GATES_FIXTURE="$TMP/gates.json"
printf '{"limits": {}, "providers": [{"id": "nan"}]}\n' >"$GATES_FIXTURE"

# The override carries the documented shape; neither script parses it -- the
# relay does -- so what matters here is that the bytes arrive untouched.
LIMITS_FIXTURE="$TMP/limits.json"
cat >"$LIMITS_FIXTURE" <<'JSON'
{
  "maxConcurrent": 7,
  "requestsPerMinute": 60,
  "slotTtlSecs": 600
}
JSON

# Three stubs on PATH: the two commands that would otherwise act on the machine,
# and `uname`, so the installer's macOS guard is satisfied on any host and the
# launchd code path is the one under test everywhere.
STUB="$TMP/stub"
mkdir -p "$STUB"
for name in launchctl curl; do
    cat >"$STUB/$name" <<SH
#!/usr/bin/env bash
printf '$name %s\n' "\$*" >>"\${FAKE_LOG:?}"
exit 0
SH
    chmod +x "$STUB/$name"
done
cat >"$STUB/uname" <<'SH'
#!/usr/bin/env bash
printf 'Darwin\n'
SH
chmod +x "$STUB/uname"

# The scripts under test are staged, unmodified, into a scratch checkout: the
# installer derives its root from its own path and needs an executable
# bin/nan-proxy there, and staging is how that fixture is provided without
# writing inside this repository.
STAGE_NAN="$TMP/stage/providers/nan"
mkdir -p "$STAGE_NAN/scripts" "$STAGE_NAN/bin"
cp "$INSTALLER" "$STAGE_NAN/scripts/install-gentle-shell.sh"
cp "$START" "$STAGE_NAN/scripts/start.sh"
cat >"$STAGE_NAN/bin/nan-proxy" <<'SH'
#!/usr/bin/env bash
if [ -n "${FAKE_ARGV_LOG:-}" ]; then printf '%s\n' "$@" >"$FAKE_ARGV_LOG"; fi
printf 'fake-relay: %s\n' "$*"
SH
chmod +x "$STAGE_NAN/bin/nan-proxy"
STAGED_INSTALLER="$STAGE_NAN/scripts/install-gentle-shell.sh"
STAGED_START="$STAGE_NAN/scripts/start.sh"

RELAY_LISTEN="127.0.0.1:8083"
OTHER_LISTEN="127.0.0.1:9999"

case_dir() {
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    printf '%s\n' "$dir"
}

have_plutil() {
    command -v plutil >/dev/null 2>&1
}

# The ProgramArguments of a written plist, one per line: plistlib is stdlib, so
# this reads the same bytes plutil would on the platform that writes them.
plist_argv() {
    python3 - "$1" <<'PY'
import plistlib
import sys

with open(sys.argv[1], "rb") as handle:
    document = plistlib.load(handle)
for argument in document["ProgramArguments"]:
    print(argument)
PY
}

# --- assertions -----------------------------------------------------------

# check_argv <name> <log> <expected arguments...>: the fixture binary records one
# argument per line, so an exact argv is one diff away.
check_argv() {
    local name="$1" log="$2"
    shift 2
    local dir expected
    dir=$(dirname "$log")
    expected="$dir/argv-expected"
    printf '%s\n' "$@" >"$expected"
    if [ ! -f "$log" ]; then
        fail "$name" "the relay was never started: no argv was recorded"
    elif diff -u "$expected" "$log" >"$dir/argv-diff" 2>&1; then
        pass "$name"
    else
        fail "$name" "$(cat "$dir/argv-diff")"
    fi
}

check_plist_argv() {
    local name="$1" plist="$2"
    shift 2
    local dir expected
    dir=$(dirname "$plist")
    expected="$dir/plist-argv-expected"
    printf '%s\n' "$@" >"$expected"
    if [ ! -f "$plist" ]; then
        fail "$name" "no plist was written at $plist"
    elif ! plist_argv "$plist" >"$dir/plist-argv" 2>"$dir/plist-argv.err"; then
        fail "$name" "$(cat "$dir/plist-argv.err")"
    elif diff -u "$expected" "$dir/plist-argv" >"$dir/plist-argv.diff" 2>&1; then
        pass "$name"
    else
        fail "$name" "$(cat "$dir/plist-argv.diff")"
    fi
}

# Every stub call made by a run, in order, filtered by the command prefix.
stub_calls() {
    local log="$1" prefix="$2"
    if [ -f "$log" ]; then grep -c "^$prefix" "$log"; else printf '0\n'; fi
}

# --- the foreground launcher ---------------------------------------------

test_start_without_limits_is_the_argv_it_always_built() {
    local dir code
    dir=$(case_dir start-plain)
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        bash "$STAGED_START" "$GATES_FIXTURE" "$OTHER_LISTEN" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh: with no limits the argv is exactly the one it always built" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    check_argv "start.sh: with no limits the argv is exactly the one it always built" \
        "$dir/argv" --gates "$GATES_FIXTURE" --listen "$OTHER_LISTEN"
}

test_start_flag_adds_limits_before_listen() {
    local dir code
    dir=$(case_dir start-flag)
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        bash "$STAGED_START" "$GATES_FIXTURE" --limits "$LIMITS_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh: --limits adds the flag and the path, before --listen" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    check_argv "start.sh: --limits adds the flag and the path, before --listen" \
        "$dir/argv" --gates "$GATES_FIXTURE" --limits "$LIMITS_FIXTURE" --listen "$RELAY_LISTEN"
}

test_start_environment_supplies_the_path() {
    local dir code
    dir=$(case_dir start-env)
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        NAN_PROXY_LIMITS="$LIMITS_FIXTURE" \
        bash "$STAGED_START" "$GATES_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh: NAN_PROXY_LIMITS is used when the flag is absent" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    check_argv "start.sh: NAN_PROXY_LIMITS is used when the flag is absent" \
        "$dir/argv" --gates "$GATES_FIXTURE" --limits "$LIMITS_FIXTURE" --listen "$RELAY_LISTEN"
}

test_start_flag_wins_over_the_environment() {
    local dir code other
    dir=$(case_dir start-precedence)
    other="$dir/other-limits.json"
    printf '{"requestsPerMinute": 60}\n' >"$other"
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        NAN_PROXY_LIMITS="$LIMITS_FIXTURE" \
        bash "$STAGED_START" "$GATES_FIXTURE" --limits "$other" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh: an explicit --limits wins over NAN_PROXY_LIMITS" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    check_argv "start.sh: an explicit --limits wins over NAN_PROXY_LIMITS" \
        "$dir/argv" --gates "$GATES_FIXTURE" --limits "$other" --listen "$RELAY_LISTEN"
}

test_start_refuses_a_missing_limits_file() {
    local dir code absent
    dir=$(case_dir start-missing-limits)
    absent="$dir/absent.json"
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        NAN_PROXY_LIMITS="$absent" \
        bash "$STAGED_START" "$GATES_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "start.sh: a missing limits file is refused before exec" "exited 0"
    elif [ "$code" -ne 2 ]; then
        fail "start.sh: a missing limits file is refused before exec" "exited $code, expected 2"
    elif [ -f "$dir/argv" ]; then
        fail "start.sh: a missing limits file is refused before exec" \
            "the relay was started anyway: $(cat "$dir/argv")"
    elif ! grep -qF "no limits override at $absent" "$dir/err"; then
        fail "start.sh: a missing limits file is refused before exec" \
            "message: $(cat "$dir/err")"
    elif ! grep -qF -- '--limits or NAN_PROXY_LIMITS' "$dir/err"; then
        fail "start.sh: a missing limits file is refused before exec" \
            "the refusal does not say how to supply the path: $(cat "$dir/err")"
    else
        pass "start.sh: a missing limits file is refused before exec"
    fi
}

test_start_still_refuses_without_a_gates_artifact() {
    local dir code
    dir=$(case_dir start-no-gates)
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        bash "$STAGED_START" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "start.sh: a launch with no gates artifact is still refused" "exited $code, expected 2"
    elif [ -f "$dir/argv" ]; then
        fail "start.sh: a launch with no gates artifact is still refused" "the relay was started"
    elif ! grep -q 'usage:' "$dir/err"; then
        fail "start.sh: a launch with no gates artifact is still refused" \
            "message: $(cat "$dir/err")"
    else
        pass "start.sh: a launch with no gates artifact is still refused"
    fi
}

test_start_help_names_the_flag() {
    local out code
    out=$(bash "$START" --help 2>"$TMP/start-help.err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh --help: documents --limits and NAN_PROXY_LIMITS" \
            "exit $code: $(cat "$TMP/start-help.err")"
    elif ! grep -qF -- '--limits' <<<"$out"; then
        fail "start.sh --help: documents --limits and NAN_PROXY_LIMITS" "no --limits in: $out"
    elif ! grep -qF 'NAN_PROXY_LIMITS' <<<"$out"; then
        fail "start.sh --help: documents --limits and NAN_PROXY_LIMITS" "no environment: $out"
    else
        pass "start.sh --help: documents --limits and NAN_PROXY_LIMITS"
    fi
}

# --- the installer and the job it writes ---------------------------------

# install_run <case> <dir> [arguments...]: a full install against the scratch
# checkout, the stubs on PATH and a prefix inside the case directory.
install_run() {
    local dir="$1"
    shift
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_LOG="$dir/stub.log" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        bash "$STAGED_INSTALLER" --no-build --gates "$GATES_FIXTURE" "$@"
}

uninstall_run() {
    local dir="$1"
    shift
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_LOG="$dir/stub.log" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        bash "$STAGED_INSTALLER" --uninstall "$@"
}

# install_with_usage_log <case-dir> <usage-log-value>: a full install (staged
# stubs, scratch HOME) with NAN_PROXY_USAGE_LOG set to the given value, so the
# usage-log summary line the installer prints is observable. The value is
# forwarded verbatim into the job; only the summary judgement is under test.
install_with_usage_log() {
    local dir="$1" value="$2"
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_LOG="$dir/stub.log" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        NAN_PROXY_USAGE_LOG="$value" \
        bash "$STAGED_INSTALLER" --no-build --gates "$GATES_FIXTURE"
}

test_install_without_limits_changes_nothing() {
    local dir code plist limits_copy
    dir=$(case_dir install-plain)
    mkdir -p "$dir/home"
    install_run "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    limits_copy="$dir/home/configs/nan/limits.json"
    if [ "$code" -ne 0 ]; then
        fail "installer: with no --limits the job argv and the files are as before" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ -e "$limits_copy" ]; then
        fail "installer: with no --limits the job argv and the files are as before" \
            "a limits copy was written at $limits_copy"
        return
    fi
    if grep -qF -- '--limits' "$dir/out"; then
        fail "installer: with no --limits the job argv and the files are as before" \
            "the plan mentions --limits: $(cat "$dir/out")"
        return
    fi
    check_plist_argv "installer: with no --limits the job argv and the files are as before" \
        "$plist" \
        "$dir/home/.local/bin/nan-proxy" \
        --gates "$dir/home/configs/nan/gates.json" \
        --listen "$RELAY_LISTEN"
}

test_install_with_limits_copies_and_wires_the_job() {
    local dir code plist limits_copy
    dir=$(case_dir install-limits)
    mkdir -p "$dir/home"
    install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    limits_copy="$dir/home/configs/nan/limits.json"
    if [ "$code" -ne 0 ]; then
        fail "installer: --limits copies the file and names it in the job argv" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ ! -f "$limits_copy" ]; then
        fail "installer: --limits copies the file and names it in the job argv" \
            "no copy at $limits_copy"
        return
    fi
    if ! cmp -s "$LIMITS_FIXTURE" "$limits_copy"; then
        fail "installer: --limits copies the file and names it in the job argv" \
            "the copy is not byte-identical to the source"
        return
    fi
    if ! grep -qF "installed the limits override at $limits_copy" "$dir/out"; then
        fail "installer: --limits copies the file and names it in the job argv" \
            "the copy was not reported: $(cat "$dir/out")"
        return
    fi
    check_plist_argv "installer: --limits copies the file and names it in the job argv" \
        "$plist" \
        "$dir/home/.local/bin/nan-proxy" \
        --gates "$dir/home/configs/nan/gates.json" \
        --limits "$limits_copy" \
        --listen "$RELAY_LISTEN"
}

test_install_refuses_a_missing_limits_file() {
    local dir code absent
    dir=$(case_dir install-missing-limits)
    mkdir -p "$dir/home"
    absent="$dir/absent.json"
    install_run "$dir" --limits "$absent" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "installer: a missing limits file is an actionable refusal" "exited 0"
    elif [ "$code" -ne 2 ]; then
        fail "installer: a missing limits file is an actionable refusal" "exited $code, expected 2"
    elif ! grep -qF "no limits override at $absent" "$dir/err"; then
        fail "installer: a missing limits file is an actionable refusal" \
            "message: $(cat "$dir/err")"
    elif ! grep -qF -- 'drop --limits' "$dir/err"; then
        fail "installer: a missing limits file is an actionable refusal" \
            "the refusal does not name the way out: $(cat "$dir/err")"
    elif [ -e "$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist" ]; then
        fail "installer: a missing limits file is an actionable refusal" "a plist was written"
    elif [ -e "$dir/home/configs/nan/gates.json" ]; then
        fail "installer: a missing limits file is an actionable refusal" \
            "the gates artifact was copied anyway"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ]; then
        fail "installer: a missing limits file is an actionable refusal" \
            "launchctl was called: $(cat "$dir/stub.log")"
    else
        pass "installer: a missing limits file is an actionable refusal"
    fi
}

test_install_dry_run_reports_the_copy() {
    local dir code limits_copy
    dir=$(case_dir install-dry-run)
    mkdir -p "$dir/home"
    install_run "$dir" --limits "$LIMITS_FIXTURE" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    limits_copy="$dir/home/configs/nan/limits.json"
    if [ "$code" -ne 0 ]; then
        fail "installer --dry-run: reports the limits copy and writes nothing" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "would copy the limits override to $limits_copy" "$dir/out"; then
        fail "installer --dry-run: reports the limits copy and writes nothing" \
            "plan: $(cat "$dir/out")"
    elif ! grep -qF "limits $limits_copy" "$dir/out"; then
        fail "installer --dry-run: reports the limits copy and writes nothing" \
            "the plan does not name the limits file in the job: $(cat "$dir/out")"
    elif [ -e "$limits_copy" ]; then
        fail "installer --dry-run: reports the limits copy and writes nothing" "a copy was written"
    elif [ -e "$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist" ]; then
        fail "installer --dry-run: reports the limits copy and writes nothing" "a plist was written"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ]; then
        fail "installer --dry-run: reports the limits copy and writes nothing" \
            "launchctl was called: $(cat "$dir/stub.log")"
    else
        pass "installer --dry-run: reports the limits copy and writes nothing"
    fi
}

test_uninstall_removes_the_copy_the_job_names() {
    local dir code limits_copy plist
    if ! have_plutil; then
        skip "installer --uninstall: removes the limits copy the job names (needs plutil)"
        return
    fi
    dir=$(case_dir uninstall)
    mkdir -p "$dir/home"
    limits_copy="$dir/home/configs/nan/limits.json"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    if ! install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/install.out" 2>"$dir/install.err"; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "the install failed: $(cat "$dir/install.err")"
        return
    fi
    uninstall_run "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "exit $code: $(cat "$dir/err")"
    elif [ -e "$limits_copy" ]; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "the copy survived at $limits_copy"
    elif [ -e "$plist" ]; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "the plist survived at $plist"
    elif [ -e "$dir/home/.local/bin/nan-proxy" ]; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "the binary survived"
    elif ! grep -qF "removed the limits override at $limits_copy" "$dir/out"; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "the removal was not reported: $(cat "$dir/out")"
    elif [ "$(stub_calls "$dir/stub.log" 'launchctl bootstrap')" != "1" ] \
        || [ "$(stub_calls "$dir/stub.log" 'launchctl bootout')" != "2" ]; then
        fail "installer --uninstall: removes the limits copy the job names" \
            "expected one bootstrap from the install and two bootouts: $(cat "$dir/stub.log")"
    else
        pass "installer --uninstall: removes the limits copy the job names"
    fi
}

test_uninstall_leaves_a_limits_file_no_job_names() {
    local dir code stray
    if ! have_plutil; then
        skip "installer --uninstall: leaves a limits file no job names (needs plutil)"
        return
    fi
    dir=$(case_dir uninstall-stray)
    mkdir -p "$dir/home"
    stray="$dir/home/configs/nan/limits.json"
    if ! install_run "$dir" >"$dir/install.out" 2>"$dir/install.err"; then
        fail "installer --uninstall: leaves a limits file no job names" \
            "the install failed: $(cat "$dir/install.err")"
        return
    fi
    # Written by hand after the install: the job does not name it, so it is not
    # this installer's to delete.
    mkdir -p "$(dirname "$stray")"
    printf '{"requestsPerMinute": 5}\n' >"$stray"
    uninstall_run "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --uninstall: leaves a limits file no job names" \
            "exit $code: $(cat "$dir/err")"
    elif [ ! -f "$stray" ]; then
        fail "installer --uninstall: leaves a limits file no job names" \
            "the file was deleted: $stray"
    elif grep -qF "removed the limits override at $stray" "$dir/out"; then
        fail "installer --uninstall: leaves a limits file no job names" \
            "the removal was reported: $(cat "$dir/out")"
    else
        pass "installer --uninstall: leaves a limits file no job names"
    fi
}

test_a_plist_it_does_not_own_is_never_replaced() {
    local dir code plist before
    if ! have_plutil; then
        skip "installer: a plist it does not own is refused and left byte-identical (needs plutil)"
        return
    fi
    dir=$(case_dir foreign-plist)
    mkdir -p "$dir/home/Library/LaunchAgents"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    cat >"$plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.javitxy.nan-proxy</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/elsewhere/nan-proxy</string>
        <string>--gates</string>
        <string>/opt/elsewhere/gates.json</string>
    </array>
</dict>
</plist>
PLIST
    before=$(shasum -a 1 "$plist" | cut -d' ' -f1)
    install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "installer: a plist it does not own is refused and left byte-identical" "exited 0"
    elif [ "$code" -ne 2 ]; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "exited $code, expected 2"
    elif [ "$(shasum -a 1 "$plist" | cut -d' ' -f1)" != "$before" ]; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "the plist was rewritten"
    elif ! grep -qF '/opt/elsewhere/nan-proxy' "$dir/err"; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "the message does not name the binary it runs: $(cat "$dir/err")"
    elif ! grep -qF 'not this installer' "$dir/err"; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "message: $(cat "$dir/err")"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ]; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "launchctl was called: $(cat "$dir/stub.log")"
    elif [ -e "$dir/home/configs/nan/limits.json" ]; then
        fail "installer: a plist it does not own is refused and left byte-identical" \
            "the limits file was copied despite the refusal"
    else
        pass "installer: a plist it does not own is refused and left byte-identical"
    fi
}

test_install_help_documents_the_option() {
    local out code needle missing=""
    out=$(bash "$INSTALLER" --help 2>"$TMP/install-help.err")
    code=$?
    for needle in '--limits' NAN_LIMITS_PATH 'configs/nan/limits.json'; do
        if ! grep -qF -- "$needle" <<<"$out"; then
            missing="$missing $needle"
        fi
    done
    if [ "$code" -ne 0 ]; then
        fail "installer --help: documents --limits and its destination" \
            "exit $code: $(cat "$TMP/install-help.err")"
    elif [ -n "$missing" ]; then
        fail "installer --help: documents --limits and its destination" "missing:$missing"
    else
        pass "installer --help: documents --limits and its destination"
    fi
}

# --- the pre-validation both writers do ----------------------------------

# The valid override gains the uniform per-model cap that really subdivides
# maxConcurrent, so a file carrying every field the relay understands is
# accepted here.
LIMITS_PER_MODEL_FIXTURE="$TMP/limits-per-model.json"
cat >"$LIMITS_PER_MODEL_FIXTURE" <<'JSON'
{
  "maxConcurrent": 7,
  "requestsPerMinute": 60,
  "slotTtlSecs": 600,
  "maxConcurrentPerModel": 4
}
JSON

# limits_fixture <dir> <name> <object>: one limits object in its own file, so a
# refusal can only have come from the one defect it carries.
limits_fixture() {
    local dir="$1" name="$2" body="$3"
    local path="$dir/$name.json"
    printf '%s\n' "$body" >"$path"
    printf '%s\n' "$path"
}

# expect_start_refusal <name> <case-dir> <limits> <needle...>: one refused launch
# must exit 2, start nothing, and name every value the message owes the reader.
expect_start_refusal() {
    local name="$1" dir="$2" limits="$3"
    shift 3
    local code needle missing=""
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        bash "$STAGED_START" "$GATES_FIXTURE" --limits "$limits" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "$name" "exit $code, expected 2: $(cat "$dir/err")"
        return
    fi
    if [ -f "$dir/argv" ]; then
        fail "$name" "the relay was started anyway: $(cat "$dir/argv")"
        return
    fi
    for needle in "$@"; do
        if ! grep -qF -- "$needle" "$dir/err"; then
            missing="$missing [$needle]"
        fi
    done
    if [ -n "$missing" ]; then
        fail "$name" "the refusal does not name$missing: $(cat "$dir/err")"
        return
    fi
    pass "$name"
}

# expect_install_refusal <name> <case-dir> <limits> <needle...>: the same for the
# installer, plus the promise that nothing was installed and no job was touched.
expect_install_refusal() {
    local name="$1" dir="$2" limits="$3"
    shift 3
    local code needle missing=""
    local plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    local limits_copy="$dir/home/configs/nan/limits.json"
    mkdir -p "$dir/home"
    install_run "$dir" --limits "$limits" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "$name" "exit $code, expected 2: $(cat "$dir/err")"
        return
    fi
    for needle in "$@"; do
        if ! grep -qF -- "$needle" "$dir/err"; then
            missing="$missing [$needle]"
        fi
    done
    if [ -n "$missing" ]; then
        fail "$name" "the refusal does not name$missing: $(cat "$dir/err")"
    elif [ -e "$plist" ]; then
        fail "$name" "a plist was written at $plist"
    elif [ -e "$limits_copy" ]; then
        fail "$name" "a limits copy was written at $limits_copy"
    elif [ -e "$dir/home/configs/nan/gates.json" ]; then
        fail "$name" "the gates artifact was copied despite the refusal"
    elif [ -e "$dir/home/.local/bin/nan-proxy" ]; then
        fail "$name" "the binary was installed despite the refusal"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ]; then
        fail "$name" "launchctl was called: $(cat "$dir/stub.log")"
    else
        pass "$name"
    fi
}

test_start_accepts_a_valid_per_model_limits_file() {
    local dir code
    dir=$(case_dir start-per-model)
    env -i \
        HOME="$SCRATCH_HOME" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_ARGV_LOG="$dir/argv" \
        bash "$STAGED_START" "$GATES_FIXTURE" --limits "$LIMITS_PER_MODEL_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh: a valid limits object with a uniform per-model cap is accepted" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    check_argv "start.sh: a valid limits object with a uniform per-model cap is accepted" \
        "$dir/argv" --gates "$GATES_FIXTURE" --limits "$LIMITS_PER_MODEL_FIXTURE" --listen "$RELAY_LISTEN"
}

test_start_refuses_invalid_json() {
    local dir bad
    dir=$(case_dir start-bad-json)
    bad=$(limits_fixture "$dir" bad-json '{not json')
    expect_start_refusal "start.sh: invalid JSON is refused with the path named" \
        "$dir" "$bad" "invalid limits override at $bad" "not valid JSON"
}

test_start_refuses_a_non_object() {
    local dir bad
    dir=$(case_dir start-not-object)
    bad=$(limits_fixture "$dir" not-object '[1, 2]')
    expect_start_refusal "start.sh: a limits file that is not a JSON object is refused" \
        "$dir" "$bad" "invalid limits override at $bad" "JSON object"
}

test_start_refuses_per_model_cap_above_max_concurrent() {
    local dir bad
    dir=$(case_dir start-cap)
    bad=$(limits_fixture "$dir" cap '{"maxConcurrent": 3, "maxConcurrentPerModel": 4}')
    expect_start_refusal "start.sh: a per-model cap above maxConcurrent is refused" \
        "$dir" "$bad" "invalid limits override at $bad" \
        "maxConcurrentPerModel 4" "above maxConcurrent 3"
}

test_start_refuses_a_per_model_object() {
    local dir bad
    dir=$(case_dir start-per-model-object)
    bad=$(limits_fixture "$dir" per-model-object '{"maxConcurrent": 7, "maxConcurrentPerModel": {"nan-pro": 4}}')
    expect_start_refusal "start.sh: a maxConcurrentPerModel object is refused by name" \
        "$dir" "$bad" "invalid limits override at $bad" \
        "maxConcurrentPerModel" "stated as an object" "maxConcurrentPerModel: <n>"
}

test_start_refuses_max_concurrent_unlisted() {
    local dir bad
    dir=$(case_dir start-unlisted)
    bad=$(limits_fixture "$dir" unlisted '{"maxConcurrent": 7, "maxConcurrentUnlisted": 2}')
    expect_start_refusal "start.sh: a stated maxConcurrentUnlisted is refused by name" \
        "$dir" "$bad" "invalid limits override at $bad" \
        "maxConcurrentUnlisted" "is removed" "maxConcurrentPerModel: <n>"
}

test_start_refuses_a_non_positive_limit() {
    local dir bad
    dir=$(case_dir start-zero)
    bad=$(limits_fixture "$dir" zero '{"maxConcurrent": 0}')
    expect_start_refusal "start.sh: a non-positive limit is refused with its value" \
        "$dir" "$bad" "invalid limits override at $bad" "maxConcurrent" "0"
}

test_start_refuses_a_non_positive_per_model_cap() {
    local dir bad
    dir=$(case_dir start-zero-model)
    bad=$(limits_fixture "$dir" zero-model '{"maxConcurrent": 7, "maxConcurrentPerModel": 0}')
    expect_start_refusal "start.sh: a non-positive per-model cap is refused with its value" \
        "$dir" "$bad" "invalid limits override at $bad" "maxConcurrentPerModel" "got 0"
}

test_start_help_mentions_the_validation() {
    local out code
    out=$(bash "$START" --help 2>"$TMP/start-help-validation.err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "start.sh --help: mentions the limits validation" \
            "exit $code: $(cat "$TMP/start-help-validation.err")"
    elif ! grep -qiF 'validat' <<<"$out"; then
        fail "start.sh --help: mentions the limits validation" "help: $out"
    else
        pass "start.sh --help: mentions the limits validation"
    fi
}

test_install_accepts_a_valid_per_model_limits_file() {
    local dir code plist limits_copy
    dir=$(case_dir install-per-model)
    mkdir -p "$dir/home"
    install_run "$dir" --limits "$LIMITS_PER_MODEL_FIXTURE" >"$dir/out" 2>"$dir/err"
    code=$?
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    limits_copy="$dir/home/configs/nan/limits.json"
    if [ "$code" -ne 0 ]; then
        fail "installer: a valid limits object with a uniform per-model cap is accepted" \
            "exit $code: $(cat "$dir/err")"
    elif ! cmp -s "$LIMITS_PER_MODEL_FIXTURE" "$limits_copy"; then
        fail "installer: a valid limits object with a uniform per-model cap is accepted" \
            "the copy at $limits_copy is not byte-identical to the source"
    else
        check_plist_argv "installer: a valid limits object with a uniform per-model cap is accepted" \
            "$plist" \
            "$dir/home/.local/bin/nan-proxy" \
            --gates "$dir/home/configs/nan/gates.json" \
            --limits "$limits_copy" \
            --listen "$RELAY_LISTEN"
    fi
}

test_install_refuses_invalid_json() {
    local dir bad
    dir=$(case_dir install-bad-json)
    bad=$(limits_fixture "$dir" bad-json '{not json')
    expect_install_refusal "installer: invalid JSON is refused before anything is written" \
        "$dir" "$bad" "install: invalid limits override at $bad" "not valid JSON"
}

test_install_refuses_a_non_object() {
    local dir bad
    dir=$(case_dir install-not-object)
    bad=$(limits_fixture "$dir" not-object '"limits"')
    expect_install_refusal "installer: a limits file that is not a JSON object is refused" \
        "$dir" "$bad" "install: invalid limits override at $bad" "JSON object"
}

test_install_refuses_per_model_cap_above_max_concurrent() {
    local dir bad
    dir=$(case_dir install-cap)
    bad=$(limits_fixture "$dir" cap '{"maxConcurrent": 3, "maxConcurrentPerModel": 4}')
    expect_install_refusal "installer: a per-model cap above maxConcurrent is refused" \
        "$dir" "$bad" "install: invalid limits override at $bad" \
        "maxConcurrentPerModel 4" "above maxConcurrent 3"
}

test_install_refuses_a_per_model_object() {
    local dir bad
    dir=$(case_dir install-per-model-object)
    bad=$(limits_fixture "$dir" per-model-object '{"maxConcurrent": 7, "maxConcurrentPerModel": {"nan-pro": 4}}')
    expect_install_refusal "installer: a maxConcurrentPerModel object is refused by name" \
        "$dir" "$bad" "install: invalid limits override at $bad" \
        "maxConcurrentPerModel" "stated as an object" "maxConcurrentPerModel: <n>"
}

test_install_refuses_a_non_positive_limit() {
    local dir bad
    dir=$(case_dir install-zero)
    bad=$(limits_fixture "$dir" zero '{"requestsPerMinute": 0}')
    expect_install_refusal "installer: a non-positive limit is refused with its value" \
        "$dir" "$bad" "install: invalid limits override at $bad" "requestsPerMinute" "0"
}

test_install_refuses_max_concurrent_unlisted() {
    local dir bad
    dir=$(case_dir install-unlisted)
    bad=$(limits_fixture "$dir" unlisted '{"maxConcurrent": 7, "maxConcurrentUnlisted": 2}')
    expect_install_refusal "installer: a stated maxConcurrentUnlisted is refused by name" \
        "$dir" "$bad" "install: invalid limits override at $bad" \
        "maxConcurrentUnlisted" "is removed" "maxConcurrentPerModel: <n>"
}

test_install_refusal_leaves_the_copy_and_the_plist_untouched() {
    local dir code bad plist limits_copy plist_before copy_before calls_before
    dir=$(case_dir install-refusal-untouched)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    limits_copy="$dir/home/configs/nan/limits.json"
    if ! install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/install.out" 2>"$dir/install.err"; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "the first install failed: $(cat "$dir/install.err")"
        return
    fi
    plist_before=$(shasum -a 1 "$plist" | cut -d' ' -f1)
    copy_before=$(shasum -a 1 "$limits_copy" | cut -d' ' -f1)
    calls_before=$(stub_calls "$dir/stub.log" launchctl)
    bad=$(limits_fixture "$dir" cap '{"maxConcurrent": 3, "maxConcurrentPerModel": 4}')
    install_run "$dir" --limits "$bad" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "exit $code, expected 2: $(cat "$dir/err")"
    elif ! grep -qF "maxConcurrentPerModel 4 is above maxConcurrent 3" "$dir/err"; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "message: $(cat "$dir/err")"
    elif [ "$(shasum -a 1 "$plist" | cut -d' ' -f1)" != "$plist_before" ]; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "the plist was rewritten"
    elif [ "$(shasum -a 1 "$limits_copy" | cut -d' ' -f1)" != "$copy_before" ]; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "the limits copy was rewritten"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "$calls_before" ]; then
        fail "installer: a refused limits file leaves the installed copy and the plist untouched" \
            "launchctl was called again after the refusal: $(cat "$dir/stub.log")"
    else
        pass "installer: a refused limits file leaves the installed copy and the plist untouched"
    fi
}

test_install_dry_run_reports_the_refusal() {
    local dir code bad
    dir=$(case_dir install-dry-run-refusal)
    mkdir -p "$dir/home"
    bad=$(limits_fixture "$dir" cap '{"maxConcurrent": 3, "maxConcurrentPerModel": 4}')
    install_run "$dir" --limits "$bad" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 2 ]; then
        fail "installer --dry-run: an invalid limits file is reported as a refusal" \
            "exit $code, expected 2: $(cat "$dir/err")"
    elif ! grep -qF "maxConcurrentPerModel 4 is above maxConcurrent 3" "$dir/err"; then
        fail "installer --dry-run: an invalid limits file is reported as a refusal" \
            "message: $(cat "$dir/err")"
    elif grep -qF 'would copy the limits override' "$dir/out"; then
        fail "installer --dry-run: an invalid limits file is reported as a refusal" \
            "the plan still promises the copy: $(cat "$dir/out")"
    elif [ -e "$dir/home/configs/nan/limits.json" ]; then
        fail "installer --dry-run: an invalid limits file is reported as a refusal" \
            "a copy was written"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ]; then
        fail "installer --dry-run: an invalid limits file is reported as a refusal" \
            "launchctl was called: $(cat "$dir/stub.log")"
    else
        pass "installer --dry-run: an invalid limits file is reported as a refusal"
    fi
}

test_install_help_mentions_the_validation() {
    local out code
    out=$(bash "$INSTALLER" --help 2>"$TMP/install-help-validation.err")
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --help: mentions the limits validation" \
            "exit $code: $(cat "$TMP/install-help-validation.err")"
    elif ! grep -qiF 'validat' <<<"$out"; then
        fail "installer --help: mentions the limits validation" "help: $out"
    else
        pass "installer --help: mentions the limits validation"
    fi
}

# --- the installer's usage-log summary -----------------------------------

test_install_summary_states_off_for_a_whitespace_padded_off_value() {
    local dir code
    dir=$(case_dir install-off-padded)
    mkdir -p "$dir/home"
    install_with_usage_log "$dir" " off " >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer summary: a whitespace-padded off value is reported as off" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "off (explicitly disabled" "$dir/out"; then
        fail "installer summary: a whitespace-padded off value is reported as off" \
            "the summary shows a path, not off: $(grep -F 'usage log:' "$dir/out")"
    else
        pass "installer summary: a whitespace-padded off value is reported as off"
    fi
}

test_install_summary_states_off_for_a_bare_off_value() {
    local dir code
    dir=$(case_dir install-off-bare)
    mkdir -p "$dir/home"
    install_with_usage_log "$dir" "off" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer summary: a bare off value is still reported as off" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "off (explicitly disabled" "$dir/out"; then
        fail "installer summary: a bare off value is still reported as off" \
            "the summary does not say off: $(grep -F 'usage log:' "$dir/out")"
    else
        pass "installer summary: a bare off value is still reported as off"
    fi
}

test_install_summary_states_the_path_for_a_path_value() {
    local dir code path
    dir=$(case_dir install-usage-path)
    mkdir -p "$dir/home"
    path="$dir/home/logs/usage.jsonl"
    install_with_usage_log "$dir" "$path" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer summary: a path value is reported as the path" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "$path (per-request" "$dir/out"; then
        fail "installer summary: a path value is reported as the path" \
            "the summary does not name the path: $(grep -F 'usage log:' "$dir/out")"
    elif grep -qF "off (explicitly disabled" "$dir/out"; then
        fail "installer summary: a path value is reported as the path" \
            "a path value was reported as off"
    else
        pass "installer summary: a path value is reported as the path"
    fi
}

test_install_summary_states_off_for_a_non_ascii_padded_off_value() {
    local dir code padded
    dir=$(case_dir install-off-nbsp)
    mkdir -p "$dir/home"
    # A non-breaking space pad (U+00A0): the relay's strings.TrimSpace trims
    # the whole Unicode whitespace family and records nothing, so the summary
    # judgement must trim the same family — an ASCII-only trim would report a
    # path the relay would never open.
    padded="$(printf '\xc2\xa0off\xc2\xa0')"
    install_with_usage_log "$dir" "$padded" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer summary: a non-ASCII-padded off value is reported as off" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "off (explicitly disabled" "$dir/out"; then
        fail "installer summary: a non-ASCII-padded off value is reported as off" \
            "the summary shows a path, not off: $(grep -F 'usage log:' "$dir/out")"
    else
        pass "installer summary: a non-ASCII-padded off value is reported as off"
    fi
}

# --- the environment pass-through (T3, S2/S3) ------------------------------

# install_with <case-dir> [extra env assignments...]: a full install like
# install_run, with the given extra environment variables set for the installer
# process — the operator's shell is where the pass-through knobs live.
install_with() {
    local dir="$1"
    shift
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$SCRATCH_TMP" \
        FAKE_LOG="$dir/stub.log" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        "$@" \
        bash "$STAGED_INSTALLER" --no-build --gates "$GATES_FIXTURE"
}

# env_snapshot <plist> <outfile>: the job's EnvironmentVariables, one KEY=VALUE
# per line in sorted order. plistlib is stdlib, so this reads the same bytes
# plutil would on the platform that writes them — and a plist whose encoding is
# not safe XML fails here as a parse error, which is the encoding assertion.
env_snapshot() {
    python3 - "$1" >"$2" 2>"$2.err" <<'PY'
import plistlib
import sys

with open(sys.argv[1], "rb") as handle:
    document = plistlib.load(handle)
environment = document.get("EnvironmentVariables", {})
for key in sorted(environment):
    print("%s=%s" % (key, environment[key]))
PY
}

# The two installer defaults the job always carries, under a case directory.
installer_default_env() {
    printf '%s\n' \
        "NAN_PROXY_METRICS_STATE=$1/home/.local/state/nan-proxy/metrics.json" \
        "NAN_PROXY_USAGE_LOG=$1/home/Library/Logs/nan-proxy-usage.jsonl"
}

# The full supported family, every variable set to a distinctive value: the
# loop-guard family and the stream idle bound reach the job verbatim, beside
# the two installer defaults and nothing else.
test_install_forwards_the_loop_guard_and_stream_idle_knobs() {
    local name="installer: the loop-guard family and the stream idle bound are forwarded into the job"
    local dir plist expected
    dir=$(case_dir forward-all)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    install_with "$dir" \
        NAN_PROXY_STREAM_IDLE_TIMEOUT=45s \
        NAN_LOOP_GUARD_ENABLED=1 \
        NAN_LOOP_GUARD_PROVIDER=nan \
        NAN_LOOP_GUARD_INJECT_PROMPT="haz una pausa" \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE=1 \
        NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE=true \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=4 \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER=6 \
        NAN_LOOP_GUARD_BURN_RATE=1 \
        NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS=90 \
        NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN=5000 \
        NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER=9000 \
        NAN_LOOP_GUARD_NO_PROGRESS=1 \
        NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN=7 \
        NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN=8 \
        NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER=9 \
        NAN_LOOP_GUARD_CYCLE=1 \
        NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=3 \
        NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=5 \
        NAN_LOOP_GUARD_CYCLE_STOP_AFTER=4 \
        >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    expected="$dir/env-expected"
    cat >"$expected" <<'EOF'
NAN_LOOP_GUARD_BURN_RATE=1
NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN=5000
NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER=9000
NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS=90
NAN_LOOP_GUARD_CYCLE=1
NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=5
NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=3
NAN_LOOP_GUARD_CYCLE_STOP_AFTER=4
NAN_LOOP_GUARD_ENABLED=1
NAN_LOOP_GUARD_INJECT_PROMPT=haz una pausa
NAN_LOOP_GUARD_NO_PROGRESS=1
NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN=8
NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN=7
NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER=9
NAN_LOOP_GUARD_PROVIDER=nan
NAN_LOOP_GUARD_REPEAT_SIGNATURE=1
NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER=6
NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=4
NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE=true
NAN_PROXY_METRICS_STATE=
NAN_PROXY_STREAM_IDLE_TIMEOUT=45s
NAN_PROXY_USAGE_LOG=
EOF
    sed -e "s|^NAN_PROXY_METRICS_STATE=$|NAN_PROXY_METRICS_STATE=$dir/home/.local/state/nan-proxy/metrics.json|" \
        -e "s|^NAN_PROXY_USAGE_LOG=$|NAN_PROXY_USAGE_LOG=$dir/home/Library/Logs/nan-proxy-usage.jsonl|" \
        "$expected" >"$expected.resolved"
    if [ ! -f "$plist" ]; then
        fail "$name" "no plist was written at $plist"
    elif ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
    elif ! diff -u "$expected.resolved" "$dir/env" >"$dir/env.diff" 2>&1; then
        fail "$name" "$(cat "$dir/env.diff")"
    elif ! grep -F "forwarding into the job:" "$dir/out" | grep -qF "NAN_LOOP_GUARD_ENABLED" \
        || ! grep -F "forwarding into the job:" "$dir/out" | grep -qF "NAN_PROXY_STREAM_IDLE_TIMEOUT"; then
        fail "$name" "the forwarding line does not name the new knobs: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# The default behaviour is preserved: with no knob set the job's environment
# carries exactly the two installer defaults and nothing else.
test_install_with_no_knobs_keeps_the_environment_to_the_defaults() {
    local name="installer: with no knob set the job environment keeps exactly the two installer defaults"
    local dir plist
    dir=$(case_dir forward-none)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    install_with "$dir" >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    if [ ! -f "$plist" ]; then
        fail "$name" "no plist was written at $plist"
    elif ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
    elif ! diff -u <(installer_default_env "$dir") "$dir/env" >"$dir/env.diff" 2>&1; then
        fail "$name" "$(cat "$dir/env.diff")"
    else
        pass "$name"
    fi
}

# Off stays off: an explicit negative value is forwarded verbatim — the relay
# trims and matches it and keeps the guard disabled / the bound disabled — and
# the summary states the guard off.
test_install_forwards_an_explicit_off_value_verbatim() {
    local name="installer: an explicit off value is forwarded verbatim and the summary states the guard off"
    local dir plist
    dir=$(case_dir forward-off)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    install_with "$dir" \
        NAN_LOOP_GUARD_ENABLED=0 \
        NAN_PROXY_STREAM_IDLE_TIMEOUT=0 \
        >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    if ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
        return
    fi
    if ! grep -qxF 'NAN_LOOP_GUARD_ENABLED=0' "$dir/env"; then
        fail "$name" "NAN_LOOP_GUARD_ENABLED=0 is not in the job environment: $(cat "$dir/env")"
        return
    fi
    if ! grep -qxF 'NAN_PROXY_STREAM_IDLE_TIMEOUT=0' "$dir/env"; then
        fail "$name" "NAN_PROXY_STREAM_IDLE_TIMEOUT=0 is not in the job environment: $(cat "$dir/env")"
        return
    fi
    if ! grep -qF "loop guard:        off (opt-in" "$dir/out"; then
        fail "$name" "the summary does not state the guard off: $(grep -F 'loop guard:' "$dir/out")"
    else
        pass "$name"
    fi
}

# No arbitrary inheritance: a relay variable that is NOT on the explicit
# PASS_THROUGH list stays out of the job even when set at install time, while
# the listed knobs beside it are forwarded.
test_install_never_inherits_a_variable_outside_the_pass_through_list() {
    local name="installer: a variable outside the pass-through list is never inherited"
    local dir plist
    dir=$(case_dir forward-not-listed)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    install_with "$dir" \
        NAN_PROXY_IMAGES_PER_MONTH=999 \
        NAN_LOOP_GUARD_ENABLED=1 \
        >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    if ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
        return
    fi
    if grep -qxF 'NAN_PROXY_IMAGES_PER_MONTH=999' "$dir/env"; then
        fail "$name" "NAN_PROXY_IMAGES_PER_MONTH leaked into the job environment: $(cat "$dir/env")"
    elif ! grep -qxF 'NAN_LOOP_GUARD_ENABLED=1' "$dir/env"; then
        fail "$name" "the listed knob beside it was not forwarded: $(cat "$dir/env")"
    else
        pass "$name"
    fi
}

# Safe plist encoding: a value carrying XML metacharacters is escaped in the
# file and plistlib reads the exact bytes back.
test_plist_encoding_escapes_xml_metacharacters_in_forwarded_values() {
    local name="installer: the plist encoding escapes XML metacharacters and plistlib reads the exact value back"
    local dir plist prompt
    dir=$(case_dir forward-escape)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    prompt='break & <resume> "now"'
    install_with "$dir" \
        NAN_LOOP_GUARD_ENABLED=1 \
        NAN_LOOP_GUARD_INJECT_PROMPT="$prompt" \
        >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    if ! grep -qF '&amp;' "$plist" || ! grep -qF '&lt;' "$plist" || ! grep -qF '&gt;' "$plist"; then
        fail "$name" "the raw plist does not carry the escapes: $(grep -F 'INJECT_PROMPT' "$plist")"
        return
    fi
    if ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
        return
    fi
    if ! grep -qxF "NAN_LOOP_GUARD_INJECT_PROMPT=$prompt" "$dir/env"; then
        fail "$name" "the value did not round-trip: $(grep -F 'INJECT_PROMPT' "$dir/env")"
    else
        pass "$name"
    fi
}

# No leaking: a distinctive break-prompt value never appears in anything the
# installer prints — the forwarding line names variables, never values.
test_forwarded_values_are_never_printed() {
    local name="installer: a forwarded value is never printed by the installer"
    local dir prompt
    dir=$(case_dir forward-no-print)
    mkdir -p "$dir/home"
    prompt="UNIQUE-PROMPT-VALUE-7f3a9c"
    install_with "$dir" \
        NAN_LOOP_GUARD_ENABLED=1 \
        NAN_LOOP_GUARD_INJECT_PROMPT="$prompt" \
        NAN_PROXY_STREAM_IDLE_TIMEOUT=45s \
        >"$dir/out" 2>"$dir/err" || { fail "$name" "install failed: $(cat "$dir/err")"; return; }
    if grep -qF "$prompt" "$dir/out" "$dir/err"; then
        fail "$name" "the prompt value leaked into the installer output"
    elif ! grep -qF "NAN_LOOP_GUARD_INJECT_PROMPT" "$dir/out"; then
        fail "$name" "the forwarding line does not even name the variable: $(cat "$dir/out")"
    else
        pass "$name"
    fi
}

# The reinstall contract: a second install over the first keeps forwarding the
# knobs, and a reinstall with a changed value replaces it — the old value is
# gone, the new one is in the job.
test_reinstall_keeps_forwarding_the_knobs_and_replaces_changed_values() {
    local name="installer: a reinstall keeps forwarding the knobs and replaces changed values"
    local dir plist
    dir=$(case_dir forward-reinstall)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    if ! install_with "$dir" \
        NAN_LOOP_GUARD_ENABLED=1 \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE=1 \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=3 \
        >"$dir/first.out" 2>"$dir/first.err"; then
        fail "$name" "the first install failed: $(cat "$dir/first.err")"
        return
    fi
    if ! install_with "$dir" \
        NAN_LOOP_GUARD_ENABLED=1 \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE=1 \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=5 \
        >"$dir/second.out" 2>"$dir/second.err"; then
        fail "$name" "the reinstall failed: $(cat "$dir/second.err")"
        return
    fi
    if ! env_snapshot "$plist" "$dir/env"; then
        fail "$name" "the plist does not parse as a plist: $(cat "$dir/env.err")"
        return
    fi
    if ! grep -qxF 'NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=5' "$dir/env"; then
        fail "$name" "the changed threshold is not in the job environment: $(cat "$dir/env")"
        return
    fi
    if grep -qxF 'NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD=3' "$dir/env"; then
        fail "$name" "the old threshold survived the reinstall: $(cat "$dir/env")"
        return
    fi
    if ! grep -qxF 'NAN_LOOP_GUARD_ENABLED=1' "$dir/env" || ! grep -qxF 'NAN_LOOP_GUARD_REPEAT_SIGNATURE=1' "$dir/env"; then
        fail "$name" "the unchanged knobs did not survive the reinstall: $(cat "$dir/env")"
    else
        pass "$name"
    fi
}

# The summary states the guard state: enabled when the switch is affirmative,
# off when it is unset — the operator can see the opt-in state at install time.
test_install_summary_states_the_loop_guard_state() {
    local name="installer summary: states the loop guard enabled/off from the switch"
    local dir
    dir=$(case_dir summary-state)
    mkdir -p "$dir/home"
    install_with "$dir" NAN_LOOP_GUARD_ENABLED=1 >"$dir/on.out" 2>"$dir/on.err" || {
        fail "$name" "install failed: $(cat "$dir/on.err")"
        return
    }
    if ! grep -qF "loop guard:        enabled (" "$dir/on.out"; then
        fail "$name" "the enabled install does not state enabled: $(grep -F 'loop guard:' "$dir/on.out")"
        return
    fi
    dir=$(case_dir summary-state-off)
    mkdir -p "$dir/home"
    install_with "$dir" >"$dir/off.out" 2>"$dir/off.err" || {
        fail "$name" "install failed: $(cat "$dir/off.err")"
        return
    }
    if ! grep -qF "loop guard:        off (opt-in" "$dir/off.out"; then
        fail "$name" "the default install does not state off: $(grep -F 'loop guard:' "$dir/off.out")"
    else
        pass "$name"
    fi
}

# The help documents the pass-through: the new variable families are named in
# the installer's own help, so an operator can discover them.
test_install_help_documents_the_pass_through() {
    local name="installer --help: documents the loop-guard and stream-idle pass-through"
    local out code needle missing=""
    out=$(bash "$INSTALLER" --help 2>"$TMP/env-help.err")
    code=$?
    for needle in \
        NAN_PROXY_STREAM_IDLE_TIMEOUT \
        NAN_LOOP_GUARD_ENABLED \
        NAN_LOOP_GUARD_INJECT_PROMPT \
        NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD \
        NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS \
        NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN \
        NAN_LOOP_GUARD_CYCLE \
        NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS \
        NAN_LOOP_GUARD_CYCLE_MAX_PERIOD \
        NAN_LOOP_GUARD_CYCLE_STOP_AFTER; do
        if ! grep -qF -- "$needle" <<<"$out"; then
            missing="$missing $needle"
        fi
    done
    if [ "$code" -ne 0 ]; then
        fail "$name" "exit $code: $(cat "$TMP/env-help.err")"
    elif [ -n "$missing" ]; then
        fail "$name" "missing:$missing"
    else
        pass "$name"
    fi
}

# --- the leftovers S11 closes ----------------------------------------------

# test_uninstall_dry_run_names_the_limits_rollback_backup: the dry-run plan
# must name the limits .prev backup --uninstall removes with the job, beside
# the binary and plist backups it already names.
test_uninstall_dry_run_names_the_limits_rollback_backup() {
    local dir code limits_copy prev calls_before
    if ! have_plutil; then
        skip "installer --uninstall --dry-run: names the limits rollback backup (needs plutil)"
        return
    fi
    dir=$(case_dir uninstall-dry-backups)
    mkdir -p "$dir/home"
    limits_copy="$dir/home/configs/nan/limits.json"
    prev="$limits_copy.prev"
    if ! install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/install.out" 2>"$dir/install.err"; then
        fail "installer --uninstall --dry-run: names the limits rollback backup" \
            "the install failed: $(cat "$dir/install.err")"
        return
    fi
    # As a previous reinstall would have left it: the backup of the copy.
    cp -p "$limits_copy" "$prev"
    calls_before=$(stub_calls "$dir/stub.log" launchctl)
    uninstall_run "$dir" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --uninstall --dry-run: names the limits rollback backup" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -F "remove the rollback backups" "$dir/out" | grep -qF "$prev"; then
        fail "installer --uninstall --dry-run: names the limits rollback backup" \
            "the plan does not name the limits .prev: $(cat "$dir/out")"
    elif [ ! -f "$limits_copy" ] || [ ! -f "$prev" ]; then
        fail "installer --uninstall --dry-run: names the limits rollback backup" \
            "the dry run removed something"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "$calls_before" ]; then
        fail "installer --uninstall --dry-run: names the limits rollback backup" \
            "launchctl was called by the dry run: $(tail -n +1 "$dir/stub.log")"
    else
        pass "installer --uninstall --dry-run: names the limits rollback backup"
    fi
}

# test_install_dry_run_plans_the_orphaned_limits_removal: a reinstall without
# --limits after an install that used one plans the removal of the limits copy
# the previous job named and its .prev, and writes nothing.
test_install_dry_run_plans_the_orphaned_limits_removal() {
    local dir code limits_copy prev calls_before
    if ! have_plutil; then
        skip "installer --dry-run: plans the orphaned limits removal (needs plutil)"
        return
    fi
    dir=$(case_dir reinstall-orphan-dry)
    mkdir -p "$dir/home"
    limits_copy="$dir/home/configs/nan/limits.json"
    prev="$limits_copy.prev"
    if ! install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/install.out" 2>"$dir/install.err"; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "the install failed: $(cat "$dir/install.err")"
        return
    fi
    cp -p "$limits_copy" "$prev"
    calls_before=$(stub_calls "$dir/stub.log" launchctl)
    install_run "$dir" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "exit $code: $(cat "$dir/err")"
    elif ! grep -qF "would remove the orphaned limits copy at $limits_copy" "$dir/out"; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "the plan does not name the orphaned copy: $(cat "$dir/out")"
    elif ! grep -qF "would remove the orphaned limits backup at $prev" "$dir/out"; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "the plan does not name the orphaned backup: $(cat "$dir/out")"
    elif [ ! -f "$limits_copy" ] || [ ! -f "$prev" ]; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "the dry run removed or wrote something"
    elif [ "$(stub_calls "$dir/stub.log" launchctl)" != "$calls_before" ]; then
        fail "installer --dry-run: plans the orphaned limits removal" \
            "launchctl was called by the dry run: $(tail -n +1 "$dir/stub.log")"
    else
        pass "installer --dry-run: plans the orphaned limits removal"
    fi
}

# test_reinstall_without_limits_removes_the_orphaned_limits_copy: the real
# path — the copy the previous job named and its .prev are removed, reported,
# the source artifact is never touched, and the new job carries no --limits.
test_reinstall_without_limits_removes_the_orphaned_limits_copy() {
    local dir code plist limits_copy prev gates_copy source_before
    if ! have_plutil; then
        skip "installer: a reinstall without --limits removes the orphaned limits copy (needs plutil)"
        return
    fi
    dir=$(case_dir reinstall-orphan)
    mkdir -p "$dir/home"
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    limits_copy="$dir/home/configs/nan/limits.json"
    prev="$limits_copy.prev"
    gates_copy="$dir/home/configs/nan/gates.json"
    if ! install_run "$dir" --limits "$LIMITS_FIXTURE" >"$dir/first.out" 2>"$dir/first.err"; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the first install failed: $(cat "$dir/first.err")"
        return
    fi
    # As a previous reinstall would have left it: the backup of the copy.
    cp -p "$limits_copy" "$prev"
    cp "$LIMITS_FIXTURE" "$dir/source.snapshot"
    install_run "$dir" >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "exit $code: $(cat "$dir/err")"
    elif [ -e "$limits_copy" ]; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the orphaned limits copy survived at $limits_copy"
    elif [ -e "$prev" ]; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the orphaned limits backup survived at $prev"
    elif ! grep -qF "removed the orphaned limits copy at $limits_copy" "$dir/out"; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the removal was not reported: $(cat "$dir/out")"
    elif ! grep -qF "removed the orphaned limits backup at $prev" "$dir/out"; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the backup removal was not reported: $(cat "$dir/out")"
    elif ! cmp -s "$dir/source.snapshot" "$LIMITS_FIXTURE"; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the source artifact was touched"
    elif [ ! -f "$gates_copy" ]; then
        fail "installer: a reinstall without --limits removes the orphaned limits copy" \
            "the gates copy was removed too"
    else
        check_plist_argv "installer: a reinstall without --limits removes the orphaned limits copy" \
            "$plist" \
            "$dir/home/.local/bin/nan-proxy" \
            --gates "$gates_copy" \
            --listen "$RELAY_LISTEN"
    fi
}

# --- run ------------------------------------------------------------------

test_start_without_limits_is_the_argv_it_always_built
test_start_flag_adds_limits_before_listen
test_start_environment_supplies_the_path
test_start_flag_wins_over_the_environment
test_start_refuses_a_missing_limits_file
test_start_still_refuses_without_a_gates_artifact
test_start_help_names_the_flag
test_install_without_limits_changes_nothing
test_install_with_limits_copies_and_wires_the_job
test_install_refuses_a_missing_limits_file
test_install_dry_run_reports_the_copy
test_uninstall_removes_the_copy_the_job_names
test_uninstall_leaves_a_limits_file_no_job_names
test_a_plist_it_does_not_own_is_never_replaced
test_install_help_documents_the_option
test_start_accepts_a_valid_per_model_limits_file
test_start_refuses_invalid_json
test_start_refuses_a_non_object
test_start_refuses_per_model_cap_above_max_concurrent
test_start_refuses_a_per_model_object
test_start_refuses_max_concurrent_unlisted
test_start_refuses_a_non_positive_limit
test_start_refuses_a_non_positive_per_model_cap
test_start_help_mentions_the_validation
test_install_accepts_a_valid_per_model_limits_file
test_install_refuses_invalid_json
test_install_refuses_a_non_object
test_install_refuses_per_model_cap_above_max_concurrent
test_install_refuses_a_per_model_object
test_install_refuses_a_non_positive_limit
test_install_refusal_leaves_the_copy_and_the_plist_untouched
test_install_dry_run_reports_the_refusal
test_install_help_mentions_the_validation
test_install_refuses_max_concurrent_unlisted
test_install_summary_states_off_for_a_whitespace_padded_off_value
test_install_summary_states_off_for_a_bare_off_value
test_install_summary_states_the_path_for_a_path_value
test_install_summary_states_off_for_a_non_ascii_padded_off_value
test_uninstall_dry_run_names_the_limits_rollback_backup
test_install_dry_run_plans_the_orphaned_limits_removal
test_reinstall_without_limits_removes_the_orphaned_limits_copy
test_install_forwards_the_loop_guard_and_stream_idle_knobs
test_install_with_no_knobs_keeps_the_environment_to_the_defaults
test_install_forwards_an_explicit_off_value_verbatim
test_install_never_inherits_a_variable_outside_the_pass_through_list
test_plist_encoding_escapes_xml_metacharacters_in_forwarded_values
test_forwarded_values_are_never_printed
test_reinstall_keeps_forwarding_the_knobs_and_replaces_changed_values
test_install_summary_states_the_loop_guard_state
test_install_help_documents_the_pass_through

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]
