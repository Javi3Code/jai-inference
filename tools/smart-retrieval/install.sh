#!/usr/bin/env bash
# Install smart-retrieval into the Pi agent home so Gentle Shell can use it.
#
#   ./install.sh              install (idempotent)
#   ./install.sh --dry-run    show what would change, touch nothing
#   ./install.sh --uninstall  remove the extension and installed skills, keep your settings file
#
# Nothing here needs root, and nothing outside ~/.pi/agent, this repository's
# .agents/ directory (skills installed from skills/, which is local agent state)
# is touched. An existing settings file is never overwritten.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PI_HOME="${PI_HOME:-$HOME/.pi/agent}"
EXT_DST="$PI_HOME/extensions/smart-retrieval"
SETTINGS="$PI_HOME/smart-retrieval.json"
AGENTS_SKILLS="$REPO_ROOT/.agents/skills"
PYTHON="${PYTHON:-python3}"

DRY=0
UNINSTALL=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY=1 ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help) sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

say() { printf '%s\n' "$*"; }
run() { if [ "$DRY" = 1 ]; then say "  would: $*"; else "$@"; fi; }

# Sanity: the pieces the extension shells out to must exist here.
for required in tools/settings_bridge.py tools/smart_retrieval_mcp.py src/smart_retrieval.py; do
  [ -f "$REPO_ROOT/$required" ] || { echo "error: $required missing — is this the repository root?" >&2; exit 1; }
done

if [ "$UNINSTALL" = 1 ]; then
  say "removing $EXT_DST"
  run rm -rf "$EXT_DST"
  # Remove only the skill directories this installer created (those with a
  # skills/<name>/ source). Any other directory under .agents/skills/ belongs
  # to agent state this script does not own and is never touched.
  if [ -d "$AGENTS_SKILLS" ]; then
    for skill in "$REPO_ROOT"/skills/*/; do
      name="$(basename "$skill")"
      say "removing installed skill $AGENTS_SKILLS/$name"
      run rm -rf "$AGENTS_SKILLS/$name"
    done
  fi
  say "kept $SETTINGS (delete it yourself if you want the settings gone)"
  exit 0
fi

say "repository : $REPO_ROOT"
say "pi home    : $PI_HOME"
say "extension  : $EXT_DST"
say "settings   : $SETTINGS"

say ""
say "1/5 installing the local agent skills (skills/ -> .agents/skills/)"
if compgen -G "$REPO_ROOT/skills/*/" >/dev/null; then
  for skill in "$REPO_ROOT"/skills/*/; do
    name="$(basename "$skill")"
    run mkdir -p "$AGENTS_SKILLS/$name"
    run cp -R "$skill." "$AGENTS_SKILLS/$name/"
  done
else
  say "  no skills/ directories found; nothing to install"
fi

say ""
say "2/5 installing the extension files"
run mkdir -p "$EXT_DST"
for f in index.ts settings.example.json README.md; do
  run cp "$REPO_ROOT/pi/smart-retrieval/$f" "$EXT_DST/$f"
done
# Key helper: the extension resolves it at <ext>/scripts (installed) or repo scripts/.
run mkdir -p "$EXT_DST/scripts"
run cp "$REPO_ROOT/scripts/nan_api_key.sh" "$EXT_DST/scripts/nan_api_key.sh"
run chmod +x "$EXT_DST/scripts/nan_api_key.sh"

say ""
say "3/5 writing settings (never overwriting an existing file)"
if [ -f "$SETTINGS" ]; then
  say "  exists, left alone: $SETTINGS"
else
  # repoRoot is mandatory for a copied install: a copy has no relative route home.
  if [ "$DRY" = 1 ]; then
    say "  would write $SETTINGS with repoRoot=$REPO_ROOT"
  else
    "$PYTHON" - "$REPO_ROOT/pi/smart-retrieval/settings.example.json" "$SETTINGS" "$REPO_ROOT" <<'PY'
import json, sys
src, dst, root = sys.argv[1], sys.argv[2], sys.argv[3]
data = json.load(open(src, encoding="utf-8"))
data["repoRoot"] = root
with open(dst, "w", encoding="utf-8") as fh:
    json.dump(data, fh, indent=2)
    fh.write("\n")
PY
    say "  wrote $SETTINGS (repoRoot=$REPO_ROOT)"
  fi
fi

say ""
say "4/5 validating the settings against the real schema"
if [ "$DRY" = 1 ]; then
  say "  would run: settings_bridge.py $SETTINGS"
else
  if ! "$PYTHON" "$REPO_ROOT/tools/settings_bridge.py" "$SETTINGS" >/dev/null; then
    echo "error: settings failed validation (see message above)" >&2
    exit 1
  fi
  say "  valid"
fi

say ""
say "5/5 end-to-end smoke test (one real call, no Pi needed)"
if [ "$DRY" = 1 ]; then
  say "  would run: settings_bridge.py $SETTINGS --call smart_search"
else
  out="$("$PYTHON" "$REPO_ROOT/tools/settings_bridge.py" "$SETTINGS" \
        --call smart_search --args '{"query":"smoke test","keyword_results":[{"id":1,"title":"t","content":"c","keyword_score":1.0}]}')"
  case "$out" in
    *"hybrid_score"*) say "  ok: returned a ranked result with the full contract" ;;
    *) echo "error: unexpected output: $out" >&2; exit 1 ;;
  esac
fi

say ""
say "done."
say ""
say "Next: reload the Pi session (new tools appear without reinstalling). Then:"
say "  - the tools are 'smart_search' and 'find_related' (transport=native)"
say "  - to switch to the MCP route, set \"transport\": \"mcp\" in $SETTINGS"
say "  - to turn the plugin off without uninstalling, set \"enabled\": false"
say "  - to undo: $0 --uninstall"
