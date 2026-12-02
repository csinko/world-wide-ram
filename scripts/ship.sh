#!/usr/bin/env bash
# Atomic, zero-SSH, zero-downtime NixOS planetary deployment script for World Wide RAM (ORBIT).
#
# Usage:
#   ./scripts/ship.sh --nix            # 100% Declarative NixOS OTA: build 4 closures -> sign & push to GCS cache -> signed OtaWave switch -> Ring 2 swap -> verify
#   ./scripts/ship.sh --web-only       # Instant ~2s Ring 2 HTML/RFC/man hot-swap (Ring 0 & Ring 3 untouched)
#   ./scripts/ship.sh v0.1.7           # Binary-only release via GitHub Actions CD + signed SHA-256 Golden Wave
set -euo pipefail

cd "$(dirname "$0")/.."
REPO="csinko/world-wide-ram"
SITE_URL="${ORBIT_SITE_URL:-https://worldwideram.com}"
NIX_CACHE_BUCKET="${ORBIT_NIX_CACHE_BUCKET:-world-wide-ram-nix-cache}"
NIX_SIGN_KEY="${ORBIT_NIX_SIGN_KEY:-${HOME}/.config/orbit/nix-cache-key.sec}"

if ! command -v cc >/dev/null 2>&1; then
  GCC_BIN="$(ls -d /nix/store/*-gcc-wrapper-*/bin 2>/dev/null | head -n 1 || true)"
  [ -n "$GCC_BIN" ] && export PATH="$GCC_BIN:$PATH"
fi
RUSTFMT_BIN="${HOME}/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin"

usage() {
  echo "usage:"
  echo "  $0 --nix                 # Build all 4 NixOS closures, push signed to GCS cache, OtaWave switch all 4 continents"
  echo "  $0 --web-only            # Hot-swap Ring 2 HTML/RFC/man only (Ring 0 & Ring 3 untouched)"
  echo "  $0 <vX.Y.Z>              # Tag + GitHub Actions CD + signed SHA-256 binary OTA"
  exit 1
}

ensure_orbit_cli() {
  if [ ! -x ./target/release/orbit ]; then
    RUSTFLAGS="-D warnings" cargo build --release --bin orbit
  fi
}

hot_swap_web() {
  echo "==> Hot-swapping Ring 2 web assets (Ring 0 & Ring 3 untouched)..."
  if command -v mandoc >/dev/null 2>&1; then
    mandoc -Tascii -O width=76 man/orbit.1 | col -bx > man/orbit.1.txt
  fi
  local stage
  stage="$(mktemp -d)"
  trap 'rm -rf "$stage"' RETURN
  nix shell nixpkgs#esbuild nixpkgs#zopfli -c python3 scripts/pack-web.py "$stage"
  ./target/release/orbit abort --ring 2
  sleep 2
  ./target/release/orbit publish-web --web-only --single-chamber \
    --html "${stage}/index.html.gz" \
    --play "${stage}/play.html.gz" \
    --rfc "${stage}/RFC-0001.txt.gz" \
    --man "${stage}/orbit.1.txt.gz"
  sleep 2
  CODE=$(curl -s -o /dev/null -w "%{http_code}" "${SITE_URL}/")
  echo "==> GET ${SITE_URL}/ -> HTTP ${CODE}"
  [ "$CODE" = "200" ] || { echo "ERROR: website returned HTTP $CODE"; exit 1; }
  if [ -f mission-control/play.html ]; then
    PCODE=$(curl -s -o /dev/null -w "%{http_code}" "${SITE_URL}/play")
    echo "==> GET ${SITE_URL}/play -> HTTP ${PCODE}"
    [ "$PCODE" = "200" ] || { echo "ERROR: /play returned HTTP $PCODE"; exit 1; }
  fi
}

push_signed_nix_cache() {
  local tmp_cache
  tmp_cache="$(mktemp -d)"
  trap 'rm -rf "$tmp_cache"' RETURN
  echo "==> Signing and staging Nix closures into local binary cache..."
  nix copy --to "file://${tmp_cache}?secret-key=${NIX_SIGN_KEY}&compression=zstd" "$@"
  echo "==> Syncing signed Nix binary cache to gs://${NIX_CACHE_BUCKET}/..."
  nix shell nixpkgs#google-cloud-sdk -c bash -e -c "
    export CLOUDSDK_AUTH_ACCESS_TOKEN=\"\$(gcloud auth application-default print-access-token)\"
    gcloud storage rsync -r '${tmp_cache}' 'gs://${NIX_CACHE_BUCKET}' --quiet
  "
}

if [ "${1:-}" = "--web-only" ]; then
  ensure_orbit_cli
  hot_swap_web
  exit 0
fi

if [ "${1:-}" = "--nix" ]; then
  echo "==> 1. Checking formatting, Rust tests, and building all 4 NixOS system closures..."
  if [ -d "$RUSTFMT_BIN" ]; then
    PATH="$RUSTFMT_BIN:$PATH" cargo fmt --all -- --check
  fi
  node --check mission-control/server.mjs
  [ -f mission-control/test-play.mjs ] && node mission-control/test-play.mjs
  RUSTFLAGS="-D warnings" cargo test --workspace
  RUSTFLAGS="-D warnings" cargo build --release --bin orbit

  P_IOWA="$(nix build --no-link --print-out-paths .#nixosConfigurations.iowa.config.system.build.toplevel)"
  P_FRA="$(nix build --no-link --print-out-paths .#nixosConfigurations.frankfurt.config.system.build.toplevel)"
  P_TYO="$(nix build --no-link --print-out-paths .#nixosConfigurations.tokyo.config.system.build.toplevel)"
  P_SYD="$(nix build --no-link --print-out-paths .#nixosConfigurations.sydney.config.system.build.toplevel)"
  echo "    iowa:      ${P_IOWA}"
  echo "    frankfurt: ${P_FRA}"
  echo "    tokyo:     ${P_TYO}"
  echo "    sydney:    ${P_SYD}"

  push_signed_nix_cache "$P_IOWA" "$P_FRA" "$P_TYO" "$P_SYD"

  PRE_LAP="$(curl -s "${SITE_URL}/api/state" | python3 -c "import sys,json; print(json.load(sys.stdin).get('lap',0))" 2>/dev/null || echo 0)"
  echo "==> 2. Pre-switch live lap = #${PRE_LAP}. Launching signed NixOS OtaWaves across all 4 continents..."

  for sp in "$P_FRA" "$P_TYO" "$P_SYD" "$P_IOWA"; do
    ./target/release/orbit deploy-wave 2 --store-path "$sp"
    sleep 8
  done

  echo "==> 3. Waiting 12s for NixOS switch-to-configuration across all 4 continents..."
  sleep 12
  hot_swap_web

  echo "==> 4. Verifying continuous live planetary telemetry..."
  curl -s "${SITE_URL}/api/state" | python3 -c "
import sys, json
d = json.load(sys.stdin)
pre = int('${PRE_LAP}')
print('    alive:', d['alive'], 'webRingAlive:', d['webRingAlive'], 'lap:', d['lap'], f'(was {pre})',
      'rtt:', d['rttMs'], 'ms dwell:', d['dwellUs'], 'us eccHeals:', d['eccHeals'])
assert d['alive'] and d['webRingAlive'], 'ring not alive after NixOS switch!'
assert d['lap'] >= pre, f'lap regressed ({d[\"lap\"]} < {pre})!'
"
  echo "==> All 4 NixOS continents atomically switched with ZERO downtime and ZERO lost laps."
  exit 0
fi

# Fallback: tag-based GitHub Actions binary OTA
OTA_ONLY=0
if [ "${1:-}" = "--ota-only" ]; then
  OTA_ONLY=1
  TAG="${2:-}"
else
  TAG="${1:-}"
fi
[ -n "$TAG" ] || usage

WAVE_VER="$(echo "$TAG" | sed -E 's/^v?[0-9]+\.[0-9]+\.([0-9]+).*/\1/' || echo 2)"
if ! [[ "$WAVE_VER" =~ ^[0-9]+$ ]] || [ "$WAVE_VER" -lt 1 ] || [ "$WAVE_VER" -gt 254 ]; then
  WAVE_VER=2
fi

if [ "$OTA_ONLY" -eq 0 ]; then
  if [ -d "$RUSTFMT_BIN" ]; then
    PATH="$RUSTFMT_BIN:$PATH" cargo fmt --all -- --check
  fi
  node --check mission-control/server.mjs
  [ -f mission-control/test-play.mjs ] && node mission-control/test-play.mjs
  RUSTFLAGS="-D warnings" cargo test --workspace
  RUSTFLAGS="-D warnings" cargo build --release --bin orbit
  BRANCH="$(git rev-parse --abbrev-ref HEAD)"
  [ "$BRANCH" = "master" ] || { echo "ERROR: must ship from master (on '$BRANCH')"; exit 1; }
  [ -z "$(git status --porcelain)" ] || { echo "ERROR: working tree has uncommitted changes"; exit 1; }
  git push origin master
  git tag "$TAG"
  git push origin "$TAG"
else
  ensure_orbit_cli
fi

SUMS_URL="https://github.com/${REPO}/releases/download/${TAG}/SHA256SUMS.txt"
SUMS=""
for i in $(seq 1 45); do
  if SUMS="$(curl -fsSL "$SUMS_URL" 2>/dev/null)" && echo "$SUMS" | grep -q "orbit-alu"; then
    break
  fi
  sleep 10
done
[ -n "$SUMS" ] || { echo "ERROR: timed out waiting for ${SUMS_URL}"; exit 1; }

SHA_ALU="$(echo "$SUMS" | awk '$2=="orbit-alu" {print $1}')"
SHA_REF="$(echo "$SUMS" | awk '$2=="orbit-reflector" {print $1}')"
SHA_SRV="$(echo "$SUMS" | awk '$2=="server.mjs" {print $1}')"
PRE_LAP="$(curl -s "${SITE_URL}/api/state" | python3 -c "import sys,json; print(json.load(sys.stdin).get('lap',0))" 2>/dev/null || echo 0)"
[ -n "$SHA_REF" ] && ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target reflector --sha256 "$SHA_REF" && sleep 4
[ -n "$SHA_ALU" ] && ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target alu --sha256 "$SHA_ALU" && sleep 4
[ -n "$SHA_SRV" ] && ./target/release/orbit deploy-wave "$WAVE_VER" --tag "$TAG" --target server --sha256 "$SHA_SRV" && sleep 3
hot_swap_web
curl -s "${SITE_URL}/api/state" | python3 -c "import sys,json; d=json.load(sys.stdin); print('alive:',d['alive'],'lap:',d['lap'],'rtt:',d['rttMs']); assert d['alive'] and d['webRingAlive']"
