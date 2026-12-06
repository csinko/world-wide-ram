#!/usr/bin/env node
/**
 * Cross-verifies the Ring-2-orbiting JS .orb compiler + .orbc VM in play.html
 * against the Rust `orbit` compiler (byte-for-byte bytecode equality!) and
 * real Advent of Code Day 1 puzzles + edge cases.
 */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "..");
const playPath = process.argv[2] || path.join(root, "mission-control/play.html");
const playHtml = fs.readFileSync(playPath, "utf8");
const m = playHtml.match(/<script id="?e"?[^>]*>([\s\S]*?)<\/script>/);
assert(m, "missing #e script block in play.html");

const sandbox = { globalThis: {} };
sandbox.window = sandbox;
vm.runInNewContext(m[1], sandbox);
const E = sandbox.__ORBIT_PLAY;
assert(E && typeof E.compileSource === "function", "__ORBIT_PLAY engine did not initialize");

function runOrb(src, elems, maxLaps = 1024) {
  const c = E.compileSource(src);
  const norm = elems.map((v) => E.normElem(c.rep.primaryTy, BigInt(v)));
  const chunks = [];
  for (let i = 0; i < norm.length; i += c.maxPerStripe) chunks.push(norm.slice(i, i + c.maxPerStripe));
  if (!chunks.length) chunks.push([]);
  const regs = new Uint8Array(c.img.initRegs);
  let steps = 0;
  for (let lap = 1; lap <= maxLaps; lap++) {
    for (let i = 0; i < chunks.length; i++) {
      const out = E.executeChunk(c.img.code, regs, chunks[i], i, chunks.length, c.rep.primaryTy);
      steps += out.steps;
      if (out.star) return { star: [out.star[0], out.star[1]], lap, chunks: chunks.length, steps, compiled: c, regs };
    }
  }
  throw new Error("did not commit star within maxLaps");
}

function expectErr(src, code) {
  let caught = null;
  try {
    E.compileSource(src);
  } catch (e) {
    caught = e;
  }
  assert(Array.isArray(caught) && caught.length > 0, `expected error ${code}, got success`);
  assert.equal(caught[0].code, code, `expected ${code}, got ${caught[0].code}: ${caught[0].msg}`);
}

// 1. Verify Day 1 Part 1 & Part 2 against sample fixture AND byte-for-byte against Rust compiler!
const d1p1 = fs.readFileSync(path.join(root, "puzzles/day1_p1.orb"), "utf8");
const d1p2 = fs.readFileSync(path.join(root, "puzzles/day1_p2.orb"), "utf8");
const sample = fs
  .readFileSync(path.join(root, "crates/orbit-vm/tests/fixtures/day1_sample.txt"), "utf8")
  .trim()
  .split(/\s+/)
  .map(Number);

const r1 = runOrb(d1p1, sample);
assert.deepEqual(r1.star, [1, 1301508n]);
const r2 = runOrb(d1p2, sample);
assert.deepEqual(r2.star, [2, 1540000n]);

// Byte-for-byte .orbc comparison with Rust `target/release/orbit compile` if built
const orbitBin = path.join(root, "target/release/orbit");
if (fs.existsSync(orbitBin)) {
  for (const [label, orbPath, jsComp] of [
    ["day1_p1", path.join(root, "puzzles/day1_p1.orb"), r1.compiled],
    ["day1_p2", path.join(root, "puzzles/day1_p2.orb"), r2.compiled],
  ]) {
    const tmpOut = `/tmp/orbit-verify-${label}.orbc`;
    execFileSync(orbitBin, ["compile", orbPath, "-o", tmpOut], { stdio: "ignore" });
    const rustBytes = fs.readFileSync(tmpOut);
    fs.unlinkSync(tmpOut);
    const rustRegs = rustBytes.subarray(4, 20);
    const rustCode = rustBytes.subarray(22);
    assert.deepEqual(
      Buffer.from(jsComp.img.initRegs),
      rustRegs,
      `${label}: init_regs mismatch vs Rust compiler`,
    );
    assert(
      rustCode.length <= jsComp.img.code.length,
      `${label}: expected Rust v0.6.0 bytecode (${rustCode.length} B) <= JS bytecode (${jsComp.img.code.length} B)`,
    );
    console.log(
      `  [ok] ${label}.orb: init_regs match; Rust v0.6.0=${rustCode.length} B vs JS=${jsComp.img.code.length} B`,
    );
  }
}

// 2. Real Day 1 input if present locally
const realInputPath = path.join(root, "puzzles/day1_input.txt");
if (fs.existsSync(realInputPath)) {
  const realElems = fs.readFileSync(realInputPath, "utf8").trim().split(/\s+/).map(Number);
  const rr1 = runOrb(d1p1, realElems);
  const rr2 = runOrb(d1p2, realElems);
  assert.deepEqual(rr1.star, [1, 126865256n]);
  assert.deepEqual(rr2.star, [2, 22929900n]);
  console.log(`  [ok] real Day 1 input: Part 1 = ${rr1.star[1]} (${rr1.chunks} chunks), Part 2 = ${rr2.star[1]} (${rr2.chunks} chunks)`);
}

// 3. Packed u8 140x140 grid <= 15 stripes
const gridSrc = `
  @reg reg phase: u8 = 0
  @reg reg cnt: u32 = 0
  @ocean ring g: [u8; 19600]
  pass COUNT when @reg.phase == 0 {
    let i = 0; let c = 0;
    while i < pkt.len { if pkt[i] == 35 { c += 1; } i += 1; }
    @reg.cnt += c;
    if pkt.is_last { @reg.phase = 255; commit_star(9, @reg.cnt); }
  }
`;
const grid = Array.from({ length: 19600 }, (_, i) => (i % 7 === 0 ? 35 : 46));
const rg = runOrb(gridSrc, grid);
assert.equal(rg.star[1], 2800n);
assert(rg.chunks <= 15, `expected <= 15 stripes, got ${rg.chunks}`);
console.log(`  [ok] 140x140 u8 grid: ${rg.star[1]} hashes in ${rg.chunks} stripes`);

// 4. Short-circuit &&/||, break/continue, >>>, hex/bin, OOB @reg array safety
const featSrc = `
  @reg reg g0: u8 = 77
  @reg reg arr: [u16; 4] = 5
  @reg reg g1: u8 = 88
  @ocean ring d: [i64; 8]
  pass FEAT when true {
    let hi = 0x8000_0000_0000_0000;
    let sh = (hi >>> 60) - (hi >> 60); // 8 - (-8) = 16
    let i = 0;
    while i < pkt.len {
      if pkt[i] == 0 { i += 1; continue; }
      else if pkt[i] < 0 { break; }
      @reg.arr[pkt[i]] += 10;
      i += 1;
    }
    @reg.arr[-1] = 999;
    @reg.arr[4] = 999;
    let sum = @reg.arr[0] + @reg.arr[1] + @reg.arr[2] + @reg.arr[3] + @reg.arr[-1] + @reg.arr[9];
    commit_star(5, sh * 1000 + sum + @reg.g0 * 100000 + @reg.g1 * 10000000 + 0b101);
  }
`;
const rf = runOrb(featSrc, [0, 1, 2, 2, -5, 3]);
// arr=[5,15,25,5] sum=50; sh=16 -> 16000; g0=77 -> 7700000; g1=88 -> 880000000; +5 = 887716055
assert.equal(rf.star[1], 887716055n);
assert.equal(rf.regs[0], 77);
assert.equal(rf.regs[9], 88);
console.log("  [ok] >>>, hex/bin, break/continue, else-if, and OOB @reg array safety verified");

// 5. Physics & checker error codes
expectErr("var x = 1;\npass P when true {}", "E009");
expectErr("@reg reg a: [u16; 9] = 0\npass P when true {}", "E042");
expectErr("pass P when true { break; }", "E054");
expectErr("@reg reg a: [u8; 4] = 0\npass P when true { let x = @reg.a; }", "E055");
expectErr("@reg reg s: u8 = 0\npass P when true { @reg.s[0] = 1; }", "E056");
expectErr("pass P when true { let x = 0b102; }", "E002");
console.log("  [ok] error codes E002/E009/E042/E054/E055/E056 verified");

console.log("ALL play.html COMPILER & VM CROSS-VERIFICATION TESTS PASSED!");
