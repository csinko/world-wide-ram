#!/usr/bin/env bash
# Launch the local 4-continent World Wide RAM Digital Twin.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BIN="$ROOT/target/release"
LOSS_BPS="${ORBIT_LOSS_BPS:-150}"
KILL_SECS="${ORBIT_KILL_SECS:-10}"

if [ ! -x "$BIN/orbit" ] || [ ! -x "$BIN/orbit-alu" ] || [ ! -x "$BIN/orbit-sim" ]; then
  echo "building orbit release binaries..."
  (cd "$ROOT" && cargo build --release --workspace)
fi

PIDS=()
cleanup() {
  echo ""
  echo "stopping orbit digital twin..."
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
"$BIN/orbit" publish-web

cat <<EOF

orbit digital twin online
  observatory  http://localhost:8080  (served from Ring 2 ocean packets)
  rfc          http://localhost:8080/RFC-0001.txt
  guestbook    Ring 3 (16-slot circular buffer)
  assassin     SIGKILL every ${KILL_SECS}s (simulated loss ${LOSS_BPS} bps)
  manual       man ./man/orbit.1

next commands:
  ./target/release/orbit status
  ./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt
  ./target/release/orbit hibernate
  ./target/release/orbit wake
  ./target/release/orbit deploy-wave 2

press Ctrl+C to stop.
EOF

wait
