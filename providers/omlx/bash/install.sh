#!/usr/bin/env bash
# install.sh — put omlx-client on PATH and wire the shell extension.
#
# Idempotent: running it twice changes nothing. Every step says what it did.
#
# Usage:
#     bash bash/install.sh [--dry-run] [--uninstall] [--no-build] [--prefix DIR]
#
# Environment:
#     OMLX_INSTALL_PREFIX  where the binary goes (default ~/.local/bin)
#     OMLX_RC_FILE         shell rc to edit (default ~/.zshrc)
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PREFIX="${OMLX_INSTALL_PREFIX:-$HOME/.local/bin}"
RC_FILE="${OMLX_RC_FILE:-$HOME/.zshrc}"
GENTLE_DIR="${OMLX_GENTLE_DIR:-$HOME/.gentle-shell}"
AGENT_NAME="omlx-docs"
AGENT_SOURCE="$ROOT/integrations/pi/agents/$AGENT_NAME.md"
EXTENSION="$ROOT/bash/omlx.bash"
BLOCK_BEGIN="# >>> omlx-client >>>"
BLOCK_END="# <<< omlx-client <<<"
DRY_RUN=0
UNINSTALL=0
DO_BUILD=1

usage() {
    sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
}

for argument in "$@"; do
    case "$argument" in
        --dry-run) DRY_RUN=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --no-build) DO_BUILD=0 ;;
        --prefix)
            shift
            PREFIX="${1:-}"
            [ -n "$PREFIX" ] || { printf 'install: --prefix needs a directory\n' >&2; exit 2; }
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf 'install: unknown argument %s\n' "$argument" >&2
            exit 2
            ;;
    esac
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

# --------------------------------------------------------------- uninstall ---

if [ "$UNINSTALL" -eq 1 ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        would "remove $PREFIX/omlx-client"
        would "remove the omlx-client block from $RC_FILE"
        exit 0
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
    if [ -x "$ROOT/target/release/omlx-client" ]; then
        say "install: binary already built"
    elif [ "$DRY_RUN" -eq 1 ]; then
        would "build with cargo build --release"
    else
        say "install: building (cargo build --release)"
        if ! cargo build --release --manifest-path "$ROOT/Cargo.toml" >/dev/null 2>&1; then
            printf 'install: the build failed; run cargo build --release to see why\n' >&2
            exit 1
        fi
        did "built $ROOT/target/release/omlx-client"
    fi
fi

# ------------------------------------------------------------- binary copy ---

if [ "$DRY_RUN" -eq 1 ]; then
    would "copy the binary to $PREFIX/omlx-client"
else
    mkdir -p "$PREFIX" || exit 1
    install -m 755 "$ROOT/target/release/omlx-client" "$PREFIX/omlx-client" || exit 1
    did "installed $PREFIX/omlx-client"
fi

case ":$PATH:" in
    *":$PREFIX:"*) say "install: $PREFIX is already on PATH" ;;
    *) say "install: note: add $PREFIX to PATH in your shell rc" ;;
esac

# ------------------------------------------------------------------ config ---

CONFIG="${OMLX_CONFIG:-$HOME/ai_suite/configs/omlx/env.json}"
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
say "note: 'omlx' stays the OMLX server CLI; ours is 'omlx-client'."
