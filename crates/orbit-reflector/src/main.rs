//! Eternal source-routed stateless UDP reflector (`orbit-reflector`).
//!
//! Deployed once to each cloud region (Frankfurt, Tokyo, Sydney). Reads the
//! next destination directly from each packet's source-route header, stamps
//! microsecond silicon dwell time, and forwards immediately without buffering
//! puzzle memory. Supports HMAC-authenticated Golden Wave OTA updates (with a
//! 2-second rollback watchdog) and signed mid-flight route splicing.

use orbit_proto::{
    trace, ControlAction, ControlPayload, OrbitPacket, OtaStager, OtaWavePayload, PacketKind,
    RouteHop, MAX_HOPS, OTA_FLAG_EXEC_REFLECTOR, OTA_FLAG_NIX_SWITCH, RING_HEARTBEAT,
};
use std::env;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CONTROL_WINDOW: Duration = Duration::from_millis(1600);
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHDOG_HEALTHY_PACKETS: u32 = 3;

// Supplied only by the Digital Twin. All simulated reflectors share one
// absolute window, regardless of the order their processes start in.
#[derive(Clone, Copy)]
struct Blackout {
    home_only: bool,
    start: u64,
    end: u64,
}
impl Blackout {
    fn contains(self, at: u64, home_leg: bool) -> bool {
        (!self.home_only || home_leg) && (self.start..self.end).contains(&at)
    }
}

struct ReflectorConfig {
    bind_addr: String,
    region_name: String,
    region_id: u8,
    tel_addr: Option<SocketAddrV4>,
    ota_secret: String,
    sim_delay_ms: u64,
    sim_west_offset_ms: u64,
    sim_jitter_ms: u64,
    sim_loss_bps: u32,
    blackout: Option<Blackout>,
}

impl ReflectorConfig {
    fn from_env_and_args() -> Self {
        let args: Vec<String> = env::args().collect();
        let bind_addr = arg_val(&args, "--bind")
            .or_else(|| env::var("ORBIT_BIND").ok())
            .unwrap_or_else(|| "0.0.0.0:9101".to_string());
        let region_name = arg_val(&args, "--region")
            .or_else(|| env::var("ORBIT_REGION").ok())
            .unwrap_or_else(|| "frankfurt".to_string());
        let region_id = arg_val(&args, "--region-id")
            .or_else(|| env::var("ORBIT_REGION_ID").ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let tel_addr = arg_val(&args, "--telemetry")
            .or_else(|| env::var("ORBIT_TELEMETRY").ok())
            .and_then(|s| s.parse().ok());
        let ota_secret = arg_val(&args, "--ota-secret")
            .or_else(|| env::var("ORBIT_SECRET").ok())
            .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());
        let sim_delay_ms = arg_val(&args, "--sim-delay-ms")
            .or_else(|| env::var("ORBIT_SIM_DELAY_MS").ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let sim_west_offset_ms = arg_val(&args, "--sim-west-offset-ms")
            .or_else(|| env::var("ORBIT_SIM_WEST_OFFSET_MS").ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let sim_jitter_ms = arg_val(&args, "--sim-jitter-ms")
            .or_else(|| env::var("ORBIT_SIM_JITTER_MS").ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let sim_loss_bps = arg_val(&args, "--sim-loss-bps")
            .or_else(|| env::var("ORBIT_SIM_LOSS_BPS").ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let blackout = arg_val(&args, "--sim-blackout").map(|spec| {
            assert!(sim_delay_ms > 0, "blackouts require simulated delays");
            let mut fields = spec.split(',');
            Blackout {
                home_only: fields.next() == Some("home"),
                start: fields.next().unwrap().parse().unwrap(),
                end: fields.next().unwrap().parse().unwrap(),
            }
        });
        Self {
            blackout,
            bind_addr,
            region_name,
            region_id,
            tel_addr,
            ota_secret,
            sim_delay_ms,
            sim_west_offset_ms,
            sim_jitter_ms,
            sim_loss_bps,
        }
    }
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

struct ReflectorState {
    active_version: u8,
    prev_version: u8,
    last_nonce: u64,
    pending_watchdog: Option<(Instant, u32)>,
    active_splice: Option<ActiveSplice>,
    active_abort: Option<ActiveAbort>,
    rng_state: u64,
    forwarded: u64,
}

impl ReflectorState {
    fn new(region_id: u8) -> Self {
        Self {
            // Version 3 advertises ORB2 compact wire header support to orbit-alu.
            // (Old reflectors receiving `deploy-wave 2` set active_version=2 while staging,
            // so >= 3 guarantees the new binary is actually running before ORB2 activates!)
            active_version: 3,
            prev_version: 3,
            last_nonce: 0,
            pending_watchdog: None,
            active_splice: None,
            active_abort: None,
            rng_state: now_ms() ^ ((region_id as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15,
            forwarded: 0,
        }
    }

    fn tick_timers(&mut self, now: Instant, region: &str) {
        if let Some(sp) = self.active_splice {
            if now >= sp.expires_at {
                self.active_splice = None;
            }
        }
        if let Some(ab) = self.active_abort {
            if now >= ab.expires_at {
                self.active_abort = None;
            }
        }
        if let Some((flipped_at, healthy)) = self.pending_watchdog {
            if healthy >= WATCHDOG_HEALTHY_PACKETS {
                self.pending_watchdog = None;
            } else if flipped_at.elapsed() > WATCHDOG_TIMEOUT {
                eprintln!(
                    "[orbit-reflector:{region}] watchdog rollback v{} -> v{}",
                    self.active_version, self.prev_version
                );
                self.active_version = self.prev_version;
                self.pending_watchdog = None;
            }
        }
    }

    fn next_rand(&mut self) -> u64 {
        // Xorshift64 PRNG for deterministic, dependency-free loss & jitter simulation.
        self.rng_state ^= self.rng_state << 13;
        self.rng_state ^= self.rng_state >> 7;
        self.rng_state ^= self.rng_state << 17;
        self.rng_state
    }

    fn should_simulate_drop(&mut self, loss_bps: u32) -> bool {
        if loss_bps == 0 {
            return false;
        }
        ((self.next_rand() % 10_000) as u32) < loss_bps
    }

    fn sim_leg_delay(&mut self, cfg: &ReflectorConfig, route_dir: u8) -> Duration {
        let mut us = cfg.sim_delay_ms * 1000;
        if route_dir == 1 {
            us = us.saturating_add(cfg.sim_west_offset_ms * 1000);
        }
        if cfg.sim_jitter_ms > 0 {
            us = us.saturating_add(self.next_rand() % (cfg.sim_jitter_ms * 1000 + 1));
        }
        Duration::from_micros(us)
    }
}

fn reflector_socket(cfg: &ReflectorConfig) -> (UdpSocket, bool) {
    use std::os::fd::FromRawFd;
    let systemd_fd = env::var("LISTEN_FDS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n >= 1)
        .and_then(|_| {
            let lpid = env::var("LISTEN_PID").ok()?.parse::<u32>().ok()?;
            (lpid == std::process::id()).then_some(3i32)
        });
    if let Some(fd) = systemd_fd {
        // SAFETY: systemd passed listening UDP socket on fd 3 (`SD_LISTEN_FDS_START`) to this PID.
        let sock = unsafe { UdpSocket::from_raw_fd(fd) };
        if sock.local_addr().is_ok() {
            return (sock, true);
        }
        std::mem::forget(sock);
    }
    let sock = UdpSocket::bind(&cfg.bind_addr).expect("failed to bind orbit-reflector");
    (sock, false)
}

fn release_socket(sock: UdpSocket, inherited: bool) {
    if inherited {
        std::mem::forget(sock);
    } else {
        drop(sock);
    }
}

fn main() {
    let cfg = ReflectorConfig::from_env_and_args();
    let (sock, inherited) = reflector_socket(&cfg);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(20)));
    let mut st = ReflectorState::new(cfg.region_id);
    let mut ota = OtaStager::new();

    eprintln!(
        "[orbit-reflector:{} id={}] listening on {} (v{}, sim_delay={}ms, loss={:.2}%{})",
        cfg.region_name,
        cfg.region_id,
        cfg.bind_addr,
        st.active_version,
        cfg.sim_delay_ms,
        cfg.sim_loss_bps as f64 / 100.0,
        if inherited { ", systemd socket" } else { "" }
    );

    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    loop {
        if ota.should_rollback_now() {
            release_socket(sock, inherited);
            ota.exec_in_place(false);
        }

        let (n, _src) = match sock.recv_from(&mut rx_buf) {
            Ok(v) => v,
            Err(_) => {
                if ota.is_ready_to_exec() {
                    release_socket(sock, inherited);
                    ota.exec_in_place(true);
                }
                continue;
            }
        };
        let t_in = Instant::now();
        st.tick_timers(t_in, &cfg.region_name);

        let Some(mut pkt) = OrbitPacket::decode(&rx_buf[..n]) else {
            continue;
        };

        if cfg
            .blackout
            .is_some_and(|b| b.contains(now_ms(), pkt.hop_idx == 1 && pkt.hops[0].region_id == 0))
        {
            trace_rx(&sock, &cfg, &pkt, "blackout", None, 0);
            continue;
        }
        if pkt.kind == PacketKind::Control {
            handle_control(&sock, &cfg, &mut st, &pkt, t_in);
            continue;
        }

        if let Some(ab) = st.active_abort {
            if pkt.ring_id == ab.target_ring_id {
                trace_rx(&sock, &cfg, &pkt, "abort", None, 0);
                continue;
            }
        }

        if pkt.kind != PacketKind::OtaWave && st.should_simulate_drop(cfg.sim_loss_bps) {
            trace_rx(&sock, &cfg, &pkt, "drop", None, 0);
            emit_telemetry(
                &sock,
                cfg.tel_addr,
                &format!(
                    r#"{{"event":"packet_dropped","region":"{}","region_id":{},"ts":{}}}"#,
                    cfg.region_name,
                    cfg.region_id,
                    now_ms()
                ),
            );
            continue;
        }

        if pkt.kind == PacketKind::OtaWave {
            if !handle_ota_wave(&sock, &cfg, &mut st, &ota, &mut pkt) {
                continue;
            }
        } else {
            ota.record_healthy_packet();
            if let Some((_, ref mut healthy)) = st.pending_watchdog {
                *healthy += 1;
            }
        }

        apply_route_splice(&cfg, &st, &mut pkt);
        forward_packet(&sock, &cfg, &mut st, &mut pkt, t_in, &mut tx_buf);
    }
}

fn handle_control(
    sock: &UdpSocket,
    cfg: &ReflectorConfig,
    st: &mut ReflectorState,
    pkt: &OrbitPacket,
    now: Instant,
) {
    let Some(ctrl) = ControlPayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return;
    };
    if !ctrl.verify(cfg.ota_secret.as_bytes()) || ctrl.nonce <= st.last_nonce {
        return;
    }
    st.last_nonce = ctrl.nonce;

    match ctrl.action {
        ControlAction::SpliceRoute => {
            let hc = ctrl.hop_count.min(MAX_HOPS as u8);
            if hc < 2 {
                return;
            }
            st.active_splice = Some(ActiveSplice {
                target_ring_id: ctrl.target_ring_id,
                hop_count: hc,
                hops: ctrl.hops,
                expires_at: now + CONTROL_WINDOW,
            });
            let has_home = ctrl.hops[..hc as usize].iter().any(|h| h.region_id == 0);
            let mode = if has_home { "active" } else { "hibernating" };
            let ids: Vec<String> = ctrl.hops[..hc as usize]
                .iter()
                .map(|h| h.region_id.to_string())
                .collect();

            eprintln!(
                "[orbit-reflector:{}] armed SpliceRoute ring={} hops=[{}] mode={mode}",
                cfg.region_name,
                ctrl.target_ring_id,
                ids.join(",")
            );
            emit_telemetry(
                sock,
                cfg.tel_addr,
                &format!(
                    r#"{{"event":"route_spliced","region":"{}","ring_id":{},"hop_ids":[{}],"mode":"{mode}","ts":{}}}"#,
                    cfg.region_name,
                    ctrl.target_ring_id,
                    ids.join(","),
                    now_ms()
                ),
            );
        }
        ControlAction::AbortRing => {
            st.active_abort = Some(ActiveAbort {
                target_ring_id: ctrl.target_ring_id,
                expires_at: now + CONTROL_WINDOW,
            });
            eprintln!(
                "[orbit-reflector:{}] armed AbortRing ring={}",
                cfg.region_name, ctrl.target_ring_id
            );
            emit_telemetry(
                sock,
                cfg.tel_addr,
                &format!(
                    r#"{{"event":"ring_aborted","region":"{}","ring_id":{},"ts":{}}}"#,
                    cfg.region_name,
                    ctrl.target_ring_id,
                    now_ms()
                ),
            );
        }
    }
}

fn handle_ota_wave(
    sock: &UdpSocket,
    cfg: &ReflectorConfig,
    st: &mut ReflectorState,
    ota: &OtaStager,
    pkt: &mut OrbitPacket,
) -> bool {
    let Some(mut wave) = OtaWavePayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return false;
    };
    if !wave.verify(cfg.ota_secret.as_bytes()) || wave.nonce <= st.last_nonce {
        return false;
    }

    st.prev_version = st.active_version;
    st.active_version = wave.target_version.max(3);
    st.last_nonce = wave.nonce;
    st.pending_watchdog = Some((Instant::now(), 0));

    if let Some(tag) = wave.tag_str() {
        if (wave.flags & OTA_FLAG_EXEC_REFLECTOR) != 0 {
            ota.stage_self_binary(tag, "orbit-reflector", wave.config_bytes);
        }
        if (wave.flags & OTA_FLAG_NIX_SWITCH) != 0 {
            ota.stage_nix_closure(wave.config_bytes, tag);
        }
    }

    wave.applied_mask |= 1u8 << cfg.region_id.min(7);
    pkt.payload_len = wave.encode(&mut pkt.payload) as u16;

    eprintln!(
        "[orbit-reflector:{}] golden wave applied: v{} -> v{}",
        cfg.region_name, st.prev_version, st.active_version
    );
    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"ota_hop","region":"{}","region_id":{},"version":{},"ts":{}}}"#,
            cfg.region_name,
            cfg.region_id,
            st.active_version,
            now_ms()
        ),
    );
    true
}

fn apply_route_splice(cfg: &ReflectorConfig, st: &ReflectorState, pkt: &mut OrbitPacket) {
    let Some(sp) = st.active_splice else {
        return;
    };
    if pkt.ring_id != sp.target_ring_id {
        return;
    }

    let hc = sp.hop_count as usize;
    let mut new_hops = sp.hops;
    if pkt.route_dir == 1 && hc > 2 {
        if new_hops[0].region_id == 0 {
            new_hops[1..hc].reverse();
        } else {
            new_hops[0..hc].reverse();
        }
    }

    pkt.hop_count = sp.hop_count;
    pkt.hops = new_hops;
    if let Some(pos) = pkt.hops[..hc]
        .iter()
        .position(|h| h.region_id == cfg.region_id)
    {
        pkt.hop_idx = pos as u8;
    } else {
        pkt.hop_idx = (hc - 1) as u8;
    }
}

fn forward_packet(
    sock: &UdpSocket,
    cfg: &ReflectorConfig,
    st: &mut ReflectorState,
    pkt: &mut OrbitPacket,
    t_in: Instant,
    tx_buf: &mut [u8; 2048],
) {
    let cur_idx = (pkt.hop_idx as usize) % (pkt.hop_count.max(1) as usize);
    pkt.hops[cur_idx].ota_version = st.active_version;

    // Record real silicon processing dwell before any Digital Twin propagation sleep.
    let dwell_us = t_in.elapsed().as_micros() as u32;
    pkt.total_dwell_us = pkt.total_dwell_us.saturating_add(dwell_us);

    let Some(next_hop) = pkt.advance_hop() else {
        return;
    };
    let Some(len) = pkt.encode(tx_buf) else {
        return;
    };
    let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);

    if cfg.sim_delay_ms > 0 {
        let payload_copy = tx_buf[..len].to_vec();
        let sock_clone = sock.try_clone().expect("clone reflector UDP socket");
        let delay = st.sim_leg_delay(cfg, pkt.route_dir);
        trace_rx(
            sock,
            cfg,
            pkt,
            "fwd",
            Some(next_hop.region_id),
            delay.as_micros() as u64,
        );
        let blackout = cfg.blackout;
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            if blackout.is_some_and(|b| b.contains(now_ms(), next_hop.region_id == 0)) {
                return;
            }
            let _ = sock_clone.send_to(&payload_copy, dst);
        });
    } else {
        trace_rx(sock, cfg, pkt, "fwd", Some(next_hop.region_id), 0);
        let _ = sock.send_to(&tx_buf[..len], dst);
    }

    st.forwarded += 1;
    let heartbeat_hop = pkt.ring_id == RING_HEARTBEAT && pkt.shard_idx == 0;
    if heartbeat_hop && pkt.compact && pkt.kind == PacketKind::Heartbeat {
        // WHP1 carries just the Ring 0 pulse fields Mission Control consumes.
        // No JSON allocation, wall-clock read or region name on the hot path.
        if let Some(addr) = cfg.tel_addr {
            let mut frame = [0; 8];
            frame[..4].copy_from_slice(b"WHP1");
            frame[4] = cfg.region_id;
            frame[5] = next_hop.region_id;
            frame[6] = pkt.route_dir;
            frame[7] = st.active_version;
            let _ = sock.send_to(&frame, addr);
        }
    } else if heartbeat_hop || pkt.kind == PacketKind::OtaWave {
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"hop","region":"{}","region_id":{},"next_region_id":{},"ring_id":{},"kind":{},"route_dir":{},"dwell_us":{dwell_us},"version":{},"ts":{}}}"#,
                cfg.region_name,
                cfg.region_id,
                next_hop.region_id,
                pkt.ring_id,
                pkt.kind as u8,
                pkt.route_dir,
                st.active_version,
                now_ms()
            ),
        );
    }
}

/// Opt-in (`ORBIT_TRACE`) per-packet arrival record: what arrived here and what happened to it.
fn trace_rx(
    sock: &UdpSocket,
    cfg: &ReflectorConfig,
    pkt: &OrbitPacket,
    fate: &str,
    to: Option<u8>,
    delay_us: u64,
) {
    if !trace::enabled() {
        return;
    }
    let to = to.map_or_else(|| "null".to_string(), |r| r.to_string());
    trace::emit(
        sock,
        &format!(
            r#"{{"tr":"rx","node":{},"ring":{},"stripe":{},"shard":{},"lap":{},"park":{},"kind":{},"dir":{},"echo":{},"ep":{},"fate":"{fate}","to":{to},"delay_us":{delay_us},"plen":{},"t":{}}}"#,
            cfg.region_id,
            pkt.ring_id,
            pkt.stripe_id,
            pkt.shard_idx,
            pkt.lap,
            pkt.park,
            pkt.kind as u8,
            pkt.route_dir,
            pkt.echo,
            pkt.epoch,
            pkt.payload_len,
            trace::now_us()
        ),
    );
}

fn emit_telemetry(sock: &UdpSocket, tel_addr: Option<SocketAddrV4>, json: &str) {
    if let Some(addr) = tel_addr {
        let _ = sock.send_to(json.as_bytes(), addr);
    }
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
