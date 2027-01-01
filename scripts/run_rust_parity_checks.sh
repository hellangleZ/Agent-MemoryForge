#!/usr/bin/env bash
# Rust CI & parity verification gates for Agent-MemoryForge.
#
# Important workspace note:
#   sdk-compat/amf-sdk, sdk-compat/amf-task-graph, and sdk-compat/amf-portal-user each declare
#   their own `[workspace]` and have their own `Cargo.lock`. Root Cargo.toml intentionally does
#   NOT list them in `members` (doing so would produce a nested-workspace error). Therefore this
#   script runs FOUR explicit cargo test invocations: the root workspace plus each sdk-compat crate.
#
# Python test commands are kept strictly separate:
#   - `pytest parity-tests` verifies the compiled Rust binaries (`amf`, `amf-distill-worker`).
#   - `pytest tests -q` verifies the original Python source ONLY and does NOT exercise Rust.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ -d "$HOME/.cargo/bin" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

PYTHON="${PYTHON:-python3}"
STAGE="${1:-all}"

run_rust_gates() {
  echo "==> [1/7] cargo fmt --all -- --check"
  cargo fmt --all -- --check

  echo "==> [2/7] cargo clippy --workspace --all-targets -- -D warnings"
  cargo clippy --workspace --all-targets -- -D warnings

  echo "==> [3/7] cargo test --workspace --no-fail-fast"
  cargo test --workspace --no-fail-fast

  echo "==> [4/7] Standalone sdk-compat crate tests (separate Cargo workspaces)"
  # amf-sdk has a synced committed Cargo.lock -> use --locked when tracked.
  if git ls-files --error-unmatch sdk-compat/amf-sdk/Cargo.lock >/dev/null 2>&1; then
    cargo test --manifest-path sdk-compat/amf-sdk/Cargo.toml --locked
  else
    cargo test --manifest-path sdk-compat/amf-sdk/Cargo.toml
  fi
  # task-graph / portal-user Cargo.lock files may lag their manifests in the checkout;
  # run without --locked as specified and restore tracked lockfiles afterwards so worktrees stay clean.
  for crate in amf-task-graph amf-portal-user; do
    lock="sdk-compat/${crate}/Cargo.lock"
    backup="$(mktemp)"
    if [ -f "$lock" ]; then cp "$lock" "$backup"; else rm -f "$backup"; backup=""; fi
    cargo test --manifest-path "sdk-compat/${crate}/Cargo.toml"
    if [ -n "$backup" ] && [ -f "$backup" ]; then
      cp "$backup" "$lock"
      rm -f "$backup"
    fi
  done

  echo "==> [5/7] Build Rust server & distill worker binaries"
  cargo build -p amf-server --bin amf -p amf-distill-worker --bin amf-distill-worker
}

run_parity_tests() {
  echo "==> [6/7] pytest parity-tests against Rust binaries"
  # _helpers.find_binary checks AMF_<NAME>_BIN first (AMF_AMF_BIN, AMF_AMF_DISTILL_WORKER_BIN),
  # then AMF_DISTILL_WORKER_BIN, then AMF_BIN (for `amf`). Export all of them explicitly.
  export AMF_BIN="$ROOT/target/debug/amf"
  export AMF_AMF_BIN="$ROOT/target/debug/amf"
  export AMF_DISTILL_WORKER_BIN="$ROOT/target/debug/amf-distill-worker"
  export AMF_AMF_DISTILL_WORKER_BIN="$ROOT/target/debug/amf-distill-worker"
  "$PYTHON" -m pytest -c /dev/null -o addopts="" -p no:cacheprovider -m "not live" parity-tests -q
}

case "$STAGE" in
  rust) run_rust_gates ;;
  parity) run_parity_tests ;;
  all)
    run_rust_gates
    run_parity_tests
    ;;
  *)
    echo "usage: $0 [all|rust|parity]" >&2
    exit 2
    ;;
esac
