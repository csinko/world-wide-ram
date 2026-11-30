#!/usr/bin/env node
/**
 * ORBIT Mission Control — High-Scale Read-Only Telemetry Fan-Out Server
 *
 * Designed to survive a Hacker News / viral traffic spike (10,000+ concurrent viewers):
 *  - Coalesces UDP telemetry into a single pre-serialized Buffer broadcast at 10 Hz
 *    (zero per-client JSON.stringify; zero per-packet fan-out storms).
 *  - Drops slow consumers via TCP writableLength backpressure (>64 KB).
 *  - Hard connection ceiling (ORBIT_MAX_CLIENTS, default 20000) + CDN-cacheable /api/state.
 *  - Exposes K8s /healthz, /readyz, and Prometheus /metrics endpoints.
 *  - Strictly read-only passive tap: never writes back to the planetary ring.
 */
import dgram from "node:dgram";
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const UDP_PORT = Number(process.env.ORBIT_TEL_PORT || 9900);
const UDP_BIND = process.env.ORBIT_TEL_BIND || "0.0.0.0";
const HTTP_PORT = Number(process.env.ORBIT_HTTP_PORT || 8080);
const MAX_CLIENTS = Number(process.env.ORBIT_MAX_CLIENTS || 20000);
const MAX_BACKPRESSURE_BYTES = 65536;

const clients = new Set();
let pendingPulses = [];
let cachedStateBuf = Buffer.from("{}");
let cachedSnapshotSseBuf = Buffer.from("event: snapshot\ndata: {}\n\n");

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
  regHex: "00000000000000000000000000000000",
  viewers: 0,
  nodeVersions: { 0: 1, 1: 1, 2: 1, 3: 1 },
  recentLogs: [],
};

function pushLog(text, level = "info") {
  state.recentLogs.unshift({ ts: Date.now(), level, text });
  if (state.recentLogs.length > 25) state.recentLogs.pop();
}

function refreshCachedBuffers() {
  state.viewers = clients.size;
  const json = JSON.stringify(state);
  cachedStateBuf = Buffer.from(json);
  cachedSnapshotSseBuf = Buffer.from(`event: snapshot\ndata: ${json}\n\n`);
}

function writeToAllClients(buf) {
  for (const res of clients) {
    if (res.destroyed || res.writableEnded || res.writableLength > MAX_BACKPRESSURE_BYTES) {
      clients.delete(res);
      try { res.destroy(); } catch {}
      continue;
    }
    try {
      res.write(buf);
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
        pushLog(`Reed-Solomon healed ${ev.healed_this_lap} dropped shard(s) on lap #${ev.lap}`, "heal");
      }
      pendingPulses.push({ t: "hb" });
      break;
    case "hop":
      state.nodeVersions[ev.region_id] = ev.version;
      if (ev.ring_id === 0 && state.orbitMode === "hibernating") {
        state.alive = true;
        state.lastHeartbeatTs = Date.now();
      }
      if (pendingPulses.length < 16) {
        pendingPulses.push({ t: "hop", f: ev.region_id, to: ev.next_region_id, k: ev.kind, d: ev.route_dir });
      }
      break;
    case "route_spliced":
      state.orbitMode = ev.mode;
      state.activeHops = ev.hop_ids || state.activeHops;
      pushLog(`LIVE ROUTE SPLICE at ${ev.region.toUpperCase()}: Ring ${ev.ring_id} -> [${(ev.hop_ids || []).join(",")}] (${ev.mode})`, "ota");
      break;
    case "ring_aborted":
      pushLog(`WORKSPACE RING ${ev.ring_id} ABORTED at ${ev.region.toUpperCase()}`, "kill");
      break;
    case "packet_dropped":
      state.dropsSeen += 1;
      break;
    case "alu_killed":
      pushLog(`SIGKILL #${ev.kill_num} hit orbit-alu (pid=${ev.pid}) — blank CPU respawned`, "kill");
      break;
    case "alu_boot":
      pushLog(`orbit-alu online (pid=${ev.pid}) — 0 bytes persistent RAM`, "info");
      break;
    case "star_committed":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      pushLog(`STAR COMMITTED! Day ${ev.day} = ${ev.answer} (${ev.steps} steps)`, "star");
      break;
    case "workspace_step":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      break;
    case "ota_hop":
      state.nodeVersions[ev.region_id] = ev.version;
      pushLog(`GOLDEN WAVE OTA: ${ev.region.toUpperCase()} flipped to v${ev.version} (zero SSH)`, "ota");
      pendingPulses.push({ t: "ota", f: ev.region_id, to: (ev.region_id + 1) % 4 });
      break;
    case "ota_complete":
      state.nodeVersions[0] = ev.version;
      pushLog(`GOLDEN WAVE v${ev.version} circled Earth in ${ev.rtt_ms}ms!`, "ota");
      break;
  }
});

udp.bind(UDP_PORT, UDP_BIND, () => {
  console.log(`[mission-control] Passive UDP tap listening on ${UDP_BIND}:${UDP_PORT}`);
});

// 10 Hz coalesced fan-out loop (single Buffer allocation shared across all viewers!)
setInterval(() => {
  if (pendingPulses.length > 0 && clients.size > 0) {
    const batchBuf = Buffer.from(`event: batch\ndata: ${JSON.stringify(pendingPulses)}\n\n`);
    pendingPulses = [];
    writeToAllClients(batchBuf);
  } else {
    pendingPulses = [];
  }
}, 100);

// 2 Hz state snapshot & flatline check
setInterval(() => {
  if (state.alive && Date.now() - state.lastHeartbeatTs > 2500) {
    state.alive = false;
    pushLog("HEARTBEAT FLATLINE DETECTED (>2.5s without planetary return)", "kill");
  }
  refreshCachedBuffers();
  if (clients.size > 0) {
    writeToAllClients(cachedSnapshotSseBuf);
  }
}, 500);

// 2. Public Read-Only HTTP + SSE Server
const indexHtmlBuf = fs.readFileSync(path.join(__dirname, "index.html"));
refreshCachedBuffers();

const server = http.createServer((req, res) => {
  const url = (req.url || "/").split("?")[0];

  if (url === "/healthz" || url === "/readyz") {
    res.writeHead(200, { "Content-Type": "text/plain" });
    res.end("ok\n");
    return;
  }

  if (url === "/metrics") {
    const metrics = [
      `orbit_heartbeat_alive ${state.alive ? 1 : 0}`,
      `orbit_laps_total ${state.lap}`,
      `orbit_rtt_ms ${state.rttMs}`,
      `orbit_dwell_us ${state.dwellUs}`,
      `orbit_photon_duty_pct ${state.photonDutyPct}`,
      `orbit_ecc_heals_total ${state.eccHeals}`,
      `orbit_alu_kills_survived_total ${state.killsSurvived}`,
      `orbit_stars_count ${state.stars}`,
      `orbit_viewers_connected ${clients.size}`,
    ].join("\n") + "\n";
    res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4" });
    res.end(metrics);
    return;
  }

  if (url === "/api/state") {
    res.writeHead(200, {
      "Content-Type": "application/json",
      "Cache-Control": "public, max-age=1",
      "Access-Control-Allow-Origin": "*",
    });
    res.end(cachedStateBuf);
    return;
  }

  if (url === "/events") {
    if (clients.size >= MAX_CLIENTS) {
      res.writeHead(503, { "Content-Type": "text/plain", "Retry-After": "5" });
      res.end("Viewer capacity reached; poll /api/state\n");
      return;
    }
    res.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      Connection: "keep-alive",
      "X-Accel-Buffering": "no",
      "Access-Control-Allow-Origin": "*",
    });
    res.write(cachedSnapshotSseBuf);
    clients.add(res);
    req.on("close", () => clients.delete(res));
    return;
  }

  res.writeHead(200, {
    "Content-Type": "text/html; charset=utf-8",
    "Cache-Control": "public, max-age=10",
  });
  res.end(indexHtmlBuf);
});

server.keepAliveTimeout = 65000;
server.listen(HTTP_PORT, "0.0.0.0", () => {
  console.log(`[mission-control] Public observatory live at http://0.0.0.0:${HTTP_PORT} (max_clients=${MAX_CLIENTS})`);
});
