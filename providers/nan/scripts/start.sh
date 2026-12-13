#!/usr/bin/env bash
# Start the relay from the artifact the platform renders.
#
# The artifact is the only source of limits, so this script refuses to invent
# one: pass the file the renderer wrote, and the relay itself will refuse to
# start while the gate is declared but not enforcing.
set -euo pipefail

gates="${1:-}"
listen="${2:-127.0.0.1:8083}"

if [ -z "$gates" ]; then
	echo "usage: $0 <gates.json> [listen]" >&2
	echo "" >&2
	echo "Render it first, in the platform repository:" >&2
	echo "  node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <gates.json>" >&2
	exit 2
fi

if [ ! -f "$gates" ]; then
	echo "no gates artifact at $gates" >&2
	exit 2
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
binary="$root/bin/nan-proxy"

if [ ! -x "$binary" ]; then
	echo "build it first: cd $root && go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy" >&2
	exit 2
fi

# exec keeps the pid the operator sees: no wrapper to lose when signalling.
exec "$binary" --gates "$gates" --listen "$listen"
