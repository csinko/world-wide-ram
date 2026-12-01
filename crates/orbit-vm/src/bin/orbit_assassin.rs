//! Statelessness proof supervisor (`orbit-assassin`).
//!
//! Spawns `orbit-alu`, sends `SIGKILL` every `N` seconds, and immediately
//! respawns a fresh process. Any hidden local memory would corrupt the live
//! puzzle; surviving proves all state lives strictly in transit.
//!
//! Home's UDP socket is bound here once and handed to every ALU as its stdin
//! (`--socket-from-stdin`, the inetd / systemd `StandardInput=socket` convention), so
//! packets that arrive during the respawn wait in the kernel queue instead of being
//! dropped at a closed port. The assassin never reads from it. `--no-socket-handoff`
//! restores the old behavior (each ALU binds its own socket).

use std::env;
use std::net::{SocketAddrV4, UdpSocket};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

fn main() {
    let args: Vec<String> = env::args().collect();
    let interval_secs: u64 = arg_val(&args, "--interval")
        .or_else(|| env::var("ORBIT_KILL_SECS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let alu_bin = arg_val(&args, "--bin").unwrap_or_else(|| "orbit-alu".to_string());
    let bind = arg_val(&args, "--bind")
        .or_else(|| env::var("ORBIT_BIND").ok())
        .unwrap_or_else(|| "127.0.0.1:9000".to_string());
    let tel = arg_val(&args, "--telemetry")
        .or_else(|| env::var("ORBIT_TELEMETRY").ok())
        .unwrap_or_else(|| "127.0.0.1:9900".to_string());

    let handoff = !args.iter().any(|a| a == "--no-socket-handoff");
    let home = handoff.then(|| UdpSocket::bind(&bind).expect("failed to bind Home UDP socket"));
    let sock = UdpSocket::bind("127.0.0.1:0").expect("failed to bind telemetry socket");
    let tel_addr: Option<SocketAddrV4> = tel.parse().ok();

    eprintln!("[orbit-assassin] armed: SIGKILL {alu_bin} every {interval_secs}s");

    let mut kills: u64 = 0;
    loop {
        let mut cmd = Command::new(&alu_bin);
        cmd.args(["--bind", &bind, "--telemetry", &tel]);
        if let Some(ref home) = home {
            let fd = std::os::fd::OwnedFd::from(home.try_clone().expect("dup Home socket"));
            cmd.arg("--socket-from-stdin").stdin(Stdio::from(fd));
        }
        let mut child = cmd.spawn().expect("failed to spawn orbit-alu");
        let pid = child.id();

        thread::sleep(Duration::from_secs(interval_secs));

        let _ = child.kill();
        let _ = child.wait();
        kills += 1;

        eprintln!("[orbit-assassin] SIGKILL #{kills} -> pid={pid}; respawning blank CPU");
        if let Some(addr) = tel_addr {
            let msg = format!(
                r#"{{"event":"alu_killed","kill_num":{kills},"pid":{pid},"ts":{}}}"#,
                now_ms()
            );
            let _ = sock.send_to(msg.as_bytes(), addr);
        }
    }
}
