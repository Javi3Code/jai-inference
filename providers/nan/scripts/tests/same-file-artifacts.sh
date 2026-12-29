#!/usr/bin/env bash
# Deterministic suite for the installer's acceptance of a source that is
# already its own copy target: the standard operator invocation passes the
# live gates path and the live limits path, which are exactly the files the
# installer copies them to (NAN_GATES_PATH and NAN_LIMITS_PATH defaults).
#
# What makes it deterministic and harmless:
#   - no network, no sleep, no real service. `launchctl`, `curl` and `uname`
#     are stubs that record their arguments into a scratch log and pretend to
#     succeed, so no run in here can boot out a real launchd job or reach a
#     vendor endpoint;
#   - no build. The installer is staged into a scratch checkout whose
#     bin/nan-proxy is a fixture, staged the way limits-wiring.sh stages it;
#   - every path either writer can touch lives under one `mktemp -d`
#     directory that HOME points into, so the real ~/ai_suite, ~/.local/bin
#     and ~/Library/LaunchAgents are never read or written.
#
# Usage: bash scripts/tests/same-file-artifacts.sh
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
REPO_ROOT=$(cd "$ROOT/.." && pwd)
INSTALLER="$ROOT/scripts/install-gentle-shell.sh"

TMP=$(mktemp -d) || exit 1
case "$TMP" in
    "$REPO_ROOT" | "$REPO_ROOT"/*)
        printf 'refusing to run: scratch dir %s is inside the repository\n' "$TMP" >&2
        exit 1
        ;;
esac
cleanup() {
    rm -rf -- "$TMP"
}
trap cleanup EXIT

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

# The installer is staged, unmodified, into a scratch checkout: it derives its
# root from its own path and needs an executable bin/nan-proxy there, and
# staging is how that fixture is provided without writing inside this repo.
STAGE_NAN="$TMP/stage/providers/nan"
mkdir -p "$STAGE_NAN/scripts" "$STAGE_NAN/bin"
cp "$INSTALLER" "$STAGE_NAN/scripts/install-gentle-shell.sh"
cat >"$STAGE_NAN/bin/nan-proxy" <<'SH'
#!/usr/bin/env bash
printf 'fake-relay: %s\n' "$*"
SH
chmod +x "$STAGE_NAN/bin/nan-proxy"
STAGED_INSTALLER="$STAGE_NAN/scripts/install-gentle-shell.sh"

RELAY_LISTEN="127.0.0.1:8083"

# The live artifacts of a case home: the very files NAN_GATES_PATH and
# NAN_LIMITS_PATH default to, and which the operator then passes back as the
# sources. Their contents are distinctive so "unchanged" is observable.
live_artifacts() {
    local dir="$1"
    mkdir -p "$dir/home/configs/nan"
    printf '{"limits": {}, "providers": [{"id": "nan"}], "marker": "live-gates"}\n' \
        >"$dir/home/configs/nan/gates.json"
    printf '{"maxConcurrent": 5, "requestsPerMinute": 30, "slotTtlSecs": 300}\n' \
        >"$dir/home/configs/nan/limits.json"
}

# A limits object beside the artifacts, distinct from the live limits copy.
outside_limits_source() {
    local dir="$1"
    local path="$dir/limits-source.json"
    printf '{"maxConcurrent": 9, "requestsPerMinute": 90}\n' >"$path"
    printf '%s\n' "$path"
}

case_dir() {
    local dir="$TMP/case-$1"
    mkdir -p "$dir"
    printf '%s\n' "$dir"
}

# install_run <case> <dir> [gates argument...] : a full install (--no-build)
# against the scratch checkout, the stubs on PATH and a prefix inside the case
# directory. The caller supplies the gates argument and any further flags.
install_run() {
    local dir="$1"
    shift
    env -i \
        HOME="$dir/home" \
        PATH="$STUB:$PATH" \
        TMPDIR="$TMP/scratch-temp" \
        FAKE_LOG="$dir/stub.log" \
        NAN_INSTALL_PREFIX="$dir/home/.local/bin" \
        NAN_GATES_PATH="$dir/home/configs/nan/gates.json" \
        bash "$STAGED_INSTALLER" --no-build "$@"
}

# Every stub call made by a run, in order, filtered by the command prefix.
stub_calls() {
    local log="$1" prefix="$2"
    if [ -f "$log" ]; then grep -c "^$prefix" "$log"; else printf '0\n'; fi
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

sha_of() {
    shasum -a 256 "$1" | cut -d' ' -f1
}

# --- the live paths as their own sources ----------------------------------

test_install_accepts_the_live_paths_as_their_own_sources() {
    local dir code plist gates limits gates_before limits_before
    dir=$(case_dir same-file-install)
    live_artifacts "$dir"
    gates="$dir/home/configs/nan/gates.json"
    limits="$dir/home/configs/nan/limits.json"
    gates_before=$(sha_of "$gates")
    limits_before=$(sha_of "$limits")
    install_run "$dir" "$gates" --limits "$limits" >"$dir/out" 2>"$dir/err"
    code=$?
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    if [ "$code" -ne 0 ]; then
        fail "installer: the live paths as their own sources install without aborting" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ "$(sha_of "$gates")" != "$gates_before" ]; then
        fail "installer: the live paths as their own sources install without aborting" \
            "the gates artifact was rewritten: $gates"
        return
    fi
    if [ "$(sha_of "$limits")" != "$limits_before" ]; then
        fail "installer: the live paths as their own sources install without aborting" \
            "the limits override was rewritten: $limits"
        return
    fi
    if ! grep -qF "the gates artifact at $gates is already in place" "$dir/out"; then
        fail "installer: the live paths as their own sources install without aborting" \
            "the gates artifact was not reported as in place: $(cat "$dir/out")"
        return
    fi
    if ! grep -qF "the limits override at $limits is already in place" "$dir/out"; then
        fail "installer: the live paths as their own sources install without aborting" \
            "the limits override was not reported as in place: $(cat "$dir/out")"
        return
    fi
    if [ "$(stub_calls "$dir/stub.log" 'launchctl bootstrap')" != "1" ]; then
        fail "installer: the live paths as their own sources install without aborting" \
            "the job was not started: $(cat "$dir/stub.log")"
        return
    fi
    if [ "$(stub_calls "$dir/stub.log" curl)" -lt 1 ]; then
        fail "installer: the live paths as their own sources install without aborting" \
            "healthz was never polled: $(cat "$dir/stub.log")"
        return
    fi
    check_plist_argv "installer: the live paths as their own sources install without aborting" \
        "$plist" \
        "$dir/home/.local/bin/nan-proxy" \
        --gates "$gates" \
        --limits "$limits" \
        --listen "$RELAY_LISTEN"
}

test_install_dry_run_reports_the_live_paths_without_copying() {
    local dir code gates limits gates_before limits_before written
    dir=$(case_dir same-file-dry-run)
    live_artifacts "$dir"
    gates="$dir/home/configs/nan/gates.json"
    limits="$dir/home/configs/nan/limits.json"
    gates_before=$(sha_of "$gates")
    limits_before=$(sha_of "$limits")
    install_run "$dir" "$gates" --limits "$limits" --dry-run >"$dir/out" 2>"$dir/err"
    code=$?
    if [ "$code" -ne 0 ]; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! grep -qF "the gates artifact at $gates is already in place" "$dir/out"; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "the gates artifact was not reported as in place: $(cat "$dir/out")"
        return
    fi
    if ! grep -qF "the limits override at $limits is already in place" "$dir/out"; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "the limits override was not reported as in place: $(cat "$dir/out")"
        return
    fi
    if grep -qF "would copy the gates artifact" "$dir/out" \
        || grep -qF "would copy the limits override" "$dir/out"; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "the plan still promises a copy: $(cat "$dir/out")"
        return
    fi
    # Every other plan line survives: the binary copy, the job write, the
    # restart and the health wait.
    local missing=""
    local needle
    for needle in "would replace the binary at $dir/home/.local/bin/nan-proxy atomically (stage a temp beside it, then one same-directory rename)" \
        "would write the launchd job" \
        "would restart the job with launchctl" \
        "would wait for http://$RELAY_LISTEN/healthz" \
        "dry run; nothing was written"; do
        if ! grep -qF -- "$needle" "$dir/out"; then
            missing="$missing [$needle]"
        fi
    done
    if [ -n "$missing" ]; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "the plan lost line$missing: $(cat "$dir/out")"
        return
    fi
    written=$(find "$dir/home" -type f | sort)
    if [ "$written" != "$gates"$'\n'"$limits" ]; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "files under the case home changed: $(printf '%s' "$written" | tr '\n' ' ')"
        return
    fi
    if [ "$(sha_of "$gates")" != "$gates_before" ] \
        || [ "$(sha_of "$limits")" != "$limits_before" ]; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "an artifact was rewritten"
        return
    fi
    if [ "$(stub_calls "$dir/stub.log" launchctl)" != "0" ] \
        || [ "$(stub_calls "$dir/stub.log" curl)" != "0" ]; then
        fail "installer --dry-run: the live paths are reported in place and nothing is written" \
            "a stub was called: $(cat "$dir/stub.log")"
        return
    fi
    pass "installer --dry-run: the live paths are reported in place and nothing is written"
}

test_install_accepts_a_symlink_to_the_live_gate_as_its_source() {
    local dir code gates limits gates_before outside plist
    dir=$(case_dir same-file-symlink)
    live_artifacts "$dir"
    gates="$dir/home/configs/nan/gates.json"
    limits="$dir/home/configs/nan/limits.json"
    gates_before=$(sha_of "$gates")
    # A different spelling of the same file: a link beside the case directory
    # pointing at the live gates artifact. Canonical-path equality, not string
    # equality, has to see it as already in place.
    ln -s "$gates" "$dir/live-gates-link.json"
    outside=$(outside_limits_source "$dir")
    install_run "$dir" "$dir/live-gates-link.json" --limits "$outside" >"$dir/out" 2>"$dir/err"
    code=$?
    plist="$dir/home/Library/LaunchAgents/com.javitxy.nan-proxy.plist"
    if [ "$code" -ne 0 ]; then
        fail "installer: a symlink to the live gate counts as the live gate itself" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if [ "$(sha_of "$gates")" != "$gates_before" ]; then
        fail "installer: a symlink to the live gate counts as the live gate itself" \
            "the gates artifact was rewritten: $gates"
        return
    fi
    if ! grep -qF "the gates artifact at $gates is already in place" "$dir/out"; then
        fail "installer: a symlink to the live gate counts as the live gate itself" \
            "the gates artifact was not reported as in place: $(cat "$dir/out")"
        return
    fi
    # A source that is not its own target is still copied, as always.
    if ! cmp -s "$outside" "$limits"; then
        fail "installer: a symlink to the live gate counts as the live gate itself" \
            "the distinct limits source was not copied to $limits"
        return
    fi
    if ! grep -qF "installed the limits override at $limits" "$dir/out"; then
        fail "installer: a symlink to the live gate counts as the live gate itself" \
            "the limits copy was not reported: $(cat "$dir/out")"
        return
    fi
    check_plist_argv "installer: a symlink to the live gate counts as the live gate itself" \
        "$plist" \
        "$dir/home/.local/bin/nan-proxy" \
        --gates "$gates" \
        --limits "$limits" \
        --listen "$RELAY_LISTEN"
}

test_install_still_copies_a_source_that_is_not_its_own_target() {
    local dir code gates limits gates_copy limits_copy
    dir=$(case_dir same-file-distinct)
    live_artifacts "$dir"
    gates="$dir/home/configs/nan/gates.json"
    limits="$dir/home/configs/nan/limits.json"
    local gates_src limits_src
    gates_src=$(outside_gates_source "$dir")
    limits_src=$(outside_limits_source "$dir")
    install_run "$dir" "$gates_src" --limits "$limits_src" >"$dir/out" 2>"$dir/err"
    code=$?
    gates_copy="$dir/home/configs/nan/gates.json"
    limits_copy="$dir/home/configs/nan/limits.json"
    if [ "$code" -ne 0 ]; then
        fail "installer: a source that is not its own target is still copied" \
            "exit $code: $(cat "$dir/err")"
        return
    fi
    if ! cmp -s "$gates_src" "$gates_copy" || ! cmp -s "$limits_src" "$limits_copy"; then
        fail "installer: a source that is not its own target is still copied" \
            "the copies are not byte-identical to their sources"
        return
    fi
    if ! grep -qF "installed the gates artifact at $gates_copy" "$dir/out"; then
        fail "installer: a source that is not its own target is still copied" \
            "the gates copy was not reported: $(cat "$dir/out")"
        return
    fi
    if grep -qF 'already in place' "$dir/out"; then
        fail "installer: a source that is not its own target is still copied" \
            "an artifact was reported as already in place: $(cat "$dir/out")"
        return
    fi
    pass "installer: a source that is not its own target is still copied"
}

# A gates source beside the case directory, distinct from the live copy.
outside_gates_source() {
    local dir="$1"
    local path="$dir/gates-source.json"
    printf '{"limits": {}, "providers": [{"id": "nan"}], "marker": "source-gates"}\n' >"$path"
    printf '%s\n' "$path"
}

# --- run ------------------------------------------------------------------

test_install_accepts_the_live_paths_as_their_own_sources
test_install_dry_run_reports_the_live_paths_without_copying
test_install_accepts_a_symlink_to_the_live_gate_as_its_source
test_install_still_copies_a_source_that_is_not_its_own_target

printf '\n%d passed, %d failed, %d skipped\n' "$PASS" "$FAIL" "$SKIP"
[ -n "$FAILED" ] && printf 'failed:%s\n' "$FAILED"
[ "$FAIL" -eq 0 ]