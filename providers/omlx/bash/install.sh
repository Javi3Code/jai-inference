#!/usr/bin/env bash
# install.sh — put omlx-client on PATH, wire the shell extension and, with
# --launchd, install the launchd agent that serves it.
#
# Idempotent: running it twice changes nothing. Every step says what it did. It
# never overwrites an existing launchd agent, and it never prints the contents
# of the machine-local config.
#
# Usage:
#     bash bash/install.sh [--dry-run] [--uninstall] [--launchd] [--no-build] [--prefix DIR]
#
#     --dry-run     print what it would write; change nothing
#     --uninstall   remove the binary, the launchd agent, the rc block, the
#                   subagent and its routing key
#     --launchd     install or refresh the launchd agent
#                   com.javitxy.omlx-client-serve running `omlx-client serve`
#     --no-build    reuse the existing release binary even when it is stale;
#                   by default the build step rebuilds when the candidate is
#                   missing or any file it links has an mtime not older than
#                   the candidate's: every file under the linked crate roots
#                   (target/ and .git pruned), same second included (S9/S12)
#     --no-canary   skip the canary that proves the candidate; preflight, the
#                   new-vnode replacement and the post-deploy check still run
#     --prefix DIR  install prefix (same as OMLX_INSTALL_PREFIX)
#
# Environment:
#     OMLX_INSTALL_PREFIX  where the binary goes (default ~/.local/bin)
#     OMLX_RC_FILE         shell rc to edit (default ~/.zshrc)
#     OMLX_GENTLE_DIR      Gentle install (default ~/.gentle-shell)
#     OMLX_CONFIG          client config (default ~/ai_suite/configs/omlx/env.json)
#     OMLX_PLIST_DIR       launchd agents directory (default ~/Library/LaunchAgents)
#     OMLX_LOG_DIR         launchd log directory (default ~/Library/Logs)
#     OMLX_REQUEST_LOG     request log passed to the agent
#                          (default ~/omlx-requests.jsonl)
#     OMLX_BUILD_BIN       candidate artifact (default: the release build under
#                          the checkout)
#     OMLX_CANARY_PORT     first port tried by the canary (default 18811); never
#                          8000 (the model server) and never 8082 (the proxy)
#     OMLX_SERVE_PORT      port the agent serves (default serve.port in the
#                          client config, else 8082)
#     OMLX_VERIFY_ATTEMPTS attempts per bounded check (default 40)
#     OMLX_VERIFY_DELAY    seconds between those attempts (default 0.25)
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PREFIX="${OMLX_INSTALL_PREFIX:-$HOME/.local/bin}"
RC_FILE="${OMLX_RC_FILE:-$HOME/.zshrc}"
GENTLE_DIR="${OMLX_GENTLE_DIR:-$HOME/.gentle-shell}"
CONFIG="${OMLX_CONFIG:-$HOME/ai_suite/configs/omlx/env.json}"
LABEL="com.javitxy.omlx-client-serve"
PLIST_DIR="${OMLX_PLIST_DIR:-$HOME/Library/LaunchAgents}"
PLIST="$PLIST_DIR/$LABEL.plist"
LOG_DIR="${OMLX_LOG_DIR:-$HOME/Library/Logs}"
REQUEST_LOG="${OMLX_REQUEST_LOG:-$HOME/omlx-requests.jsonl}"
AGENT_NAME="omlx-docs"
AGENT_SOURCE="$ROOT/integrations/pi/agents/$AGENT_NAME.md"
EXTENSION="$ROOT/bash/omlx.bash"
BLOCK_BEGIN="# >>> omlx-client >>>"
BLOCK_END="# <<< omlx-client <<<"
DRY_RUN=0
UNINSTALL=0
LAUNCHD=0
DO_BUILD=1
CANARY=1
# Set by keep_previous: the rollback copy, empty when there was nothing served.
PREVIOUS=""
# Set by manage_launchd / agent_runs_ours: 1 when an agent manages this prefix.
AGENT_MANAGED=0
VERIFY_ATTEMPTS="${OMLX_VERIFY_ATTEMPTS:-40}"
VERIFY_DELAY="${OMLX_VERIFY_DELAY:-0.25}"
CANARY_PORT_BASE="${OMLX_CANARY_PORT:-18811}"
case "$VERIFY_ATTEMPTS" in '' | *[!0-9]*) VERIFY_ATTEMPTS=40 ;; esac
case "$CANARY_PORT_BASE" in '' | *[!0-9]*) CANARY_PORT_BASE=18811 ;; esac

# The candidate artifact: the release build of this crate. A workspace build (the
# usual checkout) writes to the repository target directory, a standalone one
# beside the crate, so both are resolved and the first executable one wins.
# OMLX_BUILD_BIN names one directly, which is the only honest way to prove the
# canary path without building.
resolve_artifact() {
    local candidate
    if [ -n "${OMLX_BUILD_BIN:-}" ]; then
        printf '%s\n' "$OMLX_BUILD_BIN"
        return 0
    fi
    for candidate in "$ROOT/target/release/omlx-client" \
        "$ROOT/../../target/release/omlx-client"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    printf '%s\n' "$ROOT/target/release/omlx-client"
}

BUILT="$(resolve_artifact)"

# The directories whose sources the binary links: the crate itself plus every
# path dependency declared in its Cargo.toml, so a new linked workspace crate
# (rate-limiter-adapter, loop-guard, ...) is covered without editing this
# installer.
linked_source_roots() {
    local manifest="$ROOT/Cargo.toml" dep
    printf '%s\n' "$ROOT"
    [ -f "$manifest" ] || return 0
    while IFS= read -r dep; do
        [ -n "$dep" ] || continue
        case "$dep" in
            /*) printf '%s\n' "$dep" ;;
            *) printf '%s\n' "$ROOT/$dep" ;;
        esac
    done < <(sed -n 's/.*path[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$manifest")
}

# True when any file under the linked roots has an mtime not older than the
# candidate: a deploy must never ship a binary older than the sources it links
# (S9). The scan covers every file under the roots (target/ and .git pruned),
# not only *.rs and Cargo.toml, so no linked source or asset can change without
# a rebuild (S12). The comparison is >= at second granularity, so a source
# edited in the same second as the candidate build also counts as stale
# (find -newer is strict and misses that corner, S12). Only --no-build reuses
# such a candidate.
candidate_is_stale() {
    local built="$1" dir newest built_mtime
    built_mtime="$(stat -f '%m' "$built" 2>/dev/null)" || return 1
    [ -n "$built_mtime" ] || return 1
    while IFS= read -r dir; do
        [ -d "$dir" ] || continue
        newest="$(find "$dir" -type d \( -name target -o -name .git \) -prune -o \
            -type f ! -samefile "$built" -exec stat -f '%m' {} + 2>/dev/null \
            | sort -rn | head -n 1)"
        if [ -n "$newest" ] && [ "$newest" -ge "$built_mtime" ]; then
            return 0
        fi
    done < <(linked_source_roots)
    return 1
}

# Prints the header comment only: stop at the first non-comment line, so the
# help can never leak source code the way a fixed line range did.
usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --launchd) LAUNCHD=1 ;;
        --no-build) DO_BUILD=0 ;;
        --no-canary) CANARY=0 ;;
        --prefix)
            [ $# -ge 2 ] && [ -n "${2:-}" ] || { printf 'install: --prefix needs a directory\n' >&2; exit 2; }
            PREFIX="$2"
            shift
            ;;
        --prefix=*)
            [ -n "${1#--prefix=}" ] || { printf 'install: --prefix needs a directory\n' >&2; exit 2; }
            PREFIX="${1#--prefix=}"
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'install: unknown argument %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

say() { printf '%s\n' "$1"; }
did() { printf 'install: %s\n' "$1"; }
would() { printf 'install: would %s\n' "$1"; }

run() {
    if [ "$DRY_RUN" -eq 1 ]; then
        would "$1"
    else
        shift
        "$@"
        did "done"
    fi
}

# --------------------------------------------------------------- launchd ---

# The agent is what keeps `omlx-client serve` running. It is written only with
# --launchd, only when absent, and --uninstall removes it when it runs our
# binary. This function never restarts it: replacing the binary and restarting
# are separate steps, so a bootstrap failure can still roll the binary back
# (S5). `launchctl kickstart -k` is never used: it reuses the cached signature
# and launchd refuses the job with OS_REASON_CODESIGNING.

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
        <string>$PREFIX/omlx-client</string>
        <string>serve</string>
        <string>--request-log</string>
        <string>$REQUEST_LOG</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>$HOME</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>$LOG_DIR/omlx-client-serve.log</string>
    <key>StandardErrorPath</key>
    <string>$LOG_DIR/omlx-client-serve.err.log</string>
</dict>
</plist>
PLIST
}

# Prints the executable an existing agent runs; nothing when it cannot be read.
# It never prints any other field, so a log path or a HOME value stays put.
launchd_owner() {
    [ -f "$PLIST" ] || return 0
    command -v plutil >/dev/null 2>&1 || return 0
    plutil -extract ProgramArguments.0 raw -o - "$PLIST" 2>/dev/null || true
}

manage_launchd() {
    local owner
    owner="$(launchd_owner)"
    if [ -f "$PLIST" ]; then
        if [ "$owner" != "$PREFIX/omlx-client" ]; then
            printf 'install: %s runs %s, not %s; left it alone\n' \
                "$PLIST" "${owner:-an unreadable path}" "$PREFIX/omlx-client" >&2
            printf 'install: to replace it: launchctl bootout gui/%s/%s, remove %s, then re-run with --launchd\n' \
                "$UID" "$LABEL" "$PLIST" >&2
            return 0
        fi
        say "install: launchd agent $LABEL already runs $PREFIX/omlx-client"
        AGENT_MANAGED=1
    elif [ "$DRY_RUN" -eq 1 ]; then
        would "create $LOG_DIR"
        would "write the launchd agent $PLIST (label $LABEL, runs $PREFIX/omlx-client serve)"
        AGENT_MANAGED=1
    else
        mkdir -p "$PLIST_DIR" "$LOG_DIR" || exit 1
        plist_text >"$PLIST" || exit 1
        did "wrote the launchd agent $PLIST (label $LABEL)"
        AGENT_MANAGED=1
    fi
}

# True when an installed agent already runs the binary this prefix serves, so a
# plain install refreshes what the agent maps instead of leaving it on the old
# vnode.
agent_runs_ours() {
    [ -f "$PLIST" ] || return 1
    [ "$(launchd_owner)" = "$PREFIX/omlx-client" ]
}

# --------------------------------------------------------------- uninstall ---

if [ "$UNINSTALL" -eq 1 ]; then
    owner="$(launchd_owner)"
    if [ "$DRY_RUN" -eq 1 ]; then
        would "remove $PREFIX/omlx-client"
        if [ -f "$PLIST" ] && [ "$owner" != "$PREFIX/omlx-client" ]; then
            say "install: $PLIST runs ${owner:-an unreadable path}; it would be left alone"
        else
            would "stop the launchd agent $LABEL and remove $PLIST"
        fi
        would "remove the omlx-client block from $RC_FILE"
        exit 0
    fi
    if [ -f "$PLIST" ] && [ "$owner" != "$PREFIX/omlx-client" ]; then
        say "install: left $PLIST alone (it runs ${owner:-an unreadable path}, not $PREFIX/omlx-client)"
    else
        launchctl bootout "gui/$UID/$LABEL" 2>/dev/null || true
        did "stopped the launchd agent $LABEL (if it was loaded)"
        if [ -f "$PLIST" ]; then rm -f "$PLIST" && did "removed $PLIST"; fi
    fi
    rm -f "$PREFIX/omlx-client" && did "removed $PREFIX/omlx-client"
    if [ -f "$RC_FILE" ] && grep -qF "$BLOCK_BEGIN" "$RC_FILE"; then
        python3 - "$RC_FILE" "$BLOCK_BEGIN" "$BLOCK_END" <<'PY'
import sys

path, begin, end = sys.argv[1], sys.argv[2], sys.argv[3]
with open(path, encoding="utf-8") as handle:
    lines = handle.readlines()
out, skipping = [], False
for line in lines:
    if line.strip() == begin:
        skipping = True
        continue
    if line.strip() == end:
        skipping = False
        continue
    if not skipping:
        out.append(line)
with open(path, "w", encoding="utf-8") as handle:
    handle.writelines(out)
PY
        did "removed the omlx-client block from $RC_FILE"
    fi
    if [ -f "$GENTLE_DIR/agent/agents/$AGENT_NAME.md" ]; then
        rm -f "$GENTLE_DIR/agent/agents/$AGENT_NAME.md" && did "removed the $AGENT_NAME subagent"
    fi
    if [ -f "$GENTLE_DIR/agent/models.json" ]; then
        python3 - "$GENTLE_DIR/agent/models.json" "$AGENT_NAME" <<'PY2'
import json
import os
import sys

path, agent = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)
if agent in data:
    del data[agent]
    mode = os.stat(path).st_mode & 0o777
    temporary = path + ".tmp"
    with open(temporary, "w", encoding="utf-8") as handle:
        json.dump(data, handle, indent=2, ensure_ascii=False)
        handle.write("\n")
    os.chmod(temporary, mode)
    os.replace(temporary, path)
    print("install: removed the %s routing" % agent)
PY2
    fi
    say "install: uninstalled (your config in ~/ai_suite was left alone)"
    exit 0
fi

# ------------------------------------------------------------------- build ---

if [ "$DO_BUILD" -eq 1 ]; then
    STALE=0
    if [ -x "$BUILT" ] && candidate_is_stale "$BUILT"; then
        STALE=1
        say "install: workspace sources are newer than $BUILT; the candidate is stale"
    fi
    if [ -x "$BUILT" ] && [ "$STALE" -eq 0 ]; then
        say "install: binary already built"
    elif [ "$DRY_RUN" -eq 1 ]; then
        would "build with cargo build --release"
    else
        say "install: building (cargo build --release)"
        if ! cargo build --release --manifest-path "$ROOT/Cargo.toml" >/dev/null 2>&1; then
            printf 'install: the build failed; run cargo build --release to see why\n' >&2
            exit 1
        fi
        did "built $BUILT"
    fi
fi

# ------------------------------------------------- preflight (fail closed) ---
# Nothing below may touch the served binary until the candidate is known to be
# there and executable. This is the incident this step prevents: a redeploy ran
# `rm -f` on the served binary, the copy failed, and the proxy stayed down with
# ECONNREFUSED until it was restored by hand.

if [ ! -x "$BUILT" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        say "install: preflight would fail: no executable candidate at $BUILT"
        say "install: it would leave $PREFIX/omlx-client untouched"
    else
        printf 'install: preflight failed: no executable candidate at %s\n' "$BUILT" >&2
        printf 'install: %s was left untouched; build it first: cargo build --release\n' \
            "$PREFIX/omlx-client" >&2
        exit 1
    fi
elif [ "$DRY_RUN" -eq 0 ]; then
    say "install: preflight: $BUILT is executable"
fi

# ------------------------------------------------------------------ canary ---
# The candidate proves itself before it can replace anything: it listens on a
# disposable port, answers /healthz and /v1/models, and is stopped again. No model
# is loaded and the live agent is not disturbed.

port_in_use() {
    command -v lsof >/dev/null 2>&1 || return 1
    lsof -nP -iTCP:"$1" -sTCP:LISTEN >/dev/null 2>&1
}

# Prints the first free port from the base upward, skipping the model server's
# port and the served proxy's. Fails when the whole window is taken.
free_port() {
    local port="$1" tries=0
    while [ "$tries" -lt 32 ]; do
        case "$port" in
            8000 | 8082) ;;
            *)
                if ! port_in_use "$port"; then
                    printf '%s\n' "$port"
                    return 0
                fi
                ;;
        esac
        port=$((port + 1))
        tries=$((tries + 1))
    done
    return 1
}

# 0 when the URL answers 2xx: curl -f turns every other status into a non-zero
# exit, so the response body is never parsed.
http_ok() {
    curl -fsS -o /dev/null --max-time 2 "$1" >/dev/null 2>&1
}

# Bounded attempts on the real service, never an open wait. The delay is a
# variable so a test can drive this loop with 0.
service_answers() {
    local port="$1" attempt=0
    while [ "$attempt" -lt "$VERIFY_ATTEMPTS" ]; do
        attempt=$((attempt + 1))
        if http_ok "http://127.0.0.1:$port/healthz"; then
            return 0
        fi
        sleep "$VERIFY_DELAY"
    done
    return 1
}

canary() {
    local port pid attempt=0 answered=1
    if ! port="$(free_port "$CANARY_PORT_BASE")"; then
        printf 'install: canary failed: no free port from %s; %s was left untouched\n' \
            "$CANARY_PORT_BASE" "$PREFIX/omlx-client" >&2
        exit 1
    fi
    "$BUILT" serve --port "$port" >/dev/null 2>&1 &
    pid=$!
    while [ "$attempt" -lt "$VERIFY_ATTEMPTS" ]; do
        attempt=$((attempt + 1))
        # A candidate that died cannot answer later: stop instead of waiting out
        # the budget.
        if ! kill -0 "$pid" 2>/dev/null; then
            break
        fi
        if http_ok "http://127.0.0.1:$port/healthz" \
            && http_ok "http://127.0.0.1:$port/v1/models"; then
            answered=0
            break
        fi
        sleep "$VERIFY_DELAY"
    done
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null || true
    if [ "$answered" -ne 0 ]; then
        printf 'install: canary failed: the candidate did not answer /healthz and /v1/models on port %s\n' \
            "$port" >&2
        printf 'install: %s was left untouched; the previous binary still serves\n' \
            "$PREFIX/omlx-client" >&2
        exit 1
    fi
    did "canary passed: the candidate answered /healthz and /v1/models on port $port"
}

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$CANARY" -eq 1 ]; then
        would "start $BUILT on the first free port from $CANARY_PORT_BASE, require GET /healthz and GET /v1/models to answer 2xx, then stop it"
    else
        say "install: --no-canary: it would skip the canary and keep preflight, the replace and the post-deploy check"
    fi
elif [ "$CANARY" -eq 1 ]; then
    canary
else
    say "install: --no-canary: skipped the canary; preflight, the new-vnode replace and the post-deploy check still run"
fi

# -------------------------------------------------- replace (new vnode) ---
# The served binary is replaced through a new vnode: the candidate is written
# beside it, its mode is set, and it is renamed onto the path. Copying or
# installing over a binary the running agent maps leaves the old inode's
# signature attached to new content, and launchd then refuses the job with
# OS_REASON_CODESIGNING.

keep_previous() {
    local temporary="$PREFIX/.omlx-client.previous"
    PREVIOUS=""
    [ -f "$PREFIX/omlx-client" ] || return 0
    if ! install -m 755 "$PREFIX/omlx-client" "$temporary"; then
        printf 'install: cannot keep a copy of %s; left it untouched\n' "$PREFIX/omlx-client" >&2
        return 1
    fi
    PREVIOUS="$temporary"
    did "kept the previous binary at $PREVIOUS for the rollback"
}

replace_binary() {
    local temporary="$PREFIX/.omlx-client.new"
    if ! install -m 755 "$BUILT" "$temporary"; then
        printf 'install: cannot write %s; %s was left untouched\n' \
            "$temporary" "$PREFIX/omlx-client" >&2
        exit 1
    fi
    if ! mv -f "$temporary" "$PREFIX/omlx-client"; then
        printf 'install: cannot move %s onto %s; the served binary was left untouched\n' \
            "$temporary" "$PREFIX/omlx-client" >&2
        printf 'install: %s is left in place for inspection\n' "$temporary" >&2
        exit 1
    fi
    did "replaced $PREFIX/omlx-client through a new vnode"
}

if [ "$DRY_RUN" -eq 1 ]; then
    would "keep the current binary at $PREFIX/.omlx-client.previous (when one is served) for the rollback"
    would "write $PREFIX/.omlx-client.new and mv it onto $PREFIX/omlx-client (a new vnode, never a copy over the live binary)"
else
    mkdir -p "$PREFIX" || exit 1
    keep_previous || exit 1
    replace_binary
fi

# --------------------------------------- restart, verify and roll back ---
# bootout + bootstrap, never kickstart: kickstart reuses the cached signature.
# The real service is verified with bounded attempts, and a failed upgrade must
# never leave the proxy down: the previous binary goes back through the same
# new-vnode rule and the install exits non-zero naming the rollback.

# The port the agent serves. Its arguments carry no --port, so the value comes
# from serve.port in the client config; only that number is ever read, never any
# other field. A missing or unreadable config falls back to the documented
# default.
serve_port() {
    local port=""
    case "${OMLX_SERVE_PORT:-}" in
        '' | *[!0-9]*) ;;
        *)
            printf '%s\n' "$OMLX_SERVE_PORT"
            return 0
            ;;
    esac
    if [ -f "$CONFIG" ] && command -v python3 >/dev/null 2>&1; then
        port="$(python3 - "$CONFIG" <<'PY' 2>/dev/null
import json
import sys

path = sys.argv[1]
try:
    with open(path, encoding="utf-8") as handle:
        print(json.load(handle).get("serve", {}).get("port", ""))
except (OSError, ValueError, AttributeError):
    print("")
PY
)"
    fi
    case "$port" in
        '' | *[!0-9]*) printf '8082\n' ;;
        *) printf '%s\n' "$port" ;;
    esac
}

restart_agent() {
    launchctl bootout "gui/$UID/$LABEL" 2>/dev/null || true
    if launchctl bootstrap "gui/$UID" "$PLIST"; then
        did "restarted the launchd agent $LABEL"
        return 0
    fi
    printf 'install: launchctl bootstrap failed; check %s\n' "$PLIST" >&2
    return 1
}

# Puts the previous binary back, restarts, verifies the restored service, and
# always exits non-zero: a failed upgrade is a failure, named as one.
restore_previous() {
    local port="$1"
    if [ -z "$PREVIOUS" ] || [ ! -f "$PREVIOUS" ]; then
        printf 'install: rollback: no previous binary to restore; %s stays in place\n' \
            "$PREFIX/omlx-client" >&2
        exit 1
    fi
    printf 'install: rollback: restoring the previous binary from %s\n' "$PREVIOUS" >&2
    if ! mv -f "$PREVIOUS" "$PREFIX/omlx-client"; then
        printf 'install: rollback failed: cannot move %s onto %s\n' \
            "$PREVIOUS" "$PREFIX/omlx-client" >&2
        exit 1
    fi
    did "rollback: restored the previous binary"
    if ! restart_agent; then
        printf 'install: rollback: the agent did not restart; check %s\n' "$PLIST" >&2
        exit 1
    fi
    if service_answers "$port"; then
        printf 'install: rollback: the restored service answers /healthz on port %s\n' "$port" >&2
        printf 'install: the upgrade did not complete; the previous binary serves again\n' >&2
    else
        printf 'install: rollback: the restored service still does not answer /healthz on port %s\n' \
            "$port" >&2
        printf 'install: check %s and the agent logs in %s\n' "$PLIST" "$LOG_DIR" >&2
    fi
    exit 1
}

post_deploy() {
    local port
    port="$(serve_port)"
    if ! restart_agent; then
        restore_previous "$port"
    fi
    if service_answers "$port"; then
        did "the upgraded service answers /healthz on port $port"
        if [ -n "$PREVIOUS" ] && rm -f "$PREVIOUS"; then
            did "removed the rollback copy $PREVIOUS"
        fi
        return 0
    fi
    printf 'install: the upgraded service did not answer /healthz on port %s\n' "$port" >&2
    restore_previous "$port"
}

if [ "$LAUNCHD" -eq 1 ]; then
    manage_launchd
elif agent_runs_ours; then
    AGENT_MANAGED=1
    say "install: the launchd agent $LABEL manages $PREFIX/omlx-client; it will be restarted"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$AGENT_MANAGED" -eq 1 ]; then
        would "restart the launchd agent $LABEL (bootout + bootstrap, never kickstart)"
        would "verify GET http://127.0.0.1:$(serve_port)/healthz, at most $VERIFY_ATTEMPTS attempts"
        would "on failure: restore $PREFIX/.omlx-client.previous through the same mv, restart the agent, verify again, exit non-zero naming the rollback"
    else
        would "skip the post-deploy check and the rollback: no launchd agent manages $PREFIX/omlx-client"
    fi
elif [ "$AGENT_MANAGED" -eq 1 ]; then
    post_deploy
else
    say "install: no launchd agent manages $PREFIX/omlx-client; skipped the post-deploy check"
fi

case ":$PATH:" in
    *":$PREFIX:"*) say "install: $PREFIX is already on PATH" ;;
    *) say "install: note: add $PREFIX to PATH in your shell rc" ;;
esac

# ------------------------------------------------------------------ config ---

if [ -f "$CONFIG" ]; then
    say "install: config already present at $CONFIG"
elif [ "$DRY_RUN" -eq 1 ]; then
    would "create $CONFIG with bash/init-config.sh"
else
    bash "$ROOT/bash/init-config.sh" >/dev/null 2>&1 && did "created $CONFIG"
fi

# -------------------------------------------------------------- shell block ---

wire_rc() {
    if [ ! -f "$RC_FILE" ]; then
        [ "$DRY_RUN" -eq 1 ] && { would "create $RC_FILE with the omlx-client block"; return; }
        : >"$RC_FILE"
    fi
    if grep -qF "$BLOCK_BEGIN" "$RC_FILE"; then
        say "install: $RC_FILE already sources the extension"
        return
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        would "append the omlx-client block to $RC_FILE"
        return
    fi
    {
        printf '\n%s\n' "$BLOCK_BEGIN"
        printf '# omlx-client: shell commands on top of the OMLX CLI\n'
        printf 'source %s\n' "$EXTENSION"
        printf '%s\n' "$BLOCK_END"
    } >>"$RC_FILE"
    did "appended the omlx-client block to $RC_FILE"
}

wire_rc

# ------------------------------------------------------------- subagent ---

wire_agent() {
    if [ ! -d "$GENTLE_DIR/agent/agents" ]; then
        say "install: no Gentle install at $GENTLE_DIR; skipped the $AGENT_NAME subagent"
        return
    fi
    if [ "$DRY_RUN" -eq 1 ]; then
        would "copy $AGENT_NAME into $GENTLE_DIR/agent/agents"
        would "route $AGENT_NAME to the omlx provider in models.json"
        return
    fi
    install -m 644 "$AGENT_SOURCE" "$GENTLE_DIR/agent/agents/$AGENT_NAME.md" \
        && did "installed the $AGENT_NAME subagent"

    local models="$GENTLE_DIR/agent/models.json"
    [ -f "$models" ] || { say "install: no models.json; skipped routing"; return; }
    python3 - "$models" "$AGENT_NAME" <<'PY2'
import json
import os
import sys

path, agent = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    data = json.load(handle)

if agent in data:
    print("install: %s routing already present" % agent)
    raise SystemExit(0)

provider = data.get("providers", {}).get("omlx")
if not provider or not provider.get("models"):
    print("install: no omlx provider in models.json; skipped routing")
    raise SystemExit(0)

model_id = provider["models"][0].get("id")
data[agent] = {"model": "omlx/%s" % model_id, "thinking": "low"}

mode = os.stat(path).st_mode & 0o777
temporary = path + ".tmp"
with open(temporary, "w", encoding="utf-8") as handle:
    json.dump(data, handle, indent=2, ensure_ascii=False)
    handle.write("\n")
os.chmod(temporary, mode)
os.replace(temporary, path)
print("install: routed %s to omlx/%s (thinking low)" % (agent, model_id))
PY2
}

wire_agent

say ""
say "install: next"
say "  1. open a new shell (or: source $RC_FILE)"
say "  2. omlx-client doctor          # check config, server and Pi wiring"
say "  3. omlx-client chat \"hola\"     # one prompt from the terminal"
say "  4. delegate docs to the local model: subagent '$AGENT_NAME' (thinking low, no API cost)"
say ""
say "install: the proxy (the port comes from serve.port in $CONFIG)"
say "  bash $0 --launchd            # write the launchd agent $LABEL when absent, then restart it"
say "  launchctl print gui/$UID/$LABEL"
say "  bash $0 --uninstall          # stop the agent and remove what this installer wrote"
say ""
say "note: 'omlx' stays the OMLX server CLI; ours is 'omlx-client'."
