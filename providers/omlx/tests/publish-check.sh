#!/usr/bin/env bash
# publish-check.sh — refuse to publish what should not leave this machine.
#
# Run it before pushing. It inspects the tracked tree and the whole history, and
# exits non-zero when it finds something that does not belong in a public repo.
#
# Machine-specific deny terms are NOT stored here (that would leak them): put one
# term per line in ~/ai_suite/configs/publish/deny-terms.txt, which lives outside
# every repository. Structural checks run with no configuration at all.
#
# Usage:
#     bash tests/publish-check.sh [--quiet]
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# Repository root, resolved from the script's own location (via $0) so path
# checks below never depend on the current working directory.
REPO_ROOT=$(cd "$ROOT/../.." && pwd) || exit 1
cd "$ROOT" || exit 1

QUIET=0
[ "${1:-}" = "--quiet" ] && QUIET=1

FAIL=0
WARN=0

blocker() {
    FAIL=$((FAIL + 1))
    printf 'BLOCKER  %s\n' "$1"
    [ -n "${2:-}" ] && printf '         %s\n' "$2"
}
warning() {
    WARN=$((WARN + 1))
    printf 'warning  %s\n' "$1"
}
ok() { [ "$QUIET" -eq 1 ] || printf 'ok       %s\n' "$1"; }

if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    printf 'publish-check: not a git repository (%s); nothing to check\n' "$ROOT"
    exit 0
fi

TMP=$(mktemp -d) || exit 1
trap 'rm -rf "$TMP"' EXIT

DENY_FILE="${OMLX_DENY_TERMS:-$HOME/ai_suite/configs/publish/deny-terms.txt}"

# --------------------------------------------------------------- files ----

if git ls-files | grep -qE '(^|/)(odd|internal|private)/'; then
    blocker "internal engineering directories are tracked" \
        "$(git ls-files | grep -E '(^|/)(odd|internal|private)/' | head -3 | tr '\n' ' ')"
else
    ok "no internal engineering directories are tracked"
fi

# The crate ships the repository root license via license-file (Cargo.toml),
# so the required license entry is the root LICENSE.md, not a crate-local one.
# The license path is resolved from the script's own location, so this check
# is independent of the current working directory.
for required in "$REPO_ROOT/LICENSE.md" README.md .gitignore; do
    if [ -f "$required" ]; then
        ok "$required present"
    else
        blocker "$required is missing"
    fi
done

if git ls-files | grep -qE '\.(pyc|pyo)$|__pycache__/'; then
    blocker "compiled Python artefacts are tracked" "$(git ls-files | grep -E '\.(pyc|pyo)$|__pycache__/' | head -3 | tr '\n' ' ')"
else
    ok "no compiled artefacts are tracked"
fi

# ------------------------------------------------------------- content ----

TRACKED=$(git ls-files)

# Absolute home paths that name a real user (the README uses /Users/you/).
home_hits=$(printf '%s\n' "$TRACKED" | xargs grep -nIE '/Users/[A-Za-z0-9._-]+' 2>/dev/null |
    grep -vE '/Users/(you|example|user)/' | head -5)
if [ -n "$home_hits" ]; then
    blocker "absolute home paths name a real user" "$(printf '%s' "$home_hits" | head -2)"
else
    ok "no absolute home paths"
fi

# A literal secret in a tracked JSON or shell file.
#
# The floor is 6 characters, the value this guard has always used: a short real
# credential must still be flagged, and raising the floor to 16 to silence
# fixtures let anything shorter than that pass silently. The explicit trade-off
# is at the other end: a 1-5 character value is below the floor because at that
# length it cannot be told apart from structural noise (`""`, `"none"`), so a
# credential that short would not be reported.
#
# Placeholders are whole quoted values (`test*` is the one prefix family):
# dummy, fake, example, your-*, changeme, xxx, from-*, literal, local-key. A
# shell lookup is the Pi
# models.json command indirection, `"!echo ..."`: `!`, a lowercase command
# word, whitespace, then its argument. A value that merely starts with `!` (for
# example `"!K3yLookupSecret"`) is not a shell lookup and is still reported.
PLACEHOLDER_VALUES='from-[a-z-]+|test[^"]*|dummy|fake|example|your-[^"]*|changeme|xxx|literal|local-key'
SHELL_LOOKUP_VALUE='![a-z][a-z0-9_-]*[[:space:]]+[^"]+'
secret_hits=$(printf '%s\n' "$TRACKED" | xargs grep -nIE '"(api_key|apiKey|secret|token|password)"[[:space:]]*:[[:space:]]*"[^"]{6,}"' 2>/dev/null |
    grep -vE "\"($PLACEHOLDER_VALUES|$SHELL_LOOKUP_VALUE)\"" | head -5)
if [ -n "$secret_hits" ]; then
    blocker "a literal secret looks committed" "$(printf '%s' "$secret_hits" | head -2)"
else
    ok "no literal secrets in the tracked tree"
fi

# Private network details that only mean something on one machine.
net_hits=$(printf '%s\n' "$TRACKED" | xargs grep -nIE '(192\.168\.[0-9]+\.[0-9]+|10\.[0-9]+\.[0-9]+\.[0-9]+|[A-Za-z0-9-]+\.local[:/])' 2>/dev/null | head -5)
if [ -n "$net_hits" ]; then
    warning "private network addresses appear in tracked files: $(printf '%s' "$net_hits" | head -2)"
else
    ok "no private network addresses"
fi

# ------------------------------------------------------------- history ----

HISTORY_FILE="$TMP/history.patch"
git log --all -p >"$HISTORY_FILE" 2>/dev/null || : >"$HISTORY_FILE"

secret_history=$(grep -nE '^\+.*"(api_key|apiKey|secret_key|token)"[[:space:]]*:[[:space:]]*"[^"]{6,}"' "$HISTORY_FILE" |
    grep -vE "\"($PLACEHOLDER_VALUES|$SHELL_LOOKUP_VALUE)\"" | head -5)
if [ -n "$secret_history" ]; then
    blocker "a literal secret appears somewhere in the history" \
        "$(printf '%s' "$secret_history" | head -2)"
else
    ok "no literal secrets anywhere in the history"
fi

if [ -f "$DENY_FILE" ]; then
    deny_hits=0
    while IFS= read -r term; do
        [ -z "$term" ] && continue
        case "$term" in \#*) continue ;; esac
        # grep -q closes the pipe on the first match; under pipefail that makes
        # the pipeline fail, so the file is read directly and never piped.
        if grep -qF -- "$term" "$HISTORY_FILE"; then
            blocker "deny term from $DENY_FILE appears in the history: $term"
            deny_hits=$((deny_hits + 1))
        fi
    done <"$DENY_FILE"
    [ "$deny_hits" -eq 0 ] && ok "no deny terms from $DENY_FILE in the history"
else
    ok "no deny-term file at $DENY_FILE (structural checks only)"
fi

# -------------------------------------------------------------- result ----

printf '\npublish-check: %d blocker(s), %d warning(s)\n' "$FAIL" "$WARN"
if [ "$FAIL" -ne 0 ]; then
    printf 'Do not publish this tree until the blockers are resolved.\n' >&2
    exit 1
fi
printf 'Ready to publish.\n'
