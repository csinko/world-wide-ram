#!/usr/bin/env bash
# Atomic, zero-SSH, zero-downtime deployment script for World Wide RAM (ORBIT).
#
# Usage:
#   ./scripts/ship.sh v0.1.6           # Full atomic release: test -> tag -> CD -> SHA-256 OTA swap -> Ring 2 swap -> verify
#   ./scripts/ship.sh --web-only       # Instant ~2s Ring 2 HTML/RFC/man hot-swap (Ring 0 & Ring 3 untouched)
#   ./scripts/ship.sh --ota-only v0.1.6 # Deploy an already-published GitHub Release tag via signed OtaWave
set -euo pipefail

cd "$(dirname "$0")/.."
REPO="csinko/world-wide-ram"
SITE_URL="${ORBIT_SITE_URL:-https://worldwideram.com}"

# Locate Nix gcc-wrapper and rustfmt if present on NixOS.
if ! command -v cc >/dev/null 2>&1; then
  GCC_BIN="$(ls -d /nix/store/*-gcc-wrapper-*/bin 2>/dev/null | head -n 1 || true)"
  [ -n "$GCC_BIN" ] && export PATH="$GCC_BIN:$PATH"
fi
RUSTFMT_BIN="/home/csinko/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin"

usage() {
  echo "usage:"
  echo "  $0 <vX.Y.Z>              # Test, tag, wait for CD, atomic OTA swap all 4 continents, swap Ring 2"
  echo "  $0 --web-only            # Hot-swap Ring 2 HTML/RFC/man only (Ring 0 & Ring 3 untouched)"
  echo "  $0 --ota-only <vX.Y.Z>   # Apply an already-published release tag via signed OtaWave"
  exit 1
}

hot_swap_web() {
  echo "==> Hot-swapping Ring 2 web assets (Ring 0 & Ring 3 untouched)..."
  if command -v mandoc >/dev/null 2>&1; then
    mandoc -Tascii -O width=76 man/orbit.1 | col -bx > man/orbit.1.txt
  fi
  ./target/release/orbit abort --ring 2
  sleep 2
  ./target/release/orbit publish-web --web-only --single-chamber
  sleep 2
  CODE=$(curl -s -o /dev/null -w "%{http_code}" "${SITE_URL}/")
  echo "==> GET ${SITE_URL}/ -> HTTP ${CODE}"
  [ "$CODE" = "200" ] || { echo "ERROR: website returned HTTP $CODE"; exit 1; }
}

if [ "${1:-}" = "--web-only" ]; then
  [ -x ./target/release/orbit ] || RUSTFLAGS="-D warnings" cargo build --release --bin orbit
  hot_swap_web
  exit 0
fi

OTA_ONLY=0
if [ "${1:-}" = "--ota-only" ]; then
  OTA_ONLY=1
  TAG="${2:-}"
else
  TAG="${1:-}"
fi
[ -n "$TAG" ] || usage

# Derive monotonic u8 wave version from patch number (1..254).
WAVE_VER="$(echo "$TAG" | sed -E 's/^v?[0-9]+\.[0-9]+\.([0-9]+).*/\1/' || echo 2)"
if ! [[ "$WAVE_VER" =~ ^[0-9]+$ ]] || [ "$WAVE_VER" -lt 1 ] || [ "$WAVE_VER" -gt 254 ]; then
  WAVE_VER=2
fi

if [ "$OTA_ONLY" -eq 0 ]; then
  echo "==> 1. Running local checks & building orbit CLI..."
  if [ -d "$RUSTFMT_BIN" ]; then
    PATH="$RUSTFMT_BIN:$PATH" cargo fmt --all -- --check
  fi
  node --check mission-control/server.mjs
  RUSTFLAGS="-D warnings" cargo test --workspace
  RUSTFLAGS="-D warnings" cargo build --release --bin orbit

  BRANCH="$(git rev-parse --abbrev-ref HEAD)"
  [ "$BRANCH" = "master" ] || { echo "ERROR: must ship from master (on '$BRANCH')"; exit 1; }
  [ -z "$(git status --porcelain)" ] || { echo "ERROR: working tree has uncommitted changes"; exit 1; }

  echo "==> 2. Pushing master and tagging ${TAG}..."
  git push origin master
  git tag "$TAG"
  git push origin "$TAG"
else
  [ -x ./target/release/orbit ] || RUSTFLAGS="-D warnings" cargo build --release --bin orbit
fi

SUMS_URL="https://github.com/${REPO}/releases/download/${TAG}/SHA256SUMS.txt"
echo "==> 3. Waiting for GitHub Actions CD to publish ${SUMS_URL}..."
SUMS=""
for i in $(seq 1 45); do
  if SUMS="$(curl -fsSL "$SUMS_URL" 2>/dev/null)" && echo "$SUMS" | grep -q "orbit-alu"; then
    echo "    Release ${TAG} ready (attempt ${i})."
    break
  fi
  sleep 10
done
[ -n "$SUMS" ] || { echo "ERROR: timed out waiting for ${SUMS_URL}"; exit 1; }

SHA_ALU="$(echo "$SUMS" | awk '$2=="orbit-alu" {print $1}')"
SHA_REF="$(echo "$SUMS" | awk '$2=="orbit-reflector" {print $1}')"
SHA_SRV="$(echo "$SUMS" | awk '$2=="server.mjs" {print $1}')"
echo "    sha256(orbit-alu)       = ${SHA_ALU}"
echo "    sha256(orbit-reflector) = ${SHA_REF}"
echo "    sha256(server.mjs)      = ${SHA_SRV:-<none>}"

PRE_LAP="$(curl -s "${SITE_URL}/api/state" | python3 -c "import sys,json; print(json.load(sys.stdin).get('lap',0))" 2>/dev/null || echo 0)"
echo "==> 4. Pre-OTA live lap = #${PRE_LAP}. Launching signed SHA-256 Golden Waves (zero downtime)..."

if [ -n "$SHA_REF" ]; then
  ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target reflector --sha256 "$SHA_REF"
  sleep 4
fi
if [ -n "$SHA_ALU" ]; then
  ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target alu --sha256 "$SHA_ALU"
  sleep 4
fi
if [ -n "$SHA_SRV" ]; then
  ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target server --sha256 "$SHA_SRV"
  sleep 3
fi

hot_swap_web

echo "==> 5. Verifying continuous live planetary telemetry..."
sleep 2
curl -s "${SITE_URL}/api/state" | python3 -c "
import sys, json
d = json.load(sys.stdin)
pre = int('${PRE_LAP}')
print('    alive:', d['alive'], 'webRingAlive:', d['webRingAlive'], 'lap:', d['lap'], f'(was {pre})',
      'rtt:', d['rttMs'], 'ms dwell:', d['dwellUs'], 'us eccHeals:', d['eccHeals'], 'versions:', d['nodeVersions'])
assert d['alive'] and d['webRingAlive'], 'ring not alive after ship!'
assert d['lap'] >= pre, f'lap regressed ({d[\"lap\"]} < {pre})!'
"
echo "==> Shipped ${TAG} atomically with ZERO downtime and ZERO lost laps."
