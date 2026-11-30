#!/usr/bin/env bash
# One-command local launcher for ORBIT's 4-Continent Digital Twin!
# Starts Mission Control (:8080), Digital Twin (Frankfurt/Tokyo/Sydney + @air L1),
# Stateless ALU under the `kill -9` Assassin, and ignites the 25-day Heartbeat.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BIN="$ROOT/target/release"
LOSS_BPS="${ORBIT_LOSS_BPS:-150}"
KILL_SECS="${ORBIT_KILL_SECS:-10}"

if [ ! -x "$BIN/orbit" ] || [ ! -x "$BIN/orbit-alu" ] || [ ! -x "$BIN/orbit-sim" ]; then
  echo "Building ORBIT release binaries..."
  (cd "$ROOT" && cargo build --release --workspace)
fi

PIDS=()
cleanup() {
  echo ""
  echo "Shutting down ORBIT local Digital Twin..."
  for p in "${PIDS[@]}"; do
    kill "$p" 2>/dev/null || true
  done
  pkill -P $$ 2>/dev/null || true
}
trap cleanup EXIT INT TERM

node "$ROOT/mission-control/server.mjs" &
PIDS+=($!)

"$BIN/orbit-sim" --loss-bps "$LOSS_BPS" &
PIDS+=($!)

"$BIN/orbit-assassin" --bin "$BIN/orbit-alu" --interval "$KILL_SECS" &
PIDS+=($!)

sleep 0.7
"$BIN/orbit" ignite

echo ""
echo "=================================================================="
echo "  ORBIT DIGITAL TWIN IS BREATHING!"
echo "  Mission Control : http://localhost:8080"
echo "  Chaos Assassin  : kill -9 every ${KILL_SECS}s | Simulated loss: ${LOSS_BPS} bps"
echo ""
echo "  Try in another terminal:"
echo "    ./target/release/orbit status"
echo "    ./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt"
echo "    ./target/release/orbit hibernate     # splice Home OUT -> cloud orbit"
echo "    ./target/release/orbit wake          # splice Home BACK IN (zero SSH!)"
echo "    ./target/release/orbit deploy-wave 2 # 350ms rolling OTA (zero SSH!)"
echo "=================================================================="
echo "Press Ctrl+C to stop."
wait
