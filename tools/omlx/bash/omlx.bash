#!/usr/bin/env bash
# omlx — bash extension on top of the omlx binary.
#
# Source it from your shell rc:
#     source /path/to/omlx/bash/omlx.bash
#
# It adds no magic: every function delegates to the binary or to sync-models.sh.
# Bash 3.2 compatible (macOS /bin/bash), also sourceable from zsh.

if [ -n "${BASH_SOURCE:-}" ]; then
    OMLX_PROVIDER_SELF="${BASH_SOURCE[0]}"
else
    OMLX_PROVIDER_SELF="$0"
fi
OMLX_PROVIDER_ROOT=$(cd "$(dirname "$OMLX_PROVIDER_SELF")/.." && pwd)

# Resolve the binary: OMLX_BIN, then this checkout's build output, then PATH.
_omlx_bin() {
    if [ -n "${OMLX_BIN:-}" ]; then
        printf '%s\n' "$OMLX_BIN"
        return 0
    fi
    local candidate
    for candidate in \
        "$OMLX_PROVIDER_ROOT/target/release/omlx-client" \
        "$OMLX_PROVIDER_ROOT/target/debug/omlx-client"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    if command -v omlx-client >/dev/null 2>&1; then
        command -v omlx-client
        return 0
    fi
    return 1
}

omlx() {
    local bin
    if ! bin=$(_omlx_bin); then
        printf 'omlx-client: no binary found. Build it with: cargo build --release --manifest-path %s/Cargo.toml\n' \
            "$OMLX_PROVIDER_ROOT" >&2
        return 127
    fi
    "$bin" "$@"
}

# What is the local server offering right now?
omlx-models() {
    omlx models "$@"
}

# One prompt against the local model.
omlx-chat() {
    omlx chat "$@"
}

# Refresh the omlx provider block in Pi's models.json from live discovery.
# Optional adapter: only present when the Pi integration is installed.
omlx-sync() {
    local adapter="$OMLX_PROVIDER_ROOT/integrations/pi/sync-models.sh"
    if [ ! -f "$adapter" ]; then
        printf 'omlx-sync: the Pi adapter is not installed (%s)\n' "$adapter" >&2
        printf 'omlx-sync: everything else works with any OpenAI client via `omlx serve`\n' >&2
        return 127
    fi
    bash "$adapter" "$@"
}

omlx-health() {
    omlx models --json >/dev/null 2>&1 &&
        printf 'omlx: reachable\n' ||
        { printf 'omlx: unreachable (is OMLX running?)\n' >&2; return 1; }
}
