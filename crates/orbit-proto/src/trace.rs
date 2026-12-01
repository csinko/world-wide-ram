//! Opt-in ground-truth packet tracing (`ORBIT_TRACE=ip:port`).
//!
//! Off by default: when `ORBIT_TRACE` is unset or unparsable every call here
//! is a cheap `None` check and nothing is formatted or sent. When set, the
//! reflector, ALU and CLI send one small JSON datagram per packet event
//! (`{"tr":...}`) to that address so a collector can replay the run.

use std::net::{SocketAddrV4, UdpSocket};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static ADDR: OnceLock<Option<SocketAddrV4>> = OnceLock::new();

/// Trace sink from `ORBIT_TRACE`, resolved once per process.
pub fn addr() -> Option<SocketAddrV4> {
    *ADDR.get_or_init(|| {
        std::env::var("ORBIT_TRACE")
            .ok()
            .and_then(|s| s.parse().ok())
    })
}

pub fn enabled() -> bool {
    addr().is_some()
}

/// Wall-clock microseconds since the Unix epoch (shared time base across processes).
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Send one trace record. Callers should guard formatting with `enabled()`.
pub fn emit(sock: &UdpSocket, json: &str) {
    if let Some(a) = addr() {
        let _ = sock.send_to(json.as_bytes(), a);
    }
}
