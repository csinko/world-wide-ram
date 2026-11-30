#!/usr/bin/env node
/**
 * ORBIT Mission Control — Strictly Read-Only Passive Telemetry Fan-Out Server
 *
 * Listens for passive fire-and-forget UDP telemetry JSON on :9900 and fans out
 * live Server-Sent Events (SSE) to public browser viewers on :8080.
 * Zero external npm dependencies. Cannot mutate or store planetary RAM!
 */
import dgram from "node:dgram";
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const UDP_PORT = Number(process.env.ORBIT_TEL_PORT || 9900);
const HTTP_PORT = Number(process.env.ORBIT_HTTP_PORT || 8080);

const clients = new Set();
const state = {
  alive: false,
  orbitMode: "active",
  activeHops: [0, 1, 2, 3],
  lastHeartbeatTs: 0,
  bornMs: 0,
  lap: 0,
  rttMs: 0,
  dwellUs: 0,
  photonDutyPct: 99.96,
  eccHeals: 0,
  killsSurvived: 0,
  dropsSeen: 0,
  stars: 0,
  activeDay: 0,
  starDay1: 0,
  airHex: "00000000000000000000000000000000",
  airPhase: 0,
  airAccum: 0,
  nodeVersions: { 0: 1, 1: 1, 2: 1, 3: 1 },
  recentLogs: [],
};

function pushLog(text, level = "info") {
  state.recentLogs.unshift({ ts: Date.now(), level, text });
  if (state.recentLogs.length > 30) state.recentLogs.pop();
}

function broadcast(eventName, payload) {
  const frame = `event: ${eventName}\ndata: ${JSON.stringify(payload)}\n\n`;
  for (const res of clients) {
    try {
      res.write(frame);
    } catch {
      clients.delete(res);
    }
  }
}

// 1. Passive UDP Telemetry Tap
const udp = dgram.createSocket("udp4");
udp.on("message", (msg) => {
  let ev;
  try {
    ev = JSON.parse(msg.toString("utf8"));
  } catch {
    return;
  }

  switch (ev.event) {
    case "heartbeat":
      state.alive = true;
      state.lastHeartbeatTs = Date.now();
      state.bornMs = ev.born_ms || state.bornMs;
      state.lap = Math.max(state.lap, ev.lap);
      state.rttMs = ev.rtt_ms;
      state.dwellUs = ev.dwell_us;
      state.photonDutyPct = ev.photon_duty_pct;
      state.eccHeals = Math.max(state.eccHeals, ev.ecc_heals);
      state.killsSurvived = Math.max(state.killsSurvived, ev.kills_survived);
      state.stars = Math.max(state.stars, ev.stars);
      state.activeDay = Math.max(state.activeDay, ev.active_day);
      if (ev.star_day1) state.starDay1 = ev.star_day1;
      if (ev.healed_this_lap > 0) {
        pushLog(`Reed-Solomon healed ${ev.healed_this_lap} dropped ocean shard(s) on lap #${ev.lap}`, "heal");
      }
      break;
    case "hop":
      state.nodeVersions[ev.region_id] = ev.version;
      // While hibernating in pure cloud orbit, Ring 0 hops keep the heartbeat alive!
      if (ev.ring_id === 0 && state.orbitMode === "hibernating") {
        state.alive = true;
        state.lastHeartbeatTs = Date.now();
      }
      break;
    case "route_spliced":
      state.orbitMode = ev.mode;
      state.activeHops = ev.hop_ids || state.activeHops;
      pushLog(
        `LIVE ROUTE SPLICE at ${ev.region.toUpperCase()}: Ring ${ev.ring_id} -> hops [${(ev.hop_ids || []).join(",")}] (${ev.mode})`,
        "ota"
      );
      break;
    case "ring_aborted":
      pushLog(`WORKSPACE RING ${ev.ring_id} ABORTED at ${ev.region.toUpperCase()} (Heartbeat untouched)`, "kill");
      break;
    case "packet_dropped":
      state.dropsSeen += 1;
      break;
    case "alu_killed":
      pushLog(`CHAOS ASSASSIN: SIGKILL #${ev.kill_num} hit orbit-alu (pid=${ev.pid}) — blank CPU respawned!`, "kill");
      break;
    case "alu_boot":
      pushLog(`orbit-alu online (pid=${ev.pid}) — 0 bytes persistent RAM`, "info");
      break;
    case "star_committed":
      pushLog(`STAR COMMITTED! Day ${ev.day} = ${ev.answer} (computed statelessly in ${ev.steps} steps)`, "star");
      break;
    case "ota_hop":
      state.nodeVersions[ev.region_id] = ev.version;
      pushLog(`GOLDEN WAVE OTA: ${ev.region.toUpperCase()} flipped live to v${ev.version} (zero SSH!)`, "ota");
      break;
    case "ota_complete":
      state.nodeVersions[0] = ev.version;
      pushLog(`GOLDEN WAVE v${ev.version} circled Earth in ${ev.rtt_ms}ms! mask=0b${ev.applied_mask.toString(2).padStart(4, "0")}`, "ota");
      break;
    case "air_pulse":
      state.airHex = ev.hex;
      state.airPhase = ev.phase;
      state.airAccum = ev.accum;
      break;
    case "air_clap":
      pushLog(ev.msg, "heal");
      break;
  }

  broadcast("tel", ev);
});

udp.bind(UDP_PORT, "127.0.0.1", () => {
  console.log(`[mission-control] Passive UDP telemetry tap listening on 127.0.0.1:${UDP_PORT}`);
});

// Check for flatline every 500ms
setInterval(() => {
  if (state.alive && Date.now() - state.lastHeartbeatTs > 2500) {
    state.alive = false;
    pushLog("HEARTBEAT FLATLINE DETECTED (>2.5s without planetary return)", "kill");
  }
  broadcast("snapshot", state);
}, 500);

// 2. Public Read-Only HTTP + SSE Server
const indexHtml = fs.readFileSync(path.join(__dirname, "index.html"), "utf8");

const server = http.createServer((req, res) => {
  if (req.url === "/events") {
    res.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      Connection: "keep-alive",
      "Access-Control-Allow-Origin": "*",
    });
    res.write(`event: snapshot\ndata: ${JSON.stringify(state)}\n\n`);
    clients.add(res);
    req.on("close", () => clients.delete(res));
    return;
  }

  if (req.url === "/api/state") {
    res.writeHead(200, { "Content-Type": "application/json", "Access-Control-Allow-Origin": "*" });
    res.end(JSON.stringify(state));
    return;
  }

  res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
  res.end(indexHtml);
});

server.listen(HTTP_PORT, "0.0.0.0", () => {
  console.log(`[mission-control] Public 3D NORAD Globe live at http://localhost:${HTTP_PORT}`);
});
