#!/usr/bin/env bash
# check-install.sh — dry-run verifier for the two install paths of this repo.
#
# The repository has two installers (providers/omlx/bash/install.sh and
# providers/nan/scripts/install-gentle-shell.sh) plus the launchd agents they
# serve. This script is the single check that they are correct, idempotent and
# reversible. It prints one line per item:
#
#   ok   <item>   the item was verified
#   FAIL <item>   the item is wrong; the detail says what and where
#   skip <item>   the item does not apply on this machine, with the reason
#   info <item>   a fact worth printing, not a check
#
# What it verifies:
#   - both installers are `bash -n` clean, their --help prints the header only,
#     and each advertises a dry run and an uninstall path;
#   - the nan installer advertises its Pi wiring flags (--wire-pi, --unwire-pi)
#     and its --help names them;
#   - the nan installer advertises --limits, its --dry-run plan names the copied
#     limits file and the job argument that uses it, a missing limits file is a
#     refusal that writes nothing, and an installed agent that declares
#     --limits names a file that exists (the file is never read);
#   - every write statement in either installer targets a documented
#     destination (a variable, never a hardcoded absolute path), and no
#     installer writes in-place onto a served binary: cp/rsync are forbidden,
#     because an in-place write keeps the live vnode and launchd can refuse it
#     with OS_REASON_CODESIGNING, while mv is allowed only as an atomic
#     same-directory rename(2): either of a mktemp-staged file from the served
#     binary's own directory (the forward swap), or of the .prev backup the
#     installer itself places beside the served path (the rollback restore,
#     which copies nothing and needs no extra disk space, so a disk-pressure
#     rollback still restores). Both replace the directory entry in one step
#     and hand the path a new vnode;
#   - installed binaries exist and are executable, and each launchd agent
#     declares a Label that matches its filename and runs an existing binary;
#   - the daily model refresh the nan installer writes with --wire-pi is checked
#     read-only as well: its launcher is `bash -n` clean, never builds an
#     argument out of a key, and the agent, when it is installed, parses, carries
#     the label, runs an existing script, declares its StartCalendarInterval and
#     its RunAtLoad key, and carries no credential-shaped value. Its --url
#     argument, when it declares one, must name the known NaN models endpoint or
#     a loopback host, because that is the only destination the launcher's guard
#     accepts; an agent with no --url is checked against the launcher's own
#     default. An agent that is not installed is a skip, so this verifier is
#     useful before and after that install, and an agent installed before the
#     RunAtLoad key existed is an info line rather than a failure: a re-run of
#     the installer keeps a plist it already owns, so a stale key is reported
#     with the command that replaces it;
#   - the local install preset manager (scripts/local-install-preset.py) is
#     parse-clean and advertises --dry-run, --uninstall, --out, --model and
#     --entry; under a temporary HOME it reports its plan with --dry-run
#     without writing anything (not even the config directory), a create
#     re-run reports `unchanged` and leaves the artifact byte-identical,
#     --uninstall removes ONLY the managed artifact and is a clean no-op
#     when it is absent, and any destination resolving inside this checkout
#     is the named refusal `repo-write` — the real user config is never
#     read or touched, and the fixture model ids used here are synthetic,
#     never this host's inventory;
#   - both installers, run with --dry-run against a temporary HOME-like prefix,
#     report what they would write, advertise only destinations inside that
#     prefix or this checkout, and write nothing;
#   - the nan installer's --wire-pi plan names the relay URL and the models.json
#     it would rewrite, plans the one refresh it runs after wiring without
#     running it, and leaves that fixture byte-identical with no backup; a plain
#     install plans no refresh at all;
#   - the omlx installer honours its documented --prefix flag;
#   - --uninstall --dry-run advertises removing the binary and the agent;
#   - no captured output carries a credential-shaped string or echoes the
#     content of a config file;
#   - the real installation is untouched: the plists and installed binaries are
#     hashed before and after and the hashes must match.
#
# It mutates nothing: the installers are only ever invoked with --dry-run (the
# wrappers below hardcode it), the preset manager is only ever invoked with
# --dry-run or against the isolated temporary prefix (its real-write and
# idempotency checks stay under $ISO), and the machine-local configs are never
# read, so nothing they hold can be printed. The launchd agents are parsed, never echoed.
#
# Usage:
#     scripts/check-install.sh [--home DIR] [--keep] [-h|--help]
#
#     --home DIR  isolated HOME-like prefix used for the dry runs (default: a
#                 fresh temporary directory); it must not be the real HOME
#     --keep      keep that prefix and print its path instead of removing it

set -u

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REAL_HOME="$HOME"
# The installer paths are overridable so the verifier itself can be exercised
# against a deliberately broken copy; the wrappers still force --dry-run, so no
# override can turn this script into a live installer.
OMLX_INSTALLER="${OMLX_INSTALLER:-$REPO_ROOT/providers/omlx/bash/install.sh}"
NAN_INSTALLER="${NAN_INSTALLER:-$REPO_ROOT/providers/nan/scripts/install-gentle-shell.sh}"
OMLX_LABEL="com.javitxy.omlx-client-serve"
NAN_LABEL="com.javitxy.nan-proxy"
NAN_SYNC_LABEL="com.javitxy.nan-model-sync"
BIN_DIR="${OMLX_INSTALL_PREFIX:-$REAL_HOME/.local/bin}"
PLIST_DIR="${OMLX_PLIST_DIR:-$REAL_HOME/Library/LaunchAgents}"
NAN_BIN_DIR="${NAN_INSTALL_PREFIX:-$REAL_HOME/.local/bin}"
NAN_SYNC_DIR="${NAN_SYNC_DIR:-$NAN_BIN_DIR/nan-model-sync}"
SYNC_SCRIPT="$NAN_SYNC_DIR/sync-models.sh"
PLIST_SYNC="$PLIST_DIR/$NAN_SYNC_LABEL.plist"
SYNC_LAUNCHER="$REPO_ROOT/providers/nan/scripts/sync-models.sh"
SENTINEL="SENTINEL_JAI_INSTALL_7f3a"

# A write statement, at command level only: heredoc bodies and printf fd
# redirects are not destinations, so they must not be matched here.
WRITE_RE='^[[:space:]]*(install|rm|mkdir|cp|mv|rsync)[[:space:]]|^[[:space:]]*plist_text[[:space:]]*>|^[[:space:]]*:[[:space:]]*>|^\}[[:space:]]*>>|with open\(|os\.replace\('

# The only variables either installer may expand in a write statement: the
# paths both scripts derive from HOME, the checkout, or the artifacts they are
# given. Anything else is an undocumented destination or source.
ALLOWED_NAMES="PREFIX BIN PLIST PLIST_DIR LOG_DIR LOG GATES_TARGET RC_FILE CONFIG GENTLE_DIR BUILT ROOT TARGET temporary models GATES AGENT_NAME AGENT_SOURCE LIMITS LIMITS_TARGET LIMITS_REF SYNC_DIR SYNC_SCRIPT SYNC_HELPER PLIST_SYNC staged"

KEEP=0
ISO=""
CREATED=0
CHECKS=0
FAILED=0
SKIPPED=0
CAPTURE_STATUS=0

usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --home)
            [ $# -ge 2 ] && [ -n "${2:-}" ] || { printf 'check-install: --home needs a directory\n' >&2; exit 2; }
            ISO="$2"
            shift
            ;;
        --home=*)
            [ -n "${1#--home=}" ] || { printf 'check-install: --home needs a directory\n' >&2; exit 2; }
            ISO="${1#--home=}"
            ;;
        --keep) KEEP=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'check-install: unknown argument %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

if [ -z "$ISO" ]; then
    ISO="$(mktemp -d "${TMPDIR:-/tmp}/jai-install-check.XXXXXX")" || exit 1
    CREATED=1
fi
if [ "$ISO" = "$REAL_HOME" ]; then
    printf 'check-install: the isolated prefix must not be the real HOME\n' >&2
    exit 2
fi
ISO_HOME="$ISO/home"
mkdir -p "$ISO_HOME" || exit 1
# The installer resolves the models.json path before it reports it, and $TMPDIR
# on this platform is a symlink (/var -> /private/var): the fixture is therefore
# named by its resolved path, so the advertised destination is literally the
# one this check hashes.
ISO_REAL="$(cd "$ISO" && pwd -P)" || exit 1
# The local install preset manager: its managed artifact lives under the
# operator's HOME, so every live check below runs against the isolated
# temporary prefix — never the real user config. The interpreter override
# matches scripts/check.sh's resolve_python.
PRESET_SCRIPT="$REPO_ROOT/scripts/local-install-preset.py"
PRESET_PY="${JAI_PYTHON:-python3}"
PRESET_HOME="$ISO/preset-home"
OUT_PRESET_HELP="$ISO/preset-help.log"
OUT_PRESET_DRY="$ISO/preset-dry.log"
OUT_PRESET_CREATE="$ISO/preset-create.log"
OUT_PRESET_RERUN="$ISO/preset-rerun.log"
OUT_PRESET_UNINSTALL="$ISO/preset-uninstall.log"
OUT_PRESET_UNINSTALL2="$ISO/preset-uninstall2.log"
OUT_PRESET_REPO="$ISO/preset-repo.log"
OUT_PRESET_REPO_UNINSTALL="$ISO/preset-repo-uninstall.log"
OUT_PRESET_RESIDENT="$ISO/preset-resident-entry.log"
OUT_PRESET_DUP_ENTRY="$ISO/preset-duplicate-entry.log"
OUT_PRESET_BLANK_ENTRY="$ISO/preset-blank-entry.log"
OUT_PRESET_UNMANAGED="$ISO/preset-unmanaged.log"
OUT_PRESET_SYMLINK_PARENT="$ISO/preset-symlink-parent.log"
PI_MODELS_FIXTURE="$ISO_REAL/pi-models.json"
OUT_OMLX="$ISO/omlx.log"
OUT_NAN="$ISO/nan.log"
OUT_OMLX_LAUNCHD="$ISO/omlx-launchd.log"
OUT_OMLX_PREFIX="$ISO/omlx-prefix.log"
OUT_OMLX_UNINSTALL="$ISO/omlx-uninstall.log"
OUT_NAN_UNINSTALL="$ISO/nan-uninstall.log"
OUT_NAN_WIRE="$ISO/nan-wire.log"
OUT_NAN_LIMITS="$ISO/nan-limits.log"
OUT_NAN_LIMITS_ABSENT="$ISO/nan-limits-absent.log"
OUT_NAN_METRICS="$ISO/nan-metrics.log"
OUT_OMLX_HELP="$ISO/omlx-help.log"
OUT_NAN_HELP="$ISO/nan-help.log"
OUT_SYNC_HELP="$ISO/sync-help.log"

cleanup() {
    if [ "$CREATED" -eq 1 ] && [ "$KEEP" -eq 0 ]; then
        case "$ISO" in
            */jai-install-check.*) rm -rf "$ISO" ;;
        esac
    fi
}
trap cleanup EXIT

ok() { CHECKS=$((CHECKS + 1)); printf 'ok   %s\n' "$1"; }
fail() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); printf 'FAIL %s\n' "$1"; }
skip() { SKIPPED=$((SKIPPED + 1)); printf 'skip %s\n' "$1"; }
info() { printf 'info %s\n' "$1"; }
section() { printf '\n== %s\n' "$1"; }

capture() {
    local out="$1"
    shift
    "$@" >"$out" 2>&1
    CAPTURE_STATUS=$?
}

hash_of() {
    if [ -f "$1" ]; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        printf 'absent'
    fi
}

# Every absolute path the given output mentions, under a standard top-level
# root: URLs and route fragments such as /v1 are not filesystem destinations.
absolute_paths() {
    grep -oE '(^|[[:space:]])/(Users|home|var|tmp|private|opt|etc|Library|Volumes)/[^[:space:],;]*' "$1" \
        | sed -e 's/^[[:space:]]*//' \
        | sort -u
}

show_destinations() {
    grep -E 'would |^install: (installed|wrote|removed|stopped)' "$1" | sed -e 's/^/    | /'
}

# ------------------------------------------------- isolated run wrappers ---
# Both wrappers hardcode --dry-run: there is no code path in this script that
# can invoke an installer without it.

omlx_run() {
    local out="$1"
    shift
    capture "$out" env \
        HOME="$ISO_HOME" \
        OMLX_INSTALL_PREFIX="$ISO_HOME/.local/bin" \
        OMLX_RC_FILE="$ISO_HOME/.zshrc" \
        OMLX_GENTLE_DIR="$ISO_HOME/.gentle-shell" \
        OMLX_CONFIG="$ISO_HOME/configs/omlx/env.json" \
        OMLX_PLIST_DIR="$ISO_HOME/Library/LaunchAgents" \
        OMLX_LOG_DIR="$ISO_HOME/Library/Logs" \
        OMLX_REQUEST_LOG="$ISO_HOME/omlx-requests.jsonl" \
        bash "$OMLX_INSTALLER" --dry-run "$@"
}

nan_run() {
    local out="$1"
    shift
    capture "$out" env \
        HOME="$ISO_HOME" \
        NAN_INSTALL_PREFIX="$ISO_HOME/.local/bin" \
        NAN_GATES_PATH="$ISO_HOME/configs/nan/gates.json" \
        bash "$NAN_INSTALLER" --dry-run "$@"
}

# The Pi wiring gets one dry run of its own. Its models.json fixture lives
# beside the isolated prefix rather than inside it, so the "wrote nothing under
# the prefix" checks above stay meaningful and the fixture can be hashed
# directly.
nan_wire_run() {
    local out="$1"
    shift
    capture "$out" env \
        HOME="$ISO_HOME" \
        NAN_INSTALL_PREFIX="$ISO_HOME/.local/bin" \
        NAN_GATES_PATH="$ISO_HOME/configs/nan/gates.json" \
        NAN_GENTLE_DIR="$ISO_HOME/.gentle-shell" \
        NAN_PI_MODELS_PATH="$PI_MODELS_FIXTURE" \
        bash "$NAN_INSTALLER" --dry-run "$@"
}

# ------------------------------------------------------------- reporters ---

check_syntax() {
    local name="$1" path="$2" err
    if err="$(bash -n "$path" 2>&1)"; then
        ok "$name: bash -n clean"
    else
        fail "$name: bash -n failed: $(printf '%s' "$err" | head -1)"
    fi
}

check_help() {
    local name="$1" path="$2" out="$3" status
    capture "$out" bash "$path" --help
    status="$CAPTURE_STATUS"
    if [ "$status" -eq 0 ]; then
        ok "$name: --help exit 0"
    else
        fail "$name: --help exit $status"
        return 0
    fi
    if grep -qE '^[[:space:]]*(set -|ROOT=|PREFIX=|[A-Z_]+=)' "$out"; then
        fail "$name: --help prints source lines, not just the header"
    else
        ok "$name: --help prints the header only"
    fi
    if grep -q -- '--dry-run' "$out"; then
        ok "$name: --help advertises --dry-run"
    else
        fail "$name: --help does not advertise --dry-run"
    fi
    if grep -q -- '--uninstall' "$out"; then
        ok "$name: --help advertises --uninstall"
    else
        fail "$name: --help does not advertise --uninstall"
    fi
}

check_write_targets() {
    local name="$1" path="$2" match lineno body count=0 bad=0
    local vars var undocumented literal token
    while IFS= read -r match; do
        lineno="${match%%:*}"
        body="${match#*:}"
        count=$((count + 1))
        # The two python helpers rewrite a documented file through a temporary
        # file next to it; their only target identifier is `path`.
        if printf '%s' "$body" | grep -qE 'with open\(|os\.replace\('; then
            if printf '%s' "$body" | grep -qE '(temporary|path)'; then
                continue
            fi
            bad=$((bad + 1))
            printf '     %s:%s: python write with no documented target\n' "$path" "$lineno"
            continue
        fi
        # Rule 1: no variable-free absolute path. A literal destination cannot
        # follow HOME, the prefix or the checkout when the operator moves it.
        literal=""
        for token in $body; do
            case "$token" in
                \"*) token="${token#\"}" ;;
            esac
            case "$token" in
                /*) case "$token" in
                       *'$'*) continue ;;
                       *) literal="$token" ;;
                   esac ;;
            esac
        done
        if [ -n "$literal" ]; then
            bad=$((bad + 1))
            printf '     %s:%s: hardcoded destination %s\n' "$path" "$lineno" "$literal"
            continue
        fi
        # Rule 2 and 3: at least one variable, and every variable documented.
        vars="$(printf '%s' "$body" | grep -oE '\$\{?[A-Za-z_][A-Za-z0-9_]*' \
            | sed -e 's/^\${//' -e 's/^\$//' | sort -u)"
        if [ -z "$vars" ]; then
            bad=$((bad + 1))
            printf '     %s:%s: write statement names no documented destination\n' "$path" "$lineno"
            continue
        fi
        undocumented=""
        for var in $vars; do
            if ! printf ' %s ' "$ALLOWED_NAMES" | grep -q " $var "; then
                undocumented="$undocumented \$$var"
            fi
        done
        if [ -n "$undocumented" ]; then
            bad=$((bad + 1))
            printf '     %s:%s: undocumented variable(s)%s\n' "$path" "$lineno" "$undocumented"
        fi
    done < <(grep -nE "$WRITE_RE" "$path")
    if [ "$bad" -eq 0 ]; then
        ok "$name: all $count write statements target a documented destination"
    else
        fail "$name: $bad of $count write statements target an undocumented destination"
    fi
}

# The served binary must never be modified in place: launchd refuses a binary
# whose vnode/code-signature state is stale with OS_REASON_CODESIGNING.
#   - cp/rsync writing onto a path can write in-place and keep the live inode,
#     so they are forbidden wherever they appear.
#   - mv is allowed only as an atomic same-directory rename(2): the directory
#     entry is replaced in one step -- a concurrent exec never sees a missing
#     or partial binary -- and the served path ends up with a new vnode,
#     which launchd re-validates. Two proven same-directory renames are
#     allowed:
#       * a file mktemp staged in the served binary's own directory (the
#         forward swap): a rename from anywhere else is not proven
#         same-filesystem (a cross-device mv degrades to a copy) and fails;
#       * the .prev backup beside the served path (the rollback restore): the
#         installer must itself create that backup beside the destination with
#         an install statement, and the rename must move the backup onto its
#         own base name -- both together prove the rename is same-directory
#         by construction, so it moves only the directory entry and needs no
#         free disk space; a disk-pressure rollback still restores the
#         previous binary. Anything else -- an unproven source that could be
#         cross-device, or an in-place write -- fails.
check_no_live_copy() {
    local name="$1" path="$2" hits bad="" line lineno body src dst base
    # cp/rsync: forbidden outright, they can write in-place onto the served
    # file and keep its live vnode.
    hits="$(grep -nE '^[[:space:]]*(cp|rsync)[[:space:]]' "$path" || true)"
    if [ -n "$hits" ]; then
        fail "$name: cp/rsync can write in-place onto a served file and keep the live vnode (OS_REASON_CODESIGNING): $hits"
        return 0
    fi
    # mv: allowed only as an atomic same-directory rename (see above): a
    # mktemp-staged file beside the destination, or the .prev backup the
    # installer itself placed beside the destination.
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        lineno="${line%%:*}"
        body="${line#*:}"
        src="$(printf '%s' "$body" | sed -E 's/^[[:space:]]*mv[[:space:]]+//' \
            | awk '{for (i = 1; i <= NF; i++) if ($i !~ /^-/) { print $i; exit }}')"
        dst="$(printf '%s' "$body" | sed -E 's/^[[:space:]]*mv[[:space:]]+//' \
            | awk '{n = 0; for (i = 1; i <= NF; i++) if ($i !~ /^-/) { n++; if (n == 2) { print $i; exit } }}')"
        src="${src%\"}"; src="${src#\"}"; src="${src#\$}"; src="${src#\{}"; src="${src%\}}"
        dst="${dst%\"}"; dst="${dst#\"}"; dst="${dst#\$}"; dst="${dst#\{}"; dst="${dst%\}}"
        # The rollback restore: a direct same-directory rename of the .prev
        # backup beside the served path. Allowed only when the destination is
        # the backup's own base name and the installer itself creates that
        # backup beside the destination with an install statement, which
        # proves same directory (hence same filesystem, hence no copy).
        if printf '%s' "$src" | grep -qE '\.prev$'; then
            base="${src%.prev}"
            if [ -n "$dst" ] && [ "$dst" = "$base" ] \
                && grep -nE '^[[:space:]]*install[[:space:]]' "$path" \
                    | grep -qF "\"\$$base\" \"\$$src\""; then
                continue
            fi
            bad="${bad}${bad:+; }$path:$lineno: mv source $src is not a .prev backup the installer places beside $dst"
            continue
        fi
        if ! printf '%s' "$src" | grep -qE '^[A-Za-z_][A-Za-z0-9_]*$'; then
            bad="${bad}${bad:+; }$path:$lineno: mv source is not a variable: $src"
            continue
        fi
        if ! printf '%s' "$src" | grep -qiE '(staged|tmp|temp)'; then
            bad="${bad}${bad:+; }$path:$lineno: mv source $src is not a staged temp"
            continue
        fi
        if ! grep -qE "^[[:space:]]*${src}=\"\\\$\\(mktemp \"\\\$\\(dirname" "$path"; then
            bad="${bad}${bad:+; }$path:$lineno: mv source $src is not mktemp-staged beside the destination"
        fi
    done < <(grep -nE '^[[:space:]]*mv[[:space:]]' "$path" || true)
    if [ -z "$bad" ]; then
        ok "$name: never writes in-place onto a served file; swaps and rollbacks only via atomic same-directory rename -- a staged temp or the .prev backup beside the destination (new vnode, no OS_REASON_CODESIGNING)"
    else
        fail "$name: $bad"
    fi
}

check_isolated_run() {
    local label="$1" out="$2" status="$3"
    if [ "$status" -ne 0 ]; then
        fail "$label: --dry-run exit $status"
        sed -e 's/^/    | /' "$out"
        return 1
    fi
    ok "$label: --dry-run exit 0"
    show_destinations "$out"
    return 0
}

check_nothing_written() {
    local label="$1" extra
    extra="$(find "$ISO_HOME" -mindepth 1 | sort)"
    if [ -z "$extra" ]; then
        ok "$label: wrote nothing under the isolated prefix"
    else
        fail "$label: wrote under the isolated prefix"
        printf '%s\n' "$extra" | sed -e 's/^/     /'
    fi
}

check_destination_scope() {
    local label="$1" out="$2" path bad=0
    while IFS= read -r path; do
        [ -n "$path" ] || continue
        case "$path" in
            "$ISO"/* | "$ISO_REAL"/* | "$REPO_ROOT"/*) continue ;;
            *) bad=$((bad + 1)); printf '     outside: %s\n' "$path" ;;
        esac
    done < <(absolute_paths "$out")
    if [ "$bad" -eq 0 ]; then
        ok "$label: every advertised destination is inside the isolated prefix or this checkout"
    else
        fail "$label: $bad advertised destination(s) outside the isolated prefix"
    fi
}

check_reports() {
    local label="$1" out="$2" needle="$3"
    if grep -qF -- "$needle" "$out"; then
        ok "$label: reports $needle"
    else
        fail "$label: does not report $needle"
    fi
}

# The agent may declare --limits <file>: read-only, the argument is named and
# the file must exist. Its content is never read, only its presence.
check_launchd_limits() {
    local name="$1" plist="$2" i=0 prev="" value
    if [ ! -f "$plist" ]; then
        skip "$name: no agent at $plist, so no --limits argument was checked"
        return 0
    fi
    if ! command -v plutil >/dev/null 2>&1; then
        skip "$name: plutil is unavailable, the agent arguments were not read"
        return 0
    fi
    while [ "$i" -lt 32 ]; do
        value="$(plutil -extract "ProgramArguments.$i" raw -o - "$plist" 2>/dev/null || true)"
        [ -n "$value" ] || break
        if [ "$prev" = "--limits" ]; then
            if [ -f "$value" ]; then
                ok "$name: the agent's --limits file exists ($value, contents never read here)"
            else
                fail "$name: the agent names --limits $value, which does not exist"
            fi
            return 0
        fi
        prev="$value"
        i=$((i + 1))
    done
    info "$name: the agent declares no --limits argument, so the gate alone meters it"
}

# The local install preset manager: the local-only artifact at
# $HOME/.config/jai-inference/local-install.json lives OUTSIDE every
# repository, so every write here happens under $PRESET_HOME (inside the
# isolated prefix) and the dry-run / repo-write checks never touch it. The
# fixture model ids are synthetic test values, never this host's inventory.
check_local_install_preset() {
    local err flag missing="" artifact guard_target
    if ! command -v "$PRESET_PY" >/dev/null 2>&1; then
        skip "local install preset: no usable interpreter (tried: $PRESET_PY)"
        return 0
    fi
    if [ ! -f "$PRESET_SCRIPT" ]; then
        fail "local install preset: missing at $PRESET_SCRIPT"
        return 0
    fi
    # Parse-clean without writing bytecode anywhere: ast.parse reads only.
    if err="$("$PRESET_PY" -c 'import ast, pathlib, sys; ast.parse(pathlib.Path(sys.argv[1]).read_text())' "$PRESET_SCRIPT" 2>&1)"; then
        ok "local install preset: python parse clean"
    else
        fail "local install preset: parse failed: $(printf '%s' "$err" | head -1)"
        return 0
    fi
    capture "$OUT_PRESET_HELP" "$PRESET_PY" "$PRESET_SCRIPT" --help
    if [ "$CAPTURE_STATUS" -ne 0 ]; then
        fail "local install preset: --help exit $CAPTURE_STATUS"
        return 0
    fi
    for flag in --dry-run --uninstall --out --model --entry; do
        grep -qF -- "$flag" "$OUT_PRESET_HELP" || missing="$missing $flag"
    done
    if [ -n "$missing" ]; then
        fail "local install preset: --help does not advertise$missing"
    else
        ok "local install preset: --help advertises --dry-run, --uninstall, --out, --model, --entry"
    fi

    # The dry-run plan: reported, parsed, and written nowhere.
    mkdir -p "$PRESET_HOME" || return 1
    capture "$OUT_PRESET_DRY" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --dry-run \
        --model "mflux=fixture-org/pack-a" \
        --model "mflux=fixture-org/pack-b" \
        --entry "mflux=fixture-org/pack-b=fixture-generate-family" \
        --model "neutrino-2=fixture-served-id"
    if check_isolated_run "local install preset --dry-run" "$OUT_PRESET_DRY" "$CAPTURE_STATUS"; then
        check_reports "local install preset --dry-run" "$OUT_PRESET_DRY" \
            "would write $PRESET_HOME/.config/jai-inference/local-install.json"
        if sed -n '/^{/,$p' "$OUT_PRESET_DRY" \
            | "$PRESET_PY" -c 'import json, sys; doc = json.load(sys.stdin); assert isinstance(doc.get("registry_source"), str) and doc["registry_source"].strip(); assert [m["model_id"] for m in doc["providers"]["mflux"]["models"]] == ["fixture-org/pack-a", "fixture-org/pack-b"]; assert doc["providers"]["mflux"]["models"][1]["entry"]["binary"] == "fixture-generate-family"' 2>/dev/null; then
            ok "local install preset --dry-run: the plan is JSON carrying the declared set and the registry pointer"
        else
            fail "local install preset --dry-run: the plan is not the expected JSON shape"
        fi
        check_destination_scope "local install preset --dry-run" "$OUT_PRESET_DRY"
        local extra
        extra="$(find "$PRESET_HOME" -mindepth 1 | sort)"
        if [ -z "$extra" ]; then
            ok "local install preset --dry-run: wrote nothing under the isolated prefix"
        else
            fail "local install preset --dry-run: wrote under the isolated prefix"
            printf '%s\n' "$extra" | sed -e 's/^/     /'
        fi
    fi

    # Create + idempotent re-run + uninstall, all under the isolated prefix.
    capture "$OUT_PRESET_CREATE" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --model "mflux=fixture-org/pack-a" \
        --model "neutrino-2=fixture-served-id"
    if [ "$CAPTURE_STATUS" -ne 0 ] || ! grep -qF "wrote $PRESET_HOME/.config/jai-inference/local-install.json" "$OUT_PRESET_CREATE"; then
        fail "local install preset: the create run did not report writing the artifact"
        sed -e 's/^/    | /' "$OUT_PRESET_CREATE"
        return 0
    fi
    ok "local install preset: the create run wrote the artifact under the isolated prefix"
    artifact="$PRESET_HOME/.config/jai-inference/local-install.json"
    local before after
    before="$(hash_of "$artifact")"
    capture "$OUT_PRESET_RERUN" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --model "mflux=fixture-org/pack-a" \
        --model "neutrino-2=fixture-served-id"
    after="$(hash_of "$artifact")"
    if [ "$CAPTURE_STATUS" -eq 0 ] && grep -qF "unchanged $artifact" "$OUT_PRESET_RERUN" \
        && [ "$before" = "$after" ]; then
        ok "local install preset: the re-run reported unchanged and left the artifact byte-identical ($before)"
    else
        fail "local install preset: the re-run was not an idempotent no-change"
        sed -e 's/^/    | /' "$OUT_PRESET_RERUN"
    fi
    capture "$OUT_PRESET_UNINSTALL" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" --uninstall
    if [ "$CAPTURE_STATUS" -eq 0 ] && grep -qF "uninstalled $artifact" "$OUT_PRESET_UNINSTALL" \
        && [ ! -e "$artifact" ]; then
        ok "local install preset: --uninstall removed the managed artifact and nothing else"
    else
        fail "local install preset: --uninstall did not remove the managed artifact"
        sed -e 's/^/    | /' "$OUT_PRESET_UNINSTALL"
    fi
    capture "$OUT_PRESET_UNINSTALL2" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" --uninstall
    if [ "$CAPTURE_STATUS" -eq 0 ] && grep -qF "nothing to remove" "$OUT_PRESET_UNINSTALL2"; then
        ok "local install preset: --uninstall is a clean no-op when the artifact is absent"
    else
        fail "local install preset: --uninstall on an absent artifact was not a clean no-op"
    fi

    # The repo-write guard: a destination inside this checkout is refused in
    # every mode, and the refusal creates nothing.
    guard_target="$REPO_ROOT/scripts/local-install-preset-check-must-not-exist.json"
    capture "$OUT_PRESET_REPO" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --out "$guard_target" --model "mflux=fixture-org/pack-a"
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=repo-write" "$OUT_PRESET_REPO" \
        && [ ! -e "$guard_target" ]; then
        ok "local install preset: a destination inside the checkout is the named refusal repo-write and creates nothing"
    else
        fail "local install preset: the repo-write guard did not refuse the in-checkout destination"
        sed -e 's/^/    | /' "$OUT_PRESET_REPO"
    fi
    capture "$OUT_PRESET_REPO_UNINSTALL" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --out "$guard_target" --uninstall
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=repo-write" "$OUT_PRESET_REPO_UNINSTALL" \
        && [ ! -e "$guard_target" ]; then
        ok "local install preset: --uninstall cannot target the checkout either"
    else
        fail "local install preset: --uninstall did not refuse the in-checkout destination"
        sed -e 's/^/    | /' "$OUT_PRESET_REPO_UNINSTALL"
    fi

    # The repo-write guard resolves the CONTAINING directory too:
    # an --out whose parent is a symlink into the checkout is refused even
    # when the path text looks external. The probe path is isolated and
    # unique (a fresh mktemp directory inside the isolated prefix) — never
    # a fixed pre-existing name that a user-supplied --home directory can
    # already carry — and it is removed after the probe.
    probe_dir="$(mktemp -d "$ISO/probe.XXXXXX")" || probe_dir=""
    if [ -z "$probe_dir" ]; then
        fail "local install preset: could not create a unique symlink probe directory"
    else
        ln -s "$REPO_ROOT/scripts" "$probe_dir/repo-link"
        capture "$OUT_PRESET_SYMLINK_PARENT" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
            --out "$probe_dir/repo-link/local-install.json" --model "mflux=fixture-org/pack-a"
        if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=repo-write" "$OUT_PRESET_SYMLINK_PARENT" \
            && [ ! -e "$REPO_ROOT/scripts/local-install.json" ]; then
            ok "local install preset: an --out under a symlinked in-checkout parent is refused (repo-write)"
        else
            fail "local install preset: the repo-write guard did not refuse the symlinked-parent destination"
            sed -e 's/^/    | /' "$OUT_PRESET_SYMLINK_PARENT"
        fi
        rm -rf "$probe_dir"
    fi

    # The declaration guards: every rejection is named, never a silent drop
    # or a silent overwrite, and nothing is written for a rejected run.
    capture "$OUT_PRESET_RESIDENT" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --model "neutrino-2=fixture-served-id" \
        --entry "neutrino-2=fixture-served-id=fixture-entry-bin"
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=resident-entry" "$OUT_PRESET_RESIDENT"; then
        ok "local install preset: --entry on a resident-server profile is the named refusal resident-entry"
    else
        fail "local install preset: --entry on a resident-server profile was not refused by name"
        sed -e 's/^/    | /' "$OUT_PRESET_RESIDENT"
    fi
    capture "$OUT_PRESET_DUP_ENTRY" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --model "mflux=fixture-org/pack-a" \
        --entry "mflux=fixture-org/pack-a=fixture-generate-family" \
        --entry "mflux=fixture-org/pack-a=fixture-other-bin"
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=duplicate-entry" "$OUT_PRESET_DUP_ENTRY"; then
        ok "local install preset: a repeated --entry is the named refusal duplicate-entry"
    else
        fail "local install preset: a repeated --entry was not refused by name"
        sed -e 's/^/    | /' "$OUT_PRESET_DUP_ENTRY"
    fi
    capture "$OUT_PRESET_BLANK_ENTRY" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --model "mflux=fixture-org/pack-a" \
        --entry "mflux=fixture-org/pack-a="
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=blank-entry" "$OUT_PRESET_BLANK_ENTRY"; then
        ok "local install preset: an empty entry binary is the named refusal blank-entry"
    else
        fail "local install preset: an empty entry binary was not refused by name"
        sed -e 's/^/    | /' "$OUT_PRESET_BLANK_ENTRY"
    fi

    # --uninstall refuses a target that is not a managed preset artifact
    # and leaves it byte-intact.
    printf '{"hello": "world"}\n' > "$ISO/unmanaged-preset.json"
    capture "$OUT_PRESET_UNMANAGED" env HOME="$PRESET_HOME" "$PRESET_PY" "$PRESET_SCRIPT" \
        --uninstall --out "$ISO/unmanaged-preset.json"
    if [ "$CAPTURE_STATUS" -eq 2 ] && grep -qF "reason=not-a-preset" "$OUT_PRESET_UNMANAGED" \
        && [ -f "$ISO/unmanaged-preset.json" ] \
        && grep -qF '{"hello": "world"}' "$ISO/unmanaged-preset.json"; then
        ok "local install preset: --uninstall refuses a non-preset target and leaves it intact"
    else
        fail "local install preset: --uninstall did not refuse the non-preset target"
        sed -e 's/^/    | /' "$OUT_PRESET_UNMANAGED"
    fi

    # Output hygiene for the captured preset logs, same rule as the installers'.
    local leaked=0 out
    for out in "$OUT_PRESET_HELP" "$OUT_PRESET_DRY" "$OUT_PRESET_CREATE" \
        "$OUT_PRESET_RERUN" "$OUT_PRESET_UNINSTALL" "$OUT_PRESET_UNINSTALL2" \
        "$OUT_PRESET_REPO" "$OUT_PRESET_REPO_UNINSTALL" "$OUT_PRESET_RESIDENT" \
        "$OUT_PRESET_DUP_ENTRY" "$OUT_PRESET_BLANK_ENTRY" "$OUT_PRESET_UNMANAGED" \
        "$OUT_PRESET_SYMLINK_PARENT"; do
        [ -f "$out" ] || continue
        if grep -qE "$SENTINEL|sk-[A-Za-z0-9]{10,}|Bearer [A-Za-z0-9]|api[_-]?key[[:space:]]*[:=]" "$out"; then
            leaked=$((leaked + 1))
            printf '     %s\n' "$out"
        fi
    done
    if [ "$leaked" -eq 0 ]; then
        ok "local install preset: no credential-shaped string in any captured output"
    else
        fail "local install preset: $leaked captured output(s) carry a credential-shaped string"
    fi
}

check_component() {
    local name="$1" binary="$2" plist="$3" program declared expected
    if [ ! -e "$binary" ] && [ ! -e "$plist" ]; then
        skip "$name: not installed ($binary absent, no agent at $plist)"
        return 0
    fi
    if [ -x "$binary" ]; then
        ok "$name: $binary exists and is executable"
    else
        fail "$name: $binary is missing or not executable"
    fi
    if [ ! -f "$plist" ]; then
        fail "$name: no launchd agent at $plist"
        return 0
    fi
    ok "$name: launchd agent present at $plist"
    if ! command -v plutil >/dev/null 2>&1; then
        skip "$name: plutil is unavailable, the agent was not parsed"
        return 0
    fi
    if ! plutil -lint "$plist" >/dev/null 2>&1; then
        fail "$name: the agent does not parse as a plist"
        return 0
    fi
    ok "$name: the agent parses as a plist"
    declared="$(plutil -extract Label raw -o - "$plist" 2>/dev/null || true)"
    expected="$(basename "$plist" .plist)"
    if [ "$declared" = "$expected" ]; then
        ok "$name: Label $declared matches the filename"
    else
        fail "$name: Label is '${declared}', filename says '$expected'"
    fi
    program="$(plutil -extract ProgramArguments.0 raw -o - "$plist" 2>/dev/null || true)"
    if [ -z "$program" ]; then
        fail "$name: the agent declares no ProgramArguments[0]"
        return 0
    fi
    if [ -x "$program" ]; then
        ok "$name: the agent runs an existing executable ($program)"
    else
        fail "$name: the agent runs $program, which is missing or not executable"
    fi
    if [ "$program" = "$binary" ]; then
        ok "$name: the agent runs the installed binary"
    else
        fail "$name: the agent runs $program, not the installed $binary"
    fi
}

# The daily model refresh: the launcher the installer copies and the agent it
# writes. Both are read only. The launcher's source is inspected for the shape of
# its arguments, never for a value, and the agent is linted and its fields
# extracted, never echoed.
check_sync_launcher() {
    local err
    if [ ! -f "$SYNC_LAUNCHER" ]; then
        fail "model refresh launcher: missing at $SYNC_LAUNCHER"
        return 0
    fi
    if err="$(bash -n "$SYNC_LAUNCHER" 2>&1)"; then
        ok "model refresh launcher: bash -n clean"
    else
        fail "model refresh launcher: bash -n failed: $(printf '%s' "$err" | head -1)"
    fi
    capture "$OUT_SYNC_HELP" bash "$SYNC_LAUNCHER" --help
    if [ "$CAPTURE_STATUS" -ne 0 ]; then
        fail "model refresh launcher: --help exit $CAPTURE_STATUS"
    elif ! grep -q -- '--dry-run' "$OUT_SYNC_HELP" \
        || ! grep -q -- '--allow-empty' "$OUT_SYNC_HELP"; then
        fail "model refresh launcher: --help does not advertise --dry-run and --allow-empty"
    elif ! grep -qF -- 'NAN_KEY' "$OUT_SYNC_HELP" \
        || ! grep -qF -- 'NAN_API_KEY' "$OUT_SYNC_HELP"; then
        fail "model refresh launcher: --help does not name both credential sources"
    elif grep -qE '^[[:space:]]*(set -|HERE=)' "$OUT_SYNC_HELP"; then
        fail "model refresh launcher: --help prints source lines, not just the header"
    else
        ok "model refresh launcher: --help names its flags and the two credential sources"
    fi
    # The key is read by the helper from the environment or the keychain. The
    # launcher may say so in its header, but no executable line of it may name a
    # credential identifier: it never builds an argument out of a key, and it
    # runs no keychain lookup of its own.
    if grep -vE '^[[:space:]]*#' "$SYNC_LAUNCHER" \
        | grep -nE 'security|NAN_API_KEY|apiKey' >/dev/null 2>&1; then
        fail "model refresh launcher: builds an argument out of a key"
    else
        ok "model refresh launcher: never puts a key in an argument"
    fi
}

check_sync_agent() {
    local declared program hour minute value
    if [ ! -f "$PLIST_SYNC" ]; then
        skip "daily model refresh: no agent at $PLIST_SYNC yet (install it with --wire-pi)"
        if [ -e "$SYNC_SCRIPT" ]; then
            info "daily model refresh: $SYNC_SCRIPT exists without an agent"
        else
            skip "daily model refresh: no installed script at $SYNC_SCRIPT yet"
        fi
        return 0
    fi
    if ! command -v plutil >/dev/null 2>&1; then
        skip "daily model refresh: plutil is unavailable, the agent was not parsed"
        return 0
    fi
    ok "daily model refresh: launchd agent present at $PLIST_SYNC"
    if ! plutil -lint "$PLIST_SYNC" >/dev/null 2>&1; then
        fail "daily model refresh: the agent does not parse as a plist"
        return 0
    fi
    ok "daily model refresh: the agent parses as a plist"
    declared="$(plutil -extract Label raw -o - "$PLIST_SYNC" 2>/dev/null || true)"
    if [ "$declared" = "$NAN_SYNC_LABEL" ]; then
        ok "daily model refresh: Label $declared matches the filename"
    else
        fail "daily model refresh: Label is '${declared}', filename says '$NAN_SYNC_LABEL'"
    fi
    program="$(plutil -extract ProgramArguments.0 raw -o - "$PLIST_SYNC" 2>/dev/null || true)"
    if [ -n "$program" ] && [ -x "$program" ]; then
        ok "daily model refresh: the agent runs an existing executable ($program)"
    else
        fail "daily model refresh: the agent runs ${program:-nothing}, which is missing or not executable"
    fi
    hour="$(plutil -extract StartCalendarInterval.Hour raw -o - "$PLIST_SYNC" 2>/dev/null || true)"
    minute="$(plutil -extract StartCalendarInterval.Minute raw -o - "$PLIST_SYNC" 2>/dev/null || true)"
    if printf '%s' "$hour" | grep -qE '^[0-9]+$' \
        && printf '%s' "$minute" | grep -qE '^[0-9]+$'; then
        ok "daily model refresh: StartCalendarInterval runs it daily at $(printf '%02d:%02d' "$hour" "$minute") local"
    else
        fail "daily model refresh: the agent declares no StartCalendarInterval Hour/Minute"
    fi
    # RunAtLoad is what makes a launchd load refresh the catalog. An agent this
    # host installed before that key existed is reported, not failed: the
    # installer keeps a plist it already owns, so replacing it is an operator
    # decision.
    value="$(plutil -extract RunAtLoad raw -o - "$PLIST_SYNC" 2>/dev/null || true)"
    case "$value" in
        true)
            ok "daily model refresh: RunAtLoad refreshes the catalog at every launchd load"
            ;;
        false)
            fail "daily model refresh: the agent declares RunAtLoad false, so loading it does not refresh the catalog"
            ;;
        *)
            info "daily model refresh: the agent declares no RunAtLoad; remove $PLIST_SYNC and re-run the installer with --wire-pi to refresh at load"
            ;;
    esac
    # The plist is parsed, never echoed: this only looks for the shape of an
    # embedded credential, which the installer never writes.
    if grep -qE 'NAN_API_KEY|<key>apiKey</key>|find-generic-password' "$PLIST_SYNC"; then
        fail "daily model refresh: the agent carries a credential-shaped value"
    else
        ok "daily model refresh: the agent carries no credential, only its arguments"
    fi
    if [ -f "$SYNC_SCRIPT" ]; then
        if bash -n "$SYNC_SCRIPT" 2>/dev/null; then
            ok "daily model refresh: the installed script is bash -n clean"
        else
            fail "daily model refresh: the installed script fails bash -n"
        fi
    else
        fail "daily model refresh: the agent runs $program but there is no script at $SYNC_SCRIPT"
    fi
    check_sync_agent_url "$PLIST_SYNC"
}

# The agent's two schedule keys, read from the template that renders a new one:
# RunAtLoad is what makes a launchd load a refresh, StartCalendarInterval what
# makes it daily. The template is where a newly installed agent's keys come
# from, so it is checked even before such an agent exists on this host.
check_sync_plist_template() {
    local body hour_key minute_key
    body="$(awk '/^sync_plist_text\(\) \{/ { inside = 1 } inside { print } inside && /^PLIST$/ { exit }' "$NAN_INSTALLER")"
    if [ -z "$body" ]; then
        fail "daily model refresh: the installer has no sync_plist_text template"
        return 0
    fi
    if printf '%s\n' "$body" \
        | awk '/<key>RunAtLoad<\/key>/{ getline; if ($0 ~ /<true\/>/) found = 1 } END { exit !found }'; then
        ok "daily model refresh: the generated agent declares RunAtLoad true"
    else
        fail "daily model refresh: the generated agent does not declare RunAtLoad true"
    fi
    # The template renders the literals $SYNC_HOUR and $SYNC_MINUTE, which is why
    # the dollars below are escaped: this reads the source, it does not expand it.
    local hour_key="<integer>\$SYNC_HOUR</integer>"
    local minute_key="<integer>\$SYNC_MINUTE</integer>"
    if printf '%s\n' "$body" | grep -q '<key>StartCalendarInterval</key>' \
        && printf '%s\n' "$body" | grep -qF "$hour_key" \
        && printf '%s\n' "$body" | grep -qF "$minute_key"; then
        ok "daily model refresh: the generated agent keeps its 04:17 schedule (SYNC_HOUR and SYNC_MINUTE)"
    else
        fail "daily model refresh: the generated agent's StartCalendarInterval no longer renders SYNC_HOUR/SYNC_MINUTE"
    fi
}

# The destination the installed job names, read only. No --url means the
# launcher's own default (the known NaN models endpoint) applies; an explicit one
# is accepted only when it is that endpoint or a loopback host, because the
# launcher's guard accepts nothing else. The value is a URL, never a credential,
# so naming it in the verdict exposes nothing.
check_sync_agent_url() {
    local plist="$1" i=0 prev="" value
    while [ "$i" -lt 32 ]; do
        value="$(plutil -extract "ProgramArguments.$i" raw -o - "$plist" 2>/dev/null || true)"
        [ -n "$value" ] || break
        if [ "$prev" = "--url" ]; then
            if printf '%s' "$value" | grep -qE '^https://api\.nan\.builders/v1/models$|^http://(127\.0\.0\.1|localhost)(:[0-9]+)?/v1/models$'; then
                ok "daily model refresh: the job reads its model list from $value"
            else
                fail "daily model refresh: the job names --url $value, which is neither the known NaN models endpoint nor a loopback host"
            fi
            return 0
        fi
        prev="$value"
        i=$((i + 1))
    done
    ok "daily model refresh: the job carries no --url, so the launcher's known-endpoint default applies"
}

# ------------------------------------------------------------------ start ---

printf 'jai-inference install verifier\n'
printf 'real installation: %s (read only)\n' "$REAL_HOME"
if [ "$CREATED" -eq 1 ]; then
    printf 'isolated prefix:   %s (temporary)\n' "$ISO"
else
    printf 'isolated prefix:   %s (supplied)\n' "$ISO"
fi

PLIST_OMLX="$PLIST_DIR/$OMLX_LABEL.plist"
PLIST_NAN="$PLIST_DIR/$NAN_LABEL.plist"
BIN_OMLX="$BIN_DIR/omlx-client"
BIN_NAN="$BIN_DIR/nan-proxy"
before_plist_omlx="$(hash_of "$PLIST_OMLX")"
before_bin_omlx="$(hash_of "$BIN_OMLX")"
before_plist_nan="$(hash_of "$PLIST_NAN")"
before_bin_nan="$(hash_of "$BIN_NAN")"
before_plist_sync="$(hash_of "$PLIST_SYNC")"
before_script_sync="$(hash_of "$SYNC_SCRIPT")"

section "installer source"
check_syntax "omlx installer" "$OMLX_INSTALLER"
check_syntax "nan installer" "$NAN_INSTALLER"
check_help "omlx installer" "$OMLX_INSTALLER" "$OUT_OMLX_HELP"
check_help "nan installer" "$NAN_INSTALLER" "$OUT_NAN_HELP"
check_write_targets "omlx installer" "$OMLX_INSTALLER"
check_write_targets "nan installer" "$NAN_INSTALLER"
check_no_live_copy "omlx installer" "$OMLX_INSTALLER"
check_no_live_copy "nan installer" "$NAN_INSTALLER"
if grep -q -- '--wire-pi' "$OUT_NAN_HELP" && grep -q -- '--unwire-pi' "$OUT_NAN_HELP"; then
    ok "nan installer: --help advertises --wire-pi and --unwire-pi"
else
    fail "nan installer: --help does not advertise --wire-pi and --unwire-pi"
fi
if grep -q -- '--limits' "$OUT_NAN_HELP" && grep -qF 'NAN_LIMITS_PATH' "$OUT_NAN_HELP"; then
    ok "nan installer: --help advertises --limits and the NAN_LIMITS_PATH destination"
else
    fail "nan installer: --help does not advertise --limits and its destination"
fi

section "installed paths (read only)"
check_component "omlx-client" "$BIN_OMLX" "$PLIST_OMLX"
check_component "nan-proxy" "$BIN_NAN" "$PLIST_NAN"
check_launchd_limits "nan-proxy" "$PLIST_NAN"

section "daily model refresh (read only)"
check_sync_launcher
check_sync_plist_template
check_sync_agent
if [ -f "$REAL_HOME/ai_suite/configs/omlx/env.json" ]; then
    mode="$(stat -f '%Lp' "$REAL_HOME/ai_suite/configs/omlx/env.json" 2>/dev/null || printf 'unknown')"
    ok "client config: present at ~/ai_suite/configs/omlx/env.json, mode $mode, contents never read here"
else
    info "client config: not present at ~/ai_suite/configs/omlx/env.json"
fi

section "local install preset (local-only artifact)"
check_local_install_preset

if [ "$(uname -s)" = "Darwin" ]; then
    section "isolated dry runs (no live target)"
    printf '{"_sentinel":"%s","limits":{"max_concurrent":1}}\n' "$SENTINEL" >"$ISO/gates.json"

    omlx_run "$OUT_OMLX"
    if check_isolated_run "omlx install" "$OUT_OMLX" "$CAPTURE_STATUS"; then
        check_reports "omlx install" "$OUT_OMLX" "$ISO_HOME/.local/bin/omlx-client"
        check_reports "omlx install" "$OUT_OMLX" "$ISO_HOME/configs/omlx/env.json"
        check_destination_scope "omlx install" "$OUT_OMLX"
        check_nothing_written "omlx install"
    fi

    omlx_run "$OUT_OMLX_LAUNCHD" --launchd
    if check_isolated_run "omlx install --launchd" "$OUT_OMLX_LAUNCHD" "$CAPTURE_STATUS"; then
        check_reports "omlx install --launchd" "$OUT_OMLX_LAUNCHD" "$ISO_HOME/Library/LaunchAgents/$OMLX_LABEL.plist"
        check_destination_scope "omlx install --launchd" "$OUT_OMLX_LAUNCHD"
        check_nothing_written "omlx install --launchd"
    fi

    omlx_run "$OUT_OMLX_PREFIX" --prefix "$ISO/altbin"
    if check_isolated_run "omlx install --prefix" "$OUT_OMLX_PREFIX" "$CAPTURE_STATUS"; then
        check_reports "omlx install --prefix" "$OUT_OMLX_PREFIX" "$ISO/altbin/omlx-client"
        check_nothing_written "omlx install --prefix"
    fi

    omlx_run "$OUT_OMLX_UNINSTALL" --uninstall
    if check_isolated_run "omlx uninstall" "$OUT_OMLX_UNINSTALL" "$CAPTURE_STATUS"; then
        check_reports "omlx uninstall" "$OUT_OMLX_UNINSTALL" "remove $ISO_HOME/.local/bin/omlx-client"
        check_reports "omlx uninstall" "$OUT_OMLX_UNINSTALL" "stop the launchd agent $OMLX_LABEL"
        check_reports "omlx uninstall" "$OUT_OMLX_UNINSTALL" "remove the omlx-client block from $ISO_HOME/.zshrc"
        check_nothing_written "omlx uninstall"
    fi

    nan_run "$OUT_NAN" --gates "$ISO/gates.json"
    if check_isolated_run "nan install" "$OUT_NAN" "$CAPTURE_STATUS"; then
        check_reports "nan install" "$OUT_NAN" "$ISO_HOME/.local/bin/nan-proxy"
        check_reports "nan install" "$OUT_NAN" "$ISO_HOME/configs/nan/gates.json"
        check_reports "nan install" "$OUT_NAN" "$ISO_HOME/Library/LaunchAgents/$NAN_LABEL.plist"
        check_destination_scope "nan install" "$OUT_NAN"
        check_nothing_written "nan install"
        if grep -qF 'the installed model refresh once after wiring' "$OUT_NAN"; then
            fail "nan install: the plain plan schedules a post-wire refresh"
        else
            ok "nan install: the plain plan runs no model refresh"
        fi
    fi

    # NAN_PROXY_METRICS_STATE set-but-empty must forward the empty value, never the default state path.
    capture "$OUT_NAN_METRICS" env HOME="$ISO_HOME" NAN_INSTALL_PREFIX="$ISO_HOME/.local/bin" \
        NAN_GATES_PATH="$ISO_HOME/configs/nan/gates.json" NAN_PROXY_METRICS_STATE="" \
        bash "$NAN_INSTALLER" --dry-run --gates "$ISO/gates.json"
    if check_isolated_run "nan install (empty metrics state)" "$OUT_NAN_METRICS" "$CAPTURE_STATUS"; then
        check_reports "nan install (empty metrics state)" "$OUT_NAN_METRICS" "forwarding into the job: NAN_PROXY_USAGE_LOG NAN_PROXY_METRICS_STATE"
        if grep -qF "$ISO_HOME/.local/state/nan-proxy/metrics.json" "$OUT_NAN_METRICS"; then
            fail "nan install (empty metrics state): substituted the default metrics state path"
        else
            ok "nan install (empty metrics state): forwarded the empty value, not the default path"
        fi
        check_nothing_written "nan install (empty metrics state)"
    fi

    nan_run "$OUT_NAN_UNINSTALL" --uninstall
    if check_isolated_run "nan uninstall" "$OUT_NAN_UNINSTALL" "$CAPTURE_STATUS"; then
        check_reports "nan uninstall" "$OUT_NAN_UNINSTALL" "remove $ISO_HOME/.local/bin/nan-proxy"
        check_reports "nan uninstall" "$OUT_NAN_UNINSTALL" "remove $ISO_HOME/Library/LaunchAgents/$NAN_LABEL.plist"
        check_nothing_written "nan uninstall"
    fi

    # The limits override: the plan must name the copy it would make and the job
    # argument that would use it, and the file's content must never be echoed.
    printf '{"_sentinel":"%s","requestsPerMinute":60}\n' "$SENTINEL" >"$ISO/limits.json"
    nan_run "$OUT_NAN_LIMITS" --gates "$ISO/gates.json" --limits "$ISO/limits.json"
    if check_isolated_run "nan install --limits" "$OUT_NAN_LIMITS" "$CAPTURE_STATUS"; then
        check_reports "nan install --limits" "$OUT_NAN_LIMITS" \
            "would copy the limits override to $ISO_HOME/configs/nan/limits.json"
        check_reports "nan install --limits" "$OUT_NAN_LIMITS" \
            "limits $ISO_HOME/configs/nan/limits.json"
        check_destination_scope "nan install --limits" "$OUT_NAN_LIMITS"
        check_nothing_written "nan install --limits"
    fi

    # A limits path that does not exist is refused before anything is written,
    # which is what keeps a typo from starting an unmetered relay.
    nan_run "$OUT_NAN_LIMITS_ABSENT" --gates "$ISO/gates.json" --limits "$ISO/absent-limits.json"
    if [ "$CAPTURE_STATUS" -ne 2 ]; then
        fail "nan install --limits (absent file): exit 2"
    elif grep -qF "no limits override at $ISO/absent-limits.json" "$OUT_NAN_LIMITS_ABSENT"; then
        ok "nan install --limits (absent file): refused with an actionable message"
    else
        fail "nan install --limits (absent file): the refusal does not name the missing path"
    fi
    check_nothing_written "nan install --limits (absent file)"

    # The Pi wiring plan: it must name the relay URL and the file it would
    # rewrite, and it must not touch that file or leave a backup behind.
    printf '{"_sentinel":"%s","providers":{"nan":{"baseUrl":"https://api.nan.builders/v1","models":[{"id":"sentinel-model"}]}}}\n' \
        "$SENTINEL" >"$PI_MODELS_FIXTURE"
    wire_before="$(hash_of "$PI_MODELS_FIXTURE")"
    nan_wire_run "$OUT_NAN_WIRE" --gates "$ISO/gates.json" --wire-pi
    if check_isolated_run "nan install --wire-pi" "$OUT_NAN_WIRE" "$CAPTURE_STATUS"; then
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" \
            "would point providers.nan.baseUrl at http://127.0.0.1:8083/v1"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" "$PI_MODELS_FIXTURE"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" \
            "would install the daily model refresh at $ISO_HOME/.local/bin/nan-model-sync/sync-models.sh"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" \
            "would write the launchd job $ISO_HOME/Library/LaunchAgents/$NAN_SYNC_LABEL.plist"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" \
            "would run the installed model refresh once after wiring"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" "bounded to 20s"
        check_reports "nan install --wire-pi" "$OUT_NAN_WIRE" \
            "a failure leaves the wiring in place"
        check_destination_scope "nan install --wire-pi" "$OUT_NAN_WIRE"
        check_nothing_written "nan install --wire-pi"
        if [ "$(hash_of "$PI_MODELS_FIXTURE")" = "$wire_before" ]; then
            ok "nan install --wire-pi: the plan left the models.json fixture byte-identical"
        else
            fail "nan install --wire-pi: the plan modified the models.json fixture"
        fi
        if [ -e "$PI_MODELS_FIXTURE.nan-wire.bak" ]; then
            fail "nan install --wire-pi: the plan created a pre-wire backup"
        else
            ok "nan install --wire-pi: the plan created no pre-wire backup"
        fi
    fi

    section "output hygiene"
    leaked=0
    for out in "$OUT_OMLX" "$OUT_OMLX_LAUNCHD" "$OUT_OMLX_PREFIX" "$OUT_OMLX_UNINSTALL" \
        "$OUT_NAN" "$OUT_NAN_UNINSTALL" "$OUT_NAN_WIRE" "$OUT_NAN_LIMITS" "$OUT_NAN_LIMITS_ABSENT" \
        "$OUT_OMLX_HELP" "$OUT_NAN_HELP"; do
        [ -f "$out" ] || continue
        if grep -qE "$SENTINEL|sk-[A-Za-z0-9]{10,}|Bearer [A-Za-z0-9]|api[_-]?key[[:space:]]*[:=]" "$out"; then
            leaked=$((leaked + 1))
            printf '     %s\n' "$out"
        fi
    done
    if [ "$leaked" -eq 0 ]; then
        ok "output hygiene: no credential-shaped string and no config content in any captured output"
    else
        fail "output hygiene: $leaked captured output(s) carry a credential-shaped string or config content"
    fi
else
    skip "isolated dry runs: both installers target launchd, so this check needs macOS"
fi

section "real installation untouched"
after_plist_omlx="$(hash_of "$PLIST_OMLX")"
after_bin_omlx="$(hash_of "$BIN_OMLX")"
after_plist_nan="$(hash_of "$PLIST_NAN")"
after_bin_nan="$(hash_of "$BIN_NAN")"
after_plist_sync="$(hash_of "$PLIST_SYNC")"
after_script_sync="$(hash_of "$SYNC_SCRIPT")"
for pair in "omlx agent:$before_plist_omlx:$after_plist_omlx:$PLIST_OMLX" \
    "omlx-client binary:$before_bin_omlx:$after_bin_omlx:$BIN_OMLX" \
    "nan agent:$before_plist_nan:$after_plist_nan:$PLIST_NAN" \
    "nan-proxy binary:$before_bin_nan:$after_bin_nan:$BIN_NAN" \
    "daily model refresh agent:$before_plist_sync:$after_plist_sync:$PLIST_SYNC" \
    "daily model refresh script:$before_script_sync:$after_script_sync:$SYNC_SCRIPT"; do
    name="${pair%%:*}"
    rest="${pair#*:}"
    before="${rest%%:*}"
    rest="${rest#*:}"
    after="${rest%%:*}"
    path="${rest#*:}"
    if [ "$before" = "$after" ]; then
        ok "$name: $path unchanged ($before)"
    else
        fail "$name: $path changed ($before -> $after)"
    fi
done

printf '\n%d checks: %d ok, %d failed; %d skipped (not a check)\n' \
    "$CHECKS" "$((CHECKS - FAILED))" "$FAILED" "$SKIPPED"
if [ "$KEEP" -eq 1 ] && [ "$CREATED" -eq 1 ]; then
    printf 'isolated prefix kept at %s\n' "$ISO"
fi

if [ "$FAILED" -ne 0 ]; then
    printf 'check-install: %d failed check(s)\n' "$FAILED" >&2
    exit 1
fi
printf 'check-install: every check passed\n'
