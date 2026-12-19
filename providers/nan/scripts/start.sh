#!/usr/bin/env bash
# Start the relay from the artifact the platform renders.
#
# The artifact is the only source of limits, so this script refuses to invent
# one: pass the file the renderer wrote, and the relay itself will refuse to
# start while the gate is declared but not enforcing.
#
# One optional file may override the gate's numbers field by field while the
# platform render is still pending: name it with --limits <file> or in
# NAN_PROXY_LIMITS. With no such path the command line is exactly the one this
# script has always built, so an operator who needs no override sees no change.
# A path that does not exist is refused here, before exec: a typo must not start
# a relay that believes it is metering. A path that exists but does not describe
# a coherent limits object is refused the same way, with the offending value
# named: the relay refuses that file too, and under launchd that refusal is a
# restart loop behind a closed port, so the operator would see connection
# refused instead of the one sentence that explains it.
#
# Usage:
#     bash scripts/start.sh <gates.json> [listen] [--limits <file>]
#     bash scripts/start.sh <gates.json> [listen]        # NAN_PROXY_LIMITS used
#     bash scripts/start.sh --help
set -euo pipefail

usage() {
	cat <<'USAGE'
usage: start.sh <gates.json> [listen] [--limits <file>]

  <gates.json>     the artifact the platform renderer wrote
  [listen]         address to serve on (default 127.0.0.1:8083)
  --limits <file>  optional JSON limits object that overrides the gate's numbers,
                   merged field by field. The file is validated here before the
                   relay is launched: it must be a JSON object, every stated
                   number must be a whole number >= 1, the uniform per-model cap
                   maxConcurrentPerModel must not exceed maxConcurrent, and the
                   removed shapes maxConcurrentUnlisted and a maxConcurrentPerModel
                   object are refused by name. A file that fails any rule is
                   refused with the offending value named, and nothing is
                   launched. The flag wins over the environment; the
                   environment variable NAN_PROXY_LIMITS is used when it is
                   absent; with neither, the relay takes the gate as rendered.
USAGE
}

# The rules the relay applies to a limits object when it loads it (the gate
# schema in internal/gates): a JSON object whose stated numbers are whole numbers
# >= 1, and a uniform per-model cap maxConcurrentPerModel — one whole number >= 1
# applying to every model name — that subdivides maxConcurrent instead of
# exceeding it. The removed shapes maxConcurrentUnlisted and a maxConcurrentPerModel
# object are refused by name. Prints one reason and returns 1 when the file would
# be refused by the relay; prints nothing and returns 0 when it would be accepted.
#
# A partial override states only some of the object and the relay merges it over
# the gate, so the subdivision rule runs only when this file states maxConcurrent
# itself: without it the whole the cap must fit under is the gate's, and it is
# not known here.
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

gates=""
listen=""
# The environment is the second choice, never the tie-breaker: an explicit
# --limits always wins, and an empty value is the same as unset.
limits="${NAN_PROXY_LIMITS:-}"

while [ $# -gt 0 ]; do
	case "$1" in
		--limits)
			[ $# -ge 2 ] && [ -n "${2:-}" ] || {
				printf '%s: --limits needs a file\n' "$0" >&2
				exit 2
			}
			limits="$2"
			shift 2
			;;
		--limits=*)
			[ -n "${1#--limits=}" ] || {
				printf '%s: --limits needs a file\n' "$0" >&2
				exit 2
			}
			limits="${1#--limits=}"
			shift
			;;
		-h | --help)
			usage
			exit 0
			;;
		-*)
			printf '%s: unknown option %s\n' "$0" "$1" >&2
			usage >&2
			exit 2
			;;
		*)
			if [ -z "$gates" ]; then
				gates="$1"
			elif [ -z "$listen" ]; then
				listen="$1"
			else
				printf '%s: too many arguments\n' "$0" >&2
				usage >&2
				exit 2
			fi
			shift
			;;
	esac
done

listen="${listen:-127.0.0.1:8083}"

if [ -z "$gates" ]; then
	echo "usage: $0 <gates.json> [listen] [--limits <file>]" >&2
	echo "" >&2
	echo "Render it first, in the platform repository:" >&2
	echo "  node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <gates.json>" >&2
	exit 2
fi

if [ ! -f "$gates" ]; then
	echo "no gates artifact at $gates" >&2
	exit 2
fi

# Checked here and not left to the relay: an unmetered relay that the operator
# believes is metered is the failure this whole file exists to prevent.
if [ -n "$limits" ] && [ ! -f "$limits" ]; then
	printf 'no limits override at %s\n' "$limits" >&2
	printf 'write the limits object first, then pass it again with --limits or NAN_PROXY_LIMITS\n' >&2
	printf 'to serve the gate as rendered, omit the flag and unset NAN_PROXY_LIMITS\n' >&2
	exit 2
fi

# Same rule, one step further: a file that exists but does not describe a
# coherent limits object is refused here rather than in the relay, which would
# refuse it at startup and, under launchd, restart in a loop behind a closed
# port while the operator only sees connection refused.
if [ -n "$limits" ]; then
	if ! problem="$(limits_problem "$limits")"; then
		printf 'invalid limits override at %s: %s\n' "$limits" "$problem" >&2
		printf 'fix the limits object first; the relay refuses the same file at startup\n' >&2
		exit 2
	fi
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
binary="$root/bin/nan-proxy"

if [ ! -x "$binary" ]; then
	echo "build it first: cd $root && go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy" >&2
	exit 2
fi

# exec keeps the pid the operator sees: no wrapper to lose when signalling.
if [ -n "$limits" ]; then
	exec "$binary" --gates "$gates" --limits "$limits" --listen "$listen"
fi
exec "$binary" --gates "$gates" --listen "$listen"
