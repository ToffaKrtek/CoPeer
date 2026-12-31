#!/usr/bin/env bash
# CoPeer smoke script (task 5.2).
#
# Runs the headless gates (cargo check, the 4 crate test suites, the frontend
# build) and launches the debug binary for a few seconds to make sure the
# native side comes up without panicking and emits the peer-start log line.
#
# Exit 0 only when every gate below is green. The binary launch step needs a
# graphical session: without a display/webkit it exits non-zero (that is a real
# failure of the app to start, not a script bug — the run log is printed).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "==> cargo check --workspace"
cargo check --workspace

echo "==> cargo test (crdt, copeer-core, copeer, p2pnetwork)"
cargo test -p crdt -p copeer-core -p copeer -p p2pnetwork

echo "==> pnpm build (tsc + vite)"
pnpm build

echo "==> cargo build copeer (debug binary)"
cargo build -p copeer

BIN="$ROOT/target/debug/copeer"
if [[ ! -x "$BIN" ]]; then
  echo "FAIL: binary not found: $BIN"
  exit 1
fi

LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT

echo "==> launch $BIN for 8 s (log: $LOG)"
timeout 8 "$BIN" >"$LOG" 2>&1 || true
echo "--- last 20 log lines ---"
tail -n 20 "$LOG"

if grep -qi "panicked" "$LOG"; then
  echo "FAIL: panic found in run log"
  exit 1
fi

if ! grep -qi "p2p peer started" "$LOG" && ! grep -qi "p2p peer start" "$LOG"; then
  echo "FAIL: peer-start log line missing (app may not have come up)"
  exit 1
fi

echo "==> SMOKE OK"
