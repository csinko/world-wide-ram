#!/usr/bin/env bash
# Deploy the eternal source-routed `orbit-reflector` to a Linux VPS on Day 0.
# After Day 0, route changes and updates arrive over UDP (zero SSH).
#
# Usage:
#   ./deploy/deploy-reflector.sh <user@host> <region> <region-id> <telemetry-ip:port> <secret> [port]
set -euo pipefail

if [ "$#" -lt 5 ]; then
  echo "Usage: $0 <user@host> <region> <region-id> <telemetry-ip:port> <secret> [port]"
  echo "Example: $0 root@fra.example.com frankfurt 1 203.0.113.10:9900 my-secret 9101"
  exit 1
fi

HOST="$1"
REGION="$2"
REGION_ID="$3"
TEL="$4"
SECRET="$5"
PORT="${6:-9101}"

SCRIPT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$SCRIPT_DIR/target/release/orbit-reflector"

if [ ! -f "$BIN" ]; then
  echo "Building release orbit-reflector binary..."
  (cd "$SCRIPT_DIR" && cargo build --release --bin orbit-reflector)
fi

echo "Uploading orbit-reflector to $HOST ($REGION id=$REGION_ID)..."
scp "$BIN" "$HOST:/usr/local/bin/orbit-reflector"

ssh "$HOST" bash -s <<EOF
set -euo pipefail
chmod +x /usr/local/bin/orbit-reflector

cat >/etc/orbit.env <<ENV
ORBIT_SECRET=$SECRET
ORBIT_BIND=0.0.0.0:$PORT
ORBIT_REGION=$REGION
ORBIT_REGION_ID=$REGION_ID
ORBIT_TELEMETRY=$TEL
ENV
chmod 600 /etc/orbit.env

cat >/etc/systemd/system/orbit-reflector.service <<UNIT
[Unit]
Description=ORBIT Eternal Stateless Reflector ($REGION)
After=network-online.target

[Service]
EnvironmentFile=/etc/orbit.env
ExecStart=/usr/local/bin/orbit-reflector
Restart=always
RestartSec=1
MemoryMax=16M

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable --now orbit-reflector
systemctl status --no-pager orbit-reflector | head -n 12
EOF

echo "Done: $REGION ($HOST:$PORT) is online."
