//! ORBIT command-line interface (`orbit`).
//!
//! Reads defaults from `.orbit.env` (if present) and `ORBIT_*` environment variables:
//! `ORBIT_HOME`, `ORBIT_HOPS`, `ORBIT_VIA`, `ORBIT_SECRET`, `ORBIT_CONTROL_HOST`.

use orbit_lang::compile_source;
use orbit_proto::{
    encode_stripe, parse_hex_sha256, parse_nix_store_path, trace, ControlAction, ControlPayload,
    GuestbookEntry, GuestbookStripe, HeartbeatPayload, MemoryTier, OrbitPacket, OtaWavePayload,
    PacketKind, RouteHop, WebAssetChunk, ASSET_INDEX_HTML, ASSET_MAN, ASSET_PLAY_HTML, ASSET_RFC,
    CHAMBER_BIT, DEFAULT_STRIPE_LEN, DEFAULT_TOTAL_SHARDS, MAX_HOPS, MAX_RS_DATA_SHARDS,
    MAX_RS_PARITY_SHARDS, MAX_RS_SHARD_LEN, OTA_FLAG_EXEC_ALU, OTA_FLAG_EXEC_REFLECTOR,
    OTA_FLAG_EXEC_SERVER, OTA_FLAG_NIX_SWITCH, RING_GUESTBOOK, RING_HEARTBEAT, RING_WEB_CONTENT,
    RING_WORKSPACE_BASE, WEB_CHUNK_MAX_DATA, WEB_ENC_BROTLI, WEB_ENC_GZIP, WEB_ENC_RAW,
};
use orbit_vm::{
    execute_chunk_typed, max_elems_per_stripe, pack_workspace_stripe_typed, ElemEncoding,
};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type DotEnv = HashMap<String, String>;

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
        "run" => cmd_run(&args[2..]),
        "ignite" => cmd_ignite(&args[2..], &dotenv),
        "publish-web" => cmd_publish_web(&args[2..], &dotenv),
        "restore-guestbook" => cmd_restore_guestbook(&args[2..], &dotenv),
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
    eprintln!("usage: orbit <command> [args]   (see man/orbit.1)");
    eprintln!("  check <file.orb>");
    eprintln!("  compile <file.orb> [-o out.orbc]");
    eprintln!(
        "  run <file.orb> --input <file.txt> [--format ints|ascii] [--max-laps N] [--map-laps N]"
    );
    eprintln!("  ignite [--home ip:port] [--hops id@ip:port,...]");
    eprintln!("  publish-web [--html path] [--rfc path] [--man path]");
    eprintln!(
        "  inject <file.orb> --input <file.txt> [--format ints|ascii] [--ring id] [--map-laps N]"
    );
    eprintln!("  deploy-wave <version> [--secret key]");
    eprintln!("  hibernate [--via ip:port] [--secret key]");
    eprintln!("  wake [--via ip:port] [--home ip:port] [--secret key]");
    eprintln!("  reroute --hops <id@ip:port,...> [--via ip:port] [--ring id]");
    eprintln!("  abort [--ring id] [--via ip:port]");
    eprintln!("  status [--host ip:port]");
}

fn cmd_check(args: &[String]) {
    let Some(path) = args.first() else {
        eprintln!("usage: orbit check <file.orb>");
        process::exit(1);
    };
    let src = fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("orbit: cannot read {path}: {e}");
        process::exit(1);
    });
    match compile_source(&src) {
        Ok((img, rep)) => {
            println!("check ok: {path}");
            println!(
                "  @reg        {:>6} / {:>7} B",
                rep.reg_bytes,
                MemoryTier::Reg.max_bytes()
            );
            for slot in &rep.reg_slots {
                let end = slot.offset as usize + slot.total_bytes();
                let ty_str = if slot.is_array {
                    format!("[{}; {}]", slot.ty.name(), slot.len)
                } else {
                    slot.ty.name().to_string()
                };
                println!(
                    "              {:>2}..{:<2}  {:<12} {:<10} = {}",
                    slot.offset, end, slot.name, ty_str, slot.init
                );
            }
            println!(
                "  @regional   {:>6} / {:>7} B",
                rep.regional_bytes,
                MemoryTier::Regional.max_bytes()
            );
            println!(
                "  @ocean      {:>6} / {:>7} B",
                rep.ocean_bytes,
                MemoryTier::Ocean.max_bytes()
            );
            for ring in &rep.rings {
                let enc = ElemEncoding::from_scalar(ring.elem_ty);
                let per_stripe = max_elems_per_stripe(img.code.len(), enc);
                let est_stripes = ring.len.div_ceil(per_stripe);
                println!(
                    "              {} ring {}: [{}; {}] ({} B/elem wire, <= {} elems/stripe, <= {} stripes)",
                    ring.tier.name(),
                    ring.name,
                    ring.elem_ty.name(),
                    ring.len,
                    enc.byte_size(),
                    per_stripe,
                    est_stripes
                );
            }
            println!("  bytecode    {:>6} /     960 B (1 page)", img.code.len());
            println!("  stateless   verified (kill -9 safe)");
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
    let src = fs::read_to_string(path).expect("failed to read .orb source");
    match compile_source(&src) {
        Ok((img, _)) => {
            let bytes = img.to_bytes();
            let out_path = arg_val(args, "-o").unwrap_or_else(|| format!("{path}c"));
            fs::write(&out_path, &bytes).expect("failed to write .orbc");
            println!("compiled {path} -> {out_path} ({} B)", bytes.len());
        }
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    }
}

fn map_laps(args: &[String]) -> u8 {
    if !args.iter().any(|a| a == "--map-laps") {
        return 0;
    }
    arg_val(args, "--map-laps")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| {
            eprintln!("--map-laps requires an integer between 0 and 255");
            process::exit(1);
        })
}

fn cmd_run(args: &[String]) {
    let Some(orb_path) = args.first() else {
        eprintln!("usage: orbit run <file.orb> --input <file.txt> [--format ints|ascii]");
        process::exit(1);
    };
    let input_path = arg_val(args, "--input").expect("--input <file.txt> is required");
    let format = arg_val(args, "--format").unwrap_or_else(|| "ints".to_string());
    let max_laps: usize = arg_val(args, "--max-laps")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024);

    let src = fs::read_to_string(orb_path).expect("failed to read .orb file");
    let (img, rep) = match compile_source(&src) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let enc = ElemEncoding::from_scalar(rep.primary_elem_type());
    let raw_bytes = fs::read(&input_path).expect("failed to read input file");
    let elems: Vec<i64> = parse_input_elements(&raw_bytes, &format)
        .into_iter()
        .map(|v| enc.normalize(v))
        .collect();
    let chunk_cap = max_elems_per_stripe(img.code.len(), enc);
    let mut chunks: Vec<Vec<i64>> = if elems.is_empty() {
        vec![Vec::new()]
    } else {
        elems.chunks(chunk_cap).map(|c| c.to_vec()).collect()
    };

    let total_chunks = chunks.len();
    let maps = usize::from(map_laps(args));
    let mut private = vec![img.init_regs; if maps > 0 { total_chunks } else { 0 }];
    let mut regs = img.init_regs;
    let mut total_steps = 0usize;

    for lap in 1..=max_laps {
        for (idx, chunk) in chunks.iter_mut().enumerate() {
            if lap <= maps {
                regs = private[idx];
            }
            let outcome = execute_chunk_typed(&img.code, &mut regs, chunk, idx, total_chunks, enc);
            if lap <= maps {
                if outcome.committed_star.is_some()
                    || regs[0] >= 254
                    || outcome.steps == orbit_vm::MAX_STEPS
                {
                    eprintln!(
                        "orbit: mapper halted or attempted to commit at lap {lap}, chunk {idx}"
                    );
                    process::exit(1);
                }
                private[idx] = regs;
            }
            total_steps += outcome.steps;
            if let Some((day, val)) = outcome.committed_star {
                println!(
                    "run ok: day {day} = {val} (laps={lap}, chunks={total_chunks}, steps={total_steps})"
                );
                return;
            }
        }
        if regs[0] >= 254 {
            println!("halted without commit_star (laps={lap}, chunks={total_chunks}, steps={total_steps})");
            return;
        }
    }
    eprintln!("orbit: exceeded --max-laps {max_laps} without completion");
    process::exit(1);
}

fn cmd_ignite(args: &[String], dotenv: &DotEnv) {
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home ip:port");
    let route = parse_route_with_home(args, home, dotenv);
    let entry: Option<SocketAddrV4> = cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv)
        .map(|s| s.parse().expect("invalid --entry ip:port"));

    let now = now_ms();
    let hb = HeartbeatPayload {
        born_epoch_ms: now,
        ota_version: 1,
        ..HeartbeatPayload::default()
    };

    let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
    let hb_len = hb.encode(&mut stripe);

    // Launch two staggered heartbeat chambers (150 ms apart) using 2+4 Reed-Solomon:
    // survives losing 4 of 6 shards per lap (an entire hemisphere blackout + 1 extra shard)
    // and auto-replenishes if either chamber ever dies.
    let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind injector UDP socket");
    launch_rs_stripe(
        &sock,
        &route,
        entry,
        RING_HEARTBEAT,
        MemoryTier::Ocean,
        0,
        &stripe,
        hb_len,
        2,
        4,
        now,
    );
    std::thread::sleep(Duration::from_millis(150));
    launch_rs_stripe(
        &sock,
        &route,
        entry,
        RING_HEARTBEAT,
        MemoryTier::Ocean,
        CHAMBER_BIT,
        &stripe,
        hb_len,
        2,
        4,
        now_ms(),
    );

    println!(
        "ignited dual-chamber planetary heartbeat (Ring 0) across {} hops (2+4 Reed-Solomon)",
        route.len()
    );
}

fn compress_or_raw(path: &str) -> (Vec<u8>, u8) {
    let raw = fs::read(path).unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
    if path.ends_with(".br") && !raw.is_empty() {
        return (raw, WEB_ENC_BROTLI);
    }
    if path.ends_with(".gz") && raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        return (raw, WEB_ENC_GZIP);
    }
    if let Ok(out) = process::Command::new("zopfli")
        .args(["--gzip", "--i30", "-c", path])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() && out.stdout.len() < raw.len() {
            return (out.stdout, WEB_ENC_GZIP);
        }
    }
    if let Ok(out) = process::Command::new("gzip")
        .args(["-9", "-c", path])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() && out.stdout.len() < raw.len() {
            return (out.stdout, WEB_ENC_GZIP);
        }
    }
    (raw, WEB_ENC_RAW)
}

fn cmd_publish_web(args: &[String], dotenv: &DotEnv) {
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home");
    let route = parse_route_with_home(args, home, dotenv);
    let entry: Option<SocketAddrV4> = cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv)
        .map(|s| s.parse().expect("invalid --entry ip:port"));
    let html_path = arg_val(args, "--html").unwrap_or_else(|| "mission-control/index.html".into());
    let play_path = arg_val(args, "--play").unwrap_or_else(|| "mission-control/play.html".into());
    let rfc_path = arg_val(args, "--rfc").unwrap_or_else(|| "docs/RFC-0001.txt".into());
    let man_path = arg_val(args, "--man").unwrap_or_else(|| {
        if std::path::Path::new("man/orbit.1.txt").exists() {
            "man/orbit.1.txt".into()
        } else {
            "man/orbit.1".into()
        }
    });
    let web_only = args.iter().any(|a| a == "--web-only");
    let single_chamber = args.iter().any(|a| a == "--single-chamber");
    let index_only = args.iter().any(|a| a == "--index-only");
    let chambers: u32 = if single_chamber { 1 } else { 2 };

    let mut assets = vec![(ASSET_INDEX_HTML, html_path)];
    if !index_only {
        assets.push((ASSET_RFC, rfc_path));
        assets.push((ASSET_MAN, man_path));
        if std::path::Path::new(&play_path).exists() {
            assets.push((ASSET_PLAY_HTML, play_path));
        }
    }

    let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind publish-web UDP socket");
    let mut total_stripes = 0u32;
    let mut total_bytes = 0usize;

    // Launch 1 chamber (--single-chamber for low-egress cloud prod) or 2 staggered chambers
    // (Chamber A at t=0, Chamber B at t=150ms for local SIGKILL assassin demos).
    for chamber in 0..chambers {
        let chamber_bit = chamber << 15;
        for (asset_id, path) in &assets {
            let (bytes, encoding) = compress_or_raw(path);
            if chamber == 0 {
                total_bytes += bytes.len();
            }
            let chunks: Vec<&[u8]> = bytes.chunks(WEB_CHUNK_MAX_DATA).collect();
            let total_chunks = chunks.len() as u8;
            for (idx, slice) in chunks.iter().enumerate() {
                let mut chunk = WebAssetChunk {
                    asset_id: *asset_id,
                    chunk_idx: idx as u8,
                    total_chunks,
                    encoding,
                    data_len: slice.len() as u16,
                    total_len: bytes.len() as u32,
                    visitor_hits: 0,
                    data: [0u8; WEB_CHUNK_MAX_DATA],
                };
                chunk.data[..slice.len()].copy_from_slice(slice);

                let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
                let used_len = chunk.encode(&mut stripe).expect("encode web chunk");
                let stripe_id = chamber_bit | ((*asset_id as u32) << 8) | (idx as u32);
                launch_rs_stripe(
                    &sock,
                    &route,
                    entry,
                    RING_WEB_CONTENT,
                    MemoryTier::Ocean,
                    stripe_id,
                    &stripe,
                    used_len,
                    4,
                    1,
                    now_ms(),
                );
                if chamber == 0 {
                    total_stripes += 1;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        if !web_only {
            let mut gb = GuestbookStripe::default();
            if let Some(seed) =
                GuestbookEntry::sanitized(now_ms(), 0, b"orbit", b"first byte around the earth")
            {
                gb.push(seed);
            }
            let mut gb_stripe = [0u8; DEFAULT_STRIPE_LEN];
            let gb_len = gb.encode(&mut gb_stripe).expect("encode guestbook");
            launch_rs_stripe(
                &sock,
                &route,
                entry,
                RING_GUESTBOOK,
                MemoryTier::Ocean,
                chamber_bit,
                &gb_stripe,
                gb_len,
                2,
                2,
                now_ms(),
            );
        }
        if chamber + 1 < chambers {
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    let mode = if single_chamber {
        "single-chamber"
    } else {
        "dual-chamber"
    };
    if web_only {
        println!(
            "published {mode} web assets onto Ring 2 ({total_bytes} B across {total_stripes}x{chambers} RS stripes; Ring 3 untouched)"
        );
    } else {
        println!(
            "published {mode} web assets onto Ring 2 ({total_bytes} B across {total_stripes}x{chambers} RS stripes) and guestbook onto Ring 3 (2+4 RS)"
        );
    }
}

fn cmd_restore_guestbook(args: &[String], dotenv: &DotEnv) {
    let entries_path = arg_val(args, "--entries")
        .expect("--entries <tsv-file> (ts_ms\\tlap\\tname\\tmsg) is required");
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home");
    let route = parse_route_with_home(args, home, dotenv);
    let entry: Option<SocketAddrV4> = cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv)
        .map(|s| s.parse().expect("invalid --entry ip:port"));

    let raw = fs::read_to_string(&entries_path).expect("failed to read entries TSV");
    let mut gb = GuestbookStripe::default();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        if parts.len() != 4 {
            panic!("bad TSV line (expected ts_ms\\tlap\\tname\\tmsg): {line}");
        }
        let ts_ms: u64 = parts[0].parse().expect("invalid ts_ms");
        let lap: u64 = parts[1].parse().expect("invalid lap");
        let e = GuestbookEntry::sanitized(ts_ms, lap, parts[2].as_bytes(), parts[3].as_bytes())
            .expect("invalid guestbook entry");
        gb.push(e);
    }
    let mut gb_stripe = [0u8; DEFAULT_STRIPE_LEN];
    let gb_len = gb.encode(&mut gb_stripe).expect("encode guestbook");
    let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind UDP socket");
    for chamber in 0..2u32 {
        launch_rs_stripe(
            &sock,
            &route,
            entry,
            RING_GUESTBOOK,
            MemoryTier::Ocean,
            chamber << 15,
            &gb_stripe,
            gb_len,
            2,
            2,
            now_ms(),
        );
        if chamber == 0 {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    println!(
        "restored dual-chamber 2+2 RS Ring 3 guestbook with {} entries",
        gb.count
    );
}

fn cmd_inject(args: &[String], dotenv: &DotEnv) {
    let Some(orb_path) = args.first() else {
        eprintln!("usage: orbit inject <file.orb> --input <file.txt> [--format ints|ascii]");
        process::exit(1);
    };
    let input_path = arg_val(args, "--input").expect("--input <file.txt> is required");
    let format = arg_val(args, "--format").unwrap_or_else(|| "ints".to_string());
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_WORKSPACE_BASE);
    let route = parse_route_with_home(args, home, dotenv);
    let entry: Option<SocketAddrV4> = cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv)
        .map(|s| s.parse().expect("invalid --entry ip:port"));

    let src = fs::read_to_string(orb_path).expect("failed to read .orb file");
    let (img, rep) = match compile_source(&src) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let enc = ElemEncoding::from_scalar(rep.primary_elem_type());
    let raw_bytes = fs::read(&input_path).expect("failed to read input file");
    let elems = parse_input_elements(&raw_bytes, &format);

    let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind injector UDP socket");
    let chunk_cap = max_elems_per_stripe(img.code.len(), enc);
    let chunks: Vec<&[i64]> = if elems.is_empty() {
        vec![&[]]
    } else {
        elems.chunks(chunk_cap).collect()
    };

    let maps = map_laps(args);
    let total_chunks = chunks.len() as u16;
    let now = now_ms();
    // Program instance id: the ALU only chains registers between chunks of the same instance.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let prog = (((nanos ^ (nanos >> 32)) as u32) ^ process::id().rotate_left(16)).max(1);
    for (idx, chunk) in chunks.iter().enumerate() {
        let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
        let used_len = pack_workspace_stripe_typed(
            &mut stripe,
            idx as u16,
            total_chunks,
            &img.init_regs,
            &img.code,
            chunk,
            None,
            prog,
            enc,
        );
        stripe[8] = maps; // high byte of workspace flags
        if trace::enabled() {
            let elems: Vec<String> = chunk
                .iter()
                .map(|v| enc.normalize(*v).to_string())
                .collect();
            let regs: String = img.init_regs.iter().map(|b| format!("{b:02x}")).collect();
            trace::emit(
                &sock,
                &format!(
                    r#"{{"tr":"inject","ring":{ring_id},"stripe":{idx},"chunk":{idx},"total_chunks":{total_chunks},"code_len":{},"regs":"{regs}","elems":[{}],"t":{}}}"#,
                    img.code.len(),
                    elems.join(","),
                    trace::now_us()
                ),
            );
        }
        launch_rs_stripe(
            &sock,
            &route,
            entry,
            ring_id,
            MemoryTier::Ocean,
            idx as u32,
            &stripe,
            used_len,
            3,
            3,
            now,
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    println!(
        "injected {orb_path} ({} B bytecode, {} {format} items [{}, {} B/elem] across {total_chunks} RS stripes) into Ring {ring_id} (@reg {} B)",
        img.code.len(),
        elems.len(),
        enc.name(),
        enc.byte_size(),
        rep.reg_bytes
    );
}

fn cmd_deploy_wave(args: &[String], dotenv: &DotEnv) {
    let version: u8 = args.first().and_then(|s| s.parse().ok()).unwrap_or(2);
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home");
    let secret = cfg(
        args,
        "--secret",
        "ORBIT_SECRET",
        dotenv,
        "orbit-day0-dev-secret",
    );
    let route = parse_route_with_home(args, home, dotenv);
    let via_override: Option<SocketAddrV4> = cfg_opt(args, "--via", "ORBIT_VIA", dotenv)
        .map(|s| s.parse().expect("invalid --via ip:port"));
    let entry_override: Option<SocketAddrV4> = cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv)
        .map(|s| s.parse().expect("invalid --entry ip:port"));

    let target = arg_val(args, "--target");
    let mut tag_opt = arg_val(args, "--tag");
    let sha_opt = arg_val(args, "--sha256");
    let store_path_opt = arg_val(args, "--store-path");

    let (flags, direct_to_alu, config_bytes) = if let Some(ref sp) = store_path_opt {
        let (hash_bytes, host) = parse_nix_store_path(sp).unwrap_or_else(|| {
            eprintln!("invalid --store-path '{sp}' (expected /nix/store/<32-char>-nixos-system-<host>-orbit)");
            process::exit(1);
        });
        let direct = host == "iowa";
        tag_opt = Some(host);
        (OTA_FLAG_NIX_SWITCH, direct, hash_bytes)
    } else {
        let (f, d) = match target.as_deref() {
            None => (0u8, false),
            Some("reflector") => (OTA_FLAG_EXEC_REFLECTOR, false),
            Some("alu") => (OTA_FLAG_EXEC_ALU, true),
            Some("server") => (OTA_FLAG_EXEC_SERVER, true),
            Some(other) => {
                eprintln!(
                    "invalid --target '{other}' (expected reflector, alu, server, or --store-path)"
                );
                process::exit(1);
            }
        };
        let cfg_b = if f != 0 {
            let hex = sha_opt.expect("--sha256 <64-hex> is required with --target");
            parse_hex_sha256(&hex).expect("invalid --sha256 (expected 64 hex chars)")
        } else {
            [0u8; 32]
        };
        (f, d, cfg_b)
    };

    let now = now_ms();
    let mut wave = OtaWavePayload {
        target_version: version,
        flags,
        nonce: now,
        applied_mask: 0,
        config_bytes,
        tag: [0u8; 16],
        mac: [0u8; 32],
    };
    if let Some(ref tag) = tag_opt {
        wave.set_tag(tag);
        if wave.tag_str().is_none() {
            eprintln!("invalid --tag '{tag}' (must be <=16 ASCII [a-zA-Z0-9._-])");
            process::exit(1);
        }
    } else if flags != 0 {
        eprintln!("--tag <release-tag> is required with --target");
        process::exit(1);
    }
    wave.sign(secret.as_bytes());

    let mut pkt = OrbitPacket {
        ring_id: RING_HEARTBEAT,
        kind: PacketKind::OtaWave,
        tier: MemoryTier::Ocean,
        lap_start_ms: now,
        ..OrbitPacket::default()
    };
    pkt.set_route(&route);
    pkt.payload_len = wave.encode(&mut pkt.payload) as u16;

    let mut tx_buf = [0u8; 2048];
    let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind OTA UDP socket");
    if direct_to_alu {
        if let Some(len) = pkt.encode(&mut tx_buf) {
            let dst = entry_override.unwrap_or(home);
            let _ = sock.send_to(&tx_buf[..len], dst);
        }
        println!(
            "sent signed atomic OTA wave v{version} (target={}, tag={}) directly to ALU {}",
            target.as_deref().unwrap_or("alu"),
            tag_opt.as_deref().unwrap_or("-"),
            entry_override.unwrap_or(home),
        );
    } else if let Some(next_hop) = pkt.advance_hop() {
        if let Some(len) = pkt.encode(&mut tx_buf) {
            let dst = via_override
                .unwrap_or_else(|| SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port));
            let _ = sock.send_to(&tx_buf[..len], dst);
        }
        println!(
            "launched golden wave OTA v{version} (target={}, tag={}) around {} reflectors (HMAC-SHA256, zero SSH)",
            target.as_deref().unwrap_or("dry-run"),
            tag_opt.as_deref().unwrap_or("-"),
            route.len().saturating_sub(1)
        );
    }
}

fn cmd_hibernate(args: &[String], dotenv: &DotEnv) {
    let via: SocketAddrV4 = arg_val(args, "--via")
        .or_else(|| cfg_opt(args, "--entry", "ORBIT_ENTRY", dotenv))
        .unwrap_or_else(|| cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000"))
        .parse()
        .expect("invalid --via/--entry/--home");
    let secret = cfg(
        args,
        "--secret",
        "ORBIT_SECRET",
        dotenv,
        "orbit-day0-dev-secret",
    );
    let cloud_route: Vec<RouteHop> = match cfg_opt(args, "--hops", "ORBIT_HOPS", dotenv) {
        Some(spec) => parse_explicit_hops(&spec)
            .into_iter()
            .filter(|h| h.region_id != 0)
            .collect(),
        None => default_cloud_only_route(),
    };
    send_signed_control(
        via,
        ControlAction::SpliceRoute,
        RING_HEARTBEAT,
        &cloud_route,
        &secret,
    );
    println!(
        "armed hibernation at {via}: splicing Home out -> {}-node cloud orbit",
        cloud_route.len()
    );
}

fn cmd_wake(args: &[String], dotenv: &DotEnv) {
    let via: SocketAddrV4 = cfg(args, "--via", "ORBIT_VIA", dotenv, "127.0.0.1:9101")
        .parse()
        .expect("invalid --via reflector");
    let home: SocketAddrV4 = cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000")
        .parse()
        .expect("invalid --home");
    let secret = cfg(
        args,
        "--secret",
        "ORBIT_SECRET",
        dotenv,
        "orbit-day0-dev-secret",
    );
    let full_route = parse_route_with_home(args, home, dotenv);
    send_signed_control(
        via,
        ControlAction::SpliceRoute,
        RING_HEARTBEAT,
        &full_route,
        &secret,
    );
    println!("sent wake splice via {via}: rejoining Home ({home}) into live Ring 0");
}

fn cmd_reroute(args: &[String], dotenv: &DotEnv) {
    let via: SocketAddrV4 = arg_val(args, "--via")
        .unwrap_or_else(|| cfg(args, "--home", "ORBIT_HOME", dotenv, "127.0.0.1:9000"))
        .parse()
        .expect("invalid --via");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_HEARTBEAT);
    let secret = cfg(
        args,
        "--secret",
        "ORBIT_SECRET",
        dotenv,
        "orbit-day0-dev-secret",
    );
    let spec = arg_val(args, "--hops").expect("--hops <id@ip:port,...> is required");
    let new_route = parse_explicit_hops(&spec);
    if new_route.len() < 2 {
        eprintln!("error: reroute requires at least 2 hops");
        process::exit(1);
    }
    send_signed_control(
        via,
        ControlAction::SpliceRoute,
        ring_id,
        &new_route,
        &secret,
    );
    println!(
        "armed live reroute via {via} on Ring {ring_id} -> {} hops",
        new_route.len()
    );
}

fn cmd_abort(args: &[String], dotenv: &DotEnv) {
    let via: SocketAddrV4 = cfg(args, "--via", "ORBIT_VIA", dotenv, "127.0.0.1:9101")
        .parse()
        .expect("invalid --via reflector");
    let ring_id: u16 = arg_val(args, "--ring")
        .and_then(|s| s.parse().ok())
        .unwrap_or(RING_WORKSPACE_BASE);
    if ring_id == RING_HEARTBEAT {
        eprintln!("refusing to abort Ring 0 (permanent heartbeat)");
        process::exit(1);
    }
    let secret = cfg(
        args,
        "--secret",
        "ORBIT_SECRET",
        dotenv,
        "orbit-day0-dev-secret",
    );
    send_signed_control(via, ControlAction::AbortRing, ring_id, &[], &secret);
    println!("aborted workspace Ring {ring_id} via {via} (Ring 0 heartbeat untouched)");
}

fn cmd_status(args: &[String], dotenv: &DotEnv) {
    let host = cfg(
        args,
        "--host",
        "ORBIT_CONTROL_HOST",
        dotenv,
        "127.0.0.1:8080",
    );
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

    println!("orbit status ({host})");
    println!(
        "  heartbeat   alive={} (mode={}, viewers={})",
        json_field(body, "\"alive\":"),
        json_field(body, "\"orbitMode\":"),
        json_field(body, "\"viewers\":")
    );
    println!(
        "  orbit       lap {}, rtt {} ms, photon duty {}%",
        json_field(body, "\"lap\":"),
        json_field(body, "\"rttMs\":"),
        json_field(body, "\"photonDutyPct\":")
    );
    println!(
        "  resilience  {} RS heals, {} SIGKILL survived",
        json_field(body, "\"eccHeals\":"),
        json_field(body, "\"killsSurvived\":")
    );
    println!(
        "  archive     {} star(s) committed (day 1 = {})",
        json_field(body, "\"stars\":"),
        json_field(body, "\"starDay1\":")
    );
}

fn parse_input_elements(raw_bytes: &[u8], format: &str) -> Vec<i64> {
    match format {
        "ascii" => raw_bytes.iter().map(|&b| b as i64).collect(),
        _ => String::from_utf8_lossy(raw_bytes)
            .split_whitespace()
            .filter_map(|tok| tok.parse::<i64>().ok())
            .collect(),
    }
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
    hops[..hc].copy_from_slice(&route[..hc]);

    let mut ctrl = ControlPayload {
        action,
        target_ring_id,
        hop_count: hc as u8,
        nonce: now_ms(),
        hops,
        mac: [0u8; 32],
    };
    ctrl.sign(secret.as_bytes());

    let mut pkt = OrbitPacket {
        ring_id: target_ring_id,
        kind: PacketKind::Control,
        tier: MemoryTier::Ocean,
        ..OrbitPacket::default()
    };
    pkt.payload_len = ctrl.encode(&mut pkt.payload) as u16;

    let mut tx_buf = [0u8; 2048];
    if let Some(len) = pkt.encode(&mut tx_buf) {
        let sock = UdpSocket::bind("0.0.0.0:0").expect("failed to bind control UDP socket");
        let _ = sock.send_to(&tx_buf[..len], via);
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_rs_stripe(
    sock: &UdpSocket,
    route: &[RouteHop],
    entry: Option<SocketAddrV4>,
    ring_id: u16,
    tier: MemoryTier,
    stripe_id: u32,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    used_len: usize,
    k: usize,
    m: usize,
    now: u64,
) {
    let k = k.clamp(1, MAX_RS_DATA_SHARDS);
    let m = m.min(MAX_RS_PARITY_SHARDS).min(DEFAULT_TOTAL_SHARDS - k);
    let total = k + m;
    let shard_len = used_len.div_ceil(k).clamp(1, MAX_RS_SHARD_LEN);

    let mut padded = [0u8; MAX_RS_SHARD_LEN * MAX_RS_DATA_SHARDS];
    padded[..DEFAULT_STRIPE_LEN].copy_from_slice(stripe_buf);

    let mut p = [[0u8; MAX_RS_SHARD_LEN]; MAX_RS_PARITY_SHARDS];
    let d_slices: [&[u8]; MAX_RS_DATA_SHARDS] = [
        &padded[0..shard_len],
        &padded[shard_len..2 * shard_len],
        &padded[2 * shard_len..3 * shard_len],
        &padded[3 * shard_len..4 * shard_len],
    ];
    let [p0, p1, p2, p3] = &mut p;
    let mut p_slices: [&mut [u8]; MAX_RS_PARITY_SHARDS] = [
        &mut p0[..shard_len],
        &mut p1[..shard_len],
        &mut p2[..shard_len],
        &mut p3[..shard_len],
    ];
    if m > 0 {
        encode_stripe(&d_slices[..k], &mut p_slices[..m]).expect("RS encode failed");
    }

    let mut tx_buf = [0u8; 2048];
    for shard_i in 0..total {
        let mut pkt = OrbitPacket {
            ring_id,
            tier,
            kind: if shard_i < k {
                if ring_id == RING_HEARTBEAT {
                    PacketKind::Heartbeat
                } else {
                    PacketKind::DataShard
                }
            } else {
                PacketKind::ParityShard
            },
            stripe_id,
            shard_idx: shard_i as u8,
            data_shards: k as u8,
            parity_shards: m as u8,
            lap_start_ms: now,
            payload_len: shard_len as u16,
            ..OrbitPacket::default()
        };

        let src = if shard_i < k {
            d_slices[shard_i]
        } else {
            &p[shard_i - k][..shard_len]
        };
        pkt.payload[..shard_len].copy_from_slice(src);
        pkt.set_route(route);

        if let Some(entry_dst) = entry {
            // Launch into a firewalled external entry point (e.g. Iowa ALU) carrying private VPC hops.
            if let Some(len) = pkt.encode(&mut tx_buf) {
                let _ = sock.send_to(&tx_buf[..len], entry_dst);
            }
        } else {
            // Interleave odd shards Westbound for dual-ring fault tolerance.
            if shard_i % 2 == 1 && pkt.hop_count > 2 {
                pkt.route_dir = 1;
                let hc = pkt.hop_count as usize;
                pkt.hops[1..hc].reverse();
            }

            if let Some(next_hop) = pkt.advance_hop() {
                if trace::enabled() {
                    trace::emit(
                        sock,
                        &format!(
                            r#"{{"tr":"tx","node":0,"src":"cli","ring":{},"stripe":{},"shard":{},"lap":{},"kind":{},"dir":{},"echo":false,"ep":{},"to":{},"plen":{},"t":{}}}"#,
                            pkt.ring_id,
                            pkt.stripe_id,
                            pkt.shard_idx,
                            pkt.lap,
                            pkt.kind as u8,
                            pkt.route_dir,
                            pkt.epoch,
                            next_hop.region_id,
                            pkt.payload_len,
                            trace::now_us()
                        ),
                    );
                }
                if let Some(len) = pkt.encode(&mut tx_buf) {
                    let dst = SocketAddrV4::new(Ipv4Addr::from(next_hop.ipv4), next_hop.port);
                    let _ = sock.send_to(&tx_buf[..len], dst);
                }
            }
        }
    }
}

fn load_dotenv() -> DotEnv {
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

fn cfg(args: &[String], flag: &str, env_key: &str, dotenv: &DotEnv, default: &str) -> String {
    cfg_opt(args, flag, env_key, dotenv).unwrap_or_else(|| default.to_string())
}

fn cfg_opt(args: &[String], flag: &str, env_key: &str, dotenv: &DotEnv) -> Option<String> {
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
            let inferred = if trimmed.ends_with(":9000") {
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
            (inferred, trimmed)
        };
        if let Ok(addr) = addr_str.parse::<SocketAddrV4>() {
            hops.push(RouteHop::new(addr.ip().octets(), addr.port(), rid));
        }
    }
    hops
}

fn parse_route_with_home(args: &[String], home: SocketAddrV4, dotenv: &DotEnv) -> Vec<RouteHop> {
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

fn json_field<'a>(body: &'a str, key: &str) -> &'a str {
    let Some(idx) = body.find(key) else {
        return "?";
    };
    let rest = body[idx + key.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        quoted.split('"').next().unwrap_or("?")
    } else {
        rest.split([',', '}']).next().unwrap_or("?").trim()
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
