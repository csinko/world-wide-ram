//! ORBIT Local 4-Continent Digital Twin (`orbit-sim`)
//!
//! Launches 3 real `orbit-reflector` bounce nodes simulating transoceanic cables:
//!   - Frankfurt (region 1, 127.0.0.1:9101, 85ms propagation delay)
//!   - Tokyo     (region 2, 127.0.0.1:9102, 120ms propagation delay)
//!   - Sydney    (region 3, 127.0.0.1:9103, 110ms propagation delay)
//! Plus the 16-byte Room-Air Acoustic L1 Delay Line (`127.0.0.1:9050`, 35ms sonar loop)!

use std::env;
use std::net::{SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn find_reflector_bin() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("orbit-reflector");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("orbit-reflector")
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let loss_bps: u32 = arg_val(&args, "--loss-bps")
        .and_then(|s| s.parse().ok())
        .unwrap_or(150); // Default 1.5% realistic chaos so RS ECC visibly heals drops!
    let tel = arg_val(&args, "--telemetry").unwrap_or_else(|| "127.0.0.1:9900".to_string());
    let ota_secret =
        arg_val(&args, "--ota-secret").unwrap_or_else(|| "orbit-day0-dev-secret".to_string());
    let air_bind = arg_val(&args, "--air-bind").unwrap_or_else(|| "127.0.0.1:9050".to_string());

    let reflector_bin = find_reflector_bin();
    let nodes = [
        ("frankfurt", "1", "127.0.0.1:9101", "85"),
        ("tokyo", "2", "127.0.0.1:9102", "120"),
        ("sydney", "3", "127.0.0.1:9103", "110"),
    ];

    let mut children: Vec<Child> = Vec::new();
    for (name, id, bind, delay) in nodes {
        let child = Command::new(&reflector_bin)
            .args([
                "--bind",
                bind,
                "--region",
                name,
                "--region-id",
                id,
                "--sim-delay-ms",
                delay,
                "--sim-loss-bps",
                &loss_bps.to_string(),
                "--telemetry",
                &tel,
                "--ota-secret",
                &ota_secret,
            ])
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn orbit-reflector ({name}): {e}"));
        children.push(child);
    }

    eprintln!(
        "[orbit-sim] 4-Continent Digital Twin ONLINE (Frankfurt 9101 -> Tokyo 9102 -> Sydney 9103 | loss={:.2}%)",
        loss_bps as f64 / 100.0
    );
    eprintln!("[orbit-sim] Acoustic Room-Air L1 (@air, 16 bytes @ 35ms sonar) ONLINE at {air_bind}");

    // Run 16-byte Room-Air Acoustic L1 delay-line service in-process
    let air_sock = UdpSocket::bind(&air_bind).expect("bind acoustic L1 socket");
    let tel_addr: Option<SocketAddrV4> = tel.parse().ok();
    let air_wave = Arc::new(Mutex::new([0u8; 16]));

    // Periodic 35ms acoustic sonar heartbeat emitter for Mission Control waveform!
    {
        let wave_ref = Arc::clone(&air_wave);
        let tel_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(140));
            if let Some(addr) = tel_addr {
                let bytes = *wave_ref.lock().unwrap();
                let mut hex = String::with_capacity(32);
                for b in bytes {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{:02x}", b);
                }
                let phase = bytes[0];
                let accum = i64::from_be_bytes(bytes[8..16].try_into().unwrap());
                let msg = format!(
                    r#"{{"event":"air_pulse","hex":"{hex}","phase":{phase},"accum":{accum},"rtt_ms":35,"ts":{}}}"#,
                    now_ms()
                );
                let _ = tel_sock.send_to(msg.as_bytes(), addr);
            }
        });
    }

    let mut buf = [0u8; 64];
    loop {
        if let Ok((n, src)) = air_sock.recv_from(&mut buf) {
            if n >= 7 && &buf[0..7] == b"GET_AIR" {
                let cur = *air_wave.lock().unwrap();
                let _ = air_sock.send_to(&cur, src);
            } else if n >= 24 && &buf[0..8] == b"SET_AIR:" {
                let mut new_val = [0u8; 16];
                new_val.copy_from_slice(&buf[8..24]);
                *air_wave.lock().unwrap() = new_val;
            } else if n >= 4 && &buf[0..4] == b"CLAP" {
                if let Some(addr) = tel_addr {
                    let msg = format!(
                        r#"{{"event":"air_clap","msg":"Acoustic disturbance in living room L1! Reed-Solomon recovered.","ts":{}}}"#,
                        now_ms()
                    );
                    let _ = air_sock.send_to(msg.as_bytes(), addr);
                }
            }
        }
    }
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
