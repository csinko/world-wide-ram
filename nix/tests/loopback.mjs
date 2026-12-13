// Runs inside a Linux Nix build sandbox with a private loopback interface.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createSocket } from "node:dgram";
import { readFileSync, writeFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import vm from "node:vm";

const home = "127.0.0.1:9000";
const base = "http://127.0.0.1:8080";
const signal = AbortSignal.timeout(15000);
const groups = [];

async function start(bin, args, count = 1) {
  // Keep each simulator and its reflector children in one cleanup group.
  const child = spawn(bin, args, { detached: true, stdio: ["ignore", "inherit", "pipe"] });
  groups.push(child);
  const lines = createInterface({ input: child.stderr, signal });
  let startup = "";
  for await (const line of lines) {
    startup += line + "\n";
    // Reflectors share stderr and may interleave their startup messages.
    count -= (line.match(/listening on/g) ?? []).length;
    if (count <= 0) {
      child.stderr.pipe(process.stderr);
      return;
    }
  }
  throw Error(`${bin} failed to start\n${startup}`);
}

function orbit(command, ...args) {
  execFileSync("orbit", [command, ...args, "--home", home, "--entry", home],
    { stdio: "inherit", timeout: 5000 });
}

async function get(path, options = {}) {
  const res = await fetch(base + path, { signal, ...options });
  assert.equal(res.status, 200, path);
  return res;
}

// Feed one real compact telemetry event through the gateway and packed page.
// This catches protocol drift, including "batch" vs "pulses" listener names.
async function checkMarker(html) {
  const handlers = {};
  let streams = 0;
  const page = {
    EventSource: class {
      constructor() { streams++; }
      close() { streams--; }
      addEventListener(name, fn) { handlers[name] = fn; }
    },
    document: {}, matchMedia: () => ({ matches: false }),
    dot: { style: {}, animate(frames) { this.path = frames.left; } },
    live: {}, lap: {}, chart: {}, range: {},
    st: {}, sg: {}, gf: {},
  };
  vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1], page);
  assert.equal(streams, 1);
  page.document.hidden = true;
  page.document.onvisibilitychange();
  assert.equal(streams, 0, "hidden tab still streaming");
  page.document.hidden = false;
  page.document.onvisibilitychange();
  assert.equal(streams, 1);

  const state = await (await get("/api/state")).json();
  handlers.snapshot({ data: JSON.stringify(state) });
  assert.ok(page.dot.hidden);
  assert.doesNotMatch(page.st.innerHTML, /0x/);
  Object.assign(state, { alive: true, rttMs: 330, rttHistory: [[330], [330]], starMask: 2 });
  handlers.snapshot({ data: JSON.stringify(state) });
  assert.match(page.st.innerHTML, /0x0002/);
  assert.doesNotMatch(page.st.innerHTML, /0x0001/);
  assert.equal(page.chart.textContent, "▁▁");
  assert.equal(page.range.textContent, "330/330ms");
  const events = await get("/events");
  const udp = createSocket("udp4");
  udp.send(Buffer.from("WHP1\x02\x03\x00\x03"), 9900, "127.0.0.1", () => udp.close());
  let buffer = "";
  for await (const chunk of events.body.pipeThrough(new TextDecoderStream())) {
    buffer += chunk;
    const event = buffer.match(/event: (\w+)\ndata: (\[.*\])\n\n/);
    if (!event) continue;
    assert.ok(handlers[event[1]], `packed page has no listener for ${event[1]}`);
    handlers[event[1]]({ data: event[2] });
    assert.deepEqual([...page.dot.path], ["50%", "75%"]);
    return;
  }
  throw Error("event stream closed before the hop reached the page");
}

try {
  const html = readFileSync("packed/index.html", "utf8");
  assert.ok(readFileSync("packed/index.html.br").length <= 2024, "index exceeded one stripe");
  assert.ok(readFileSync("packed/play.html.br").length <= 5 * 2024, "IDE exceeded five stripes");
  const server = spawn("orbit-mission-control", [], { detached: true, stdio: "inherit" });
  groups.push(server);
  while (!(await fetch(base + "/healthz", { signal }).catch(() => null))?.ok) {
    signal.throwIfAborted();
    assert.equal(server.exitCode, null, "gateway exited during startup");
    await delay(30);
  }
  await checkMarker(html);
  await start("orbit-sim", ["--home", home, "--dual-provider", "--loss-bps", "0", "--jitter-ms", "0"],
    6);
  await start("orbit-alu", ["--home", home, "--bind", home,
    "--primary-hops", "127.0.0.1:9101,127.0.0.1:9102,127.0.0.1:9103",
    "--secondary-hops", "127.0.0.1:9201,127.0.0.1:9202,127.0.0.1:9203"]);

  orbit("ignite");
  orbit("publish-web", "--index-only", "--html", "packed/index.html.br");
  const web = await get("/");
  assert.equal(web.headers.get("X-WWRAM-Local-Disk-Bytes"), "0");
  assert.equal(web.headers.get("X-WWRAM-Ring"), "2");
  assert.equal(await web.text(), html);

  // 12x12 blocks of 3x3 trees. Counting diagonal pairs independently
  // gives 57,492 squares. The lap budget is independent of runner speed.
  const rows = Array.from({ length: 140 }, (_, y) =>
    y % 12 < 3 ? "###.........".repeat(12).slice(0, 140) : ".".repeat(140));
  writeFileSync("grid.txt", rows.join("\n") + "\n");
  const result = execFileSync("orbit", ["run", "puzzles/day3_p2.orb", "--home", home,
    "--format", "ascii", "--input", "grid.txt", "--max-laps", "100"], { encoding: "utf8" });
  assert.match(result, /day 6 = 57492 /);
  console.log(result.trim());
  orbit("inject", "examples/parallel_trees.orb", "--format", "ascii", "--map-laps", "1", "--input", "grid.txt");
  await get("/guestbook", { method: "POST", body: JSON.stringify({ name: "Nix", msg: "in flight" }) });
  let state;
  for (;;) {
    state = await (await get("/api/state")).json();
    if (state.starMask) assert.equal(state.starsArr[0], 1296);
    if (state.starMask && state.ring0ChambersAlive === 2 &&
        state.guestbookEntries.some(e => e.name === "Nix" && e.msg === "in flight")) {
      break;
    }
    await delay(200);
  }
  assert.ok(state.alive && state.webRingAlive && state.lap > 1);
  console.log("PASS: packed page, compact hop, dual heartbeat, mapped star, guestbook and zero-disk HTTP");
} finally {
  for (const child of groups.reverse()) {
    try { process.kill(-child.pid, "SIGTERM"); } catch (e) { if (e.code !== "ESRCH") throw e; }
  }
}
