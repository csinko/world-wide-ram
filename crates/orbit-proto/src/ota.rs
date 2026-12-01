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
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_OTA_BASE_URL: &str = "https://github.com/csinko/world-wide-ram/releases/download";
const BOOT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(4);
const BOOT_WATCHDOG_HEALTHY_PACKETS: u32 = 3;

pub struct OtaStager {
    exe_path: PathBuf,
    base_url: String,
    ready_exec: Arc<AtomicBool>,
    in_progress: Arc<AtomicBool>,
    boot_watchdog: Option<(Instant, u32)>,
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
        Self {
            exe_path,
            base_url,
            ready_exec: Arc::new(AtomicBool::new(false)),
            in_progress: Arc::new(AtomicBool::new(false)),
            boot_watchdog,
        }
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
    }

    /// Returns `true` if the newly upgraded binary failed to process healthy traffic
    /// within the watchdog window and has restored `.prev` ready for immediate `exec()`.
    pub fn should_rollback_now(&mut self) -> bool {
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

    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "--max-time", "30", url, "-o"])
        .arg(&next)
        .status()
        .map_err(|e| format!("failed to spawn curl: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&next);
        return Err(format!("curl exited with {status} for {url}"));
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
}
