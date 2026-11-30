#!/usr/bin/env bash
# Launch the local 4-continent World Wide RAM Digital Twin.
# Starts Mission Control (:8080), simulated Frankfurt/Tokyo/Sydney reflectors,
# the stateless ALU under `orbit-assassin`, and ignites the Ring 0 heartbeat.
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
  echo "Stopping ORBIT Digital Twin..."
  for pid in "${PIDS[@]}"; do
    kill "$pid" 2>/dev/null || true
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

cat <<EOF

==================================================================
  WORLD WIDE RAM — LOCAL DIGITAL TWIN ONLINE
  Observatory     : http://localhost:8080
  Chaos Assassin  : SIGKILL every ${KILL_SECS}s | Simulated loss: ${LOSS_BPS} bps

  Commands to try in another terminal:
    ./target/release/orbit status
    ./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt
    ./target/release/orbit hibernate
    ./target/release/orbit wake
    ./target/release/orbit deploy-wave 2
==================================================================
Press Ctrl+C to stop.
EOF

wait
