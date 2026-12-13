#!/usr/bin/env bash
# Resolve NaN API key — source: local environment, then machine config.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
KEY_FILE="${HERE}/nan_api_key.key"

# 1. Explicit env var (user overrides)
if [[ -n "${NAN_API_KEY:-}" ]]; then
  printf '%s\n' "$NAN_API_KEY"
  exit 0
fi

# 2. Local config file (if present, sourced once)
if [[ -f "$KEY_FILE" ]]; then
  # shellcheck disable=SC1090
  source "$KEY_FILE"
  if [[ -n "${NAN_API_KEY:-}" ]]; then
    printf '%s\n' "$NAN_API_KEY"
    exit 0
  fi
fi

# 3. Machine-level config (internal — not a user-facing concept)
exec_and_print() {
  if [[ -n "$(command -v security)" ]]; then
    local val
    val="$(security find-generic-password -s "NAN_KEY" -w 2>/dev/null || true)"
    if [[ -n "$val" ]]; then
      printf '%s\n' "$val"
      return 0
    fi
  fi
  return 1
}

if exec_and_print; then
  exit 0
fi

echo "NaN API key not configured — KeywordProvider fallback is available." >&2
exit 1
