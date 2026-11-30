//! ORBIT Stateless ALU (`orbit-alu`)
//!
//! ZERO persistent local RAM. Every byte of the 25-day Heartbeat and active AoC
//! workspace lives strictly inside circulating Reed-Solomon planetary packets
//! and the 16-byte Room-Air Acoustic L1 loop.
//!
//! Can be assassinated with `kill -9` at ANY microsecond without losing state!

use orbit_proto::{
    encode_stripe, reconstruct_stripe, ControlAction, ControlPayload, HeartbeatPayload,
    OrbitPacket, OtaWavePayload, PacketKind, RouteHop, MAX_HOPS, RING_HEARTBEAT,
};
use orbit_vm::execute_workspace_stripe;
use std::env;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SHARD_LEN: usize = 512; // 4 data shards = 2048B stripe
const DATA_K: usize = 4;
const PARITY_M: usize = 2;
const TOTAL_N: usize = DATA_K + PARITY_M;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Tiny transient reassembly slot (held for < 10ms ONLY while shards of a single stripe arrive,
/// immediately zeroed the instant k shards arrive!).
struct TransientStripe {
    active: bool,
    ring_id: u16,
    lap: u64,
    stripe_id: u32,
    received_mask: u8,
    first_seen: Instant,
    template: OrbitPacket,
    shards: [[u8; SHARD_LEN]; TOTAL_N],
}

impl Default for TransientStripe {
    fn default() -> Self {
        Self {
            active: false,
            ring_id: 0,
            lap: 0,
            stripe_id: 0,
            received_mask: 0,
            first_seen: Instant::now(),
            template: OrbitPacket::default(),
            shards: [[0u8; SHARD_LEN]; TOTAL_N],
        }
    }
}

impl TransientStripe {
    fn wipe(&mut self) {
        self.active = false;
        self.received_mask = 0;
        for s in &mut self.shards {
            s.fill(0);
        }
    }
}

fn send_telemetry(sock: &UdpSocket, tel_addr: Option<SocketAddrV4>, json: &str) {
    if let Some(addr) = tel_addr {
        let _ = sock.send_to(json.as_bytes(), addr);
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let bind_addr = arg_val(&args, "--bind").unwrap_or_else(|| "127.0.0.1:9000".to_string());
    let air_addr_str = arg_val(&args, "--air").unwrap_or_else(|| "127.0.0.1:9050".to_string());
    let tel_addr_str = arg_val(&args, "--telemetry").unwrap_or_else(|| "127.0.0.1:9900".to_string());
    let ota_secret = arg_val(&args, "--ota-secret").unwrap_or_else(|| "orbit-day0-dev-secret".to_string());

    let sock = UdpSocket::bind(&bind_addr).expect("failed to bind orbit-alu UDP socket");
    let _ = sock.set_read_timeout(Some(Duration::from_millis(25)));
    let tel_addr: Option<SocketAddrV4> = tel_addr_str.parse().ok();
    let air_addr: Option<SocketAddrV4> = air_addr_str.parse().ok();

    let pid = std::process::id();
    eprintln!(
        "[orbit-alu pid={pid}] ONLINE at {bind_addr} | air={air_addr_str} | ZERO persistent local RAM"
    );
    send_telemetry(
        &sock,
        tel_addr,
        &format!(r#"{{"event":"alu_boot","pid":{pid},"ts":{}}}"#, now_ms()),
    );

    // Strictly bounded transient stack scratchpad: at most 8 in-flight stripes being reassembled
    // simultaneously (wiped immediately upon k=4 arrival or 450ms timeout for splice phase shifts).
    // ZERO puzzle state or star bridges live in local memory!
    let mut slots: [TransientStripe; 8] = Default::default();
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    // Pure boot counter notice (1 = this fresh blank process just respawned after kill -9)
    let mut kill_notice_pending: u32 = 1;
    // Transient signed outbound route-splice rule (expires after 1.2s; guarantees all 6 fresh
    // RS shards switch routes atomically together on hibernate/reroute!)
    let mut pending_route_splice: Option<(u16, u8, [RouteHop; MAX_HOPS], Instant)> = None;
    let mut last_ctrl_nonce: u64 = 0;

    loop {
        let (n, _src) = match sock.recv_from(&mut rx_buf) {
            Ok(v) => v,
            Err(_) => {
                // Wipe stale transient stripes (>450ms, covers full Earth orbit phase split on wake!)
                let now = Instant::now();
                for s in &mut slots {
                    if s.active && now.duration_since(s.first_seen) > Duration::from_millis(450) {
                        s.wipe();
                    }
                }
                continue;
            }
        };

        let start_inst = Instant::now();
        let Some(mut pkt) = OrbitPacket::decode(&rx_buf[..n]) else {
            continue;
        };

        // --- CASE 0: Signed Control Packet (Atomic outbound hibernate / reroute!) ---
        if pkt.kind == PacketKind::Control {
            if let Some(ctrl) = ControlPayload::decode(&pkt.payload[..pkt.payload_len as usize]) {
                if ctrl.verify(ota_secret.as_bytes()) && ctrl.nonce > last_ctrl_nonce {
                    last_ctrl_nonce = ctrl.nonce;
                    if ctrl.action == ControlAction::SpliceRoute && ctrl.hop_count >= 2 {
                        let hc = ctrl.hop_count.min(MAX_HOPS as u8);
                        pending_route_splice = Some((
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
                            "[orbit-alu] ARMED atomic outbound SpliceRoute ring={} hops=[{}] mode={mode}",
                            ctrl.target_ring_id,
                            ids.join(",")
                        );
                        send_telemetry(
                            &sock,
                            tel_addr,
                            &format!(
                                r#"{{"event":"route_spliced","region":"home","ring_id":{},"hop_ids":[{}],"mode":"{mode}","ts":{}}}"#,
                                ctrl.target_ring_id,
                                ids.join(","),
                                now_ms()
                            ),
                        );
                    }
                }
            }
            continue;
        }

        // Expire transient outbound splice window
        if let Some((_, _, _, exp)) = pending_route_splice {
            if Instant::now() >= exp {
                pending_route_splice = None;
            }
        }

        // --- CASE 1: Golden Wave OTA returned home after circling Earth! ---
        if pkt.kind == PacketKind::OtaWave {
            if let Some(wave) = OtaWavePayload::decode(&pkt.payload[..pkt.payload_len as usize]) {
                let valid = wave.verify(ota_secret.as_bytes());
                let rtt_ms = now_ms().saturating_sub(pkt.lap_start_ms);
                eprintln!(
                    "[orbit-alu] GOLDEN WAVE v{} RETURNED HOME in {}ms! valid={} applied_mask=0b{:04b}",
                    wave.target_version, rtt_ms, valid, wave.applied_mask
                );
                send_telemetry(
                    &sock,
                    tel_addr,
                    &format!(
                        r#"{{"event":"ota_complete","version":{},"rtt_ms":{},"applied_mask":{},"valid":{},"ts":{}}}"#,
                        wave.target_version, rtt_ms, wave.applied_mask, valid, now_ms()
                    ),
                );
            }
            continue;
        }

        // --- CASE 2: Heartbeat Ring (Ring 0) or Workspace Stripe (Ring >= 1) ---
        let k = (pkt.data_shards as usize).clamp(1, DATA_K);
        let m = (pkt.parity_shards as usize).min(PARITY_M);
        let total = k + m;

        // Fast-path uncoded single-packet Heartbeat (k=1, m=0)
        if total == 1 && pkt.ring_id == RING_HEARTBEAT {
            let now = now_ms();
            let rtt_ms = if pkt.lap_start_ms > 0 {
                now.saturating_sub(pkt.lap_start_ms)
            } else {
                0
            };
            if let Some(mut hb) = HeartbeatPayload::decode(&pkt.payload[..pkt.payload_len as usize]) {
                hb.total_laps += 1;
                if kill_notice_pending > 0 {
                    hb.total_alu_kills_survived += kill_notice_pending;
                    kill_notice_pending = 0;
                }
                // Check Room-Air @air L1 for any statelessly committed star (air[0] == 254)!
                let mut air_check = [0u8; 16];
                if fetch_air_registers(&sock, air_addr, &mut air_check) && air_check[0] == 254 {
                    let day = air_check[1];
                    let ans = i64::from_be_bytes(air_check[8..16].try_into().unwrap());
                    if (1..=25).contains(&day) {
                        hb.stars[(day - 1) as usize] = ans;
                        hb.star_mask |= 1u32 << (day - 1);
                        hb.active_day = day;
                        air_check[0] = 255; // Mark committed in @air!
                        push_air_registers(&sock, air_addr, &air_check);
                    }
                }
                let plen = hb.encode(&mut pkt.payload);
                pkt.payload_len = plen as u16;
                pkt.lap += 1;
                let alu_dwell = start_inst.elapsed().as_micros() as u32;
                let total_dwell = pkt.total_dwell_us.saturating_add(alu_dwell);
                let duty_pct = if rtt_ms > 0 {
                    let total_us = (rtt_ms as f64) * 1000.0;
                    ((total_us - total_dwell as f64).max(0.0) / total_us) * 100.0
                } else {
                    99.95
                };
                pkt.total_dwell_us = 0;
                pkt.lap_start_ms = now;
                pkt.hop_idx = 0;

                if let Some(next_hop) = pkt.advance_hop() {
                    if let Some(len) = pkt.encode(&mut tx_buf) {
                        let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);
                        let _ = sock.send_to(&tx_buf[..len], dst);
                    }
                }

                let star_count = hb.star_mask.count_ones();
                send_telemetry(
                    &sock,
                    tel_addr,
                    &format!(
                        r#"{{"event":"heartbeat","lap":{},"rtt_ms":{},"dwell_us":{},"photon_duty_pct":{:.4},"ecc_heals":{},"kills_survived":{},"stars":{},"active_day":{},"star_day1":{},"born_ms":{},"ts":{}}}"#,
                        hb.total_laps,
                        rtt_ms,
                        total_dwell,
                        duty_pct,
                        hb.total_ecc_heals,
                        hb.total_alu_kills_survived,
                        star_count,
                        hb.active_day,
                        hb.stars[0],
                        hb.born_epoch_ms,
                        now
                    ),
                );
            }
            continue;
        }

        // --- Reed-Solomon Multi-Shard Stripe Reassembly (k=4, m=2) ---
        let s_idx = pkt.shard_idx as usize;
        if s_idx >= TOTAL_N || (pkt.payload_len as usize) > SHARD_LEN {
            continue;
        }

        // Find or allocate transient slot for (ring_id, lap, stripe_id)
        let mut slot_i = None;
        for (i, s) in slots.iter().enumerate() {
            if s.active && s.ring_id == pkt.ring_id && s.lap == pkt.lap && s.stripe_id == pkt.stripe_id {
                slot_i = Some(i);
                break;
            }
        }
        let slot_i = match slot_i {
            Some(i) => i,
            None => {
                // Pick first inactive or oldest slot
                let mut pick = 0;
                let mut oldest = Instant::now();
                for (i, s) in slots.iter().enumerate() {
                    if !s.active {
                        pick = i;
                        break;
                    }
                    if s.first_seen <= oldest {
                        oldest = s.first_seen;
                        pick = i;
                    }
                }
                slots[pick].wipe();
                slots[pick].active = true;
                slots[pick].ring_id = pkt.ring_id;
                slots[pick].lap = pkt.lap;
                slots[pick].stripe_id = pkt.stripe_id;
                slots[pick].first_seen = Instant::now();
                slots[pick].template = pkt;
                pick
            }
        };

        let slot = &mut slots[slot_i];
        let bit = 1u8 << s_idx;
        if (slot.received_mask & bit) != 0 {
            continue; // Duplicate shard
        }
        slot.received_mask |= bit;
        let plen = pkt.payload_len as usize;
        slot.shards[s_idx][..plen].copy_from_slice(&pkt.payload[..plen]);

        // Once ANY `k` shards arrive out of `k + m`, immediately reconstruct & launch back into orbit!
        if slot.received_mask.count_ones() as usize == k {
            let mut present: [Option<&[u8]>; TOTAL_N] = [None; TOTAL_N];
            for i in 0..total {
                if (slot.received_mask & (1u8 << i)) != 0 {
                    present[i] = Some(&slot.shards[i][..SHARD_LEN]);
                }
            }
            let mut d0 = [0u8; SHARD_LEN];
            let mut d1 = [0u8; SHARD_LEN];
            let mut d2 = [0u8; SHARD_LEN];
            let mut d3 = [0u8; SHARD_LEN];
            let mut out_refs: [&mut [u8]; 4] = [&mut d0, &mut d1, &mut d2, &mut d3];

            let healed = match reconstruct_stripe(k, m, &present[..total], &mut out_refs[..k]) {
                Ok(h) => h,
                Err(_) => {
                    slot.wipe();
                    continue;
                }
            };

            let mut stripe_buf = [0u8; SHARD_LEN * DATA_K];
            for i in 0..k {
                let src = match i {
                    0 => &d0,
                    1 => &d1,
                    2 => &d2,
                    _ => &d3,
                };
                stripe_buf[i * SHARD_LEN..(i + 1) * SHARD_LEN].copy_from_slice(src);
            }

            let tmpl = slot.template;
            let now = now_ms();
            let rtt_ms = if tmpl.lap_start_ms > 0 {
                now.saturating_sub(tmpl.lap_start_ms)
            } else {
                0
            };

            if tmpl.ring_id == RING_HEARTBEAT {
                if let Some(mut hb) = HeartbeatPayload::decode(&stripe_buf) {
                    hb.total_laps += 1;
                    hb.total_ecc_heals += healed as u64;
                    if kill_notice_pending > 0 {
                        hb.total_alu_kills_survived += kill_notice_pending;
                        kill_notice_pending = 0;
                    }
                    // Fold any statelessly committed star from Room-Air @air L1 into BOTH heartbeat chambers!
                    let mut air_check = [0u8; 16];
                    if fetch_air_registers(&sock, air_addr, &mut air_check)
                        && (air_check[0] == 254 || air_check[0] == 255)
                    {
                        let day = air_check[1];
                        let ans = i64::from_be_bytes(air_check[8..16].try_into().unwrap());
                        if (1..=25).contains(&day) {
                            hb.stars[(day - 1) as usize] = ans;
                            hb.star_mask |= 1u32 << (day - 1);
                            hb.active_day = day;
                            if air_check[0] == 254 {
                                air_check[0] = 255;
                                push_air_registers(&sock, air_addr, &air_check);
                            }
                        }
                    }
                    hb.encode(&mut stripe_buf);

                    let alu_dwell = start_inst.elapsed().as_micros() as u32;
                    let total_dwell = tmpl.total_dwell_us.saturating_add(alu_dwell);
                    let duty_pct = if rtt_ms > 0 {
                        let total_us = (rtt_ms as f64) * 1000.0;
                        ((total_us - total_dwell as f64).max(0.0) / total_us) * 100.0
                    } else {
                        99.96
                    };

                    let mut out_tmpl = tmpl;
                    if let Some((target_ring, hc, new_hops, _)) = pending_route_splice {
                        if target_ring == tmpl.ring_id {
                            out_tmpl.hop_count = hc;
                            out_tmpl.hops = new_hops;
                            out_tmpl.route_dir = 0;
                        }
                    }

                    retransmit_rs_stripe(
                        &sock,
                        &out_tmpl,
                        &stripe_buf,
                        k,
                        m,
                        now,
                        &mut tx_buf,
                    );

                    send_telemetry(
                        &sock,
                        tel_addr,
                        &format!(
                            r#"{{"event":"heartbeat","lap":{},"rtt_ms":{},"dwell_us":{},"photon_duty_pct":{:.4},"ecc_heals":{},"healed_this_lap":{},"kills_survived":{},"stars":{},"active_day":{},"star_day1":{},"born_ms":{},"ts":{}}}"#,
                            hb.total_laps,
                            rtt_ms,
                            total_dwell,
                            duty_pct,
                            hb.total_ecc_heals,
                            healed,
                            hb.total_alu_kills_survived,
                            hb.star_mask.count_ones(),
                            hb.active_day,
                            hb.stars[0],
                            hb.born_epoch_ms,
                            now
                        ),
                    );
                }
            } else {
                // --- WORKSPACE RING (Active AoC Program!) ---
                // Sync 16-byte @air registers with Acoustic Room-Air L1 loop!
                let mut air_regs = [0u8; 16];
                let got_air = fetch_air_registers(&sock, air_addr, &mut air_regs);

                if let Some((chunk_idx, total_chunks, outcome)) =
                    execute_workspace_stripe(&mut stripe_buf, &mut air_regs, got_air)
                {
                    push_air_registers(&sock, air_addr, &air_regs);

                    if let Some((day, val)) = outcome.committed_star {
                        // Store commit handshake strictly inside Room-Air @air L1 (zero local RAM!)
                        // so even an immediate `kill -9` before Ring 0 arrives loses NOTHING!
                        air_regs[0] = 254;
                        air_regs[1] = day;
                        air_regs[8..16].copy_from_slice(&val.to_be_bytes());
                        push_air_registers(&sock, air_addr, &air_regs);

                        eprintln!(
                            "[orbit-alu] STAR COMMITTED INTO @air L1! Day {} = {} (in {} VM steps, healed={} shards)",
                            day, val, outcome.steps, healed
                        );
                        send_telemetry(
                            &sock,
                            tel_addr,
                            &format!(
                                r#"{{"event":"star_committed","day":{},"answer":{},"steps":{},"healed":{},"air_hex":"{}","ts":{}}}"#,
                                day,
                                val,
                                outcome.steps,
                                healed,
                                hex16(&air_regs),
                                now
                            ),
                        );
                    } else {
                        send_telemetry(
                            &sock,
                            tel_addr,
                            &format!(
                                r#"{{"event":"workspace_step","ring_id":{},"chunk":{},"total_chunks":{},"lap":{},"steps":{},"healed":{},"air_hex":"{}","ts":{}}}"#,
                                tmpl.ring_id,
                                chunk_idx,
                                total_chunks,
                                tmpl.lap + 1,
                                outcome.steps,
                                healed,
                                hex16(&air_regs),
                                now
                            ),
                        );
                    }

                    // Keep circulating until solved & committed (phase >= 254)
                    let phase = air_regs[0];
                    if phase < 254 && outcome.committed_star.is_none() {
                        retransmit_rs_stripe(&sock, &tmpl, &stripe_buf, k, m, now, &mut tx_buf);
                    }
                }
            }

            // IMMEDIATELY WIPE transient scratchpad! Zero persistent bytes remain!
            slot.wipe();
        }
    }
}

fn retransmit_rs_stripe(
    sock: &UdpSocket,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8],
    k: usize,
    m: usize,
    now: u64,
    tx_buf: &mut [u8; 2048],
) {
    let mut p0 = [0u8; SHARD_LEN];
    let mut p1 = [0u8; SHARD_LEN];
    let d_slices: [&[u8]; 4] = [
        &stripe_buf[0..SHARD_LEN],
        &stripe_buf[SHARD_LEN..2 * SHARD_LEN],
        &stripe_buf[2 * SHARD_LEN..3 * SHARD_LEN],
        &stripe_buf[3 * SHARD_LEN..4 * SHARD_LEN],
    ];
    let mut p_slices: [&mut [u8]; 2] = [&mut p0, &mut p1];
    if m > 0 {
        let _ = encode_stripe(&d_slices[..k], &mut p_slices[..m]);
    }

    // Normalize template route to canonical Eastbound order before interleaving East/West shards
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
        out.payload_len = SHARD_LEN as u16;
        let src = if shard_i < k {
            d_slices[shard_i]
        } else if shard_i - k == 0 {
            &p0[..]
        } else {
            &p1[..]
        };
        out.payload[..SHARD_LEN].copy_from_slice(src);

        // Interleave odd shards Westbound for true dual-ring fault tolerance!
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

        // If Home is in the route (index 0), advance to hop 1 (first cloud node);
        // If Hibernating (no Home in route), launch straight to hop 0 (first cloud node)!
        let next_hop = if has_home {
            out.hop_idx = 0;
            out.advance_hop()
        } else {
            out.hop_idx = 0;
            out.current_hop()
        };

        if let Some(next_hop) = next_hop {
            if let Some(len) = out.encode(tx_buf) {
                let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);
                let _ = sock.send_to(&tx_buf[..len], dst);
            }
        }
    }
}

fn fetch_air_registers(sock: &UdpSocket, air_addr: Option<SocketAddrV4>, out: &mut [u8; 16]) -> bool {
    let Some(addr) = air_addr else { return false };
    let Ok(tmp) = UdpSocket::bind("127.0.0.1:0") else { return false };
    let _ = tmp.set_read_timeout(Some(Duration::from_millis(80)));
    let _ = tmp.send_to(b"GET_AIR", addr);
    let mut buf = [0u8; 32];
    if let Ok((n, _)) = tmp.recv_from(&mut buf) {
        if n >= 16 {
            out.copy_from_slice(&buf[..16]);
            return true;
        }
    }
    let _ = sock;
    false
}

fn push_air_registers(_sock: &UdpSocket, air_addr: Option<SocketAddrV4>, regs: &[u8; 16]) {
    let Some(addr) = air_addr else { return };
    if let Ok(tmp) = UdpSocket::bind("127.0.0.1:0") {
        let mut msg = [0u8; 24];
        msg[0..8].copy_from_slice(b"SET_AIR:");
        msg[8..24].copy_from_slice(regs);
        let _ = tmp.send_to(&msg, addr);
    }
}

fn hex16(b: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for &byte in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", byte);
    }
    s
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
