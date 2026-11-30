//! ORBIT CLI (`orbit`)
//!
//! Automatically loads defaults from `.orbit.env` (if present) and `ORBIT_*` env vars:
//!   ORBIT_HOME, ORBIT_HOPS, ORBIT_VIA, ORBIT_SECRET, ORBIT_CONTROL_HOST
//!
//! Commands:
//!   orbit check <file.orb>                        Verify physics limits & kill-9 statelessness
//!   orbit compile <file.orb> [-o out.orbc]        Compile .orb to single-packet bytecode
//!   orbit ignite [--home IP:PORT]                 Ignite the 25-day continuous heartbeat
//!   orbit inject <file.orb> --input <txt> [--format ints|ascii]
//!   orbit deploy-wave <ver> [--secret ...]        Launch signed 350ms zero-SSH Golden Wave OTA
//!   orbit hibernate [--via IP:PORT]               Splice Home OUT -> pure cloud orbit
//!   orbit wake [--via IP:PORT]                    Splice Home BACK IN mid-flight (zero SSH!)
//!   orbit reroute --hops <id@ip:port,...>         Change orbiting continents live mid-flight
//!   orbit abort [--ring 1] [--via IP:PORT]        Flush a workspace ring without touching Heartbeat
//!   orbit status [--host 127.0.0.1:8080]          Print live terminal status from Mission Control

use orbit_lang::compile_source;
use orbit_proto::{
    encode_stripe, ControlAction, ControlPayload, HeartbeatPayload, MemoryTier, OrbitPacket,
    OtaWavePayload, PacketKind, RouteHop, MAX_HOPS, RING_HEARTBEAT, RING_WORKSPACE_BASE,
};
use orbit_vm::pack_workspace_stripe;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SHARD_LEN: usize = 512;
const DATA_K: usize = 4;
const PARITY_M: usize = 2;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_dotenv() -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Ok(content) = fs::read_to_string(".orbit.env") {
        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let val = v.trim().trim_matches('"').trim_matches('\'');
                map.insert(k.trim().to_string(), val.to_string());
            }
        }
    }
    map
}

fn cfg(args: &[String], flag: &str, env_key: &str, dotenv: &HashMap<String, String>, default: &str) -> String {
    arg_val(args, flag)
        .or_else(|| env::var(env_key).ok())
        .or_else(|| dotenv.get(env_key).cloned())
        .unwrap_or_else(|| default.to_string())
}

fn cfg_opt(args: &[String], flag: &str, env_key: &str, dotenv: &HashMap<String, String>) -> Option<String> {
    arg_val(args, flag)
        .or_else(|| env::var(env_key).ok())
        .or_else(|| dotenv.get(env_key).cloned())
}

fn default_route(home: SocketAddrV4) -> Vec<RouteHop> {
    vec![
        RouteHop::new(home.ip().octets(), home.port(), 0),
        RouteHop::new([127, 0, 0, 1], 9101, 1),
        RouteHop::new([127, 0, 0, 1], 9102, 2),
        RouteHop::new([127, 0, 0, 1], 9103, 3),
    ]
}

fn default_cloud_only_route() -> Vec<RouteHop> {
    vec![
        RouteHop::new([127, 0, 0, 1], 9101, 1),
        RouteHop::new([127, 0, 0, 1], 9102, 2),
        RouteHop::new([127, 0, 0, 1], 9103, 3),
    ]
}

fn parse_explicit_hops(spec: &str) -> Vec<RouteHop> {
    let mut hops = Vec::new();
    for (idx, raw) in spec.split(',').enumerate() {
        let trimmed = raw.trim();
        let (rid, addr_str) = if let Some((id_s, rest)) = trimmed.split_once('@') {
            (id_s.parse::<u8>().unwrap_or(idx as u8), rest)
        } else {
            let auto_id = if trimmed.ends_with(":9000") {
                0
            } else if trimmed.ends_with(":9101") {
                1
            } else if trimmed.ends_with(":9102") {
                2
            } else if trimmed.ends_with(":9103") {
                3
            } else {
                (idx + 1) as u8
            };
            (auto_id, trimmed)
        };
        if let Ok(addr) = addr_str.parse::<SocketAddrV4>() {
            hops.push(RouteHop::new(addr.ip().octets(), addr.port(), rid));
        }
    }
    hops
}

fn parse_route_with_home(args: &[String], home: SocketAddrV4, dotenv: &HashMap<String, String>) -> Vec<RouteHop> {
    let Some(spec) = cfg_opt(args, "--hops", "ORBIT_HOPS", dotenv) else {
        return default_route(home);
    };
    let parsed = parse_explicit_hops(&spec);
    if parsed.first().map(|h| h.region_id) == Some(0) {
        parsed
    } else {
        let mut hops = vec![RouteHop::new(home.ip().octets(), home.port(), 0)];
        hops.extend(parsed);
        hops
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        process::exit(1);
    }
    let dotenv = load_dotenv();

    match args[1].as_str() {
        "check" => cmd_check(&args[2..]),
        "compile" => cmd_compile(&args[2..]),
        "ignite" => cmd_ignite(&args[2..], &dotenv),
        "inject" => cmd_inject(&args[2..], &dotenv),
        "deploy-wave" => cmd_deploy_wave(&args[2..], &dotenv),
        "hibernate" => cmd_hibernate(&args[2..], &dotenv),
        "wake" => cmd_wake(&args[2..], &dotenv),
        "reroute" => cmd_reroute(&args[2..], &dotenv),
        "abort" => cmd_abort(&args[2..], &dotenv),
        "status" => cmd_status(&args[2..], &dotenv),
        _ => {
            print_usage();
            process::exit(1);
        }
    }
}

fn print_usage() {
    eprintln!("ORBIT v0.1 — Zero-RAM Planetary Delay-Line Computer");
    eprintln!("Usage:");
    eprintln!("  orbit check <file.orb>");
    eprintln!("  orbit compile <file.orb> [-o out.orbc]");
    eprintln!("  orbit ignite [--home IP:PORT] [--hops id@ip:port,...]");
    eprintln!("  orbit inject <file.orb> --input <file.txt> [--format ints|ascii] [--ring 1]");
    eprintln!("  orbit deploy-wave <version> [--secret ...]");
    eprintln!("  orbit hibernate [--via IP:PORT] [--secret ...]");
    eprintln!("  orbit wake [--via IP:PORT] [--home IP:PORT] [--secret ...]");
    eprintln!("  orbit reroute --hops <id@ip:port,...> [--via IP:PORT] [--ring 0]");
    eprintln!("  orbit abort [--ring 1] [--via IP:PORT]");
    eprintln!("  orbit status [--host 127.0.0.1:8080]");
}

fn cmd_check(args: &[String]) {
    let Some(path) = args.first() else {
        eprintln!("usage: orbit check <file.orb>");
        process::exit(1);
    };
    let src = fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("failed to read {path}: {e}");
        process::exit(1);
    });
    match compile_source(&src) {
        Ok((img, rep)) => {
            println!("ORBIT Physics & kill-9 Check PASSED: {path}");
            println!("  @reg      (L1 in-packet)  : {:>6} / {:>7} bytes", rep.air_bytes, MemoryTier::Reg.max_bytes());
            println!("  @regional (L2 25ms fiber) : {:>6} / {:>7} bytes", rep.regional_bytes, MemoryTier::Regional.max_bytes());
            println!("  @ocean    (L3 Earth ring) : {:>6} / {:>7} bytes", rep.ocean_bytes, MemoryTier::Ocean.max_bytes());
            println!("  bytecode  (in-orbit .orbc): {:>6} /     960 bytes (fits in 1 packet!)", img.code.len());
            println!("  stateless guarantee       : VERIFIED (survives `kill -9` at any microsecond)");
        }
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    }
}

fn cmd_compile(args: &[String]) {
    let Some(path) = args.first() else {
        eprintln!("usage: orbit compile <file.orb> [-o out.orbc]");
        process::exit(1);
    };
    let src = fs::read_to_string(path).expect("read .orb source");
    match compile_source(&src) {
        Ok((img, _)) => {
            let bytes = img.to_bytes();
            let out_path = arg_val(args, "-o").unwrap_or_else(|| format!("{path}c"));
            fs::write(&out_path, &bytes).expect("write .orbc");
            println!("Compiled {path} -> {out_path} ({} bytes)", bytes.len());
        }
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    }
}

fn cmd_ignite(args: &[String], dotenv: &HashMap<String, String>) {
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("valid --home ip:port");
    let route = parse_route_with_home(args, home, dotenv);

    let now = now_ms();
    let hb = HeartbeatPayload {
        born_epoch_ms: now,
        total_laps: 0,
        total_ecc_heals: 0,
        total_alu_kills_survived: 0,
        active_day: 0,
        ota_version: 1,
        star_mask: 0,
        stars: [0i64; 25],
    };

    let mut stripe = [0u8; SHARD_LEN * DATA_K];
    hb.encode(&mut stripe);

    let sock = UdpSocket::bind("0.0.0.0:0").expect("bind injector udp");
    launch_rs_stripe(&sock, &route, RING_HEARTBEAT, MemoryTier::Ocean, 0, &stripe, now);
    std::thread::sleep(Duration::from_millis(150));
    launch_rs_stripe(&sock, &route, RING_HEARTBEAT, MemoryTier::Ocean, 1, &stripe, now_ms());

    println!(
        "IGNITED 25-DAY DUAL-CHAMBER PLANETARY HEARTBEAT (Ring 0) across {} hops with 4+2 Reed-Solomon!",
        route.len()
    );
    println!("  Zero bytes on disk. Keep it breathing until Dec 25!");
}

fn cmd_inject(args: &[String], dotenv: &HashMap<String, String>) {
    let Some(orb_path) = args.first() else {
        eprintln!("usage: orbit inject <file.orb> --input <file.txt> [--format ints|ascii]");
        process::exit(1);
    };
    let input_path = arg_val(args, "--input").expect("--input <file.txt> required");
    let format = arg_val(args, "--format").unwrap_or_else(|| "ints".to_string());
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("valid --home");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_WORKSPACE_BASE);
    let route = parse_route_with_home(args, home, dotenv);

    let src = fs::read_to_string(orb_path).expect("read .orb file");
    let (img, rep) = match compile_source(&src) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let raw_bytes = fs::read(&input_path).expect("read input file");
    let elems: Vec<i64> = match format.as_str() {
        "ascii" => raw_bytes.iter().map(|&b| b as i64).collect(),
        _ => String::from_utf8_lossy(&raw_bytes)
            .split_whitespace()
            .filter_map(|tok| tok.parse::<i64>().ok())
            .collect(),
    };

    let sock = UdpSocket::bind("0.0.0.0:0").expect("bind injector udp");
    let chunk_cap = ((SHARD_LEN * DATA_K - 35 - img.code.len()) / 8).min(160).max(1);
    let chunks: Vec<&[i64]> = if elems.is_empty() {
        vec![&[]]
    } else {
        elems.chunks(chunk_cap).collect()
    };
    let total_chunks = chunks.len() as u16;
    let now = now_ms();

    for (idx, chunk) in chunks.iter().enumerate() {
        let mut stripe = [0u8; SHARD_LEN * DATA_K];
        pack_workspace_stripe(
            &mut stripe,
            idx as u16,
            total_chunks,
            &img.init_air,
            &img.code,
            chunk,
            None,
        );
        launch_rs_stripe(
            &sock,
            &route,
            ring_id,
            MemoryTier::Ocean,
            idx as u32,
            &stripe,
            now,
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    println!(
        "INJECTED {orb_path} ({} bytes bytecode, {} {} items across {} RS stripes) into Ring {ring_id}!",
        img.code.len(),
        elems.len(),
        format,
        total_chunks
    );
    println!(
        "  @reg header: {} bytes | Ring 0 Heartbeat untouched!",
        rep.air_bytes
    );
}

fn cmd_deploy_wave(args: &[String], dotenv: &HashMap<String, String>) {
    let version: u8 = args.first().and_then(|s| s.parse().ok()).unwrap_or(2);
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("valid --home");
    let secret = cfg(args, "--secret", "ORBIT_SECRET", dotenv, "orbit-day0-dev-secret");
    let route = parse_route_with_home(args, home, dotenv);

    let now = now_ms();
    let mut wave = OtaWavePayload {
        target_version: version,
        flags: 0,
        nonce: now,
        applied_mask: 0,
        config_bytes: [0u8; 32],
        mac: [0u8; 32],
    };
    wave.sign(secret.as_bytes());

    let mut pkt = OrbitPacket::default();
    pkt.ring_id = RING_HEARTBEAT;
    pkt.kind = PacketKind::OtaWave;
    pkt.tier = MemoryTier::Ocean;
    pkt.lap_start_ms = now;
    pkt.set_route(&route);
    let plen = wave.encode(&mut pkt.payload);
    pkt.payload_len = plen as u16;

    let mut tx_buf = [0u8; 2048];
    if let Some(next_hop) = pkt.advance_hop() {
        if let Some(len) = pkt.encode(&mut tx_buf) {
            let sock = UdpSocket::bind("0.0.0.0:0").expect("bind ota udp");
            let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);
            let _ = sock.send_to(&tx_buf[..len], dst);
        }
    }

    println!(
        "GOLDEN WAVE OTA v{version} LAUNCHED around {} continents (signed HMAC-SHA256, zero SSH)!",
        route.len() - 1
    );
}

fn send_signed_control(
    via: SocketAddrV4,
    action: ControlAction,
    target_ring_id: u16,
    route: &[RouteHop],
    secret: &str,
) {
    let mut hops = [RouteHop::default(); MAX_HOPS];
    let hc = route.len().min(MAX_HOPS);
    for i in 0..hc {
        hops[i] = route[i];
    }
    let mut ctrl = ControlPayload {
        action,
        target_ring_id,
        hop_count: hc as u8,
        nonce: now_ms(),
        hops,
        mac: [0u8; 32],
    };
    ctrl.sign(secret.as_bytes());

    let mut pkt = OrbitPacket::default();
    pkt.ring_id = target_ring_id;
    pkt.kind = PacketKind::Control;
    pkt.tier = MemoryTier::Ocean;
    let plen = ctrl.encode(&mut pkt.payload);
    pkt.payload_len = plen as u16;

    let mut tx_buf = [0u8; 2048];
    if let Some(len) = pkt.encode(&mut tx_buf) {
        let sock = UdpSocket::bind("0.0.0.0:0").expect("bind control udp");
        let _ = sock.send_to(&tx_buf[..len], via);
    }
}

fn cmd_hibernate(args: &[String], dotenv: &HashMap<String, String>) {
    let via: SocketAddrV4 = arg_val(args, "--via")
        .unwrap_or_else(|| cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000"))
        .parse()
        .expect("valid --via/--home ip:port");
    let secret = cfg(args, "--secret", "ORBIT_SECRET", dotenv, "orbit-day0-dev-secret");
    let cloud_route = match cfg_opt(args, "--hops", "ORBIT_HOPS", dotenv) {
        Some(spec) => parse_explicit_hops(&spec)
            .into_iter()
            .filter(|h| h.region_id != 0)
            .collect(),
        None => default_cloud_only_route(),
    };
    send_signed_control(via, ControlAction::SpliceRoute, RING_HEARTBEAT, &cloud_route, &secret);
    println!(
        "HIBERNATION ARMED at {via}: launching all 6 fresh RS shards into pure {}-continent cloud orbit!",
        cloud_route.len()
    );
}

fn cmd_wake(args: &[String], dotenv: &HashMap<String, String>) {
    let via: SocketAddrV4 = cfg(args, "--via", "ORBIT_VIA", dotenv, "127.0.0.1:9101")
        .parse()
        .expect("valid --via reflector ip:port");
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("valid --home");
    let secret = cfg(args, "--secret", "ORBIT_SECRET", dotenv, "orbit-day0-dev-secret");
    let full_route = parse_route_with_home(args, home, dotenv);
    send_signed_control(via, ControlAction::SpliceRoute, RING_HEARTBEAT, &full_route, &secret);
    println!(
        "WAKE SIGNAL SENT via {via}: splicing Home ({home}) BACK INTO live Ring 0 mid-flight (zero SSH)!"
    );
}

fn cmd_reroute(args: &[String], dotenv: &HashMap<String, String>) {
    let via: SocketAddrV4 = arg_val(args, "--via")
        .unwrap_or_else(|| cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000"))
        .parse()
        .expect("valid --via ip:port");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_HEARTBEAT);
    let secret = cfg(args, "--secret", "ORBIT_SECRET", dotenv, "orbit-day0-dev-secret");
    let spec = arg_val(args, "--hops").expect("--hops <id@ip:port,...> required");
    let new_route = parse_explicit_hops(&spec);
    if new_route.len() < 2 {
        eprintln!("error: reroute requires at least 2 hops");
        process::exit(1);
    }
    send_signed_control(via, ControlAction::SpliceRoute, ring_id, &new_route, &secret);
    println!(
        "LIVE REROUTE ARMED via {via} on Ring {ring_id} -> {} hops (zero SSH, zero downtime)!",
        new_route.len()
    );
}

fn cmd_abort(args: &[String], dotenv: &HashMap<String, String>) {
    let via: SocketAddrV4 = cfg(args, "--via", "ORBIT_VIA", dotenv, "127.0.0.1:9101")
        .parse()
        .expect("valid --via reflector ip:port");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_WORKSPACE_BASE);
    if ring_id == RING_HEARTBEAT {
        eprintln!("refusing to abort Ring 0 (25-day Heartbeat)!");
        process::exit(1);
    }
    let secret = cfg(args, "--secret", "ORBIT_SECRET", dotenv, "orbit-day0-dev-secret");
    send_signed_control(via, ControlAction::AbortRing, ring_id, &[], &secret);
    println!("ABORTED Ring {ring_id} via {via} — draining workspace while Ring 0 Heartbeat stays alive!");
}

fn cmd_status(args: &[String], dotenv: &HashMap<String, String>) {
    let host = cfg(args, "--host", "ORBIT_CONTROL_HOST", dotenv, "127.0.0.1:8080");
    let mut stream = match TcpStream::connect(&host) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot reach Mission Control at {host}: {e}");
            process::exit(1);
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(req.as_bytes());
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or("");
    if body.is_empty() {
        eprintln!("empty response from Mission Control");
        process::exit(1);
    }
    let alive = json_str_val(body, "\"alive\":");
    let mode = json_str_val(body, "\"orbitMode\":");
    let lap = json_str_val(body, "\"lap\":");
    let rtt = json_str_val(body, "\"rttMs\":");
    let duty = json_str_val(body, "\"photonDutyPct\":");
    let heals = json_str_val(body, "\"eccHeals\":");
    let kills = json_str_val(body, "\"killsSurvived\":");
    let stars = json_str_val(body, "\"stars\":");
    let day1 = json_str_val(body, "\"starDay1\":");
    let viewers = json_str_val(body, "\"viewers\":");

    println!("================ ORBIT MISSION CONTROL ================");
    println!("  Heartbeat     : alive={alive} | mode={mode} | viewers={viewers}");
    println!("  Earth Laps    : {lap} (RTT {rtt} ms | Photon Duty {duty}%)");
    println!("  Resilience    : {heals} RS heals | {kills} `kill -9`s survived");
    println!("  Orbiting Stars: {stars} ★ (Day 1 = {day1})");
    println!("=======================================================");
}

fn json_str_val<'a>(body: &'a str, key: &str) -> &'a str {
    let Some(idx) = body.find(key) else { return "?" };
    let rest = body[idx + key.len()..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        stripped.split('"').next().unwrap_or("?")
    } else {
        rest.split(|c| c == ',' || c == '}').next().unwrap_or("?").trim()
    }
}

fn launch_rs_stripe(
    sock: &UdpSocket,
    route: &[RouteHop],
    ring_id: u16,
    tier: MemoryTier,
    stripe_id: u32,
    stripe_buf: &[u8],
    now: u64,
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
    encode_stripe(&d_slices, &mut p_slices).expect("RS encode");

    let mut tx_buf = [0u8; 2048];
    for shard_i in 0..(DATA_K + PARITY_M) {
        let mut pkt = OrbitPacket::default();
        pkt.ring_id = ring_id;
        pkt.tier = tier;
        pkt.kind = if shard_i < DATA_K {
            if ring_id == RING_HEARTBEAT {
                PacketKind::Heartbeat
            } else {
                PacketKind::DataShard
            }
        } else {
            PacketKind::ParityShard
        };
        pkt.stripe_id = stripe_id;
        pkt.shard_idx = shard_i as u8;
        pkt.data_shards = DATA_K as u8;
        pkt.parity_shards = PARITY_M as u8;
        pkt.lap_start_ms = now;
        pkt.payload_len = SHARD_LEN as u16;
        let src = if shard_i < DATA_K {
            d_slices[shard_i]
        } else if shard_i - k_offset() == 0 {
            &p0[..]
        } else {
            &p1[..]
        };
        pkt.payload[..SHARD_LEN].copy_from_slice(src);
        pkt.set_route(route);

        if shard_i % 2 == 1 && pkt.hop_count > 2 {
            pkt.route_dir = 1;
            let hc = pkt.hop_count as usize;
            pkt.hops[1..hc].reverse();
        }

        if let Some(next_hop) = pkt.advance_hop() {
            if let Some(len) = pkt.encode(&mut tx_buf) {
                let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);
                let _ = sock.send_to(&tx_buf[..len], dst);
            }
        }
    }
}

#[inline]
fn k_offset() -> usize {
    DATA_K
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
