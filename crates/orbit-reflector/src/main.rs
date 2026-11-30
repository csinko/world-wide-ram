//! ORBIT Eternal Source-Routed Bounce Node (`orbit-reflector`)
//!
//! Deploy ONCE on Day 0 to Frankfurt, Tokyo, Sydney, etc. — never touch SSH again!
//! - Zero-buffer, <50us dwell time stateless UDP forwarding via packet source-route header.
//! - Cryptographically signed "Golden Wave" Planetary OTA (A/B slot swap + 2s auto-rollback).
//! - Cryptographically signed Live Route Splicing (`SpliceRoute` for hibernate/wake/reroute)
//!   and Workspace Ring Flushing (`AbortRing`) — zero SSH, zero dropped heartbeats!
//! - Passive read-only telemetry pulse to Mission Control.

use orbit_proto::{
    ControlAction, ControlPayload, OrbitPacket, OtaWavePayload, PacketKind, RouteHop, MAX_HOPS,
};
use std::env;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
struct ActiveSplice {
    target_ring_id: u16,
    hop_count: u8,
    hops: [RouteHop; MAX_HOPS],
    expires_at: Instant,
}

#[derive(Clone, Copy)]
struct ActiveAbort {
    target_ring_id: u16,
    expires_at: Instant,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let bind_addr = arg_val(&args, "--bind")
        .or_else(|| env::var("ORBIT_BIND").ok())
        .unwrap_or_else(|| "0.0.0.0:9101".to_string());
    let region_name = arg_val(&args, "--region")
        .or_else(|| env::var("ORBIT_REGION").ok())
        .unwrap_or_else(|| "frankfurt".to_string());
    let region_id: u8 = arg_val(&args, "--region-id")
        .or_else(|| env::var("ORBIT_REGION_ID").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let tel_addr_str = arg_val(&args, "--telemetry").or_else(|| env::var("ORBIT_TELEMETRY").ok());
    let ota_secret = arg_val(&args, "--ota-secret")
        .or_else(|| env::var("ORBIT_SECRET").ok())
        .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());
    let sim_delay_ms: u64 = arg_val(&args, "--sim-delay-ms")
        .or_else(|| env::var("ORBIT_SIM_DELAY_MS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let sim_loss_bps: u32 = arg_val(&args, "--sim-loss-bps")
        .or_else(|| env::var("ORBIT_SIM_LOSS_BPS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let sock = UdpSocket::bind(&bind_addr).expect("failed to bind orbit-reflector");
    let tel_addr: Option<SocketAddrV4> = tel_addr_str.and_then(|s| s.parse().ok());

    // A/B Dual-Slot OTA state + Anti-Brick Watchdog
    let mut active_version: u8 = 1;
    let mut prev_version: u8 = 1;
    let mut last_nonce: u64 = 0;
    let mut pending_watchdog: Option<(Instant, u32)> = None;

    // Transient signed route-control rules (expire after 1.5s, hold zero puzzle RAM!)
    let mut active_splice: Option<ActiveSplice> = None;
    let mut active_abort: Option<ActiveAbort> = None;

    let mut rng_state: u64 = now_ms() ^ ((region_id as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15;
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];
    let mut forwarded: u64 = 0;

    eprintln!(
        "[orbit-reflector:{region_name} id={region_id}] ONLINE on {bind_addr} | v{active_version} | sim_delay={}ms loss={:.2}%",
        sim_delay_ms,
        sim_loss_bps as f64 / 100.0
    );

    loop {
        let (n, _src) = match sock.recv_from(&mut rx_buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let t_in = Instant::now();

        // Expire transient control windows
        if let Some(sp) = active_splice {
            if t_in >= sp.expires_at {
                active_splice = None;
            }
        }
        if let Some(ab) = active_abort {
            if t_in >= ab.expires_at {
                active_abort = None;
            }
        }

        // Check 2-second anti-brick watchdog
        if let Some((flipped_at, healthy)) = pending_watchdog {
            if healthy >= 3 {
                pending_watchdog = None;
            } else if flipped_at.elapsed() > Duration::from_secs(2) {
                eprintln!(
                    "[orbit-reflector:{region_name}] WATCHDOG ROLLBACK v{active_version} -> v{prev_version}!"
                );
                active_version = prev_version;
                pending_watchdog = None;
            }
        }

        let Some(mut pkt) = OrbitPacket::decode(&rx_buf[..n]) else {
            continue;
        };

        // --- Signed Control Packets (SpliceRoute / AbortRing) bypass simulated loss ---
        if pkt.kind == PacketKind::Control {
            if let Some(ctrl) = ControlPayload::decode(&pkt.payload[..pkt.payload_len as usize]) {
                if ctrl.verify(ota_secret.as_bytes()) && ctrl.nonce > last_nonce {
                    last_nonce = ctrl.nonce;
                    match ctrl.action {
                        ControlAction::SpliceRoute => {
                            let hc = ctrl.hop_count.min(MAX_HOPS as u8);
                            if hc >= 2 {
                                active_splice = Some(ActiveSplice {
                                    target_ring_id: ctrl.target_ring_id,
                                    hop_count: hc,
                                    hops: ctrl.hops,
                                    expires_at: t_in + Duration::from_millis(1600),
                                });
                                let has_home = ctrl.hops[..hc as usize]
                                    .iter()
                                    .any(|h| h.region_id == 0);
                                let mode = if has_home { "active" } else { "hibernating" };
                                eprintln!(
                                    "[orbit-reflector:{region_name}] ARMED SpliceRoute ring={} hops={} mode={mode}",
                                    ctrl.target_ring_id, hc
                                );
                                if let Some(tel) = tel_addr {
                                    let ids: Vec<String> = ctrl.hops[..hc as usize]
                                        .iter()
                                        .map(|h| h.region_id.to_string())
                                        .collect();
                                    let msg = format!(
                                        r#"{{"event":"route_spliced","region":"{region_name}","ring_id":{},"hop_ids":[{}],"mode":"{mode}","ts":{}}}"#,
                                        ctrl.target_ring_id,
                                        ids.join(","),
                                        now_ms()
                                    );
                                    let _ = sock.send_to(msg.as_bytes(), tel);
                                }
                            }
                        }
                        ControlAction::AbortRing => {
                            active_abort = Some(ActiveAbort {
                                target_ring_id: ctrl.target_ring_id,
                                expires_at: t_in + Duration::from_millis(1600),
                            });
                            eprintln!(
                                "[orbit-reflector:{region_name}] ARMED AbortRing ring={} (draining workspace)",
                                ctrl.target_ring_id
                            );
                            if let Some(tel) = tel_addr {
                                let msg = format!(
                                    r#"{{"event":"ring_aborted","region":"{region_name}","ring_id":{},"ts":{}}}"#,
                                    ctrl.target_ring_id,
                                    now_ms()
                                );
                                let _ = sock.send_to(msg.as_bytes(), tel);
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Drop aborted workspace rings cleanly without touching Ring 0 Heartbeat!
        if let Some(ab) = active_abort {
            if pkt.ring_id == ab.target_ring_id {
                continue;
            }
        }

        // Optional simulated transoceanic packet loss (Digital Twin mode only!)
        if sim_loss_bps > 0 && pkt.kind != PacketKind::OtaWave {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            if ((rng_state % 10_000) as u32) < sim_loss_bps {
                if let Some(tel) = tel_addr {
                    let msg = format!(
                        r#"{{"event":"packet_dropped","region":"{region_name}","region_id":{region_id},"ts":{}}}"#,
                        now_ms()
                    );
                    let _ = sock.send_to(msg.as_bytes(), tel);
                }
                continue;
            }
        }

        // --- Golden Wave Planetary OTA Check ---
        if pkt.kind == PacketKind::OtaWave {
            if let Some(mut wave) = OtaWavePayload::decode(&pkt.payload[..pkt.payload_len as usize])
            {
                if wave.verify(ota_secret.as_bytes()) && wave.nonce > last_nonce {
                    prev_version = active_version;
                    active_version = wave.target_version;
                    last_nonce = wave.nonce;
                    pending_watchdog = Some((Instant::now(), 0));
                    wave.applied_mask |= 1u8 << (region_id.min(7));
                    let plen = wave.encode(&mut pkt.payload);
                    pkt.payload_len = plen as u16;
                    eprintln!(
                        "[orbit-reflector:{region_name}] GOLDEN WAVE APPLIED! v{prev_version} -> v{active_version} (zero SSH)"
                    );
                    if let Some(tel) = tel_addr {
                        let msg = format!(
                            r#"{{"event":"ota_hop","region":"{region_name}","region_id":{region_id},"version":{active_version},"ts":{}}}"#,
                            now_ms()
                        );
                        let _ = sock.send_to(msg.as_bytes(), tel);
                    }
                } else {
                    continue;
                }
            }
        } else if let Some((_, ref mut healthy)) = pending_watchdog {
            *healthy += 1;
        }

        // --- Apply Active Live Route Splice (hibernate / wake / reroute) ---
        if let Some(sp) = active_splice {
            if pkt.ring_id == sp.target_ring_id {
                let hc = sp.hop_count as usize;
                let mut new_hops = sp.hops;
                // Preserve Eastbound vs. Westbound dual-ring direction!
                if pkt.route_dir == 1 && hc > 2 {
                    if new_hops[0].region_id == 0 {
                        new_hops[1..hc].reverse();
                    } else {
                        new_hops[0..hc].reverse();
                    }
                }
                pkt.hop_count = sp.hop_count;
                pkt.hops = new_hops;
                // Anchor hop_idx on OUR node so advance_hop() jumps cleanly to the next hop!
                if let Some(pos) = pkt.hops[..hc].iter().position(|h| h.region_id == region_id) {
                    pkt.hop_idx = pos as u8;
                } else {
                    pkt.hop_idx = (hc - 1) as u8;
                }
            }
        }

        // Stamp our active version into our hop slot
        let cur_idx = (pkt.hop_idx as usize) % (pkt.hop_count.max(1) as usize);
        pkt.hops[cur_idx].ota_version = active_version;

        // Measure REAL silicon dwell time before any Digital Twin fiber propagation sleep!
        let dwell_us = t_in.elapsed().as_micros() as u32;
        pkt.total_dwell_us = pkt.total_dwell_us.saturating_add(dwell_us);

        let Some(next_hop) = pkt.advance_hop() else {
            continue;
        };
        let Some(len) = pkt.encode(&mut tx_buf) else {
            continue;
        };
        let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);

        if sim_delay_ms > 0 {
            let payload_copy = tx_buf[..len].to_vec();
            let sock_clone = sock.try_clone().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(sim_delay_ms));
                let _ = sock_clone.send_to(&payload_copy, dst);
            });
        } else {
            let _ = sock.send_to(&tx_buf[..len], dst);
        }

        forwarded += 1;
        if let Some(tel) = tel_addr {
            if pkt.kind == PacketKind::Heartbeat
                || pkt.kind == PacketKind::OtaWave
                || forwarded % 8 == 0
            {
                let msg = format!(
                    r#"{{"event":"hop","region":"{region_name}","region_id":{region_id},"next_region_id":{},"ring_id":{},"kind":{},"route_dir":{},"dwell_us":{dwell_us},"version":{active_version},"ts":{}}}"#,
                    next_hop.region_id,
                    pkt.ring_id,
                    pkt.kind as u8,
                    pkt.route_dir,
                    now_ms()
                );
                let _ = sock.send_to(msg.as_bytes(), tel);
            }
        }
    }
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
