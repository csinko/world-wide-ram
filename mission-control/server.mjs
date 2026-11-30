#!/usr/bin/env node
/**
 * World Wide RAM — Passive Read-Only Mission Control Fan-Out Server.
 *
 * Listens for fire-and-forget UDP telemetry JSON on :9900 and serves the
 * public observatory on :8080. Strictly read-only: never writes back to
 * the planetary ring or stores backup memory.
 *
 * Viewer-scale safeguards:
 *   - Coalesces telemetry bursts into one pre-serialized Buffer at 10 Hz.
 *   - Drops slow SSE consumers when socket backlog exceeds 64 KB.
 *   - Enforces ORBIT_MAX_CLIENTS (default 20,000) with CDN-cacheable /api/state.
 *   - Exposes /healthz, /readyz, and Prometheus /metrics.
 */

import dgram from "node:dgram";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

const UDP_PORT = Number(process.env.ORBIT_TEL_PORT || 9900);
const UDP_BIND = process.env.ORBIT_TEL_BIND || "0.0.0.0";
const HTTP_PORT = Number(process.env.ORBIT_HTTP_PORT || 8080);
const MAX_CLIENTS = Number(process.env.ORBIT_MAX_CLIENTS || 20000);
const MAX_BACKPRESSURE_BYTES = 65536;
const FLATLINE_TIMEOUT_MS = 2500;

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
  starMask: 0,
  activeDay: 0,
  starDay1: 0,
  starsArr: new Array(25).fill(0),
  regHex: "00000000000000000000000000000000",
  viewers: 0,
  nodeVersions: { 0: 1, 1: 1, 2: 1, 3: 1 },
  recentLogs: [],
};

function pushLog(text, level = "info") {
  state.recentLogs.unshift({ ts: Date.now(), level, text });
  if (state.recentLogs.length > 25) {
    state.recentLogs.pop();
  }
}

function refreshCachedBuffers() {
  state.viewers = clients.size;
  const json = JSON.stringify(state);
  cachedStateBuf = Buffer.from(json);
  cachedSnapshotSseBuf = Buffer.from(`event: snapshot\ndata: ${json}\n\n`);
}

function broadcastBuffer(buf) {
  for (const res of clients) {
    if (res.destroyed || res.writableEnded || res.writableLength > MAX_BACKPRESSURE_BYTES) {
      clients.delete(res);
      try {
        res.destroy();
      } catch {
        // Ignore errors when tearing down a stalled socket.
      }
      continue;
    }
    try {
      res.write(buf);
    } catch {
      clients.delete(res);
    }
  }
}

function handleTelemetryEvent(ev) {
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
      state.starMask = state.starMask | (ev.star_mask || 0);
      state.activeDay = Math.max(state.activeDay, ev.active_day);
      if (ev.star_day1) state.starDay1 = ev.star_day1;
      if (Array.isArray(ev.stars_arr) && ev.stars_arr.length === 25) {
        for (let i = 0; i < 25; i++) {
          if ((state.starMask & (1 << i)) !== 0 && ev.stars_arr[i] !== 0) {
            state.starsArr[i] = ev.stars_arr[i];
          }
        }
      }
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
        pendingPulses.push({
          t: "hop",
          f: ev.region_id,
          to: ev.next_region_id,
          k: ev.kind,
          d: ev.route_dir,
        });
      }
      break;

    case "route_spliced":
      state.orbitMode = ev.mode;
      state.activeHops = ev.hop_ids || state.activeHops;
      pushLog(
        `Route splice at ${ev.region.toUpperCase()}: Ring ${ev.ring_id} -> [${(ev.hop_ids || []).join(",")}] (${ev.mode})`,
        "ota",
      );
      break;

    case "ring_aborted":
      pushLog(`Workspace Ring ${ev.ring_id} aborted at ${ev.region.toUpperCase()}`, "kill");
      break;

    case "packet_dropped":
      state.dropsSeen += 1;
      break;

    case "alu_killed":
      pushLog(`SIGKILL #${ev.kill_num} hit orbit-alu (pid=${ev.pid}); blank CPU respawned`, "kill");
      break;

    case "alu_boot":
      pushLog(`orbit-alu online (pid=${ev.pid}, 0 bytes persistent RAM)`, "info");
      break;

    case "star_committed":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      pushLog(`Star committed: Day ${ev.day} = ${ev.answer} (${ev.steps} steps)`, "star");
      break;

    case "workspace_step":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      break;

    case "ota_hop":
      state.nodeVersions[ev.region_id] = ev.version;
      pushLog(`Golden Wave OTA: ${ev.region.toUpperCase()} -> v${ev.version}`, "ota");
      pendingPulses.push({ t: "ota", f: ev.region_id, to: (ev.region_id + 1) % 4 });
      break;

    case "ota_complete":
      state.nodeVersions[0] = ev.version;
      pushLog(`Golden Wave v${ev.version} circled Earth in ${ev.rtt_ms} ms`, "ota");
      break;
  }
}

function renderMetrics() {
  return [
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
}

// Passive UDP telemetry tap
const udp = dgram.createSocket("udp4");
udp.on("message", (msg) => {
  try {
    handleTelemetryEvent(JSON.parse(msg.toString("utf8")));
  } catch {
    // Ignore malformed datagrams.
  }
});
udp.bind(UDP_PORT, UDP_BIND, () => {
  console.log(`[mission-control] passive UDP tap on ${UDP_BIND}:${UDP_PORT}`);
});

// 10 Hz coalesced pulse fan-out (single Buffer shared across all viewers)
setInterval(() => {
  if (pendingPulses.length === 0) return;
  const batch = pendingPulses;
  pendingPulses = [];
  if (clients.size > 0) {
    broadcastBuffer(Buffer.from(`event: batch\ndata: ${JSON.stringify(batch)}\n\n`));
  }
}, 100);

// 2 Hz snapshot broadcast and flatline monitor
setInterval(() => {
  if (state.alive && Date.now() - state.lastHeartbeatTs > FLATLINE_TIMEOUT_MS) {
    state.alive = false;
    pushLog("Heartbeat flatline (>2.5s without planetary return)", "kill");
  }
  refreshCachedBuffers();
  if (clients.size > 0) {
    broadcastBuffer(cachedSnapshotSseBuf);
  }
}, 500);

// Public read-only HTTP + SSE server
const indexHtmlBuf = fs.readFileSync(path.join(__dirname, "index.html"));
const rfcPath = path.resolve(__dirname, "..", "docs", "RFC-0001.txt");
const manPath = path.resolve(__dirname, "..", "man", "orbit.1");
const rfcBuf = fs.existsSync(rfcPath) ? fs.readFileSync(rfcPath) : null;
const manBuf = fs.existsSync(manPath) ? fs.readFileSync(manPath) : null;
refreshCachedBuffers();

const server = http.createServer((req, res) => {
  const url = (req.url || "/").split("?")[0];

  if (url === "/healthz" || url === "/readyz") {
    res.writeHead(200, { "Content-Type": "text/plain" });
    res.end("ok\n");
    return;
  }

  if ((url === "/RFC-0001.txt" || url === "/docs/RFC-0001.txt") && rfcBuf) {
    res.writeHead(200, {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "public, max-age=60",
    });
    res.end(rfcBuf);
    return;
  }

  if ((url === "/orbit.1" || url === "/man/orbit.1") && manBuf) {
    res.writeHead(200, {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "public, max-age=60",
    });
    res.end(manBuf);
    return;
  }

  if (url === "/metrics") {
    res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4" });
    res.end(renderMetrics());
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
  console.log(`[mission-control] observatory on http://0.0.0.0:${HTTP_PORT} (max_clients=${MAX_CLIENTS})`);
});
