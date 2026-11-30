//! ORBIT Local 4-Continent Digital Twin (`orbit-sim`)
//!
//! Launches 3 real `orbit-reflector` bounce nodes simulating transoceanic cables:
//!   - Frankfurt (region 1, 127.0.0.1:9101, 85ms propagation delay)
//!   - Tokyo     (region 2, 127.0.0.1:9102, 120ms propagation delay)
//!   - Sydney    (region 3, 127.0.0.1:9103, 110ms propagation delay)

use std::env;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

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
        .or_else(|| env::var("ORBIT_LOSS_BPS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(150);
    let tel = arg_val(&args, "--telemetry")
        .or_else(|| env::var("ORBIT_TELEMETRY").ok())
        .unwrap_or_else(|| "127.0.0.1:9900".to_string());
    let ota_secret = arg_val(&args, "--ota-secret")
        .or_else(|| env::var("ORBIT_SECRET").ok())
        .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());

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

    loop {
        thread::sleep(Duration::from_secs(60));
        let _ = &children;
    }
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
