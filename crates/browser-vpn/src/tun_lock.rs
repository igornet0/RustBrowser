//! Host-wide lock for the single system TUN instance.
//!
//! Parallel browser windows use different SSC roots, so SSC's per-registry
//! exclusivity cannot see a TUN started by another window. This PID lock is
//! stored in the shared key root and prevents two windows from racing for the
//! host's only TUN.

use std::path::{Path, PathBuf};

pub struct TunLock {
    path: PathBuf,
    pid: u32,
    owned: bool,
}

impl TunLock {
    pub fn acquire(root: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(root).map_err(|e| format!("create tun lock dir: {e}"))?;
        let path = root.join("tun.lock");
        let pid = std::process::id();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(other) = text.trim().parse::<u32>() {
                if other != pid && process_alive(other) {
                    return Err(format!(
                        "system TUN is already active in another window (pid {other})"
                    ));
                }
                if other == pid {
                    return Ok(Self {
                        path,
                        pid,
                        owned: false,
                    });
                }
            }
        }
        std::fs::write(&path, pid.to_string())
            .map_err(|e| format!("write tun lock: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            path,
            pid,
            owned: true,
        })
    }
}

impl Drop for TunLock {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        if let Ok(text) = std::fs::read_to_string(&self.path) {
            if text.trim() == self.pid.to_string() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {    if pid == 0 {
        return false;
    }
    unsafe {
        if libc::kill(pid as i32, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(target_os = "windows")]
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .map(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout).contains(&pid.to_string())
        })
        .unwrap_or(false)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn process_alive(_pid: u32) -> bool {
    false
}

/// Cross-platform PID liveness for window-root cleanup.
pub(crate) fn pid_alive(pid: u32) -> bool {
    process_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tun_lock_acquire_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = TunLock::acquire(dir.path()).unwrap();
        assert!(dir.path().join("tun.lock").is_file());
        drop(lock);
        assert!(!dir.path().join("tun.lock").exists());
    }

    #[test]
    fn stale_tun_lock_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tun.lock"), "999999").unwrap();
        let lock = TunLock::acquire(dir.path()).unwrap();
        let stored: u32 = std::fs::read_to_string(dir.path().join("tun.lock"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(stored, std::process::id());
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn live_tun_lock_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(dir.path().join("tun.lock"), child.id().to_string()).unwrap();
        assert!(TunLock::acquire(dir.path()).is_err());
        let _ = child.kill();
        let _ = child.wait();
    }
}
