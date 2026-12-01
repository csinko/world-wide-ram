//! Zero-dependency atomic self-updater for `orbit-alu` and `orbit-reflector`.
//!
//! Triggered exclusively by HMAC-SHA256-authenticated `OtaWavePayload` packets
//! carrying an exact 32-byte SHA-256 digest (`config_bytes`) and validated
//! release `tag`. Downloads in a background thread, verifies SHA-256 before
//! touching the live binary, atomically renames into place, and performs an
//! in-place Unix `exec()` between planetary laps (~4 ms) with a 4-second
//! automatic rollback watchdog.

use crate::crypto::sha256;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_OTA_BASE_URL: &str = "https://github.com/csinko/world-wide-ram/releases/download";
pub const DEFAULT_NIX_CACHE_URL: &str = "https://storage.googleapis.com/world-wide-ram-nix-cache";
const NIX_ROLLBACK_MARKER: &str = "/run/orbit/nix-rollback-prev";
const BOOT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(6);
const BOOT_WATCHDOG_HEALTHY_PACKETS: u32 = 3;

pub struct OtaStager {
    exe_path: PathBuf,
    base_url: String,
    nix_cache_url: String,
    nix_host: String,
    ready_exec: Arc<AtomicBool>,
    in_progress: Arc<AtomicBool>,
    boot_watchdog: Option<(Instant, u32)>,
    nix_watchdog: Option<(Instant, u32, String)>,
}

impl Default for OtaStager {
    fn default() -> Self {
        Self::new()
    }
}

impl OtaStager {
    pub fn new() -> Self {
        let exe_path = env::var("ORBIT_OTA_BIN_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/local/bin/orbit-alu"))
            });
        let base_url =
            env::var("ORBIT_OTA_BASE_URL").unwrap_or_else(|_| DEFAULT_OTA_BASE_URL.to_string());
        let nix_cache_url =
            env::var("ORBIT_NIX_CACHE_URL").unwrap_or_else(|_| DEFAULT_NIX_CACHE_URL.to_string());
        let nix_host = env::var("ORBIT_NIX_HOST")
            .or_else(|_| env::var("ORBIT_REGION"))
            .unwrap_or_else(|_| "iowa".to_string());
        let pending_marker = marker_path(&exe_path, "pending");
        let boot_watchdog = if pending_marker.exists() {
            eprintln!(
                "[ota] booted upgraded binary {}; armed {}s rollback watchdog",
                exe_path.display(),
                BOOT_WATCHDOG_TIMEOUT.as_secs()
            );
            Some((Instant::now(), 0))
        } else {
            None
        };
        let nix_watchdog = fs::read_to_string(NIX_ROLLBACK_MARKER)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.starts_with("/nix/store/"))
            .map(|prev| {
                eprintln!(
                    "[ota-nix] booted switched NixOS generation; armed {}s rollback watchdog (prev={prev})",
                    BOOT_WATCHDOG_TIMEOUT.as_secs()
                );
                (Instant::now(), 0, prev)
            });
        Self {
            exe_path,
            base_url,
            nix_cache_url,
            nix_host,
            ready_exec: Arc::new(AtomicBool::new(false)),
            in_progress: Arc::new(AtomicBool::new(false)),
            boot_watchdog,
            nix_watchdog,
        }
    }

    pub fn stage_nix_closure(&self, hash_bytes: [u8; 32], host_tag: &str) {
        if host_tag != self.nix_host && host_tag != "all" {
            return;
        }
        let Ok(hash_str) = std::str::from_utf8(&hash_bytes) else {
            return;
        };
        if !is_valid_nix_base32(hash_str) {
            eprintln!("[ota-nix] rejected invalid Nix store hash");
            return;
        }
        if self.in_progress.swap(true, Ordering::SeqCst) {
            eprintln!("[ota-nix] switch already in progress; ignoring duplicate wave");
            return;
        }

        let store_path = format!("/nix/store/{hash_str}-nixos-system-{host_tag}-orbit");
        let cache_url = self.nix_cache_url.clone();
        let busy = Arc::clone(&self.in_progress);

        thread::spawn(move || {
            match switch_nixos_closure(&cache_url, &store_path) {
                Ok(()) => eprintln!("[ota-nix] atomically switched to {store_path}"),
                Err(e) => eprintln!("[ota-nix] switch to {store_path} rejected/failed: {e}"),
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub fn stage_self_binary(&self, tag: &str, artifact: &str, expected_sha256: [u8; 32]) {
        self.stage_artifact(
            tag,
            artifact,
            expected_sha256,
            self.exe_path.clone(),
            true,
            None,
        );
    }

    pub fn stage_server_mjs(&self, tag: &str, expected_sha256: [u8; 32]) {
        let target = env::var("ORBIT_OTA_SERVER_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/opt/orbit-mission-control/server.mjs"));
        self.stage_artifact(
            tag,
            "server.mjs",
            expected_sha256,
            target,
            false,
            Some(("systemctl", &["restart", "orbit-mission-control"])),
        );
    }

    fn stage_artifact(
        &self,
        tag: &str,
        artifact: &str,
        expected_sha256: [u8; 32],
        target_path: PathBuf,
        is_self_exec: bool,
        post_cmd: Option<(&'static str, &'static [&'static str])>,
    ) {
        if !matches!(artifact, "orbit-alu" | "orbit-reflector" | "server.mjs") {
            return;
        }
        if self.in_progress.swap(true, Ordering::SeqCst) {
            eprintln!(
                "[ota] staging already in progress; ignoring duplicate wave for {tag}/{artifact}"
            );
            return;
        }

        let url = format!("{}/{tag}/{artifact}", self.base_url.trim_end_matches('/'));
        let ready = Arc::clone(&self.ready_exec);
        let busy = Arc::clone(&self.in_progress);
        let tag_owned = tag.to_string();
        let art_owned = artifact.to_string();

        thread::spawn(move || {
            let res = download_verify_swap(&url, &target_path, expected_sha256, is_self_exec);
            match res {
                Ok(()) => {
                    eprintln!(
                        "[ota] verified SHA-256 and atomically staged {tag_owned}/{art_owned}"
                    );
                    if is_self_exec {
                        ready.store(true, Ordering::SeqCst);
                    } else if let Some((cmd, args)) = post_cmd {
                        match Command::new(cmd).args(args).status() {
                            Ok(st) if st.success() => {
                                eprintln!(
                                    "[ota] reloaded {art_owned} via `{cmd} {}`",
                                    args.join(" ")
                                );
                            }
                            Ok(st) => {
                                eprintln!("[ota] reload `{cmd}` exited {st}; restoring .prev");
                                restore_prev(&target_path);
                                let _ = Command::new(cmd).args(args).status();
                            }
                            Err(e) => {
                                eprintln!("[ota] failed to run `{cmd}`: {e}");
                            }
                        }
                    }
                }
                Err(msg) => {
                    eprintln!("[ota] rejected {tag_owned}/{art_owned}: {msg}");
                }
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    pub fn is_ready_to_exec(&self) -> bool {
        self.ready_exec.load(Ordering::SeqCst)
    }

    pub fn record_healthy_packet(&mut self) {
        if let Some((_, ref mut count)) = self.boot_watchdog {
            *count += 1;
            if *count >= BOOT_WATCHDOG_HEALTHY_PACKETS {
                let _ = fs::remove_file(marker_path(&self.exe_path, "pending"));
                eprintln!(
                    "[ota] committed upgraded binary {} ({count} healthy packets)",
                    self.exe_path.display()
                );
                self.boot_watchdog = None;
            }
        }
        if let Some((_, ref mut count, _)) = self.nix_watchdog {
            *count += 1;
            if *count >= BOOT_WATCHDOG_HEALTHY_PACKETS {
                let _ = fs::remove_file(NIX_ROLLBACK_MARKER);
                eprintln!(
                    "[ota-nix] committed switched NixOS generation ({count} healthy packets)"
                );
                self.nix_watchdog = None;
            }
        }
    }

    /// Returns `true` if the newly upgraded binary failed to process healthy traffic
    /// within the watchdog window and has restored `.prev` ready for immediate `exec()`.
    pub fn should_rollback_now(&mut self) -> bool {
        if let Some((started, count, ref prev)) = self.nix_watchdog {
            if count < BOOT_WATCHDOG_HEALTHY_PACKETS && started.elapsed() >= BOOT_WATCHDOG_TIMEOUT {
                let prev_path = prev.clone();
                self.nix_watchdog = None;
                let _ = fs::remove_file(NIX_ROLLBACK_MARKER);
                eprintln!(
                    "[ota-nix] ROLLBACK: only {count} healthy packet(s) in {}s; reverting NixOS generation to {prev_path}!",
                    BOOT_WATCHDOG_TIMEOUT.as_secs()
                );
                let _ = run_nix_switch(&prev_path);
            }
        }

        let Some((started, count)) = self.boot_watchdog else {
            return false;
        };
        if count >= BOOT_WATCHDOG_HEALTHY_PACKETS || started.elapsed() < BOOT_WATCHDOG_TIMEOUT {
            return false;
        }
        eprintln!(
            "[ota] ROLLBACK: only {count} healthy packet(s) in {}s; restoring previous binary!",
            BOOT_WATCHDOG_TIMEOUT.as_secs()
        );
        self.boot_watchdog = None;
        let _ = fs::remove_file(marker_path(&self.exe_path, "pending"));
        restore_prev(&self.exe_path)
    }

    /// Perform an in-place Unix `exec()` into the newly swapped binary.
    /// Caller MUST drop its bound UDP socket immediately before calling this.
    pub fn exec_in_place(&self, mark_pending: bool) -> ! {
        if mark_pending {
            let _ = fs::write(marker_path(&self.exe_path, "pending"), b"1");
        }
        let args: Vec<_> = env::args_os().skip(1).collect();
        let err = Command::new(&self.exe_path).args(&args).exec();
        eprintln!(
            "[ota] exec({}) failed: {err}; restoring .prev",
            self.exe_path.display()
        );
        let _ = fs::remove_file(marker_path(&self.exe_path, "pending"));
        if restore_prev(&self.exe_path) {
            let err2 = Command::new(&self.exe_path).args(&args).exec();
            eprintln!("[ota] fallback exec failed: {err2}");
        }
        std::process::exit(1);
    }
}

fn marker_path(target: &Path, suffix: &str) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".");
    os.push(suffix);
    PathBuf::from(os)
}

fn restore_prev(target: &Path) -> bool {
    let prev = marker_path(target, "prev");
    if prev.exists() {
        fs::rename(&prev, target).is_ok()
    } else {
        false
    }
}

fn download_verify_swap(
    url: &str,
    target: &Path,
    expected_sha256: [u8; 32],
    chmod_exec: bool,
) -> Result<(), String> {
    let next = marker_path(target, "next");
    let prev = marker_path(target, "prev");

    if let Some(local_src) = url.strip_prefix("file://") {
        fs::copy(local_src, &next).map_err(|e| format!("copy {local_src}: {e}"))?;
    } else {
        let status = Command::new("curl")
            .args(["-fsSL", "--retry", "2", "--max-time", "30", url, "-o"])
            .arg(&next)
            .status()
            .map_err(|e| format!("failed to spawn curl: {e}"))?;
        if !status.success() {
            let _ = fs::remove_file(&next);
            return Err(format!("curl exited with {status} for {url}"));
        }
    }

    let bytes = fs::read(&next).map_err(|e| format!("read staged file: {e}"))?;
    let actual = sha256(&bytes);
    if actual != expected_sha256 {
        let _ = fs::remove_file(&next);
        return Err("SHA-256 digest mismatch against signed OtaWave".to_string());
    }

    if chmod_exec {
        fs::set_permissions(&next, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod +x failed: {e}"))?;
    }

    if target.exists() {
        let _ = fs::copy(target, &prev);
        if chmod_exec {
            let _ = fs::set_permissions(&prev, fs::Permissions::from_mode(0o755));
        }
    }

    fs::rename(&next, target).map_err(|e| {
        let _ = fs::remove_file(&next);
        format!("atomic rename failed: {e}")
    })
}

pub fn parse_hex_sha256(hex: &str) -> Option<[u8; 32]> {
    let h = hex.trim();
    if h.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in h.as_bytes().chunks_exact(2).enumerate() {
        let s = core::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

pub fn is_valid_nix_base32(s: &str) -> bool {
    s.len() == 32
        && s.bytes().all(
            |b| matches!(b, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z'),
        )
}

/// Parses `/nix/store/<32-char-nix-base32>-nixos-system-<host>-orbit` into `(hash_bytes, host)`.
pub fn parse_nix_store_path(path: &str) -> Option<([u8; 32], String)> {
    let rest = path.trim().strip_prefix("/nix/store/")?;
    if rest.len() < 34 || rest.as_bytes()[32] != b'-' {
        return None;
    }
    let hash_str = &rest[..32];
    if !is_valid_nix_base32(hash_str) {
        return None;
    }
    let name = &rest[33..];
    let host = name.strip_prefix("nixos-system-")?.strip_suffix("-orbit")?;
    if host.is_empty() || host.len() > 16 {
        return None;
    }
    let mut hash_bytes = [0u8; 32];
    hash_bytes.copy_from_slice(hash_str.as_bytes());
    Some((hash_bytes, host.to_string()))
}

/// Fetches a short-lived OAuth2 Bearer token from the GCE instance metadata server
/// for reading private GCS Nix binary cache buckets (zero static credentials on disk).
fn fetch_gce_access_token() -> Option<String> {
    let out = Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            "3",
            "-H",
            "Metadata-Flavor: Google",
            "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let body = std::str::from_utf8(&out.stdout).ok()?;
    extract_json_string(body, "access_token")
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)? + needle.len();
    let rest = json[pos..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let val = &rest[..end];
    (!val.is_empty()).then(|| val.to_string())
}

/// Ephemeral loopback HTTP proxy that injects `Authorization: Bearer <token>` on requests to a
/// private GCS Nix binary cache bucket and shuts down immediately when dropped.
struct GcsAuthProxy {
    local_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl GcsAuthProxy {
    fn start(upstream_base: &str, bearer_token: String) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("proxy bind failed: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("proxy local_addr failed: {e}"))?
            .port();
        let _ = listener.set_nonblocking(true);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let base = upstream_base.trim_end_matches('/').to_string();
        let auth_hdr = format!("Authorization: Bearer {bearer_token}");

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let base_c = base.clone();
                        let auth_c = auth_hdr.clone();
                        thread::spawn(move || handle_proxy_conn(stream, &base_c, &auth_c));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            local_url: format!("http://127.0.0.1:{port}"),
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for GcsAuthProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_proxy_conn(mut stream: TcpStream, upstream_base: &str, auth_hdr: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    // Drain request headers.
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if !matches!(method, "GET" | "HEAD") || !path.starts_with('/') || path.contains("..") {
        let _ = stream.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    let url = format!("{upstream_base}{path}");
    let mut cmd = Command::new("curl");
    cmd.args(["--http1.1", "-sS", "--max-time", "120", "-H", auth_hdr]);
    if method == "HEAD" {
        cmd.args(["--head", "-o", "/dev/null", "-w", "%{http_code}", &url]);
    } else {
        cmd.args(["-w", "\n%{http_code}", &url]);
    }
    let Ok(out) = cmd.output() else {
        let _ = stream.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    };

    if method == "HEAD" {
        let code_str = std::str::from_utf8(&out.stdout).unwrap_or("502").trim();
        let code: u16 = code_str.parse().unwrap_or(502);
        let reason = http_reason(code);
        let resp =
            format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let buf = out.stdout;
    if buf.len() < 4 {
        let _ = stream.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let sep = buf.len() - 4;
    let code: u16 = std::str::from_utf8(&buf[sep + 1..])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(502);
    let body = if buf[sep] == b'\n' {
        &buf[..sep]
    } else {
        &[][..]
    };
    let reason = http_reason(code);
    let hdr = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
}

fn http_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    }
}

fn switch_nixos_closure(cache_url: &str, store_path: &str) -> Result<(), String> {
    let prev = fs::read_link("/run/current-system")
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    if !Path::new(store_path).exists() {
        let _proxy_guard;
        let effective_from = if cache_url.starts_with("https://storage.googleapis.com/") {
            if let Some(token) = fetch_gce_access_token() {
                let proxy = GcsAuthProxy::start(cache_url, token)?;
                let url = proxy.local_url.clone();
                _proxy_guard = Some(proxy);
                url
            } else {
                _proxy_guard = None;
                cache_url.to_string()
            }
        } else {
            _proxy_guard = None;
            cache_url.to_string()
        };

        let st = Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command",
                "copy",
                "--from",
                &effective_from,
                store_path,
            ])
            .status()
            .map_err(|e| format!("failed to spawn nix copy: {e}"))?;
        if !st.success() {
            return Err(format!("nix copy failed with {st}"));
        }
    }

    if let Some(ref prev_path) = prev {
        if let Some(parent) = Path::new(NIX_ROLLBACK_MARKER).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(NIX_ROLLBACK_MARKER, prev_path.as_bytes());
    }

    if let Err(e) = run_nix_switch(store_path) {
        let _ = fs::remove_file(NIX_ROLLBACK_MARKER);
        if let Some(ref prev_path) = prev {
            let _ = run_nix_switch(prev_path);
        }
        return Err(e);
    }
    Ok(())
}

fn run_nix_switch(store_path: &str) -> Result<(), String> {
    let set_st = Command::new("nix-env")
        .args(["-p", "/nix/var/nix/profiles/system", "--set", store_path])
        .status()
        .map_err(|e| format!("nix-env --set failed: {e}"))?;
    if !set_st.success() {
        return Err(format!("nix-env --set exited {set_st}"));
    }
    let switcher = format!("{store_path}/bin/switch-to-configuration");
    // Run switch-to-configuration in a detached transient systemd unit so restarting
    // orbit-alu.service or orbit-reflector.service never SIGTERMs the switch mid-flight!
    let sw_st = Command::new("systemd-run")
        .args([
            "--unit=orbit-nix-switch",
            "--collect",
            "--no-block",
            "--property=MemoryMax=infinity",
            &switcher,
            "switch",
        ])
        .status()
        .map_err(|e| format!("systemd-run switch-to-configuration failed: {e}"))?;
    if !sw_st.success() {
        return Err(format!("systemd-run exited {sw_st}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_verifies_sha256_and_rejects_tamper() {
        let dir = env::temp_dir().join(format!("orbit-ota-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let src = dir.join("orbit-alu");
        let target = dir.join("live-orbit-alu");
        fs::write(&target, b"old-binary-v1").unwrap();
        fs::write(&src, b"new-binary-v2").unwrap();

        let good_hash = sha256(b"new-binary-v2");
        let bad_hash = sha256(b"tampered-bytes");
        let url = format!("file://{}", src.display());

        // Tampered hash MUST be rejected and live binary untouched.
        assert!(download_verify_swap(&url, &target, bad_hash, true).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old-binary-v1");

        // Matching SHA-256 swaps atomically and preserves .prev backup.
        download_verify_swap(&url, &target, good_hash, true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new-binary-v2");
        assert_eq!(
            fs::read(marker_path(&target, "prev")).unwrap(),
            b"old-binary-v1"
        );

        // Rollback restores .prev atomically.
        assert!(restore_prev(&target));
        assert_eq!(fs::read(&target).unwrap(), b"old-binary-v1");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_valid_and_rejects_invalid_nix_store_paths() {
        let valid = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-iowa-orbit";
        let (h, host) = parse_nix_store_path(valid).unwrap();
        assert_eq!(&h, b"0123456789abcdfghijklmnpqrsvwxyz");
        assert_eq!(host, "iowa");

        // Invalid base32 letter 'e' or path traversal must be rejected.
        assert!(parse_nix_store_path(
            "/nix/store/eeee456789abcdfghijklmnpqrsvwxyz-nixos-system-iowa-orbit"
        )
        .is_none());
        assert!(parse_nix_store_path("/etc/passwd").is_none());
    }

    #[test]
    fn gcs_auth_proxy_injects_bearer_token_and_preserves_status() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let up_handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = upstream.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut got_auth = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if line
                        .to_ascii_lowercase()
                        .starts_with("authorization: bearer secret-tok")
                    {
                        got_auth = true;
                    }
                }
                if !got_auth {
                    let _ = s.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else if req_line.contains("/nix-cache-info") {
                    let body = b"StoreDir: /nix/store\n";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(body);
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let proxy =
            GcsAuthProxy::start(&format!("http://127.0.0.1:{up_port}"), "secret-tok".into())
                .unwrap();
        let ok_out = Command::new("curl")
            .args(["-fsS", &format!("{}/nix-cache-info", proxy.local_url)])
            .output()
            .unwrap();
        assert!(ok_out.status.success());
        assert_eq!(ok_out.stdout, b"StoreDir: /nix/store\n");

        let miss_out = Command::new("curl")
            .args([
                "-s",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                &format!("{}/missing.narinfo", proxy.local_url),
            ])
            .output()
            .unwrap();
        assert_eq!(miss_out.stdout, b"404");

        drop(proxy);
        let _ = up_handle.join();
    }
}
