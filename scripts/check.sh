#!/usr/bin/env bash
# Local validation gate for jai-inference.
#
# CI (.github/workflows/ci.yml) runs this same gate on every push and pull
# request: fast mode, plus --full with JAI_ALLOW_HEAVY_CHECKS=1 (the thread
# cap below still applies in CI). Running it locally here is identical.
#
# Usage:
#   scripts/check.sh [rust|go|python|all] [--full]
#
#   component   rust | go | python | all (default: all)
#   --full      include the test suites (Go relay tests run under the race
#               detector, go test -race ./...); without it, fast mode skips tests
#
# Safety:
#   This host kernel-panicked twice from the rate-limiter-adapter test
#   binaries spawning thousands of OS threads. Full mode therefore:
#     - refuses to run at all unless JAI_ALLOW_HEAVY_CHECKS=1 is exported,
#       and caps every Rust test invocation to two threads
#       (RAYON_NUM_THREADS=2, TOKIO_WORKER_THREADS=2,
#       cargo test ... -- --test-threads=1).
#   Do not run full mode while a large model is resident on this host.

set -u

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

component="all"
mode="fast"

usage() {
  echo "usage: scripts/check.sh [rust|go|python|all] [--full]" >&2
}

for arg in "$@"; do
  case "$arg" in
    rust|go|python|all) component="$arg" ;;
    --full)      mode="full" ;;
    *)           echo "unknown argument: $arg" >&2; usage; exit 2 ;;
  esac
done

run_step() {
  # run_step <name> <working-directory-relative-to-repo> <command...>
  # Prints the step, runs it, prints its exit status, and aborts on the
  # first failure.
  local name="$1" dir="$2" status
  shift 2
  printf '\n=== [%s/%s] %s\n' "$component" "$mode" "$name"
  ( cd "$REPO_ROOT/$dir" && "$@" )
  status=$?
  printf -- '--- %s exit status: %d\n' "$name" "$status"
  if [ "$status" -ne 0 ]; then
    printf 'FAILED at first failure: %s (exit %d)\n' "$name" "$status" >&2
    exit "$status"
  fi
}

gate_gofmt() {
  # gofmt -l exits 0 even when it lists unformatted files, so gate on
  # empty output (same rule the removed CI workflow used).
  local unformatted
  unformatted="$(gofmt -l .)"
  if [ -n "$unformatted" ]; then
    echo "unformatted files:" >&2
    echo "$unformatted" >&2
    return 1
  fi
}

require_heavy_opt_in() {
  if [ "${JAI_ALLOW_HEAVY_CHECKS:-}" = "1" ]; then
    return 0
  fi
  cat >&2 <<'EOF'
Refusing to run tests in full mode.

Export exactly this variable first:
    export JAI_ALLOW_HEAVY_CHECKS=1

Why: this host kernel-panicked twice from the rate-limiter-adapter test
binaries spawning thousands of OS threads. Full mode caps the thread
budget (RAYON_NUM_THREADS=2, TOKIO_WORKER_THREADS=2,
cargo test ... -- --test-threads=1), and tests must not run at all while
a large model is resident on this host.
EOF
  exit 3
}

skip_notice() {
  printf '\n=== fast mode: skipping %s (use --full with JAI_ALLOW_HEAVY_CHECKS=1)\n' "$1"
}

run_rust() {
  run_step "cargo fmt --check" "." cargo fmt --check
  run_step "cargo clippy --all-targets -- -D warnings" "." cargo clippy --all-targets -- -D warnings
  if [ "$mode" = "full" ]; then
    export RAYON_NUM_THREADS=2 TOKIO_WORKER_THREADS=2
    run_step "cargo test --all -- --test-threads=1" "." cargo test --all -- --test-threads=1
  else
    skip_notice "cargo test --all"
  fi
}

run_go() {
  run_step "gofmt -l ." "providers/nan" gate_gofmt
  run_step "go vet ./..." "providers/nan" go vet ./...
  run_step "go build ./..." "providers/nan" go build ./...
  if [ "$mode" = "full" ]; then
    run_step "go test -race ./..." "providers/nan" go test -race ./...
  else
    skip_notice "go test -race ./..."
  fi
}

resolve_python() {
  # The python gate runs stdlib-only suites; prefer a python3 on PATH that
  # can run them. The host venv used by the jev runtime
  # (~/.local/share/jev-audio-decision/venv/bin/python) is host-specific and
  # must not be assumed here. JAI_PYTHON overrides the interpreter choice.
  local py="${JAI_PYTHON:-python3}"
  if ! command -v "$py" >/dev/null 2>&1; then
    echo "python component: no usable interpreter (tried: $py)." >&2
    echo "Install python3 or export JAI_PYTHON=<path> first." >&2
    exit 4
  fi
  if ! "$py" -c 'import unittest' >/dev/null 2>&1; then
    echo "python component: $py cannot run stdlib unittest." >&2
    exit 4
  fi
  printf '%s\n' "$py"
}

run_python() {
  # S4: the portable Python suites join the gate (stdlib unittest only, no
  # pytest, no new dependencies):
  #   - providers/jev-audio unittest suite (stdlib unittest)
  #   - bench load_bench self-tests (in-process stub, no network)
  #   - scripts/test_local_profile_contract.py (local-profile/v1 contract
  #     tripwire: both fixture profiles validate against
  #     contracts/local-profile-v1.schema.json and the S7/S8 rejections
  #     hold; stdlib-only minimal JSON Schema subset validator)
  #   - scripts/test_provider_guarantees.py (provider-guarantees/v1
  #     tripwire: the cross-cutting guarantee vocabulary of
  #     contracts/provider-guarantees-v1.json stays coherent across the
  #     three provider kinds and every declared evidence anchor still
  #     exists — file present, cited identifier present)
  # Fast mode runs a cheap compile-only smoke of the same portable sources
  # (python -m compileall -q over every top-level source directory under
  # providers/jev-audio plus bench and scripts): no test execution, no runtime,
  # no MLX, no model — just proof the Python surface parses under the
  # resolved interpreter. Full mode runs the actual suites;
  # full mode is gated globally by JAI_ALLOW_HEAVY_CHECKS=1
  # (require_heavy_opt_in above).
  # The jev-audio runtime-bound tests drive the pinned MLX runtime + model
  # under ~/.local/share/jev-audio-decision and self-skip via
  # skipUnless(runtime_installed()) when that install is absent, so they
  # are double-gated: full mode, plus a host that actually has the runtime
  # installed. CI (ubuntu) never has it, so they never run there.
  local py
  py="$(resolve_python)"
  if [ "$mode" = "full" ]; then
    run_step "python -m unittest discover -s tests" "providers/jev-audio" \
      "$py" -m unittest discover -s tests
    run_step "python -m unittest discover -s bench -p test_*.py" "." \
      "$py" -m unittest discover -s bench -p 'test_*.py'
    run_step "python -m unittest discover -s scripts -p test_local_profile_contract.py" "." \
      "$py" -m unittest discover -s scripts -p 'test_local_profile_contract.py'
    run_step "python -m unittest discover -s scripts -p test_provider_guarantees.py" "." \
      "$py" -m unittest discover -s scripts -p 'test_provider_guarantees.py'
  else
    # S2 (R2-check-sh-python-component-silent-on-unknown): enumerate the
    # portable source directories dynamically — every top-level directory
    # under providers/jev-audio (so a new subpackage or test dir is covered
    # without editing this script) plus bench and scripts — instead of a fixed
    # list that would silently skip new portable sources while full mode
    # exercises them.
    local smoke_paths=()
    local d
    for d in providers/jev-audio/*/; do
      d="${d%/}"
      [ -d "$d" ] || continue
      case "$d" in
        */__pycache__) continue ;;
      esac
      smoke_paths+=("$d")
    done
    smoke_paths+=(bench scripts)
    run_step "python -m compileall -q (smoke)" "." \
      "$py" -m compileall -q "${smoke_paths[@]}"
  fi
}

printf 'jai-inference validation gate — mode: %s, component: %s\n' "$mode" "$component"

# Full mode runs the test suites; refuse the whole mode up front unless the
# heavy-check opt-in is exported, so no component can start work at all.
if [ "$mode" = "full" ]; then
  require_heavy_opt_in
fi

case "$component" in
  rust)   run_rust ;;
  go)     run_go ;;
  python) run_python ;;
  all)    run_rust; run_go; run_python ;;
esac

printf '\nAll selected steps passed.\n'