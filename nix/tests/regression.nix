# The orbit derivation already runs the workspace suite. Exercise the same
# installed binaries here without rebuilding Rust or booting NixOS guests.
{ pkgs, orbit, mission-control }:
let
  src = pkgs.lib.fileset.toSource {
    root = ../..;
    fileset = pkgs.lib.fileset.unions [
      ../../crates/orbit-vm/tests/fixtures/day1_sample.txt
      ../../examples
      ../../puzzles/day1_p1.orb
      ../../puzzles/day1_p2.orb
      ../../puzzles/day3_p2.orb
      ../../mission-control
      ../../scripts/pack-web.py
      ../../docs/RFC-0001.txt
      ../../man/orbit.1.txt
      ../../infra/billing-killswitch
    ];
  };
in pkgs.runCommand "orbit-regression" {
  nativeBuildInputs = [ orbit mission-control pkgs.python3 pkgs.nodejs_22 pkgs.esbuild ];
} ''
  set -euo pipefail
  cp -r ${src}/. .
  export ORBIT_HOME=127.0.0.1:9000
  orbit check examples/day0_sum.orb --home "$ORBIT_HOME"
  if orbit check examples/bad_reg_overflow.orb --home "$ORBIT_HOME" 2>bad.log; then
    echo "register overflow was accepted" >&2
    exit 1
  fi
  grep -F 'E042' bad.log
  orbit run examples/day0_sum.orb --input examples/day0_input.txt --home "$ORBIT_HOME" | grep -F 'day 1 = 83730 (laps=1,'

  node --test infra/billing-killswitch/test.js
  node --check mission-control/server.mjs
  test ! -e ${mission-control}/share/mission-control/index.html
  # pack-web runs test-play on the minified IDE. Supply the installed
  # compiler so the Rust comparison can never silently skip.
  mkdir -p target/release
  ln -s ${orbit}/bin/orbit target/release/orbit
  python3 scripts/pack-web.py packed
  timeout 25s node ${./loopback.mjs}
  touch "$out"
''
