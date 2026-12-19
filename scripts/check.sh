#!/usr/bin/env bash
# Local validation gate for jai-inference.
#
# CI (.github/workflows/ci.yml) runs this same gate on every push and pull
# request: fast mode, plus --full with JAI_ALLOW_HEAVY_CHECKS=1 (the thread
# cap below still applies in CI). Running it locally here is identical.
#
# Usage:
#   scripts/check.sh [rust|go|all] [--full]
#
#   component   rust | go | all (default: all)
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
  echo "usage: scripts/check.sh [rust|go|all] [--full]" >&2
}

for arg in "$@"; do
  case "$arg" in
    rust|go|all) component="$arg" ;;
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

printf 'jai-inference validation gate — mode: %s, component: %s\n' "$mode" "$component"

# Full mode runs the test suites; refuse the whole mode up front unless the
# heavy-check opt-in is exported, so no component can start work at all.
if [ "$mode" = "full" ]; then
  require_heavy_opt_in
fi

case "$component" in
  rust) run_rust ;;
  go)   run_go ;;
  all)  run_rust; run_go ;;
esac

printf '\nAll selected steps passed.\n'