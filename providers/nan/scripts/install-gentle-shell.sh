#!/usr/bin/env bash
# install-gentle-shell.sh — install nan-proxy as a launchd service so Gentle Shell
# (Pi-based) can point its nan provider at a running, metered relay, and point
# that provider at the relay with --wire-pi.
#
# Idempotent: running it twice replaces the job and the binary, never duplicates
# them, and a second --wire-pi is a no-op. Passing the live artifact path back
# as its own source is accepted too: the installer reports the gates artifact or
# the limits override as already in place and carries on, instead of failing the
# self-copy. It never prints or copies a credential: the caller's Authorization
# header stays with the caller, the gates artifact carries no secret, and
# models.json is never echoed.
#
# Reinstall safety — the fine canary (S8): reinstalling over a running job
# never leaves the port closed nor the old binary silently running. The
# candidate is built, then canary-verified BEFORE the live binary is replaced:
# it boots against the artifacts this install will place on a spare loopback
# port and must answer /healthz. The installed binary is then replaced
# atomically through a new vnode -- the candidate is staged to a temp file in
# the served binary's own directory and moved over the path with a single
# rename(2), so the served path is never missing or partial and never written
# in place -- keeping the previous binary, plist and limits
# copy as .prev beside themselves. A reinstall without --limits after an
# install that used one also removes the limits copy the previous job named
# and its .prev, so no
# orphaned copy is left behind (planned in --dry-run too). The job restarts
# bootout-then-bootstrap — bootout is a
# no-op when the job is not loaded, and a bootstrap that fails (a still-loaded
# job is the 2026-12-19 "Bootstrap failed: 5: Input/output error") stops the
# job again and retries, bounded. The install waits for /healthz on the job; a
# job that does not answer rolls back to the previous binary + plist + limits
# copy and restarts them: each goes back by renaming its .prev backup, which
# already sits beside its destination, over the path with one same-directory
# rename(2) -- no copy and no extra disk space, so a failed rollout under disk
# pressure still restores the previous version -- the port answers again, and
# the install still exits failing, naming the cause.
#
# The launchd job it writes is only written while that job runs the binary this
# installer installs: the label is fixed, so a plist at that path running another
# binary is somebody else's job. It is refused and left byte-identical, the same
# ownership rule the omlx installer follows, and --uninstall leaves it alone too.
#
# Usage:
#     bash scripts/install-gentle-shell.sh <gates.json> [--limits FILE] [--wire-pi] [options]
#     bash scripts/install-gentle-shell.sh --uninstall [--unwire-pi]
#     bash scripts/install-gentle-shell.sh --pi-only --wire-pi|--unwire-pi
#
# Options:
#     --gates FILE   rendered gates artifact (same as the positional argument).
#                    A source that is already its own copy target is accepted:
#                    the artifact is reported as already in place and the
#                    install carries on to the plist, the restart and the
#                    /healthz wait, exactly like a copied artifact.
#     --limits FILE  local limits override to run the job with. The file is
#                    validated before anything is copied or written: it must be
#                    a JSON object whose stated numbers are whole numbers >= 1,
#                    with a per-model map that never sums above maxConcurrent.
#                    An incoherent file is refused with the offending value
#                    named, and nothing is installed, copied or launched. A
#                    valid file is copied beside the gates artifact and named in
#                    the job's ProgramArguments as --limits <copy>, so a
#                    launchd-hosted relay meters with it instead of with the
#                    gate alone. The relay merges it field by field over the
#                    gate's numbers. Passing the live target itself is accepted
#                    the same way: the override is reported as already in place,
#                    and --dry-run reports it without copying. Without this flag
#                    no --limits argument is written at all: the job stays
#                    byte-identical to the one this installer has always
#                    produced. --uninstall removes the copy the job names.
#                    A reinstall without this flag after an install that used
#                    one removes the limits copy the previous job named and its
#                    .prev backup instead of leaving it orphaned — the new job
#                    carries no --limits argument — and reports the removal;
#                    --dry-run plans it too. The operator's source file is
#                    never touched.
#     --listen ADDR  listen address (default 127.0.0.1:8083)
#     --wire-pi      point providers.nan.baseUrl in Pi's models.json at
#                    http://<listen>/v1, after the relay answers /healthz,
#                    install the model-list refresh described below, and run
#                    that installed refresh once so the catalog is right at
#                    install time.
#                    Only that value is written: every other provider, every
#                    other field of the nan block and the file's key order are
#                    preserved, the previous file is copied once to
#                    <models>.nan-wire.bak, the write is atomic and the mode is
#                    kept. Without this flag models.json is not touched and no
#                    refresh agent is installed.
#     --unwire-pi    restore the base URL that the pre-wire backup recorded,
#                    only while providers.nan.baseUrl still points at this
#                    relay; a value edited since is never overwritten. Pass the
#                    same --listen the wiring used, or the restore can see a
#                    different relay URL and leave the file alone. With
#                    --uninstall it also removes the daily refresh agent.
#     --pi-only      do only the Pi step --wire-pi/--unwire-pi names: no build,
#                    no binary, no gates artifact, no launchd job
#     --dry-run      print what it would write; change nothing
#     --no-build     reuse the existing bin/nan-proxy
#     --uninstall    stop the job, remove the plist, the installed binary and
#                    the limits copy the job names (with its .prev backup; the
#                    dry-run plan names all of them)
#     -h, --help     this help
#
# Environment:
#     NAN_INSTALL_PREFIX   binary directory (default ~/.local/bin, the same
#                          stable path the omlx installer uses)
#     NAN_GATES_PATH       where the gates copy goes (default
#                          ~/ai_suite/configs/nan/gates.json)
#     NAN_LIMITS_PATH      where the --limits copy goes (default
#                          ~/ai_suite/configs/nan/limits.json, beside the gates
#                          copy)
#     NAN_GENTLE_DIR       Gentle Shell install (default ~/.gentle-shell)
#     NAN_PI_MODELS_PATH   the models.json to wire (default
#                          $NAN_GENTLE_DIR/agent/models.json)
#     NAN_SYNC_DIR         where the daily refresh script and its helper are
#                          installed (default $NAN_INSTALL_PREFIX/nan-model-sync)
#     NAN_SYNC_INSTALL_TIMEOUT
#                          seconds the one refresh after wiring may take
#                          (default 20); on expiry the refresh is stopped, the
#                          wiring stays and the install still succeeds
#     NAN_INSTALL_HEALTH_ATTEMPTS
#                          bounded /healthz attempts the install gives the
#                          restarted job (default 15, one per second); when a
#                          previous version was kept and the job does not
#                          answer, the install rolls back to it instead of
#                          failing with the port closed
#     NAN_INSTALL_CANARY_ATTEMPTS
#                          bounded /healthz attempts the fine canary gives the
#                          candidate on its spare loopback port (default 10,
#                          one per second)
#     NAN_PROXY_RETRIES, NAN_PROXY_RESPONSE_HEADER_TIMEOUT,
#     NAN_PROXY_REQUEST_TIMEOUT, NAN_PROXY_STREAM_IDLE_TIMEOUT,
#     NAN_PROXY_BUDGET_STATE, NAN_PROXY_USAGE_LOG, NAN_PROXY_METRICS_STATE
#                          forwarded to the job when set here; NAN_PROXY_USAGE_LOG
#                          unset takes the default
#                          ~/Library/Logs/nan-proxy-usage.jsonl, so the installed
#                          job records per-request status codes; the off switch
#                          (NAN_PROXY_USAGE_LOG=off, also 0, false, no,
#                          case-insensitive) is forwarded too and the job records
#                          nothing; NAN_PROXY_METRICS_STATE unset takes the
#                          default ~/.local/state/nan-proxy/metrics.json, so the
#                          installed job's /metrics counters persist across
#                          restarts; the other knobs' proxy defaults apply when
#                          unset
#     NAN_LOOP_GUARD_ENABLED, NAN_LOOP_GUARD_PROVIDER,
#     NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE,
#     NAN_LOOP_GUARD_INJECT_PROMPT, NAN_LOOP_GUARD_REPEAT_SIGNATURE,
#     NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD,
#     NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER, NAN_LOOP_GUARD_BURN_RATE,
#     NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS,
#     NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN,
#     NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER, NAN_LOOP_GUARD_NO_PROGRESS,
#     NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN,
#     NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN,
#     NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER,
#     NAN_LOOP_GUARD_CYCLE, NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS,
#     NAN_LOOP_GUARD_CYCLE_MAX_PERIOD, NAN_LOOP_GUARD_CYCLE_STOP_AFTER
#                          the loop-guard family, forwarded to the job when set
#                          here: verbatim and XML-escaped into the job's
#                          EnvironmentVariables, and never printed — the break
#                          prompt value stays out of every line this installer
#                          writes. The guard is opt-in: unset keeps it off and
#                          the job behaves byte-identically to a build without
#                          it; an explicit off value (0, false, no, off) is
#                          forwarded too and the guard stays off. A value that
#                          is set but invalid stops the candidate at the canary,
#                          before anything is written. Only these names and the
#                          knobs above are forwarded: no other environment
#                          variable is inherited by the job.
#
# Pi wiring: the relay is only used once Pi talks to it, and a plain install
# leaves models.json pointing at the metered upstream. --wire-pi rewrites
# providers.nan.baseUrl and nothing else, and it refuses rather than rewrites: a
# models.json that is not a JSON object, a non-object providers or
# providers.nan, a non-string baseUrl and a file it cannot read all leave the
# file byte-identical. --unwire-pi puts the recorded value back only while the
# current one is still this relay's, so a newer edit survives. The backup is
# written once and never deleted: it holds the URL from before the first wire.
#
# The refresh at install: once the base URL is wired and the installed copy
# exists, this installer runs that copy once, before the agent is started, so
# the catalog is correct the moment the provider points at the relay. The run is
# bounded by NAN_SYNC_INSTALL_TIMEOUT seconds and it is never fatal: when the key
# cannot be resolved or the endpoint is unavailable, the installer says which
# command to run and leaves the baseUrl wiring in place, and the agent's next
# run picks the refresh up. Refreshing before the agent is loaded keeps one
# writer on models.json at a time.
#
# The daily refresh: --wire-pi also installs scripts/sync-models.sh and its
# helper under NAN_SYNC_DIR and writes the launchd agent
# com.javitxy.nan-model-sync, which runs the installed copy once at every launchd
# load (RunAtLoad) and once a day at 04:17 local time (StartCalendarInterval). It
# is the same manual command on a schedule: it reads the known NaN models
# endpoint (https://api.nan.builders/v1/models) directly, not the
# relay, and rewrites only providers.nan.models -- the relay's own /v1/models
# hop reproducibly answers HTTP 400 from the vendor while a direct call with the
# same key answers 200. The plist carries no --url, so the launcher's own
# default applies. No credential is on that command line, in the plist or in a
# file this sync writes: at run time the helper reads NAN_API_KEY when that is
# set, and otherwise the keychain item NAN_KEY
# (security find-generic-password -s NAN_KEY -w), which is the same item this
# workspace's task -g nan:key / nan:check / nan:bruno use. A plist at that path
# running another program is refused and left byte-identical, and a plist this
# installer already owns is never overwritten; remove it to change the schedule.
# A plain install writes no agent, and only --uninstall --unwire-pi removes the
# job and its installed copy.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LABEL="com.javitxy.nan-proxy"
PREFIX="${NAN_INSTALL_PREFIX:-$HOME/.local/bin}"
BIN="$PREFIX/nan-proxy"
PLIST_DIR="$HOME/Library/LaunchAgents"
PLIST="$PLIST_DIR/$LABEL.plist"
LABEL_SYNC="com.javitxy.nan-model-sync"
PLIST_SYNC="$PLIST_DIR/$LABEL_SYNC.plist"
SYNC_DIR="${NAN_SYNC_DIR:-$PREFIX/nan-model-sync}"
SYNC_SCRIPT="$SYNC_DIR/sync-models.sh"
SYNC_HELPER="$SYNC_DIR/sync_models.py"
LOG_SYNC="$HOME/Library/Logs/nan-model-sync.log"
# The daily refresh hour, in the machine's local time zone.
SYNC_HOUR=4
SYNC_MINUTE=17
# The wall-clock bound on the one refresh this install runs after wiring. It
# bounds the installed launcher, never the whole install.
SYNC_INSTALL_TIMEOUT="${NAN_SYNC_INSTALL_TIMEOUT:-20}"
GATES_TARGET="${NAN_GATES_PATH:-$HOME/ai_suite/configs/nan/gates.json}"
LIMITS_TARGET="${NAN_LIMITS_PATH:-$(dirname "$GATES_TARGET")/limits.json}"
LOG="$HOME/Library/Logs/nan-proxy.log"
GENTLE_DIR="${NAN_GENTLE_DIR:-$HOME/.gentle-shell}"
MODELS="${NAN_PI_MODELS_PATH:-$GENTLE_DIR/agent/models.json}"
LISTEN="127.0.0.1:8083"
GATES=""
LIMITS=""
DRY_RUN=0
DO_BUILD=1
UNINSTALL=0
WIRE_PI=0
UNWIRE_PI=0
PI_ONLY=0

# Resilience knobs forwarded to the job when set in the environment. The
# loop-guard family (T3, S2/S3) rides the same explicit list: the installer
# forwards only these names — no other environment variable is inherited by the
# job — verbatim and XML-escaped into the plist's EnvironmentVariables, and
# never prints a value. Unset stays unset: the guard is opt-in and off stays
# off, and the relay's own startup validation (which runs before anything binds)
# is what the canary exercises on the candidate, so a set-but-invalid value
# stops the install before the live job is touched.
PASS_THROUGH="NAN_PROXY_RETRIES NAN_PROXY_RESPONSE_HEADER_TIMEOUT NAN_PROXY_REQUEST_TIMEOUT NAN_PROXY_BUDGET_STATE NAN_PROXY_USAGE_LOG NAN_PROXY_METRICS_STATE NAN_PROXY_STREAM_IDLE_TIMEOUT NAN_LOOP_GUARD_ENABLED NAN_LOOP_GUARD_PROVIDER NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE NAN_LOOP_GUARD_INJECT_PROMPT NAN_LOOP_GUARD_REPEAT_SIGNATURE NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER NAN_LOOP_GUARD_BURN_RATE NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER NAN_LOOP_GUARD_NO_PROGRESS NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER NAN_LOOP_GUARD_CYCLE NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS NAN_LOOP_GUARD_CYCLE_MAX_PERIOD NAN_LOOP_GUARD_CYCLE_STOP_AFTER"

# Prints the header comment only: stop at the first non-comment line, so the
# help can never leak source code the way a fixed line range did.
usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

say() { printf '%s\n' "$1"; }
did() { printf 'install: %s\n' "$1"; }
would() { printf 'install: would %s\n' "$1"; }

gates_hint() {
    printf 'install: no gates artifact given. Render one in the platform repository:\n' >&2
    printf '  node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <path>\n' >&2
    printf 'then pass it here as a positional argument or with --gates.\n' >&2
    printf 'This installer never invents limits.\n' >&2
}

# The canonical path of an existing path: every symlink resolved, including a
# symlinked file name itself. `cd -P` resolves the directory components; a file
# name that is itself a link is followed through a bounded chain so a cyclic
# link cannot spin forever. Returns 1 when the path cannot be resolved.
canonical_path() {
    local path="$1" dir base target links=0
    dir="$(dirname -- "$path")" || return 1
    base="$(basename -- "$path")" || return 1
    dir="$(cd -P -- "$dir" 2>/dev/null && pwd -P)" || return 1
    while [ -L "$dir/$base" ]; do
        links=$((links + 1))
        if [ "$links" -gt 16 ]; then
            return 1
        fi
        target="$(readlink -- "$dir/$base")" || return 1
        case "$target" in
            /*) dir="$(dirname -- "$target")" ;;
            *)  dir="$(dirname -- "$dir/$target")" ;;
        esac
        base="$(basename -- "$target")"
        dir="$(cd -P -- "$dir" 2>/dev/null && pwd -P)" || return 1
    done
    printf '%s/%s\n' "$dir" "$base"
}

# The same-file judgement the installer needs when an operator-supplied source
# may be its own copy target: canonical-path equality with symlinks resolved,
# never string equality of the two arguments. Two spellings of one file -- the
# live artifact path passed back as the source, or a link to it -- are one file.
same_file() {
    local a b
    a="$(canonical_path "$1")" || return 1
    b="$(canonical_path "$2")" || return 1
    [ "$a" = "$b" ]
}

# The rules the relay applies to a limits object when it loads it (the gate
# schema in internal/gates): a JSON object whose stated numbers are whole
# numbers >= 1, and a uniform per-model cap maxConcurrentPerModel — one whole
# number >= 1 applying to every model name — that subdivides maxConcurrent
# instead of exceeding it. The removed shapes maxConcurrentUnlisted and a
# maxConcurrentPerModel object are refused by name. Prints one reason and returns
# 1 when the relay would refuse the file, prints nothing and returns 0 when it
# would accept it. Run before anything is copied or written: an incoherent
# override installed into the job would leave the relay failing at launchd
# startup instead, where the operator sees the port closed and no explanation.
#
# A partial override states only some of the object and the relay merges it over
# the gate, so the subdivision rule runs only when this file states maxConcurrent
# itself: without it the whole the cap must fit under is the gate's, unknown here.
limits_problem() {
    if ! command -v python3 >/dev/null 2>&1; then
        printf 'cannot be validated: python3 is not on PATH\n'
        return 1
    fi
    python3 -c '
import json
import sys

path = sys.argv[1]


def refuse(message):
    print(message)
    raise SystemExit(1)


try:
    with open(path, encoding="utf-8") as handle:
        raw = handle.read()
except OSError as exc:
    refuse("cannot be read: %s" % exc)
try:
    data = json.loads(raw)
except ValueError as exc:
    refuse("is not valid JSON: %s" % exc)
if not isinstance(data, dict):
    refuse(
        "must be a JSON object, the same shape a gate limits field carries, not %s"
        % type(data).__name__
    )


def positive_int(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 1


if "maxConcurrentUnlisted" in data:
    refuse(
        "maxConcurrentUnlisted is removed: the per-model cap is one uniform whole "
        "number (maxConcurrentPerModel: <n>) applying to every model name a request "
        "names; remove maxConcurrentUnlisted"
    )

if "maxConcurrentPerModel" in data and isinstance(data["maxConcurrentPerModel"], dict):
    refuse(
        "maxConcurrentPerModel is stated as an object: the map is removed — the cap "
        "is one uniform whole number (maxConcurrentPerModel: <n>) and every model "
        "name gets its own dynamically created bucket with it; state the integer"
    )

for name in ("maxConcurrent", "requestsPerMinute", "slotTtlSecs", "maxConcurrentPerModel"):
    if name in data and not positive_int(data[name]):
        refuse("%s must be a whole number >= 1, got %s" % (name, json.dumps(data[name])))

whole = data.get("maxConcurrent")
per_model = data.get("maxConcurrentPerModel")
if positive_int(whole) and positive_int(per_model) and per_model > whole:
    refuse("maxConcurrentPerModel %d is above maxConcurrent %d" % (per_model, whole))
' "$1"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --gates)
            [ $# -ge 2 ] && [ -n "${2:-}" ] || { printf 'install: --gates needs a file\n' >&2; exit 2; }
            if [ -n "$GATES" ]; then printf 'install: gates given twice: %s and %s\n' "$GATES" "$2" >&2; exit 2; fi
            GATES="$2"; shift 2 ;;
        --gates=*)
            [ -n "${1#--gates=}" ] || { printf 'install: --gates needs a file\n' >&2; exit 2; }
            if [ -n "$GATES" ]; then printf 'install: gates given twice: %s and %s\n' "$GATES" "${1#--gates=}" >&2; exit 2; fi
            GATES="${1#--gates=}"; shift ;;
        --limits)
            [ $# -ge 2 ] && [ -n "${2:-}" ] || { printf 'install: --limits needs a file\n' >&2; exit 2; }
            if [ -n "$LIMITS" ]; then printf 'install: limits given twice: %s and %s\n' "$LIMITS" "$2" >&2; exit 2; fi
            LIMITS="$2"; shift 2 ;;
        --limits=*)
            [ -n "${1#--limits=}" ] || { printf 'install: --limits needs a file\n' >&2; exit 2; }
            if [ -n "$LIMITS" ]; then printf 'install: limits given twice: %s and %s\n' "$LIMITS" "${1#--limits=}" >&2; exit 2; fi
            LIMITS="${1#--limits=}"; shift ;;
        --listen)
            [ $# -ge 2 ] && [ -n "${2:-}" ] || { printf 'install: --listen needs an address\n' >&2; exit 2; }
            LISTEN="$2"; shift 2 ;;
        --listen=*) LISTEN="${1#--listen=}"; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --no-build) DO_BUILD=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --wire-pi) WIRE_PI=1; shift ;;
        --unwire-pi) UNWIRE_PI=1; shift ;;
        --pi-only) PI_ONLY=1; shift ;;
        -h | --help) usage; exit 0 ;;
        -*) printf 'install: unknown argument %s\n' "$1" >&2; exit 2 ;;
        *)
            if [ -n "$GATES" ]; then printf 'install: gates given twice: %s and %s\n' "$GATES" "$1" >&2; exit 2; fi
            GATES="$1"; shift ;;
    esac
done

RELAY_URL="http://$LISTEN/v1"

if [ "$WIRE_PI" -eq 1 ] && [ "$UNWIRE_PI" -eq 1 ]; then
    printf 'install: --wire-pi and --unwire-pi are mutually exclusive: the second undoes the first\n' >&2
    exit 2
fi
if [ "$PI_ONLY" -eq 1 ] && [ "$WIRE_PI" -eq 0 ] && [ "$UNWIRE_PI" -eq 0 ]; then
    printf 'install: --pi-only needs --wire-pi or --unwire-pi; it only narrows what they do\n' >&2
    exit 2
fi
if [ "$UNINSTALL" -eq 1 ] && [ "$WIRE_PI" -eq 1 ]; then
    printf 'install: --uninstall cannot also wire the provider; use --unwire-pi to undo a wiring\n' >&2
    exit 2
fi
if [ "$UNINSTALL" -eq 1 ] && [ "$PI_ONLY" -eq 1 ]; then
    printf 'install: --pi-only does not combine with --uninstall; --uninstall --unwire-pi does both\n' >&2
    exit 2
fi

# A bound that cannot be compared would leave the post-wire refresh unbounded.
case "$SYNC_INSTALL_TIMEOUT" in
    '' | *[!0-9]* | 0)
        printf 'install: NAN_SYNC_INSTALL_TIMEOUT must be a whole number of seconds above zero; using 20\n' >&2
        SYNC_INSTALL_TIMEOUT=20
        ;;
esac

# The bounded /healthz wait the install gives the restarted job, and the
# bounded /healthz wait the fine canary gives the candidate on its spare
# loopback port. Both are one attempt per second.
HEALTH_ATTEMPTS="${NAN_INSTALL_HEALTH_ATTEMPTS:-15}"
CANARY_ATTEMPTS="${NAN_INSTALL_CANARY_ATTEMPTS:-10}"
case "$HEALTH_ATTEMPTS" in
    '' | *[!0-9]* | 0)
        printf 'install: NAN_INSTALL_HEALTH_ATTEMPTS must be a whole number above zero; using 15\n' >&2
        HEALTH_ATTEMPTS=15
        ;;
esac
case "$CANARY_ATTEMPTS" in
    '' | *[!0-9]* | 0)
        printf 'install: NAN_INSTALL_CANARY_ATTEMPTS must be a whole number above zero; using 10\n' >&2
        CANARY_ATTEMPTS=10
        ;;
esac

# ------------------------------------------------------------- Pi wiring ---

# The only writer of models.json. One implementation for both directions: the
# helper validates the whole document before it opens anything for writing, so
# every refusal leaves the file byte-identical, and nothing it prints can be the
# content of the file -- only the provider, the URL and the path.
pi_step() {
    local direction="$1" apply="$2"
    python3 - "$MODELS" "$direction" "$apply" "$RELAY_URL" <<'PY'
import json
import os
import re
import shutil
import sys
import tempfile

path, direction, apply, relay = (
    os.path.realpath(sys.argv[1]),
    sys.argv[2],
    sys.argv[3] == "1",
    sys.argv[4],
)


def fail(message):
    sys.stderr.write("install: %s\n" % message)
    raise SystemExit(1)


def shown(value):
    """A URL with any userinfo removed: a base URL may carry a credential."""
    if value is None:
        return "unset"
    if not isinstance(value, str):
        return "a non-string value"
    return re.sub(r"//[^/@]*@", "//", value)


def backup_of(path):
    return path + ".nan-wire.bak"


def sync_directory(directory):
    """Make the rename durable, best effort: a failure here cannot corrupt."""
    try:
        descriptor = os.open(directory, os.O_RDONLY)
    except OSError:
        return
    try:
        os.fsync(descriptor)
    except OSError:
        pass
    finally:
        os.close(descriptor)


def write_atomic(path, text, mode):
    """Write ``text`` beside ``path`` and rename it into place, or not at all."""
    directory = os.path.dirname(os.path.abspath(path)) or "."
    descriptor, temporary = tempfile.mkstemp(dir=directory, prefix=".models.", suffix=".json")
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        if mode is not None:
            os.chmod(temporary, mode)
        os.replace(temporary, path)
        sync_directory(directory)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def load(path):
    """Read and validate the document; every refusal happens before any write."""
    if not os.path.exists(path):
        fail("no models.json at %s; nothing was written" % path)
    try:
        with open(path, encoding="utf-8") as handle:
            text = handle.read()
    except OSError as exc:
        fail("%s cannot be read: %s; nothing was written" % (path, exc))
    if not text.strip():
        fail("%s is empty; nothing was written" % path)
    try:
        data = json.loads(text)
    except ValueError as exc:
        fail("%s is not valid JSON: %s; nothing was written" % (path, exc))
    if not isinstance(data, dict):
        fail("%s must contain a JSON object at the top level; nothing was written" % path)
    providers = data.get("providers")
    if not isinstance(providers, dict):
        fail("%s has a non-object providers key; nothing was written" % path)
    block = providers.get("nan")
    if block is None:
        fail("no providers.nan block in %s to point at the relay; nothing was written" % path)
    if not isinstance(block, dict):
        fail("%s has a non-object providers.nan entry; nothing was written" % path)
    base = block.get("baseUrl")
    if base is not None and not isinstance(base, str):
        fail("%s has a non-string providers.nan.baseUrl; nothing was written" % path)
    return data, block, base, text


def write_block(data, block, text, path, replace, removed):
    """Replace (or delete) one key of the block and commit the file atomically."""
    if removed:
        block.pop("baseUrl", None)
    else:
        block["baseUrl"] = replace
    rendered = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    if rendered == text:
        print("install: providers.nan.baseUrl already holds the requested value; %s is unchanged" % path)
        return
    try:
        mode = os.stat(path).st_mode & 0o777
    except OSError as exc:
        fail("cannot stat %s: %s; nothing was written" % (path, exc))
    write_atomic(path, rendered, mode)


data, block, base, text = load(path)

if direction == "wire":
    if base == relay:
        print("install: providers.nan already points at %s" % relay)
        raise SystemExit(0)
    if not apply:
        print("install: would point providers.nan.baseUrl at %s (was %s)" % (relay, shown(base)))
        if not os.path.exists(backup_of(path)):
            print("install: would back the current file up to %s" % backup_of(path))
        print("install: would rewrite only that value in %s" % path)
        raise SystemExit(0)
    backup = backup_of(path)
    if not os.path.exists(backup):
        try:
            shutil.copy2(path, backup)
        except OSError as exc:
            fail("cannot copy %s to %s, nothing was written: %s" % (path, backup, exc))
        print("install: backed up the pre-wire file to %s" % backup)
    else:
        print("install: kept the pre-wire backup %s (it records the first wire)" % backup)
    write_block(data, block, text, path, relay, False)
    print("install: pointed providers.nan.baseUrl at %s in %s" % (relay, path))
    raise SystemExit(0)

if direction != "unwire":
    fail("unknown Pi step %s" % direction)

if base != relay:
    print(
        "install: left providers.nan.baseUrl alone at %s; only %s is restored"
        % (shown(base), relay)
    )
    raise SystemExit(0)

backup = backup_of(path)
if not os.path.exists(backup):
    if apply:
        fail("no pre-wire backup at %s; set providers.nan.baseUrl back by hand" % backup)
    print("install: would refuse: no pre-wire backup at %s; %s would be left alone" % (backup, path))
    raise SystemExit(0)

try:
    with open(backup_of(path), encoding="utf-8") as handle:
        previous_text = handle.read()
except OSError as exc:
    fail("cannot read the pre-wire backup %s: %s" % (backup, exc))
try:
    previous = json.loads(previous_text)
except ValueError as exc:
    fail("the pre-wire backup %s is not valid JSON: %s" % (backup, exc))
previous_providers = previous.get("providers") if isinstance(previous, dict) else None
previous_block = (
    previous_providers.get("nan") if isinstance(previous_providers, dict) else None
)
if not isinstance(previous_block, dict):
    fail("the pre-wire backup %s records no providers.nan block; set it back by hand" % backup)

if "baseUrl" not in previous_block:
    if not apply:
        print("install: would remove providers.nan.baseUrl; the pre-wire block had none")
        raise SystemExit(0)
    write_block(data, block, text, path, None, True)
    print("install: removed providers.nan.baseUrl in %s; the pre-wire block had none" % path)
    raise SystemExit(0)

restore = previous_block["baseUrl"]
if not isinstance(restore, str) or not restore.strip():
    fail("the pre-wire backup %s records an unusable baseUrl; set it back by hand" % backup)
if restore == relay:
    print("install: the pre-wire backup already records %s; %s is unchanged" % (relay, path))
    raise SystemExit(0)
if not apply:
    print("install: would restore providers.nan.baseUrl to %s in %s" % (shown(restore), path))
    raise SystemExit(0)
write_block(data, block, text, path, restore, False)
print("install: restored providers.nan.baseUrl to %s in %s" % (shown(restore), path))
PY
}

# One call site for both modes: a dry run plans, a real run writes, and a
# refusal from the helper says that the file was not modified.
run_pi_step() {
    local direction="$1"
    if [ "$DRY_RUN" -eq 1 ]; then
        if ! pi_step "$direction" 0; then
            printf 'install: %s was not modified\n' "$MODELS" >&2
            return 1
        fi
        return 0
    fi
    if ! pi_step "$direction" 1; then
        printf 'install: %s was not modified\n' "$MODELS" >&2
        return 1
    fi
}

# --pi-only and a lone --unwire-pi do the wiring and nothing else. This step is
# not macOS-specific and needs no relay: it only edits models.json, which is why
# the tests can exercise the real write without a launchd job.
if [ "$PI_ONLY" -eq 1 ] || { [ "$UNWIRE_PI" -eq 1 ] && [ "$UNINSTALL" -eq 0 ]; }; then
    if [ "$UNWIRE_PI" -eq 1 ]; then
        run_pi_step unwire || exit 1
    else
        run_pi_step wire || exit 1
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        say "install: dry run; nothing was written"
    fi
    exit 0
fi

# macOS-first: the job is a launchd agent, so anything else would half-work.
if [ "$(uname -s)" != "Darwin" ]; then
    printf 'install: this installer is macOS-only (launchd); on other platforms run the relay via scripts/start.sh under your own supervisor\n' >&2
    exit 2
fi

# ------------------------------------------------------- launchd ownership ---

# The executable an existing job runs; nothing when it cannot be read. Only
# ProgramArguments[0] is printed, never another field, so a log path or a HOME
# value stays put.
program_of() {
    [ -f "$1" ] || return 0
    command -v plutil >/dev/null 2>&1 || return 0
    plutil -extract ProgramArguments.0 raw -o - "$1" 2>/dev/null || true
}

plist_owner() { program_of "$PLIST"; }

# The --limits file an existing job names, or nothing. The scan is bounded: an
# array longer than this was not written here, and it is left alone anyway.
plist_limits() {
    local i=0 prev="" value
    [ -f "$PLIST" ] || return 0
    command -v plutil >/dev/null 2>&1 || return 0
    while [ "$i" -lt 32 ]; do
        value="$(plutil -extract "ProgramArguments.$i" raw -o - "$PLIST" 2>/dev/null || true)"
        [ -n "$value" ] || return 0
        if [ "$prev" = "--limits" ]; then
            printf '%s\n' "$value"
            return 0
        fi
        prev="$value"
        i=$((i + 1))
    done
}

# One reading of "is this plist ours": it is, when it is absent or when it runs
# the binary this installer installs. Anything else keeps its bytes and its job.
PLIST_OURS=1
PLIST_OWNER="$(plist_owner)"
if [ -f "$PLIST" ] && [ "$PLIST_OWNER" != "$BIN" ]; then
    PLIST_OURS=0
fi

# The same reading for the daily refresh agent, which is only ever written with
# --wire-pi and removed with --uninstall --unwire-pi.
SYNC_OWNER="$(program_of "$PLIST_SYNC")"
PLIST_SYNC_OURS=1
if [ -f "$PLIST_SYNC" ] && [ "$SYNC_OWNER" != "$SYNC_SCRIPT" ]; then
    PLIST_SYNC_OURS=0
fi

# A reinstall without --limits after an install that used one would leave the
# limits copy the previous job named orphaned: the new job carries no --limits
# argument and nothing reads that copy again. This install removes it and its
# .prev backup — planned in --dry-run too, reported like every other write —
# and never the source artifact the operator rendered. Only the copy the
# previous job named goes: a copy no job names is left where it is, the same
# ownership rule --uninstall follows.
LIMITS_REF=""
if [ -z "$LIMITS" ] && [ "$PLIST_OURS" -eq 1 ]; then
    LIMITS_REF="$(plist_limits)"
fi

# --------------------------------------------------------------- uninstall ---

if [ "$UNINSTALL" -eq 1 ]; then
    # Read before the plist is removed: the copy it names is this installer's
    # artifact and goes with the job that used it. A copy no job names is left
    # where it is -- deleting a limits file a hand-written job still starts with
    # would be the destructive reading of this flag.
    LIMITS_REF=""
    if [ "$PLIST_OURS" -eq 1 ]; then
        LIMITS_REF="$(plist_limits)"
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        if [ "$PLIST_OURS" -eq 1 ]; then
            would "stop the launchd job $LABEL"
            would "remove $PLIST"
        else
            say "install: $PLIST runs ${PLIST_OWNER:-an unreadable path}; it would be left alone"
        fi
        if [ -n "$LIMITS_REF" ]; then
            would "remove the limits override at $LIMITS_REF"
        fi
        would "remove $BIN"
        if [ -n "$LIMITS_REF" ]; then
            would "remove the rollback backups ($BIN.prev, $PLIST.prev, $LIMITS_TARGET.prev)"
        else
            would "remove the rollback backups ($BIN.prev, $PLIST.prev)"
        fi
        if [ "$UNWIRE_PI" -eq 1 ]; then
            if [ "$PLIST_SYNC_OURS" -eq 1 ] && [ -f "$PLIST_SYNC" ]; then
                would "stop the launchd job $LABEL_SYNC"
                would "remove $PLIST_SYNC"
                would "remove the daily model refresh at $SYNC_SCRIPT"
            elif [ -f "$PLIST_SYNC" ]; then
                say "install: $PLIST_SYNC runs ${SYNC_OWNER:-an unreadable path}; it would be left alone"
            fi
            run_pi_step unwire || exit 1
        fi
        say "install: the gates copy at $GATES_TARGET and the budget state file are left alone"
        exit 0
    fi
    if [ "$PLIST_OURS" -eq 1 ]; then
        launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
        did "stopped the launchd job $LABEL (if it was loaded)"
        if [ -f "$PLIST" ]; then rm -f "$PLIST" && did "removed $PLIST"; fi
        if [ -f "$PLIST.prev" ]; then rm -f "$PLIST.prev" && did "removed the previous-plist backup $PLIST.prev"; fi
    else
        say "install: left $PLIST alone (it runs ${PLIST_OWNER:-an unreadable path}, not $BIN)"
    fi
    if [ -f "$LIMITS_REF" ]; then rm -f "$LIMITS_REF" && did "removed the limits override at $LIMITS_REF"; fi
    if [ -n "$LIMITS_REF" ] && [ -f "$LIMITS_TARGET.prev" ]; then
        rm -f "$LIMITS_TARGET.prev" && did "removed the previous limits-copy backup $LIMITS_TARGET.prev"
    fi
    if [ -f "$BIN" ]; then rm -f "$BIN" && did "removed $BIN"; fi
    if [ -f "$BIN.prev" ]; then rm -f "$BIN.prev" && did "removed the previous-binary backup $BIN.prev"; fi
    if [ "$UNWIRE_PI" -eq 1 ]; then
        if [ "$PLIST_SYNC_OURS" -eq 1 ] && [ -f "$PLIST_SYNC" ]; then
            launchctl bootout "gui/$(id -u)/$LABEL_SYNC" 2>/dev/null || true
            did "stopped the launchd job $LABEL_SYNC (if it was loaded)"
            if [ -f "$PLIST_SYNC" ]; then rm -f "$PLIST_SYNC" && did "removed $PLIST_SYNC"; fi
            rm -f "$SYNC_SCRIPT" "$SYNC_HELPER"
            did "removed the daily model refresh at $SYNC_SCRIPT"
        elif [ -f "$PLIST_SYNC" ]; then
            say "install: left $PLIST_SYNC alone (it runs ${SYNC_OWNER:-an unreadable path}, not $SYNC_SCRIPT)"
        fi
        run_pi_step unwire || exit 1
    else
        say "install: models.json was not touched; re-run with --unwire-pi to put providers.nan.baseUrl back"
    fi
    say "install: the gates copy at $GATES_TARGET and the budget state file are left alone"
    exit 0
fi

# ------------------------------------------------------------------- gates ---

if [ -z "$GATES" ]; then
    gates_hint
    exit 2
fi

if [ ! -f "$GATES" ]; then
    printf 'install: no gates artifact at %s\n' "$GATES" >&2
    gates_hint
    exit 2
fi

if [ -n "$LIMITS" ] && [ ! -f "$LIMITS" ]; then
    printf 'install: no limits override at %s\n' "$LIMITS" >&2
    printf 'install: write the limits object first, or drop --limits to run the job against the gate as rendered\n' >&2
    printf 'install: the object has the shape of a gate limits field; docs/gates-settings.md carries one ready to copy\n' >&2
    exit 2
fi

# The same judgement the relay would make at startup, made here before anything
# is copied or a plist is written: an incoherent override must never become the
# job's --limits argument, where launchd would retry the relay's refusal behind
# a closed port. Refused here, nothing is installed and nothing is restarted.
if [ -n "$LIMITS" ]; then
    if ! problem="$(limits_problem "$LIMITS")"; then
        printf 'install: invalid limits override at %s: %s\n' "$LIMITS" "$problem" >&2
        printf 'install: fix the limits object first; the relay refuses the same file at startup\n' >&2
        printf 'install: nothing was built, copied or started\n' >&2
        exit 2
    fi
fi

# A job this installer did not write is not replaced, whatever the flags asked
# for: the label is fixed, so a foreign binary at that path owns the slot. This
# is checked before the build, so a refusal leaves no half-installed state.
if [ "$PLIST_OURS" -eq 0 ]; then
    printf "install: %s runs %s, not %s; it is not this installer's to replace\n" \
        "$PLIST" "${PLIST_OWNER:-an unreadable path}" "$BIN" >&2
    printf 'install: nothing was built, copied or started\n' >&2
    printf 'install: to let this installer own that path: launchctl bootout gui/%s/%s, remove %s, then re-run\n' \
        "$(id -u)" "$LABEL" "$PLIST" >&2
    exit 2
fi

# The same rule for the daily refresh agent, and only when this run asked for
# it: a plain install never looks at that path.
if [ "$WIRE_PI" -eq 1 ] && [ "$PLIST_SYNC_OURS" -eq 0 ]; then
    printf "install: %s runs %s, not %s; it is not this installer's to replace\n" \
        "$PLIST_SYNC" "${SYNC_OWNER:-an unreadable path}" "$SYNC_SCRIPT" >&2
    printf 'install: nothing was built, copied or started\n' >&2
    printf 'install: to let this installer own that path: launchctl bootout gui/%s/%s, remove %s, then re-run\n' \
        "$(id -u)" "$LABEL_SYNC" "$PLIST_SYNC" >&2
    exit 2
fi

# ------------------------------------------------------------------- build ---

BUILT="$ROOT/bin/nan-proxy"
if [ "$DO_BUILD" -eq 1 ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        would "build with go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy"
    else
        say "install: building (go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy)"
        mkdir -p "$ROOT/bin"
        if ! (cd "$ROOT" && go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy); then
            printf 'install: the build failed; run it directly to see why\n' >&2
            exit 1
        fi
        did "built $BUILT"
    fi
elif [ ! -x "$BUILT" ]; then
    printf 'install: --no-build but no binary at %s; build it first: cd %s && go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy\n' "$BUILT" "$ROOT" >&2
    exit 2
fi

# ------------------------------------------------------- resilience knobs ---

# The usage log is on by default (T3): the installed job records one JSONL
# line per proxied request — status codes included — beside the relay's own
# log, so a 502 diagnosis has evidence before any handling change. An
# operator-set NAN_PROXY_USAGE_LOG wins; unset takes the default path below.
# The relay opens the file 0600 and rotates it at NAN_PROXY_USAGE_LOG_MAX_BYTES
# (default 64 MiB); no credential is read or written into it.
if [ -z "${NAN_PROXY_USAGE_LOG:-}" ]; then
    NAN_PROXY_USAGE_LOG="$HOME/Library/Logs/nan-proxy-usage.jsonl"
fi

# The documented off switch (the relay honours off, 0, false and no,
# case-insensitive, surrounding whitespace ignored): an operator who set one of
# these turns the job's usage log off explicitly. The default above stays on for
# everyone who did not, and the off value is forwarded to the job like any
# operator-set value — the relay records nothing and creates no file. The relay
# trims surrounding whitespace before it matches (usageLogOff, Go
# strings.TrimSpace — the whole Unicode whitespace family, NBSP included), so
# the summary judges the same value: " off " and a non-breaking-space pad are
# off here too and are never shown as a path the relay would not open. python3
# is already an installer dependency (the canary's free-port pick) and
# str.strip() trims the same family; sed's [[:space:]] under the C locale trims
# ASCII only and would judge a NBSP-padded value a path. The forwarded value is
# the operator's own, untrimmed: the relay trims it itself.
USAGE_LOG_OFF=0
if command -v python3 >/dev/null 2>&1; then
    USAGE_LOG_JUDGED="$(printf '%s' "${NAN_PROXY_USAGE_LOG:-}" | python3 -c 'import sys; sys.stdout.write(sys.stdin.buffer.read().decode("utf-8", "replace").strip().lower())')"
else
    # No python3: the ASCII trim this installer used before. A real install
    # cannot pass the canary without python3 either, so this fallback only
    # ever shapes a summary on a host that cannot install anyway.
    USAGE_LOG_JUDGED="$(printf '%s' "${NAN_PROXY_USAGE_LOG:-}" | tr '[:upper:]' '[:lower:]' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
fi
case "$USAGE_LOG_JUDGED" in
    off | 0 | false | no) USAGE_LOG_OFF=1 ;;
esac

# The metrics state persists the relay's /metrics counters across restarts
# (T3): the installed job records them in the budget's state directory, so a
# restart continues the window instead of resetting to zero. An operator-set
# NAN_PROXY_METRICS_STATE wins; unset takes the default below. The relay opens
# the file 0600 and creates the directory 0700 on the first save, and writes it
# only when a counter changed; an unusable path degrades to per-process counters
# with one warning, never a crash loop.
# ${VAR+x} expands empty only when VAR is unset, so a set-but-empty value keeps
# its empty value here instead of being replaced by the default below.
if [ -z "${NAN_PROXY_METRICS_STATE+x}" ]; then
    NAN_PROXY_METRICS_STATE="$HOME/.local/state/nan-proxy/metrics.json"
fi

# The loop guard is opt-in (T3, S2/S3): unset keeps the relay's default — the
# guard stays off and the job behaves byte-identically to a build without it.
# The summary judges the enabled switch the same way the relay does (1/true/yes/
# on affirmative, case-insensitive, surrounding whitespace ignored): python3
# str.strip() trims the same Unicode whitespace family the relay's
# strings.TrimSpace does, and the fallback is the same ASCII trim the
# usage-log judgement carries. The value itself is forwarded verbatim by the
# pass-through loop below — the judgement here shapes only the summary line,
# never what the job receives.
LOOP_GUARD_ON=0
if [ -n "${NAN_LOOP_GUARD_ENABLED:-}" ]; then
    if command -v python3 >/dev/null 2>&1; then
        LOOP_GUARD_JUDGED="$(printf '%s' "$NAN_LOOP_GUARD_ENABLED" | python3 -c 'import sys; sys.stdout.write(sys.stdin.buffer.read().decode("utf-8", "replace").strip().lower())')"
    else
        LOOP_GUARD_JUDGED="$(printf '%s' "$NAN_LOOP_GUARD_ENABLED" | tr '[:upper:]' '[:lower:]' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
    fi
    case "$LOOP_GUARD_JUDGED" in
        1 | true | yes | on) LOOP_GUARD_ON=1 ;;
    esac
fi

ENV_XML=""
FORWARDED=""
for name in $PASS_THROUGH; do
    value="${!name:-}"
    if [ -n "$value" ]; then
        escaped="$(printf '%s' "$value" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g')"
        ENV_XML="$ENV_XML    <key>$name</key>
    <string>$escaped</string>
"
        FORWARDED="$FORWARDED $name"
    elif [ "$name" = "NAN_PROXY_METRICS_STATE" ]; then
        # Set-but-empty: forward the empty value verbatim so the relay sees the
        # operator's explicit empty setting, not a substituted default path.
        ENV_XML="$ENV_XML    <key>$name</key>
    <string></string>
"
        FORWARDED="$FORWARDED $name"
    fi
done

if [ -z "$FORWARDED" ]; then
    say "install: no resilience knobs set in the environment; the proxy's own defaults apply"
else
    say "install: forwarding into the job:$FORWARDED"
fi

# ------------------------------------------------------------------ plist ---

# The two extra ProgramArguments entries, or nothing at all. Written inline so
# the plist without --limits stays byte-identical to the one this installer has
# always produced: a substitution that expanded to an empty line would not.
limits_arguments() {
    [ -n "$LIMITS" ] || return 0
    printf '\n        <string>--limits</string>\n        <string>%s</string>' "$LIMITS_TARGET"
}

plist_text() {
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$BIN</string>
        <string>--gates</string>
        <string>$GATES_TARGET</string>$(limits_arguments)
        <string>--listen</string>
        <string>$LISTEN</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
$ENV_XML    </dict>
    <key>StandardOutPath</key>
    <string>$LOG</string>
    <key>StandardErrorPath</key>
    <string>$LOG</string>
</dict>
</plist>
PLIST
}

# ------------------------------------------------------- daily refresh ---

sync_plist_text() {
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL_SYNC</string>
    <key>ProgramArguments</key>
    <array>
        <string>$SYNC_SCRIPT</string>
        <string>--models</string>
        <string>$MODELS</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Hour</key>
        <integer>$SYNC_HOUR</integer>
        <key>Minute</key>
        <integer>$SYNC_MINUTE</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>$LOG_SYNC</string>
    <key>StandardErrorPath</key>
    <string>$LOG_SYNC</string>
</dict>
</plist>
PLIST
}

# Installed only from --wire-pi: the refresh is part of opting into Pi. The
# script copy is replaced with install(1) -- a new vnode, so a job that is still
# running the previous one cannot be left with a rewritten executable -- while a
# plist this installer already owns keeps its bytes.
install_model_sync_files() {
    mkdir -p "$SYNC_DIR" || return 1
    install -m 755 "$ROOT/scripts/sync-models.sh" "$SYNC_SCRIPT" || return 1
    install -m 644 "$ROOT/scripts/sync_models.py" "$SYNC_HELPER" || return 1
    did "installed the daily model refresh at $SYNC_SCRIPT (helper beside it)"
    if [ -f "$PLIST_SYNC" ]; then
        did "kept the existing agent at $PLIST_SYNC; remove it to change its schedule"
    else
        mkdir -p "$PLIST_DIR" || return 1
        sync_plist_text >"$PLIST_SYNC" || return 1
        did "wrote $PLIST_SYNC (label $LABEL_SYNC, daily at $(printf '%02d:%02d' "$SYNC_HOUR" "$SYNC_MINUTE") local, and at every launchd load)"
    fi
}

# Loading the agent runs it: RunAtLoad. That is the whole point of the key, so it
# is loaded only after this install's own refresh finished, keeping one writer on
# models.json at a time.
bootstrap_model_sync_job() {
    launchctl bootout "gui/$(id -u)/$LABEL_SYNC" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST_SYNC" || {
        printf 'install: launchctl bootstrap failed for %s; check %s\n' "$LABEL_SYNC" "$PLIST_SYNC" >&2
        return 1
    }
    did "started the launchd job $LABEL_SYNC"
}

# The one message every post-wire failure prints: what was kept, what to run, why
# it may have failed and when it is retried. Never a credential, never a key.
after_wire_hint() {
    printf 'install: providers.nan.baseUrl stays at %s in %s\n' "$RELAY_URL" "$MODELS" >&2
    printf 'install: the model list is unchanged until a refresh succeeds; run it by hand:\n' >&2
    printf '  bash %s --dry-run\n' "$SYNC_SCRIPT" >&2
    printf 'install: if it reports no credential, the keychain item is missing: task -g nan:check\n' >&2
    printf 'install: %s retries at %02d:%02d local and at its next launchd load\n' \
        "$LABEL_SYNC" "$SYNC_HOUR" "$SYNC_MINUTE" >&2
}

# The refresh this install runs itself, so the catalog is correct at install
# time. Bounded and never fatal: an unresolvable key or an unreachable endpoint
# leaves the wiring in place and is retried by the agent. The bound stops the
# installed launcher; a helper already inside its single request finishes at its
# own NAN_MODEL_SYNC_TIMEOUT and writes atomically, so nothing is half written.
run_after_wire() {
    local pid elapsed=0 status=0
    bash "$SYNC_SCRIPT" --models "$MODELS" &
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$elapsed" -ge "$SYNC_INSTALL_TIMEOUT" ]; then
            kill -TERM "$pid" 2>/dev/null || true
            sleep 1
            if kill -0 "$pid" 2>/dev/null; then
                kill -KILL "$pid" 2>/dev/null || true
            fi
            wait "$pid" 2>/dev/null || true
            printf 'install: the model refresh did not finish within %ss and was stopped\n' \
                "$SYNC_INSTALL_TIMEOUT" >&2
            after_wire_hint
            return 0
        fi
        elapsed=$((elapsed + 1))
        sleep 1
    done
    wait "$pid" || status=$?
    if [ "$status" -eq 0 ]; then
        did "refreshed providers.nan.models once from the vendor list ($SYNC_SCRIPT)"
    else
        printf 'install: the model refresh exited %s; the model list is unchanged\n' "$status" >&2
        after_wire_hint
    fi
    return 0
}

# ------------------------------------------------------------ fine canary ---

# The port the canary boots the candidate on: a free loopback port chosen by
# the kernel, so the canary never fights the live job for its address.
free_loopback_port() {
    python3 - <<'PY'
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
try:
    sock.bind(("127.0.0.1", 0))
    print(sock.getsockname()[1])
finally:
    sock.close()
PY
}

# Stop the canary candidate: SIGTERM first — the relay shuts down gracefully
# on it — a bounded wait, then SIGKILL. The wait never outlives the bound.
stop_process() {
    local pid="$1" waited=0
    kill -TERM "$pid" 2>/dev/null || true
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge 3 ]; then
            kill -KILL "$pid" 2>/dev/null || true
            break
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$pid" 2>/dev/null || true
}

# The fine canary (S8): prove the candidate binary boots and answers
# /healthz against the artifacts this install will place — the same gates and
# limits arguments the job will get — on a spare loopback port, BEFORE the
# live binary is replaced. A candidate that cannot boot never touches the
# installation: the failure names the port, shows the candidate's own output,
# and the previous version stays in place.
canary_check() {
    local args=(--gates "$GATES" --listen "127.0.0.1:$CANARY_PORT")
    local pid attempts=0
    if [ -n "$LIMITS" ]; then
        args=(--gates "$GATES" --limits "$LIMITS" --listen "127.0.0.1:$CANARY_PORT")
    fi
    say "install: canary: booting the candidate on 127.0.0.1:$CANARY_PORT against the artifacts this install will place"
    "$BUILT" "${args[@]}" >"$temporary" 2>&1 &
    pid=$!
    while [ "$attempts" -lt "$CANARY_ATTEMPTS" ]; do
        if curl -fsS -o /dev/null "http://127.0.0.1:$CANARY_PORT/healthz"; then
            stop_process "$pid"
            did "the canary passed: the candidate answers /healthz on 127.0.0.1:$CANARY_PORT"
            return 0
        fi
        attempts=$((attempts + 1))
        if [ "$attempts" -lt "$CANARY_ATTEMPTS" ]; then
            sleep 1
        fi
    done
    stop_process "$pid"
    printf 'install: the canary failed: the candidate binary did not answer /healthz on 127.0.0.1:%s within %s attempts; the live installation was left untouched\n' \
        "$CANARY_PORT" "$CANARY_ATTEMPTS" >&2
    printf 'install: the candidate said:\n' >&2
    tail -n 20 "$temporary" >&2 || true
    return 1
}

# ---------------------------------------------------------------- install ---

if [ "$DRY_RUN" -eq 1 ]; then
    would "run the fine canary: boot the candidate on a spare loopback port against the artifacts this install will place, and wait for its /healthz"
    would "replace the binary at $BIN atomically (stage a temp beside it, then one same-directory rename)"
    would "keep the previous binary, plist and limits copy for rollback (as .prev beside each)"
    if same_file "$GATES" "$GATES_TARGET"; then
        say "install: the gates artifact at $GATES_TARGET is already in place"
    else
        would "copy the gates artifact to $GATES_TARGET"
    fi
    if [ -n "$LIMITS" ]; then
        if same_file "$LIMITS" "$LIMITS_TARGET"; then
            say "install: the limits override at $LIMITS_TARGET is already in place"
        else
            would "copy the limits override to $LIMITS_TARGET"
        fi
        would "write the launchd job $PLIST (label $LABEL, listen $LISTEN, limits $LIMITS_TARGET)"
    else
        if [ -n "$LIMITS_REF" ]; then
            would "remove the orphaned limits copy at $LIMITS_REF (the previous job named it; this install runs without --limits)"
            would "remove the orphaned limits backup at $LIMITS_REF.prev"
        fi
        would "write the launchd job $PLIST (label $LABEL, listen $LISTEN)"
    fi
    would "restart the job with launchctl"
    would "wait for http://$LISTEN/healthz"
    if [ "$WIRE_PI" -eq 1 ]; then
        would "install the daily model refresh at $SYNC_SCRIPT (helper beside it)"
        if [ -f "$PLIST_SYNC" ]; then
            would "keep the existing agent at $PLIST_SYNC"
        else
            would "write the launchd job $PLIST_SYNC (label $LABEL_SYNC, daily at $(printf '%02d:%02d' "$SYNC_HOUR" "$SYNC_MINUTE") local, and at every launchd load)"
        fi
        run_pi_step wire || exit 1
        would "run the installed model refresh once after wiring (bash $SYNC_SCRIPT --models $MODELS, bounded to ${SYNC_INSTALL_TIMEOUT}s; a failure leaves the wiring in place)"
    fi
    say "install: dry run; nothing was written"
    exit 0
fi

# The canary runs before anything is written (S8): a candidate that cannot
# boot against the artifacts this install places never reaches the live
# installation.
CANARY_PORT="$(free_loopback_port)" || {
    printf 'install: the canary needs python3 to choose a free loopback port; nothing was installed\n' >&2
    exit 1
}
temporary="$(mkdir -p "${TMPDIR:-/tmp}" 2>/dev/null; mktemp "${TMPDIR:-/tmp}/nan-proxy-canary.XXXXXX")" || exit 1
if ! canary_check; then
    rm -f "$temporary"
    exit 1
fi
rm -f "$temporary"

# The orphaned limits copy (S11 ii): a reinstall without --limits after an
# install that used one leaves the copy the previous job named unread by any
# job, so it and its .prev backup go with the install that orphaned them. The
# removal runs before the .prev backups are taken, so a file already removed
# here is never backed up again, and it is reported like every other write.
# The operator's source artifact is never touched: nothing is copied from it
# in this run.
if [ -n "$LIMITS_REF" ]; then
    if [ -f "$LIMITS_REF" ]; then
        rm -f "$LIMITS_REF" &&
            did "removed the orphaned limits copy at $LIMITS_REF (the previous job named it; this install runs without --limits)"
    fi
    if [ -f "$LIMITS_REF.prev" ]; then
        rm -f "$LIMITS_REF.prev" && did "removed the orphaned limits backup at $LIMITS_REF.prev"
    fi
fi

mkdir -p "$PREFIX" || exit 1

# Keep the previous version for the rollback (S8): the binary, the plist and
# the limits copy go beside themselves as .prev, kept with install(1) -- a new
# vnode beside themselves, never an in-place rewrite -- so a restarted job that
# does not answer /healthz rolls back to exactly what answered before. The
# next install overwrites them; --uninstall removes them with the job.
if [ -f "$BIN" ]; then
    install -m 755 "$BIN" "$BIN.prev" || exit 1
fi
if [ -f "$PLIST" ]; then
    install -m 644 "$PLIST" "$PLIST.prev" || exit 1
fi
if [ -f "$LIMITS_TARGET" ]; then
    install -m 644 "$LIMITS_TARGET" "$LIMITS_TARGET.prev" || exit 1
fi

# Replace the installed binary atomically (S8): stage the candidate to a temp
# file in the served binary's own directory -- same directory, same
# filesystem -- then move it over the path with a single rename(2). rename(2)
# replaces the directory entry in one step: a concurrent exec never sees a
# missing or partial binary and an interrupted install never leaves the live
# path corrupt, while the served path still ends up with a fresh vnode, which
# is what launchd's OS_REASON_CODESIGNING refusal needs. install(1) directly
# on the live path is not that: it removes the destination before the copy
# completes, so a concurrent exec can see a missing or partial binary. The
# previous bytes live on in $BIN.prev until the rollback or the next install.
swap_binary_atomically() {
    local src="$1" staged=""
    # Beside the served binary, never in TMPDIR: a cross-device mv would fall
    # back to a copy and lose the single-rename atomicity.
    staged="$(mktemp "$(dirname "$BIN")/.nan-proxy-stage.XXXXXX" 2>/dev/null)" || staged=""
    if [ -z "$staged" ]; then
        return 1
    fi
    if ! install -m 755 "$src" "$staged"; then
        rm -f "$staged"
        return 1
    fi
    mv -f "$staged" "$BIN" || { rm -f "$staged"; return 1; }
    return 0
}

# Restore the previous binary from its .prev backup (the rollback side of the
# swap, R4-001): the backup already sits beside the served binary, so
# restoring it is one direct same-directory rename(2) -- atomic like the
# forward swap, but with no mktemp stage and no install copy, hence no free
# disk space needed. A staged copy would fail exactly when the disk is too
# full to hold one, leaving the failed candidate live; rename(2) moves only
# the directory entry, so a disk-pressure rollback still restores.
restore_previous_binary() {
    mv -f "$BIN.prev" "$BIN"
}

# Restore the previous plist (the rollback side of the plist write, R3-002):
# the backup already sits beside the live plist, so restoring it is one direct
# same-directory rename(2) -- not an install copy onto the live destination,
# which removes the destination before the copy completes and can leave a
# missing or partial plist when there is no space for the copy. rename(2)
# moves only the directory entry, so a disk-pressure rollback still restores.
restore_previous_plist() {
    mv -f "$PLIST.prev" "$PLIST"
}

# Restore the previous limits copy (the rollback side of its write, R3-002):
# same as the plist restore -- the backup sits beside its destination, so the
# restore is one same-directory rename(2), never a copy that needs free disk
# space.
restore_previous_limits() {
    mv -f "$LIMITS_TARGET.prev" "$LIMITS_TARGET"
}

swap_binary_atomically "$BUILT" || exit 1
did "installed $BIN"

mkdir -p "$(dirname "$GATES_TARGET")" || exit 1
if same_file "$GATES" "$GATES_TARGET"; then
    # The operator handed the installer the file it installs to: the live
    # artifact is already in place, and install(1) refuses a copy onto itself.
    # Nothing is written and the job goes on like a copied artifact.
    did "the gates artifact at $GATES_TARGET is already in place"
else
    install -m 644 "$GATES" "$GATES_TARGET" || exit 1
    did "installed the gates artifact at $GATES_TARGET"
fi

# Copied, never referenced: the job must not depend on a file the operator may
# move or edit after the install, and the copy is what --uninstall removes.
if [ -n "$LIMITS" ]; then
    mkdir -p "$(dirname "$LIMITS_TARGET")" || exit 1
    if same_file "$LIMITS" "$LIMITS_TARGET"; then
        did "the limits override at $LIMITS_TARGET is already in place"
    else
        install -m 644 "$LIMITS" "$LIMITS_TARGET" || exit 1
        did "installed the limits override at $LIMITS_TARGET"
    fi
fi

mkdir -p "$PLIST_DIR" || exit 1
plist_text >"$PLIST" || exit 1
did "wrote $PLIST (label $LABEL, listen $LISTEN)"

# ------------------------------------------------------- restart and health ---

# Bootstrap retries after a failed bootstrap: bootstrapping over a still-loaded
# job is the failure this reinstall contract exists for (2026-12-19: "Bootstrap
# failed: 5: Input/output error" left the old job serving the old binary while
# the install failed), so a failed bootstrap stops the job again and retries,
# bounded, instead of giving up on the first error.
RESTART_ATTEMPTS=3

# Bootout is a no-op when the job is not loaded; its failure never stops the
# install on its own — the bootstrap after it is what proves the job runs.
job_bootout() {
    launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
}

# Restart the job bootout-then-bootstrap: one plist, one instance, and never a
# bootstrap over a job that is still loaded.
restart_job() {
    local attempt=1
    job_bootout
    while [ "$attempt" -le "$RESTART_ATTEMPTS" ]; do
        if launchctl bootstrap "gui/$(id -u)" "$PLIST"; then
            did "started the launchd job $LABEL"
            return 0
        fi
        printf 'install: launchctl bootstrap failed for %s (attempt %s of %s); stopping the job again and retrying\n' \
            "$PLIST" "$attempt" "$RESTART_ATTEMPTS" >&2
        job_bootout
        attempt=$((attempt + 1))
        if [ "$attempt" -le "$RESTART_ATTEMPTS" ]; then
            sleep 1
        fi
    done
    return 1
}

# Roll the install back to the version that answered before it (S8): the
# previous binary, plist and limits copy go back beside themselves -- each by
# renaming its .prev backup straight over the served path, one same-directory
# rename(2) with no copy and no extra disk space, so the restore still
# succeeds when the rollout failed under disk pressure (R4-001, R3-002)
# -- the job is restarted bootout-then-bootstrap, and /healthz must answer
# again. Returns 0 only when the port answers again; a rollback that cannot
# restore service prints the manual restart here.
rollback_job() {
    local restored=""
    if [ -f "$BIN.prev" ]; then
        if restore_previous_binary; then
            restored="${restored:+$restored, }binary"
        fi
    fi
    if [ -f "$PLIST.prev" ]; then
        if restore_previous_plist; then
            restored="${restored:+$restored, }plist"
        fi
    fi
    if [ -f "$LIMITS_TARGET.prev" ]; then
        if restore_previous_limits; then
            restored="${restored:+$restored, }limits copy"
        fi
    fi
    printf 'install: rolled back the previous version (%s) and restarting the job...\n' "$restored" >&2
    if ! restart_job; then
        printf 'install: the rollback could not restart the job; restore it by hand:\n' >&2
        printf '  launchctl bootout gui/%s/%s\n' "$(id -u)" "$LABEL" >&2
        printf '  launchctl bootstrap gui/%s %s\n' "$(id -u)" "$PLIST" >&2
        return 1
    fi
    local attempts=0
    while [ "$attempts" -lt "$HEALTH_ATTEMPTS" ]; do
        if curl -fsS -o /dev/null "http://$LISTEN/healthz"; then
            did "the rolled-back relay answers /healthz on http://$LISTEN"
            return 0
        fi
        attempts=$((attempts + 1))
        if [ "$attempts" -lt "$HEALTH_ATTEMPTS" ]; then
            sleep 1
        fi
    done
    printf 'install: the rolled-back job still does not answer /healthz within %s attempts; check the log:\n' "$HEALTH_ATTEMPTS" >&2
    printf '  tail -n 50 %s\n' "$LOG" >&2
    return 1
}

# One exit for every failed install: the cause by name, the rollback when a
# previous version was kept, and the manual restart the operator's note
# carries. A failed reinstall never passes silently.
handle_failed_install() {
    printf 'install: %s\n' "$1" >&2
    if [ -f "$BIN.prev" ] || [ -f "$PLIST.prev" ]; then
        if rollback_job; then
            printf 'install: the reinstall failed, but the previous version answers /healthz again on http://%s\n' "$LISTEN" >&2
        fi
    else
        printf 'install: no previous version was kept; the log and the job state carry the diagnosis:\n' >&2
        printf '  tail -n 50 %s\n' "$LOG" >&2
        # shellcheck disable=SC2016  # the literal $(id -u) is what the operator types
        printf '  launchctl print gui/$(id -u)/%s\n' "$LABEL" >&2
    fi
    printf 'install: to restart the job by hand:\n' >&2
    printf '  launchctl bootout gui/%s/%s && launchctl bootstrap gui/%s %s\n' \
        "$(id -u)" "$LABEL" "$(id -u)" "$PLIST" >&2
    exit 1
}

if ! restart_job; then
    handle_failed_install "launchctl bootstrap failed after $RESTART_ATTEMPTS attempts; the job was not started"
fi

# The restarted job must answer /healthz on the listen address, bounded
# (NAN_INSTALL_HEALTH_ATTEMPTS, one attempt per second). A job that does not
# answer never passes silently: with a previous version kept the install rolls
# back to it and the port answers again; without one the failure names the
# cause, the log and the manual restart.
healthy=0
attempts=0
while [ "$attempts" -lt "$HEALTH_ATTEMPTS" ]; do
    if curl -fsS -o /dev/null "http://$LISTEN/healthz"; then
        healthy=1
        break
    fi
    attempts=$((attempts + 1))
    if [ "$attempts" -lt "$HEALTH_ATTEMPTS" ]; then
        sleep 1
    fi
done

if [ "$healthy" -ne 1 ]; then
    handle_failed_install "the new job did not answer /healthz on http://$LISTEN within $HEALTH_ATTEMPTS attempts"
fi
did "the relay answers /healthz on http://$LISTEN"

# Only after the relay answers: wiring is a promise that the endpoint works.
if [ "$WIRE_PI" -eq 1 ]; then
    run_pi_step wire || exit 1
    install_model_sync_files || exit 1
    # The catalog is correct at install time, not at the next scheduled run.
    run_after_wire
    bootstrap_model_sync_job || exit 1
fi

say ""
say "install: verify"
say "  curl -s http://$LISTEN/healthz"
say "  curl -s http://$LISTEN/metrics"
say ""
say "install: wire Gentle Shell / Pi"
say "  provider base URL: $RELAY_URL"
if [ "$WIRE_PI" -eq 1 ]; then
    say "  written to:        $MODELS (undo with --unwire-pi)"
    say "  pre-wire backup:   $MODELS.nan-wire.bak"
    say "  model refresh:     ran once at install, again at every launchd load, and daily at $(printf '%02d:%02d' "$SYNC_HOUR" "$SYNC_MINUTE") local under $LABEL_SYNC"
    say "                     installed copy: $SYNC_SCRIPT"
    say "                     run it by hand: bash $SYNC_SCRIPT --dry-run"
else
    say "  not written:       models.json was not touched; add --wire-pi to point providers.nan at the relay"
fi
say "  credential:        your own Authorization header; the relay never stores a key"
if [ -n "$LIMITS" ]; then
    say "  limits:            $GATES_TARGET, with $LIMITS_TARGET merged over it field by field"
    say "                     re-run with --limits after editing that file to refresh the copy"
else
    say "  limits:            only from $GATES_TARGET"
fi
if [ "$USAGE_LOG_OFF" -eq 1 ]; then
    say "  usage log:         off (explicitly disabled; unset would take the default $HOME/Library/Logs/nan-proxy-usage.jsonl)"
else
    say "  usage log:         $NAN_PROXY_USAGE_LOG (per-request status codes; the relay opens it 0600 and rotates it at NAN_PROXY_USAGE_LOG_MAX_BYTES, default 64 MiB)"
fi
say "  metrics state:     $NAN_PROXY_METRICS_STATE (the /metrics counters persist across restarts; the relay opens it 0600 and writes it only when a counter changed)"
if [ "$LOOP_GUARD_ON" -eq 1 ]; then
    say "  loop guard:        enabled (NAN_LOOP_GUARD_ENABLED=$NAN_LOOP_GUARD_ENABLED; detector selectors and parameters forwarded as set; the break prompt value is never printed here)"
else
    say "  loop guard:        off (opt-in; unset keeps the relay's default — set NAN_LOOP_GUARD_ENABLED=1 with a detector selector to enable)"
fi
say ""
say "install: to rotate the limits, re-render the artifact in jai_full_agent"
say "  node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <path>"
say "then run this installer again with the new file, or to remove everything:"
say "  bash $0 --uninstall"
