//! ORBIT `kill -9` Proof-of-Statelessness Supervisor (`orbit-assassin`)
//!
//! Spawns `orbit-alu` and ruthlessly sends SIGKILL (`kill -9`) every N seconds,
//! immediately respawning a blank process. Proves ZERO puzzle state lives locally!

use std::env;
use std::net::{SocketAddrV4, UdpSocket};
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind assassin telemetry socket");
    let tel_addr: Option<SocketAddrV4> = tel.parse().ok();

    let mut kills: u64 = 0;
    eprintln!(
        "[orbit-assassin] ARMED — will `kill -9` {alu_bin} every {interval_secs}s to prove zero local RAM!"
    );

    loop {
        let mut child = Command::new(&alu_bin)
            .args(["--bind", &bind, "--telemetry", &tel])
            .spawn()
            .expect("failed to spawn orbit-alu");
        let pid = child.id();

        thread::sleep(Duration::from_secs(interval_secs));

        let _ = child.kill();
        let _ = child.wait();
        kills += 1;
        eprintln!("[orbit-assassin] SIGKILL #{kills} delivered to orbit-alu (pid={pid}) — respawning blank CPU!");
        if let Some(addr) = tel_addr {
            let msg = format!(
                r#"{{"event":"alu_killed","kill_num":{kills},"pid":{pid},"ts":{}}}"#,
                now_ms()
            );
            let _ = sock.send_to(msg.as_bytes(), addr);
        }
    }
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}
