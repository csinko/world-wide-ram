//! Local 4-Continent Digital Twin (`orbit-sim`).
//!
//! Spawns three local `orbit-reflector` processes simulating transoceanic cable delays:
//!   - Frankfurt (region 1, 127.0.0.1:9101,  85 ms)
//!   - Tokyo     (region 2, 127.0.0.1:9102, 120 ms)
//!   - Sydney    (region 3, 127.0.0.1:9103, 110 ms)

use std::env;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct ChildGuard(Vec<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn find_reflector_bin() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("orbit-reflector");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("orbit-reflector")
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let dual = args.iter().any(|a| a == "--dual-provider");
    let target = arg_val(&args, "--blackout-target").unwrap_or_else(|| "home".into());
    if !matches!(target.as_str(), "home" | "primary" | "secondary" | "all")
        || (target == "secondary" && !dual)
    {
        panic!("--blackout-target requires home, primary, secondary (with --dual-provider) or all");
    }
    let blackout = arg_val(&args, "--blackout-ms").map(|ms| {
        let duration: u64 = ms.parse().expect("invalid --blackout-ms");
        assert!(duration > 0);
        let offset: u64 = arg_val(&args, "--blackout-at-ms")
            .unwrap_or_else(|| "5000".into())
            .parse()
            .expect("invalid --blackout-at-ms");
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + offset;
        eprintln!("[orbit-sim] {target} blackout at {start} UTC ms for {duration} ms");
        (start, start + duration)
    });
    let loss_bps: u32 = arg_val(&args, "--loss-bps")
        .or_else(|| env::var("ORBIT_LOSS_BPS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(if blackout.is_some() { 0 } else { 150 });
    let west_offset_ms: u64 = arg_val(&args, "--west-offset-ms")
        .or_else(|| env::var("ORBIT_SIM_WEST_OFFSET_MS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    let jitter_ms: u64 = arg_val(&args, "--jitter-ms")
        .or_else(|| env::var("ORBIT_SIM_JITTER_MS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(if blackout.is_some() { 0 } else { 1 });
    let telemetry = arg_val(&args, "--telemetry")
        .or_else(|| env::var("ORBIT_TELEMETRY").ok())
        .unwrap_or_else(|| "127.0.0.1:9900".to_string());
    let ota_secret = arg_val(&args, "--ota-secret")
        .or_else(|| env::var("ORBIT_SECRET").ok())
        .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());

    let reflector_bin = find_reflector_bin();
    let mut topology = vec![
        ("frankfurt", "1", "127.0.0.1:9101", "85"),
        ("tokyo", "2", "127.0.0.1:9102", "120"),
        ("sydney", "3", "127.0.0.1:9103", "110"),
    ];

    if dual {
        topology.extend([
            ("frankfurt-b", "1", "127.0.0.1:9201", "85"),
            ("tokyo-b", "2", "127.0.0.1:9202", "120"),
            ("sydney-b", "3", "127.0.0.1:9203", "110"),
        ]);
        eprintln!("[orbit-sim] secondary path 9201 -> 9202 -> 9203");
    }
    let mut guard = ChildGuard(Vec::with_capacity(topology.len()));
    for (name, id, bind, delay_ms) in topology {
        let mut cmd = Command::new(&reflector_bin);
        if let Some((start, end)) = blackout {
            let provider = if name.ends_with("-b") {
                "secondary"
            } else {
                "primary"
            };
            if target == "home" || target == "all" || target == provider {
                cmd.arg("--sim-blackout")
                    .arg(format!("{target},{start},{end}"));
            }
        }
        let child = cmd
            .args([
                "--bind",
                bind,
                "--region",
                name,
                "--region-id",
                id,
                "--sim-delay-ms",
                delay_ms,
                "--sim-west-offset-ms",
                &west_offset_ms.to_string(),
                "--sim-jitter-ms",
                &jitter_ms.to_string(),
                "--sim-loss-bps",
                &loss_bps.to_string(),
                "--telemetry",
                &telemetry,
                "--ota-secret",
                &ota_secret,
            ])
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn orbit-reflector ({name}): {e}"));
        guard.0.push(child);
    }

    eprintln!(
        "[orbit-sim] digital twin online: Frankfurt(9101) -> Tokyo(9102) -> Sydney(9103) | loss={:.2}% west_asym=+{}ms/hop jitter={}ms",
        loss_bps as f64 / 100.0,
        west_offset_ms,
        jitter_ms
    );

    loop {
        thread::sleep(Duration::from_secs(60));
    }
}
