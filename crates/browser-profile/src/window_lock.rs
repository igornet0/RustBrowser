//! One-window-per-profile lock.
//!
//! Two browser processes must not write the same profile content directory or
//! SSC instance registry. The lock is a PID file inside the profile directory;
//! stale locks from crashed processes are reclaimed.

use std::path::{Path, PathBuf};

pub struct ProfileLock {
    path: PathBuf,
    pid: u32,
    owned: bool,
}

/// True when another live process holds `window.lock` in this profile dir.
/// Used before pruning ephemeral containers so one window cannot delete a
/// temporary container that is open in another window.
pub fn profile_is_live(profile_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(profile_dir.join("window.lock")) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return false;
    };
    pid != std::process::id() && process_alive(pid)
}

impl ProfileLock {
    pub fn acquire(profile_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(profile_dir)
            .map_err(|e| format!("create profile dir: {e}"))?;
        let path = profile_dir.join("window.lock");
        let pid = std::process::id();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(other) = text.trim().parse::<u32>() {
                if other != pid && process_alive(other) {
                    return Err(format!(
                        "profile is already open in another window (pid {other})"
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
            .map_err(|e| format!("write profile lock: {e}"))?;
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

impl Drop for ProfileLock {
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
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_and_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = ProfileLock::acquire(dir.path()).unwrap();
        let path = dir.path().join("window.lock");
        assert!(path.is_file());
        let stored: u32 = std::fs::read_to_string(&path).unwrap().trim().parse().unwrap();
        assert_eq!(stored, std::process::id());
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn same_process_reentrant() {
        let dir = tempfile::tempdir().unwrap();
        let first = ProfileLock::acquire(dir.path()).unwrap();
        let second = ProfileLock::acquire(dir.path()).unwrap();
        drop(second);
        assert!(dir.path().join("window.lock").exists());
        drop(first);
        assert!(!dir.path().join("window.lock").exists());
    }

    #[test]
    fn stale_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("window.lock"), "999999").unwrap();
        let lock = ProfileLock::acquire(dir.path()).unwrap();
        let stored: u32 = std::fs::read_to_string(dir.path().join("window.lock"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(stored, std::process::id());
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn live_foreign_process_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(dir.path().join("window.lock"), child.id().to_string()).unwrap();
        assert!(ProfileLock::acquire(dir.path()).is_err());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn many_profiles_locks_are_independent() {
        let root = tempfile::tempdir().unwrap();
        let mut locks = Vec::new();
        for i in 0..100 {
            let dir = root.path().join(format!("p{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            locks.push(ProfileLock::acquire(&dir).unwrap());
            assert!(dir.join("window.lock").is_file());
        }
        assert_eq!(locks.len(), 100);
        drop(locks);
        for i in 0..100 {
            assert!(!root.path().join(format!("p{i}/window.lock")).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let lock = ProfileLock::acquire(dir.path()).unwrap();
        let mode = std::fs::metadata(dir.path().join("window.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        drop(lock);
    }
}
