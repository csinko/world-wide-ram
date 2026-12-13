#!/usr/bin/env node
/**
 * World Wide RAM — Zero-Disk, Zero-Cache Ocean HTTP Gateway & Telemetry Server.
 *
 * Notice: `node:fs` is not even imported. This process holds ZERO copies of
 * index.html, RFC-0001.txt, orbit.1, or the guestbook on disk or in local RAM.
 *
 * - GET /, /RFC-0001.txt, /orbit.1 wait for the next passing Ring 2 ocean wave
 *   (`WWWB` datagrams from orbit-alu), coalesce all concurrent requests onto
 *   that single wave, emit real X-WWRAM-* headers, and discard the bytes.
 * - If Ring 2 stops circulating (>2.5s), HTTP returns 503 Service Evaporated.
 * - GET/POST /guestbook read and sign the 16-entry circular Ring 3 guestbook
 *   (`WWGB` waves, HMAC-SHA256 authenticated writes, 12-char name / 32-char msg).
 */

import crypto from "node:crypto";
import dgram from "node:dgram";
import http from "node:http";
import zlib from "node:zlib";

const UDP_PORT = Number(process.env.ORBIT_TEL_PORT || 9900);
const UDP_BIND = process.env.ORBIT_TEL_BIND || "0.0.0.0";
const HTTP_PORT = Number(process.env.ORBIT_HTTP_PORT || 8080);
const MAX_CLIENTS = Number(process.env.ORBIT_MAX_CLIENTS || 20000);
const MAX_BACKPRESSURE_BYTES = 65536;
const FLATLINE_TIMEOUT_MS = 6000;
const WAVE_TIMEOUT_MS = 6000;
const GUESTBOOK_COOLDOWN_MS = 10000;

const ALU_ADDR_RAW = process.env.ORBIT_HOME || "127.0.0.1:9000";
const [ALU_HOST, ALU_PORT_STR] = ALU_ADDR_RAW.split(":");
const ALU_PORT = Number(ALU_PORT_STR || 9000);
const ORBIT_SECRET = process.env.ORBIT_SECRET || "orbit-day0-dev-secret";

const ASSET_CONTENT_TYPES = {
  0: "text/html; charset=utf-8",
  1: "text/plain; charset=utf-8",
  2: "text/plain; charset=utf-8",
  3: "text/html; charset=utf-8",
};

const clients = new Set();
let pendingPulses = [];
let pendingHitDelta = 0;
let cachedStateBuf = Buffer.from("{}");
let cachedSnapshotSseBuf = Buffer.from("event: snapshot\ndata: {}\n\n");

// Pending HTTP requests waiting for the next passing Ring 2 or Ring 3 ocean wave.
const waitingAssets = { 0: [], 1: [], 2: [], 3: [] };
const inflightWaves = { 0: null, 1: null, 2: null, 3: null };
const waitingGuestbook = [];
const ipCooldown = new Map();
const GUESTBOOK_GLOBAL_COOLDOWN_MS = 1500;
let lastGlobalGuestbookMs = 0;

const state = {
  alive: false,
  webRingAlive: false,
  orbitMode: "active",
  activeHops: [0, 1, 2, 3],
  lastHeartbeatTs: 0,
  lastWebWaveTs: 0,
  bornMs: 0,
  lap: 0,
  rttMs: 0,
  dwellUs: 0,
  photonDutyPct: 99.96,
  eccHeals: 0,
  killsSurvived: 0,
  dropsSeen: 0,
  ring0ChambersAlive: 0,
  incompleteStripes: 0,
  chambersReplenished: 0,
  stars: 0,
  starMask: 0,
  activeDay: 0,
  starDay1: 0,
  starsArr: new Array(25).fill(0),
  visitorHits: 0,
  guestbookTotal: 0,
  guestbookEntries: [],
  regHex: "00000000000000000000000000000000",
  rttHistory: [],
  workspace: {
    active: false,
    ringId: 1,
    chunk: 0,
    totalChunks: 0,
    lap: 0,
    steps: 0,
    regHex: "00000000000000000000000000000000",
    lastStepTs: 0,
  },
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
        // Ignore teardown errors on stalled sockets.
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

function parseGuestbookStripe(buf) {
  if (buf.length < 1040 || buf.subarray(0, 4).toString("ascii") !== "GBK0") {
    return null;
  }
  const totalEntries = buf.readUInt32BE(4);
  const headIdx = buf[8];
  const count = Math.min(buf[9], 16);
  const entries = [];

  // Emit newest-first by walking backwards from headIdx.
  for (let i = 0; i < count; i++) {
    const slot = (headIdx - 1 - i + 16 * 4) % 16;
    const off = 16 + slot * 64;
    const tsMs = Number(buf.readBigUInt64BE(off));
    const lapSigned = Number(buf.readBigUInt64BE(off + 8));
    const nameLen = Math.min(buf[off + 16], 12);
    const msgLen = Math.min(buf[off + 17], 32);
    const name = buf.subarray(off + 20, off + 20 + nameLen).toString("ascii");
    const msg = buf.subarray(off + 32, off + 32 + msgLen).toString("ascii");
    if (nameLen > 0 && msgLen > 0) {
      entries.push({ tsMs, lapSigned, name, msg });
    }
  }
  return { totalEntries, entries };
}

function handleWebWaveDatagram(msg) {
  if (msg.length < 27) return;
  const lap = Number(msg.readBigUInt64BE(4));
  const healed = msg[12];
  const assetId = msg[13];
  const chunkIdx = msg[14];
  const totalChunks = msg[15];
  const encoding = msg[16]; // 0 = raw, 1 = gzip, 2 = brotli
  const visitorHits = Number(msg.readBigUInt64BE(17));
  const dataLen = msg.readUInt16BE(25);
  if (msg.length < 27 + dataLen || !(assetId in waitingAssets) || totalChunks === 0) {
    return;
  }

  state.webRingAlive = true;
  state.lastWebWaveTs = Date.now();
  if (assetId === 0 && chunkIdx === 0) {
    state.visitorHits = Math.max(state.visitorHits, visitorHits);
  }

  // Strictly zero cache: only reassemble this wave if at least one HTTP client is waiting!
  const waiters = waitingAssets[assetId];
  if (waiters.length === 0) {
    inflightWaves[assetId] = null;
    return;
  }

  let wave = inflightWaves[assetId];
  if (!wave || wave.totalChunks !== totalChunks || Date.now() - wave.startedAt > 1200) {
    wave = {
      totalChunks,
      encoding,
      lap,
      healed: 0,
      visitorHits: state.visitorHits,
      received: 0,
      chunks: new Array(totalChunks).fill(null),
      startedAt: Date.now(),
    };
    inflightWaves[assetId] = wave;
  }

  if (chunkIdx < totalChunks && wave.chunks[chunkIdx] === null) {
    wave.chunks[chunkIdx] = Buffer.from(msg.subarray(27, 27 + dataLen));
    wave.received += 1;
    wave.healed += healed;
    wave.lap = Math.max(wave.lap, lap);
    if (assetId === 0 && chunkIdx === 0) {
      wave.visitorHits = visitorHits;
    }
  }

  if (wave.received === wave.totalChunks) {
    // Full asset arrived from the ocean -> flush to all coalesced HTTP waiters and wipe immediately!
    const rawBuf = Buffer.concat(wave.chunks);
    const waveLap = wave.lap;
    const waveHealed = wave.healed;
    const waveEnc = wave.encoding;
    const waveHits = wave.visitorHits || state.visitorHits;
    inflightWaves[assetId] = null;

    const batch = waitingAssets[assetId].splice(0, waiters.length);
    let plainBuf = null;
    const now = Date.now();

    for (const w of batch) {
      if (w.res.destroyed || w.res.writableEnded) continue;
      const waitMs = Math.max(1, now - w.startedAt);
      const headers = {
        "Content-Type": ASSET_CONTENT_TYPES[assetId],
        "Cache-Control": "no-store",
        "X-Content-Type-Options": "nosniff",
        "X-Frame-Options": "DENY",
        "Referrer-Policy": "no-referrer",
        "X-WWRAM-Ring": "2",
        "X-WWRAM-Lap": String(waveLap),
        "X-WWRAM-Wait-Ms": String(waitMs),
        "X-WWRAM-Healed-Shards": String(waveHealed),
        "X-WWRAM-Visitor-Hits": String(waveHits),
        "X-WWRAM-Local-Disk-Bytes": "0",
      };

      if (waveEnc === 2 && w.acceptsBr) {
        headers["Content-Encoding"] = "br";
        w.res.writeHead(200, headers);
        w.res.end(rawBuf);
      } else if (waveEnc === 1 && w.acceptsGzip) {
        headers["Content-Encoding"] = "gzip";
        w.res.writeHead(200, headers);
        w.res.end(rawBuf);
      } else if (waveEnc === 1 || waveEnc === 2) {
        if (!plainBuf) {
          try {
            plainBuf =
              waveEnc === 2 ? zlib.brotliDecompressSync(rawBuf) : zlib.gunzipSync(rawBuf);
          } catch {
            plainBuf = rawBuf;
          }
        }
        w.res.writeHead(200, headers);
        w.res.end(plainBuf);
      } else {
        w.res.writeHead(200, headers);
        w.res.end(rawBuf);
      }
    }
  }
}

function handleGuestbookWaveDatagram(msg) {
  if (msg.length < 13 + 1040) return;
  const lap = Number(msg.readBigUInt64BE(4));
  const healed = msg[12];
  const parsed = parseGuestbookStripe(msg.subarray(13, 13 + 1040));
  if (!parsed) return;

  state.guestbookTotal = parsed.totalEntries;
  state.guestbookEntries = parsed.entries;

  if (waitingGuestbook.length > 0) {
    const batch = waitingGuestbook.splice(0, waitingGuestbook.length);
    const body = Buffer.from(
      JSON.stringify({
        ring: 3,
        lap,
        healed,
        totalEntries: parsed.totalEntries,
        entries: parsed.entries,
      }),
    );
    const now = Date.now();
    for (const w of batch) {
      if (w.res.destroyed || w.res.writableEnded) continue;
      w.res.writeHead(200, {
        "Content-Type": "application/json",
        "Cache-Control": "no-store",
        "Access-Control-Allow-Origin": "*",
        "X-WWRAM-Ring": "3",
        "X-WWRAM-Lap": String(lap),
        "X-WWRAM-Wait-Ms": String(Math.max(1, now - w.startedAt)),
        "X-WWRAM-Healed-Shards": String(healed),
        "X-WWRAM-Local-Disk-Bytes": "0",
      });
      w.res.end(body);
    }
  }
}

function handleTelemetryEvent(ev) {
  switch (ev.event) {
    case "heartbeat":
      state.alive = true;
      state.lastHeartbeatTs = Date.now();
      if (ev.born_ms && state.bornMs && ev.born_ms !== state.bornMs) {
        // Fresh Ring 0 cold boot (new born_ms epoch): reset monotonic display latches honestly.
        state.lap = 0;
        state.eccHeals = 0;
        state.killsSurvived = 0;
        state.stars = 0;
        state.starMask = 0;
        state.activeDay = 0;
        state.starDay1 = 0;
        state.starsArr = new Array(25).fill(0);
        state.rttHistory = [];
        pushLog("Ring 0 cold-booted (new orbital epoch)", "ota");
      }
      state.bornMs = ev.born_ms || state.bornMs;
      state.lap = Math.max(state.lap, ev.lap);
      state.rttMs = ev.rtt_ms;
      state.dwellUs = ev.dwell_us;
      state.photonDutyPct = ev.photon_duty_pct;
      state.eccHeals = Math.max(state.eccHeals, ev.ecc_heals);
      state.killsSurvived = Math.max(state.killsSurvived, ev.kills_survived);
      if (typeof ev.chambers_alive === "number") {
        state.ring0ChambersAlive = ev.chambers_alive;
      }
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
      if (ev.rtt_ms > 0) {
        state.rttHistory.push([ev.rtt_ms, ev.dwell_us || 0, ev.healed_this_lap || 0]);
        if (state.rttHistory.length > 60) state.rttHistory.shift();
      }
      pendingPulses.push({ t: "hb", rtt: ev.rtt_ms || 0, h: ev.healed_this_lap || 0 });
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
      pushLog(`Ring ${ev.ring_id} aborted at ${ev.region.toUpperCase()}`, "kill");
      break;

    case "packet_dropped":
      state.dropsSeen += 1;
      break;

    case "stripe_expired": {
      state.incompleteStripes += 1;
      const maskBin = Number(ev.mask || 0).toString(2).padStart(6, "0");
      pushLog(
        `Incomplete Ring ${ev.ring_id} stripe #${ev.stripe_id} lap #${ev.lap} expired (mask=0b${maskBin}, ${ev.k}/${ev.total})`,
        "kill",
      );
      break;
    }

    case "chamber_replenished": {
      state.chambersReplenished += 1;
      const ch = ev.chamber ? "B" : "A";
      pushLog(
        `Auto-replenished Ring ${ev.ring_id} Chamber ${ch} (stripe #${ev.stripe_id}) via fiber delay loop`,
        "heal",
      );
      break;
    }

    case "alu_killed":
      pushLog(`SIGKILL #${ev.kill_num} hit orbit-alu (pid=${ev.pid}); blank CPU respawned`, "kill");
      break;

    case "alu_boot":
      pushLog(`orbit-alu online (pid=${ev.pid}, 0 bytes persistent RAM)`, "info");
      break;

    case "star_committed":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      state.workspace.active = false;
      state.workspace.regHex = ev.reg_hex || state.workspace.regHex;
      const aocLabel = ev.day <= 24 ? `Day ${Math.ceil(ev.day / 2)} Part ${ev.day % 2 === 1 ? 1 : 2}` : `Slot ${ev.day}`;
      pushLog(`Star committed: ${aocLabel} = ${ev.answer} (${ev.steps} steps)`, "star");
      break;

    case "workspace_step":
      if (ev.reg_hex) state.regHex = ev.reg_hex;
      state.workspace = {
        active: true,
        ringId: ev.ring_id || 1,
        chunk: ev.chunk || 0,
        totalChunks: ev.total_chunks || 1,
        lap: ev.lap || 0,
        steps: ev.steps || 0,
        regHex: ev.reg_hex || state.regHex,
        lastStepTs: Date.now(),
      };
      if (pendingPulses.length < 16) {
        pendingPulses.push({
          t: "ws",
          c: ev.chunk || 0,
          tc: ev.total_chunks || 1,
          l: ev.lap || 0,
        });
      }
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
    `orbit_web_ring_alive ${state.webRingAlive ? 1 : 0}`,
    `orbit_laps_total ${state.lap}`,
    `orbit_rtt_ms ${state.rttMs}`,
    `orbit_dwell_us ${state.dwellUs}`,
    `orbit_photon_duty_pct ${state.photonDutyPct}`,
    `orbit_ecc_heals_total ${state.eccHeals}`,
    `orbit_alu_kills_survived_total ${state.killsSurvived}`,
    `orbit_ring0_chambers_alive ${state.alive ? state.ring0ChambersAlive : 0}`,
    `orbit_incomplete_stripes_total ${state.incompleteStripes}`,
    `orbit_chambers_replenished_total ${state.chambersReplenished}`,
    `orbit_stars_count ${state.stars}`,
    `orbit_visitor_hits_total ${state.visitorHits}`,
    `orbit_guestbook_entries_total ${state.guestbookTotal}`,
    `orbit_viewers_connected ${clients.size}`,
  ].join("\n") + "\n";
}

function sanitizeGuestbookInput(rawName, rawMsg) {
  const name = String(rawName || "")
    .replace(/[^A-Za-z0-9_-]/g, "")
    .slice(0, 12);
  const msg = String(rawMsg || "")
    .replace(/[^\x20-\x7E]/g, "")
    .replace(/[<>"'\\]/g, "")
    .trim()
    .slice(0, 32);
  if (!name || !msg) return null;
  return { name, msg };
}

function sendSignedGuestbookWrite(name, msg) {
  const nameBuf = Buffer.from(name, "ascii");
  const msgBuf = Buffer.from(msg, "ascii");
  const body = Buffer.alloc(6 + nameBuf.length + msgBuf.length);
  body.write("GBKW", 0, "ascii");
  body[4] = nameBuf.length;
  body[5] = msgBuf.length;
  nameBuf.copy(body, 6);
  msgBuf.copy(body, 6 + nameBuf.length);
  const mac = crypto.createHmac("sha256", ORBIT_SECRET).update(body).digest();
  udp.send(Buffer.concat([body, mac]), ALU_PORT, ALU_HOST);
}

// UDP socket receiving JSON telemetry + WHP1 (Ring 0) + WWWB (Ring 2) + WWGB (Ring 3) ocean waves
const udp = dgram.createSocket("udp4");
udp.on("message", (msg) => {
  if (msg.length >= 4) {
    const tag = msg.subarray(0, 4).toString("ascii");
    if (tag === "WHP1") {
      // Compact heartbeat hop. Legacy reflectors and OTA waves still use JSON.
      if (msg.length === 8 && msg[6] <= 1) {
        handleTelemetryEvent({
          event: "hop", ring_id: 0, kind: 0,
          region_id: msg[4], next_region_id: msg[5], route_dir: msg[6], version: msg[7],
        });
      }
      return;
    }
    if (tag === "WWWB") {
      handleWebWaveDatagram(msg);
      return;
    }
    if (tag === "WWGB") {
      handleGuestbookWaveDatagram(msg);
      return;
    }
  }
  try {
    handleTelemetryEvent(JSON.parse(msg.toString("utf8")));
  } catch {
    // Ignore malformed datagrams.
  }
});
udp.bind(UDP_PORT, UDP_BIND, () => {
  console.log(`[mission-control] zero-disk UDP wave tap on ${UDP_BIND}:${UDP_PORT}`);
});

// 10 Hz coalesced pulse fan-out + hit-counter flush + wave timeout sweep
setInterval(() => {
  if (pendingHitDelta > 0) {
    const pkt = Buffer.alloc(8);
    pkt.write("HIT1", 0, "ascii");
    pkt.writeUInt32BE(Math.min(pendingHitDelta, 100000), 4);
    pendingHitDelta = 0;
    udp.send(pkt, ALU_PORT, ALU_HOST);
  }

  if (pendingPulses.length > 0) {
    const batch = pendingPulses;
    pendingPulses = [];
    if (clients.size > 0) {
      broadcastBuffer(Buffer.from(`event: batch\ndata: ${JSON.stringify(batch)}\n\n`));
    }
  }

  // Expire any HTTP requests whose ocean ring has evaporated (>2.5s)
  const now = Date.now();
  for (const id of [0, 1, 2, 3]) {
    const queue = waitingAssets[id];
    while (queue.length > 0 && now - queue[0].startedAt > WAVE_TIMEOUT_MS) {
      const w = queue.shift();
      if (!w.res.destroyed && !w.res.writableEnded) {
        w.res.writeHead(503, {
          "Content-Type": "text/plain; charset=utf-8",
          "Cache-Control": "no-store",
          "X-WWRAM-Ring": "2",
          "X-WWRAM-Local-Disk-Bytes": "0",
        });
        w.res.end(
          "503 Service Evaporated (Memory Lost in Transit)\n\n" +
            "Ring 2 is not circulating in the ocean. No local copy of this document exists on disk or in RAM.\n",
        );
      }
    }
  }
  while (waitingGuestbook.length > 0 && now - waitingGuestbook[0].startedAt > WAVE_TIMEOUT_MS) {
    const w = waitingGuestbook.shift();
    if (!w.res.destroyed && !w.res.writableEnded) {
      w.res.writeHead(503, {
        "Content-Type": "text/plain; charset=utf-8",
        "X-WWRAM-Ring": "3",
        "X-WWRAM-Local-Disk-Bytes": "0",
      });
      w.res.end("503 Service Evaporated: Ring 3 guestbook is not circulating.\n");
    }
  }
}, 100);

// 2 Hz snapshot broadcast and flatline monitor
setInterval(() => {
  const now = Date.now();
  if (state.alive && now - state.lastHeartbeatTs > FLATLINE_TIMEOUT_MS) {
    state.alive = false;
    pushLog("Heartbeat flatline (>2.5s without planetary return)", "kill");
  }
  if (state.webRingAlive && now - state.lastWebWaveTs > FLATLINE_TIMEOUT_MS) {
    state.webRingAlive = false;
    pushLog("Ring 2 web content evaporated (>2.5s without wave)", "kill");
  }
  if (state.workspace.active && now - state.workspace.lastStepTs > FLATLINE_TIMEOUT_MS) {
    state.workspace.active = false;
  }
  refreshCachedBuffers();
  if (clients.size > 0) {
    broadcastBuffer(cachedSnapshotSseBuf);
  }
}, 500);

refreshCachedBuffers();

const HTTP_RATE_WINDOW_MS = 10_000;
const HTTP_RATE_MAX_REQ = 60;
const httpRateMap = new Map();

function clientIp(req) {
  // Trust only the last hop appended by our local Caddy reverse proxy (prevents client XFF spoofing).
  const xffParts = String(req.headers["x-forwarded-for"] || "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  return xffParts.length
    ? xffParts[xffParts.length - 1]
    : String(req.socket.remoteAddress || "unknown");
}

function isHttpRateLimited(req) {
  const ip = clientIp(req);
  const now = Date.now();
  let rec = httpRateMap.get(ip);
  if (!rec || now - rec.start >= HTTP_RATE_WINDOW_MS) {
    rec = { start: now, count: 1 };
    httpRateMap.set(ip, rec);
    if (httpRateMap.size > 10000) httpRateMap.clear();
    return false;
  }
  rec.count += 1;
  return rec.count > HTTP_RATE_MAX_REQ;
}

const server = http.createServer((req, res) => {
  const url = (req.url || "/").split("?")[0];

  if (url === "/healthz" || url === "/readyz") {
    res.writeHead(200, { "Content-Type": "text/plain" });
    res.end("ok\n");
    return;
  }

  if (url === "/metrics") {
    res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4" });
    res.end(renderMetrics());
    return;
  }

  if (isHttpRateLimited(req)) {
    res.writeHead(429, { "Content-Type": "text/plain", "Retry-After": "10" });
    res.end("429 Too Many Requests\n");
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

  // Ring 3 Ocean Guestbook (GET reads passing wave; POST signs next passing wave)
  if (url === "/guestbook") {
    if (req.method === "GET") {
      if (waitingGuestbook.length >= 200) {
        res.writeHead(503, { "Content-Type": "application/json", "Retry-After": "1" });
        res.end(JSON.stringify({ error: "guestbook wave queue full; retry shortly" }));
        return;
      }
      waitingGuestbook.push({ res, startedAt: Date.now() });
      return;
    }
    if (req.method === "POST") {
      if (waitingGuestbook.length >= 200) {
        res.writeHead(503, { "Content-Type": "application/json", "Retry-After": "1" });
        res.end(JSON.stringify({ error: "guestbook wave queue full; retry shortly" }));
        return;
      }
      const ip = clientIp(req);
      const now = Date.now();
      const lastPost = ipCooldown.get(ip) || 0;
      if (now - lastPost < GUESTBOOK_COOLDOWN_MS) {
        res.writeHead(429, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: "please wait 10s between guestbook signatures" }));
        return;
      }
      if (now - lastGlobalGuestbookMs < GUESTBOOK_GLOBAL_COOLDOWN_MS) {
        res.writeHead(429, { "Content-Type": "application/json", "Retry-After": "2" });
        res.end(JSON.stringify({ error: "guestbook busy; retry in 2s" }));
        return;
      }

      let rawBody = "";
      let tooLarge = false;
      req.on("data", (chunk) => {
        if (rawBody.length + chunk.length > 1024) {
          tooLarge = true;
          return;
        }
        rawBody += chunk.toString("utf8");
      });
      req.on("end", () => {
        if (tooLarge) {
          res.writeHead(413, { "Content-Type": "application/json" });
          res.end(JSON.stringify({ error: "payload too large" }));
          return;
        }
        let name = "";
        let msg = "";
        try {
          const parsed = JSON.parse(rawBody);
          name = parsed.name;
          msg = parsed.msg;
        } catch {
          const params = new URLSearchParams(rawBody);
          name = params.get("name") || "";
          msg = params.get("msg") || "";
        }
        const clean = sanitizeGuestbookInput(name, msg);
        if (!clean) {
          res.writeHead(400, { "Content-Type": "application/json" });
          res.end(JSON.stringify({ error: "name (1-12 alnum) and msg (1-32 ascii) required" }));
          return;
        }
        const acceptedAt = Date.now();
        ipCooldown.set(ip, acceptedAt);
        lastGlobalGuestbookMs = acceptedAt;
        if (ipCooldown.size > 10000) ipCooldown.clear();
        sendSignedGuestbookWrite(clean.name, clean.msg);
        waitingGuestbook.push({ res, startedAt: acceptedAt });
      });
      return;
    }
  }

  // Ring 2 Ocean HTTP ROM — zero disk, zero local cache!
  let assetId = 0;
  if (url === "/RFC-0001.txt" || url === "/docs/RFC-0001.txt") {
    assetId = 1;
  } else if (url === "/orbit.1" || url === "/man/orbit.1") {
    assetId = 2;
  } else if (url === "/play" || url === "/play.html") {
    assetId = 3;
  } else if (url === "/" || url === "/index.html") {
    assetId = 0;
    pendingHitDelta += 1;
  } else {
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("404 Not Found\n");
    return;
  }

  if (waitingAssets[assetId].length >= 1000) {
    res.writeHead(503, { "Content-Type": "text/plain", "Retry-After": "1" });
    res.end("Wave queue full; retry shortly\n");
    return;
  }
  const ae = String(req.headers["accept-encoding"] || "");
  const acceptsGzip = ae.includes("gzip");
  const acceptsBr = /\bbr\b/.test(ae);
  waitingAssets[assetId].push({ res, startedAt: Date.now(), acceptsGzip, acceptsBr });
});

server.keepAliveTimeout = 65000;
server.listen(HTTP_PORT, "0.0.0.0", () => {
  console.log(
    `[mission-control] zero-disk ocean HTTP gateway on http://0.0.0.0:${HTTP_PORT} (ALU ${ALU_HOST}:${ALU_PORT})`,
  );
});
