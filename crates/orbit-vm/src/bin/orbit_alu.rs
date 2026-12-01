//! ORBIT Stateless ALU (`orbit-alu`).
//!
//! Holds zero persistent puzzle memory. Every byte of the 25-day heartbeat,
//! active AoC workspace, and 16-byte `@reg` register file circulates through
//! undersea fiber as 4+2 Reed-Solomon UDP shards. Killing this process with
//! `kill -9` at any moment drops at most one transient in-flight shard, which
//! Reed-Solomon heals on the next arrival.

use orbit_proto::{
    encode_stripe, reconstruct_stripe, verify_hmac_sha256, ControlAction, ControlPayload,
    GuestbookEntry, GuestbookStripe, HeartbeatPayload, OrbitPacket, OtaStager, OtaWavePayload,
    PacketKind, RouteHop, WebAssetChunk, ASSET_INDEX_HTML, DEFAULT_DATA_SHARDS,
    DEFAULT_PARITY_SHARDS, DEFAULT_SHARD_LEN, DEFAULT_STRIPE_LEN, DEFAULT_TOTAL_SHARDS, MAX_HOPS,
    OTA_FLAG_EXEC_ALU, OTA_FLAG_EXEC_SERVER, OTA_FLAG_NIX_SWITCH, RING_GUESTBOOK, RING_HEARTBEAT,
    RING_WEB_CONTENT, WEB_CHUNK_MAX_DATA,
};
use orbit_vm::execute_workspace_stripe;
use std::env;
use std::fmt::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RING0_SLOTS: usize = 8;
const TRANSIENT_SLOTS: usize = 256;
const INCOMPLETE_STRIPE_TIMEOUT: Duration = Duration::from_millis(5000);
const COMPLETED_STRIPE_TIMEOUT: Duration = Duration::from_millis(1000);

struct AluConfig {
    bind_addr: String,
    tel_addr: Option<SocketAddrV4>,
    ota_secret: String,
}

impl AluConfig {
    fn from_env_and_args() -> Self {
        let args: Vec<String> = env::args().collect();
        let bind_addr = arg_val(&args, "--bind")
            .or_else(|| env::var("ORBIT_BIND").ok())
            .unwrap_or_else(|| "127.0.0.1:9000".to_string());
        let tel_str = arg_val(&args, "--telemetry")
            .or_else(|| env::var("ORBIT_TELEMETRY").ok())
            .unwrap_or_else(|| "127.0.0.1:9900".to_string());
        let ota_secret = arg_val(&args, "--ota-secret")
            .or_else(|| env::var("ORBIT_SECRET").ok())
            .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());

        Self {
            bind_addr,
            tel_addr: tel_str.parse().ok(),
            ota_secret,
        }
    }
}

/// Transient shard reassembly buffer; shard payloads are wiped immediately once `k` shards arrive.
/// Completed slots briefly track late trailing shards (up to `STRIPE_TIMEOUT`) so directional
/// asymmetry reordering is absorbed cleanly and only genuine dropped shards increment `ecc_heals`.
struct TransientStripe {
    active: bool,
    completed: bool,
    reconstructed: bool,
    data_shards: u8,
    total_shards: u8,
    ring_id: u16,
    lap: u64,
    stripe_id: u32,
    received_mask: u8,
    first_seen: Instant,
    template: OrbitPacket,
    shards: [[u8; DEFAULT_SHARD_LEN]; DEFAULT_TOTAL_SHARDS],
}

impl Default for TransientStripe {
    fn default() -> Self {
        Self {
            active: false,
            completed: false,
            reconstructed: false,
            data_shards: 0,
            total_shards: 0,
            ring_id: 0,
            lap: 0,
            stripe_id: 0,
            received_mask: 0,
            first_seen: Instant::now(),
            template: OrbitPacket::default(),
            shards: [[0u8; DEFAULT_SHARD_LEN]; DEFAULT_TOTAL_SHARDS],
        }
    }
}

impl TransientStripe {
    fn wipe_payloads(&mut self) {
        for shard in &mut self.shards {
            shard.fill(0);
        }
    }

    fn wipe(&mut self) {
        self.active = false;
        self.completed = false;
        self.reconstructed = false;
        self.data_shards = 0;
        self.total_shards = 0;
        self.received_mask = 0;
        self.wipe_payloads();
    }
}

/// Transient per-lap register carryover for ordered multi-chunk sweeps (`chunk 0 -> N-1`).
struct ChunkCarry {
    ring_id: u16,
    expected_chunk: u16,
    regs: [u8; 16],
    expires_at: Instant,
}

/// Strictly transient runtime coordination state (never stores AoC memory across kills).
struct AluRuntime {
    slots: [TransientStripe; TRANSIENT_SLOTS],
    pending_real_heals: [u64; 2],
    kill_notice_pending: u32,
    transient_star_handoff: Option<(u8, i64, Instant)>,
    last_confirmed_star_mask: u32,
    chunk_carry: Option<ChunkCarry>,
    pending_web_hits: u64,
    last_seen_web_hits: u64,
    pending_guestbook_entry: Option<(GuestbookEntry, Instant)>,
    pending_route_splice: Option<(u16, u8, [RouteHop; MAX_HOPS], Instant)>,
    last_ctrl_nonce: u64,
    last_ota_nonce: u64,
}

impl Default for AluRuntime {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| TransientStripe::default()),
            pending_real_heals: [0, 0],
            kill_notice_pending: 1,
            transient_star_handoff: None,
            last_confirmed_star_mask: 0,
            chunk_carry: None,
            pending_web_hits: 0,
            last_seen_web_hits: 0,
            pending_guestbook_entry: None,
            pending_route_splice: None,
            last_ctrl_nonce: 0,
            last_ota_nonce: 0,
        }
    }
}

impl AluRuntime {
    fn finalize_slot(&mut self, slot_i: usize) {
        let slot = &self.slots[slot_i];
        if slot.active && slot.ring_id == RING_HEARTBEAT {
            if slot.completed && slot.reconstructed {
                let data_mask = (1u8 << slot.data_shards) - 1;
                let missing_data = (data_mask & !slot.received_mask).count_ones() as u64;
                if missing_data > 0 {
                    let chamber = ((slot.stripe_id >> 15) & 1) as usize;
                    self.pending_real_heals[chamber] =
                        self.pending_real_heals[chamber].saturating_add(missing_data);
                }
            } else if !slot.completed {
                eprintln!(
                    "[orbit-alu] WARN incomplete Ring 0 stripe lap={} stripe={} mask=0b{:06b} expired after {}ms",
                    slot.lap,
                    slot.stripe_id,
                    slot.received_mask,
                    slot.first_seen.elapsed().as_millis()
                );
            }
        }
        self.slots[slot_i].wipe();
    }

    fn expire_transient_state(&mut self, now: Instant) {
        for i in 0..TRANSIENT_SLOTS {
            if self.slots[i].active {
                let limit = if self.slots[i].completed {
                    COMPLETED_STRIPE_TIMEOUT
                } else {
                    INCOMPLETE_STRIPE_TIMEOUT
                };
                if now.duration_since(self.slots[i].first_seen) > limit {
                    self.finalize_slot(i);
                }
            }
        }
        if let Some((_, _, exp)) = self.transient_star_handoff {
            if now >= exp {
                self.transient_star_handoff = None;
            }
        }
        if let Some(ref cc) = self.chunk_carry {
            if now >= cc.expires_at {
                self.chunk_carry = None;
            }
        }
        if let Some((_, exp)) = self.pending_guestbook_entry {
            if now >= exp {
                self.pending_guestbook_entry = None;
            }
        }
        if let Some((_, _, _, exp)) = self.pending_route_splice {
            if now >= exp {
                self.pending_route_splice = None;
            }
        }
    }

    fn find_or_allocate_slot(&mut self, pkt: &OrbitPacket) -> usize {
        // Partition slot table so Ring 1/2/3 traffic can never evict the sacred Ring 0 heartbeat.
        let (range_start, range_end) = if pkt.ring_id == RING_HEARTBEAT {
            (0, RING0_SLOTS)
        } else {
            (RING0_SLOTS, TRANSIENT_SLOTS)
        };

        for i in range_start..range_end {
            let slot = &self.slots[i];
            if slot.active
                && slot.ring_id == pkt.ring_id
                && slot.lap == pkt.lap
                && slot.stripe_id == pkt.stripe_id
            {
                return i;
            }
        }

        let mut pick = range_start;
        let mut pick_completed = false;
        let mut oldest = Instant::now();
        for i in range_start..range_end {
            let slot = &self.slots[i];
            if !slot.active {
                pick = i;
                break;
            }
            if (slot.completed && !pick_completed)
                || (slot.completed == pick_completed && slot.first_seen <= oldest)
            {
                pick_completed = slot.completed;
                oldest = slot.first_seen;
                pick = i;
            }
        }

        self.finalize_slot(pick);
        let slot = &mut self.slots[pick];
        slot.active = true;
        slot.ring_id = pkt.ring_id;
        slot.lap = pkt.lap;
        slot.stripe_id = pkt.stripe_id;
        slot.first_seen = Instant::now();
        slot.template = *pkt;
        pick
    }
}

fn main() {
    let cfg = AluConfig::from_env_and_args();
    let sock = UdpSocket::bind(&cfg.bind_addr).expect("failed to bind orbit-alu UDP socket");
    let _ = sock.set_read_timeout(Some(Duration::from_millis(25)));

    let pid = std::process::id();
    eprintln!(
        "[orbit-alu pid={pid}] listening on {} (0 bytes persistent RAM)",
        cfg.bind_addr
    );
    emit_telemetry(
        &sock,
        cfg.tel_addr,
        &format!(r#"{{"event":"alu_boot","pid":{pid},"ts":{}}}"#, now_ms()),
    );

    let mut ota = OtaStager::new();
    let mut rt = AluRuntime::default();
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    loop {
        if ota.should_rollback_now() {
            drop(sock);
            ota.exec_in_place(false);
        }

        let (n, _src) = match sock.recv_from(&mut rx_buf) {
            Ok(v) => v,
            Err(_) => {
                rt.expire_transient_state(Instant::now());
                if ota.is_ready_to_exec() {
                    drop(sock);
                    ota.exec_in_place(true);
                }
                continue;
            }
        };

        let start = Instant::now();
        rt.expire_transient_state(start);

        // Authenticated Mission Control impulses for Ring 2 hit counter and Ring 3 guestbook.
        if n >= 8 && &rx_buf[0..4] == b"HIT1" {
            let delta = u32::from_be_bytes([rx_buf[4], rx_buf[5], rx_buf[6], rx_buf[7]]) as u64;
            rt.pending_web_hits = rt.pending_web_hits.saturating_add(delta.min(100_000));
            continue;
        }
        if n >= 38 && &rx_buf[0..4] == b"GBKW" {
            handle_guestbook_write(&cfg, &mut rt, &rx_buf[..n]);
            continue;
        }

        let Some(pkt) = OrbitPacket::decode(&rx_buf[..n]) else {
            continue;
        };

        match pkt.kind {
            PacketKind::Control => handle_control(&sock, &cfg, &mut rt, &pkt),
            PacketKind::OtaWave => handle_ota_return(&sock, &cfg, &mut rt, &ota, &pkt),
            _ => {
                let completed_hb =
                    handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, start, &mut tx_buf);
                if completed_hb {
                    ota.record_healthy_packet();
                }
            }
        }
    }
}

fn handle_control(sock: &UdpSocket, cfg: &AluConfig, rt: &mut AluRuntime, pkt: &OrbitPacket) {
    let Some(ctrl) = ControlPayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return;
    };
    if !ctrl.verify(cfg.ota_secret.as_bytes()) || ctrl.nonce <= rt.last_ctrl_nonce {
        return;
    }
    rt.last_ctrl_nonce = ctrl.nonce;

    if ctrl.action == ControlAction::SpliceRoute && ctrl.hop_count >= 2 {
        let hc = ctrl.hop_count.min(MAX_HOPS as u8);
        rt.pending_route_splice = Some((
            ctrl.target_ring_id,
            hc,
            ctrl.hops,
            Instant::now() + Duration::from_millis(1200),
        ));
        let has_home = ctrl.hops[..hc as usize].iter().any(|h| h.region_id == 0);
        let mode = if has_home { "active" } else { "hibernating" };
        let ids: Vec<String> = ctrl.hops[..hc as usize]
            .iter()
            .map(|h| h.region_id.to_string())
            .collect();

        eprintln!(
            "[orbit-alu] armed outbound SpliceRoute ring={} hops=[{}] mode={mode}",
            ctrl.target_ring_id,
            ids.join(",")
        );
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"route_spliced","region":"home","ring_id":{},"hop_ids":[{}],"mode":"{mode}","ts":{}}}"#,
                ctrl.target_ring_id,
                ids.join(","),
                now_ms()
            ),
        );
    }
}

fn handle_ota_return(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    ota: &OtaStager,
    pkt: &OrbitPacket,
) {
    let Some(wave) = OtaWavePayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return;
    };
    let valid = wave.verify(cfg.ota_secret.as_bytes());
    let rtt_ms = now_ms().saturating_sub(pkt.lap_start_ms);

    eprintln!(
        "[orbit-alu] golden wave v{} returned in {}ms (valid={} flags=0x{:02x} mask=0b{:04b} tag={:?})",
        wave.target_version,
        rtt_ms,
        valid,
        wave.flags,
        wave.applied_mask,
        wave.tag_str()
    );

    if valid && wave.nonce > rt.last_ota_nonce {
        rt.last_ota_nonce = wave.nonce;
        if let Some(tag) = wave.tag_str() {
            if (wave.flags & OTA_FLAG_EXEC_ALU) != 0 {
                ota.stage_self_binary(tag, "orbit-alu", wave.config_bytes);
            }
            if (wave.flags & OTA_FLAG_EXEC_SERVER) != 0 {
                ota.stage_server_mjs(tag, wave.config_bytes);
            }
            if (wave.flags & OTA_FLAG_NIX_SWITCH) != 0 {
                ota.stage_nix_closure(wave.config_bytes, tag);
            }
        }
    }

    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"ota_complete","version":{},"rtt_ms":{},"applied_mask":{},"valid":{},"ts":{}}}"#,
            wave.target_version,
            rtt_ms,
            wave.applied_mask,
            valid,
            now_ms()
        ),
    );
}

fn handle_stripe_shard(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    pkt: &OrbitPacket,
    start: Instant,
    tx_buf: &mut [u8; 2048],
) -> bool {
    let k = (pkt.data_shards as usize).clamp(1, DEFAULT_DATA_SHARDS);
    let m = (pkt.parity_shards as usize).min(DEFAULT_PARITY_SHARDS);
    let total = k + m;
    let shard_idx = pkt.shard_idx as usize;

    if shard_idx >= DEFAULT_TOTAL_SHARDS || (pkt.payload_len as usize) > DEFAULT_SHARD_LEN {
        return false;
    }

    let slot_i = rt.find_or_allocate_slot(pkt);
    let bit = 1u8 << shard_idx;
    if (rt.slots[slot_i].received_mask & bit) != 0 {
        return false;
    }
    rt.slots[slot_i].received_mask |= bit;

    // Absorb late trailing shards from an already-decoded stripe without re-decoding.
    if rt.slots[slot_i].completed {
        if rt.slots[slot_i].received_mask.count_ones() as u8 >= rt.slots[slot_i].total_shards {
            rt.slots[slot_i].wipe();
        }
        return false;
    }

    let plen = pkt.payload_len as usize;
    rt.slots[slot_i].shards[shard_idx][..plen].copy_from_slice(&pkt.payload[..plen]);

    // Trigger reconstruction the moment any `k` shards arrive out of `k + m`.
    if rt.slots[slot_i].received_mask.count_ones() as usize != k {
        return false;
    }

    let mut present: [Option<&[u8]>; DEFAULT_TOTAL_SHARDS] = [None; DEFAULT_TOTAL_SHARDS];
    let shard_len = (rt.slots[slot_i].template.payload_len as usize).clamp(1, DEFAULT_SHARD_LEN);
    for (i, entry) in present.iter_mut().take(total).enumerate() {
        if (rt.slots[slot_i].received_mask & (1u8 << i)) != 0 {
            *entry = Some(&rt.slots[slot_i].shards[i][..shard_len]);
        }
    }

    let mut d = [[0u8; DEFAULT_SHARD_LEN]; DEFAULT_DATA_SHARDS];
    let healed = {
        let [d0, d1, d2, d3] = &mut d;
        let mut out_refs: [&mut [u8]; 4] = [
            &mut d0[..shard_len],
            &mut d1[..shard_len],
            &mut d2[..shard_len],
            &mut d3[..shard_len],
        ];
        match reconstruct_stripe(k, m, &present[..total], &mut out_refs[..k]) {
            Ok(h) => h,
            Err(_) => {
                rt.slots[slot_i].wipe();
                return false;
            }
        }
    };

    let mut stripe_buf = [0u8; DEFAULT_STRIPE_LEN];
    for (i, shard) in d.iter().take(k).enumerate() {
        stripe_buf[i * shard_len..(i + 1) * shard_len].copy_from_slice(&shard[..shard_len]);
    }

    let tmpl = rt.slots[slot_i].template;
    if total > k {
        rt.slots[slot_i].wipe_payloads();
        rt.slots[slot_i].completed = true;
        rt.slots[slot_i].reconstructed = healed > 0;
        rt.slots[slot_i].data_shards = k as u8;
        rt.slots[slot_i].total_shards = total as u8;
    } else {
        rt.slots[slot_i].wipe();
    }

    if tmpl.ring_id == RING_HEARTBEAT {
        process_heartbeat_stripe(
            sock,
            cfg,
            rt,
            &tmpl,
            &mut stripe_buf,
            k,
            m,
            healed,
            start,
            tx_buf,
        );
        return true;
    } else if tmpl.ring_id == RING_WEB_CONTENT {
        process_web_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    } else if tmpl.ring_id == RING_GUESTBOOK {
        process_guestbook_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    } else {
        process_workspace_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    }
    false
}

/// Format of signed Mission Control -> ALU guestbook impulse:
/// `b"GBKW" (4) || name_len (1) || msg_len (1) || name || msg || hmac_sha256 (32)`
fn handle_guestbook_write(cfg: &AluConfig, rt: &mut AluRuntime, buf: &[u8]) {
    let nlen = buf[4] as usize;
    let mlen = buf[5] as usize;
    let body_end = 6 + nlen + mlen;
    if buf.len() < body_end + 32 {
        return;
    }
    let mac: &[u8; 32] = match buf[body_end..body_end + 32].try_into() {
        Ok(m) => m,
        Err(_) => return,
    };
    if !verify_hmac_sha256(cfg.ota_secret.as_bytes(), &buf[0..body_end], mac) {
        return;
    }
    let raw_name = &buf[6..6 + nlen];
    let raw_msg = &buf[6 + nlen..body_end];
    if let Some(entry) = GuestbookEntry::sanitized(now_ms(), 0, raw_name, raw_msg) {
        rt.pending_guestbook_entry = Some((entry, Instant::now() + Duration::from_millis(1200)));
    }
}

#[allow(clippy::too_many_arguments)]
fn process_web_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    let Some(mut chunk) = WebAssetChunk::decode(stripe_buf) else {
        return;
    };
    if chunk.asset_id == ASSET_INDEX_HTML && chunk.chunk_idx == 0 {
        let synced = chunk
            .visitor_hits
            .max(rt.last_seen_web_hits)
            .saturating_add(rt.pending_web_hits);
        rt.pending_web_hits = 0;
        rt.last_seen_web_hits = synced;
        if synced != chunk.visitor_hits {
            chunk.visitor_hits = synced;
            let _ = chunk.encode(stripe_buf);
        }
    }

    let now = now_ms();
    let lap = tmpl.lap + 1;
    retransmit_rs_stripe(sock, tmpl, stripe_buf, k, m, now, tx_buf);

    // Emit the passing wave chunk to Mission Control (`WWWB` binary datagram, zero local cache).
    if let Some(tel) = cfg.tel_addr {
        let dlen = chunk.data_len as usize;
        let mut frame = [0u8; 27 + WEB_CHUNK_MAX_DATA];
        frame[0..4].copy_from_slice(b"WWWB");
        frame[4..12].copy_from_slice(&lap.to_be_bytes());
        frame[12] = healed.min(255) as u8;
        frame[13] = chunk.asset_id;
        frame[14] = chunk.chunk_idx;
        frame[15] = chunk.total_chunks;
        frame[16] = u8::from(chunk.is_gzip);
        frame[17..25].copy_from_slice(&chunk.visitor_hits.to_be_bytes());
        frame[25..27].copy_from_slice(&chunk.data_len.to_be_bytes());
        frame[27..27 + dlen].copy_from_slice(&chunk.data[..dlen]);
        let _ = sock.send_to(&frame[..27 + dlen], tel);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_guestbook_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    let Some(mut gb) = GuestbookStripe::decode(stripe_buf) else {
        return;
    };
    let lap = tmpl.lap + 1;
    // Apply pending guestbook write to both Chamber A and Chamber B (expire after 180ms so both see it once).
    if let Some((mut entry, exp)) = rt.pending_guestbook_entry {
        let already_present = (0..gb.count as usize).any(|i| {
            let e = gb.entries[i];
            e.ts_ms == entry.ts_ms && e.name == entry.name && e.msg == entry.msg
        });
        if !already_present {
            entry.lap_signed = lap;
            gb.push(entry);
            let _ = gb.encode(stripe_buf);
        }
        if Instant::now() >= exp {
            rt.pending_guestbook_entry = None;
        }
    }

    let now = now_ms();
    let mut out_tmpl = *tmpl;
    if let Some((target_ring, hc, new_hops, _)) = rt.pending_route_splice {
        if target_ring == tmpl.ring_id {
            out_tmpl.hop_count = hc;
            out_tmpl.hops = new_hops;
            out_tmpl.route_dir = 0;
        }
    }
    retransmit_rs_stripe(sock, &out_tmpl, stripe_buf, k, m, now, tx_buf);

    // Emit the passing Ring 3 guestbook wave to Mission Control (`WWGB` binary datagram).
    if let Some(tel) = cfg.tel_addr {
        let mut frame = [0u8; 13 + 1040];
        frame[0..4].copy_from_slice(b"WWGB");
        frame[4..12].copy_from_slice(&lap.to_be_bytes());
        frame[12] = healed.min(255) as u8;
        if let Some(len) = gb.encode(&mut frame[13..]) {
            let _ = sock.send_to(&frame[..13 + len], tel);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_heartbeat_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    start: Instant,
    tx_buf: &mut [u8; 2048],
) {
    let Some(mut hb) = HeartbeatPayload::decode(stripe_buf) else {
        return;
    };

    hb.total_laps += 1;
    let chamber = ((tmpl.stripe_id >> 15) & 1) as usize;
    let confirmed_heals = rt.pending_real_heals[chamber];
    rt.pending_real_heals[chamber] = 0;
    hb.total_ecc_heals += confirmed_heals;
    let _ = healed;
    if rt.kill_notice_pending > 0 {
        hb.total_alu_kills_survived += rt.kill_notice_pending;
        rt.kill_notice_pending = 0;
    }
    if let Some((day, ans, _)) = rt.transient_star_handoff {
        if (1..=25).contains(&day) {
            hb.stars[(day - 1) as usize] = ans;
            hb.star_mask |= 1u32 << (day - 1);
            hb.active_day = day;
        }
    }
    rt.last_confirmed_star_mask = hb.star_mask;
    hb.encode(stripe_buf);

    let now = now_ms();
    let rtt_ms = if tmpl.lap_start_ms > 0 {
        now.saturating_sub(tmpl.lap_start_ms)
    } else {
        0
    };
    let total_dwell = tmpl
        .total_dwell_us
        .saturating_add(start.elapsed().as_micros() as u32);
    let duty_pct = if rtt_ms > 0 {
        let total_us = (rtt_ms as f64) * 1000.0;
        ((total_us - total_dwell as f64).max(0.0) / total_us) * 100.0
    } else {
        99.96
    };

    let mut out_tmpl = *tmpl;
    if let Some((target_ring, hc, new_hops, _)) = rt.pending_route_splice {
        if target_ring == tmpl.ring_id {
            out_tmpl.hop_count = hc;
            out_tmpl.hops = new_hops;
            out_tmpl.route_dir = 0;
        }
    }

    retransmit_rs_stripe(sock, &out_tmpl, stripe_buf, k, m, now, tx_buf);

    let stars_json = format_stars_json(&hb.stars);
    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"heartbeat","lap":{},"rtt_ms":{},"dwell_us":{},"photon_duty_pct":{:.4},"ecc_heals":{},"healed_this_lap":{},"kills_survived":{},"stars":{},"star_mask":{},"active_day":{},"star_day1":{},"stars_arr":{stars_json},"born_ms":{},"ts":{}}}"#,
            hb.total_laps,
            rtt_ms,
            total_dwell,
            duty_pct,
            hb.total_ecc_heals,
            confirmed_heals,
            hb.total_alu_kills_survived,
            hb.star_mask.count_ones(),
            hb.star_mask,
            hb.active_day,
            hb.stars[0],
            hb.born_epoch_ms,
            now
        ),
    );
}

#[allow(clippy::too_many_arguments)]
fn process_workspace_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    let chunk_idx = u16::from_be_bytes([stripe_buf[0], stripe_buf[1]]);
    let total_chunks = u16::from_be_bytes([stripe_buf[2], stripe_buf[3]]);
    let flags = u16::from_be_bytes([stripe_buf[8], stripe_buf[9]]);
    let pending_day = stripe_buf[10];
    let pending_val = i64::from_be_bytes(stripe_buf[11..19].try_into().unwrap());
    let now = now_ms();

    // If this chunk is already carrying a committed star awaiting Ring 0 confirmation,
    // either complete the handoff or drain cleanly once Ring 0 has confirmed it.
    if (flags & 2) != 0 && (1..=25).contains(&pending_day) {
        let confirmed = (rt.last_confirmed_star_mask & (1u32 << (pending_day - 1))) != 0;
        if !confirmed {
            rt.transient_star_handoff = Some((
                pending_day,
                pending_val,
                Instant::now() + Duration::from_millis(800),
            ));
            retransmit_rs_stripe(sock, tmpl, stripe_buf, k, m, now, tx_buf);
        }
        return;
    }

    // Ordered multi-chunk carryover: chunk 0 begins (or continues from the prior lap's end)
    // and passes the 16-byte @reg state sequentially through chunks 1..total_chunks-1.
    // Out-of-order arrivals (e.g. right after a SIGKILL) pass through untouched until chunk 0
    // cleanly restarts the sweep on the next lap.
    let carry_regs = if total_chunks > 1 {
        if chunk_idx == 0 {
            match rt.chunk_carry {
                Some(ref cc) if cc.ring_id == tmpl.ring_id && cc.expected_chunk == 0 => {
                    Some(cc.regs)
                }
                _ => None, // Use chunk 0's own inline @reg header
            }
        } else {
            match rt.chunk_carry {
                Some(ref cc) if cc.ring_id == tmpl.ring_id && cc.expected_chunk == chunk_idx => {
                    Some(cc.regs)
                }
                _ => {
                    // Drain cleanly if Ring 0 already received the finished star; otherwise pass through.
                    let active_done = stripe_buf[19] >= 254;
                    if !active_done {
                        retransmit_rs_stripe(sock, tmpl, stripe_buf, k, m, now, tx_buf);
                    }
                    return;
                }
            }
        }
    } else {
        None
    };

    let Some(step) = execute_workspace_stripe(stripe_buf, carry_regs.as_ref()) else {
        return;
    };

    if total_chunks > 1 {
        let next_expected = if chunk_idx + 1 < total_chunks {
            chunk_idx + 1
        } else {
            0
        };
        rt.chunk_carry = Some(ChunkCarry {
            ring_id: tmpl.ring_id,
            expected_chunk: next_expected,
            regs: step.regs,
            expires_at: Instant::now() + Duration::from_millis(1200),
        });
    }

    if let Some((day, val)) = step.outcome.committed_star {
        rt.transient_star_handoff = Some((day, val, Instant::now() + Duration::from_millis(800)));
        eprintln!(
            "[orbit-alu] star committed: day {day} = {val} ({} steps, healed={healed})",
            step.outcome.steps
        );
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"star_committed","day":{day},"answer":{val},"steps":{},"healed":{healed},"reg_hex":"{}","ts":{now}}}"#,
                step.outcome.steps,
                hex16(&step.regs)
            ),
        );
        retransmit_rs_stripe(sock, tmpl, stripe_buf, k, m, now, tx_buf);
    } else {
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"workspace_step","ring_id":{},"chunk":{},"total_chunks":{},"lap":{},"steps":{},"healed":{healed},"reg_hex":"{}","ts":{now}}}"#,
                tmpl.ring_id,
                step.chunk_idx,
                step.total_chunks,
                tmpl.lap + 1,
                step.outcome.steps,
                hex16(&step.regs)
            ),
        );
        if step.regs[0] < 254 {
            retransmit_rs_stripe(sock, tmpl, stripe_buf, k, m, now, tx_buf);
        }
    }
}

fn retransmit_rs_stripe(
    sock: &UdpSocket,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    now: u64,
    tx_buf: &mut [u8; 2048],
) {
    let shard_len = (tmpl.payload_len as usize).clamp(1, DEFAULT_SHARD_LEN);
    let mut p0 = [0u8; DEFAULT_SHARD_LEN];
    let mut p1 = [0u8; DEFAULT_SHARD_LEN];
    let d_slices: [&[u8]; 4] = [
        &stripe_buf[0..shard_len],
        &stripe_buf[shard_len..2 * shard_len],
        &stripe_buf[2 * shard_len..3 * shard_len],
        &stripe_buf[3 * shard_len..4 * shard_len],
    ];
    let mut p_slices: [&mut [u8]; 2] = [&mut p0[..shard_len], &mut p1[..shard_len]];
    if m > 0 {
        let _ = encode_stripe(&d_slices[..k], &mut p_slices[..m]);
    }

    // Normalize itinerary to Eastbound order before interleaving East/West shards.
    let mut base = *tmpl;
    let hc = base.hop_count as usize;
    let has_home = hc > 0 && base.hops[0].region_id == 0;
    if base.route_dir == 1 && hc > 2 {
        if has_home {
            base.hops[1..hc].reverse();
        } else {
            base.hops[0..hc].reverse();
        }
        base.route_dir = 0;
    }

    for shard_i in 0..(k + m) {
        let mut out = base;
        out.lap += 1;
        out.shard_idx = shard_i as u8;
        out.kind = if shard_i < k {
            if tmpl.ring_id == RING_HEARTBEAT {
                PacketKind::Heartbeat
            } else {
                PacketKind::DataShard
            }
        } else {
            PacketKind::ParityShard
        };
        out.total_dwell_us = 0;
        out.lap_start_ms = now;
        out.payload_len = shard_len as u16;

        let src = if shard_i < k {
            d_slices[shard_i]
        } else if shard_i == k {
            &p0[..shard_len]
        } else {
            &p1[..shard_len]
        };
        out.payload[..shard_len].copy_from_slice(src);

        if shard_i % 2 == 1 && hc > 2 {
            out.route_dir = 1;
            if has_home {
                out.hops[1..hc].reverse();
            } else {
                out.hops[0..hc].reverse();
            }
        } else {
            out.route_dir = 0;
        }

        // Awake routes place Home at hop 0 and advance to hop 1; hibernating routes launch to hop 0.
        out.hop_idx = 0;
        let next_hop = if has_home {
            out.advance_hop()
        } else {
            out.current_hop()
        };

        if let Some(hop) = next_hop {
            if let Some(len) = out.encode(tx_buf) {
                let dst = SocketAddrV4::new(Ipv4Addr::from(hop.ipv4), hop.port);
                let _ = sock.send_to(&tx_buf[..len], dst);
            }
        }
    }
}

fn emit_telemetry(sock: &UdpSocket, tel_addr: Option<SocketAddrV4>, json: &str) {
    if let Some(addr) = tel_addr {
        let _ = sock.send_to(json.as_bytes(), addr);
    }
}

fn format_stars_json(stars: &[i64; 25]) -> String {
    let mut out = String::with_capacity(96);
    out.push('[');
    for (i, val) in stars.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(&mut out, "{val}");
    }
    out.push(']');
    out
}

fn hex16(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
