//! Hands the fans back to firmware auto (`pwmN_enable = 5`) however fand
//! exits. Three pieces do this:
//! - a Drop guard, for normal exits and exits on error;
//! - a panic hook, for a crash on any thread (it restores, then stops the
//!   whole process);
//! - `restore_all`, used by `--restore-auto`, which systemd runs after the
//!   daemon stops, even if it was killed with SIGKILL.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

/// pwmN_enable value for firmware auto on the NCT6799 (verified on the
/// target board; `1` would be manual).
pub const FIRMWARE_AUTO: &str = "5";

/// The set of pwmN_enable paths to restore on exit, shared between the
/// Drop guard, the panic hook, and the engine (which updates it when a hot
/// reload changes the controlled-channel set). Clones share one list.
#[derive(Clone)]
pub struct SharedPaths(Arc<Mutex<Vec<PathBuf>>>);

impl SharedPaths {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self(Arc::new(Mutex::new(paths)))
    }

    /// Replace the whole list (hot reload changed the channel set).
    pub fn set(&self, paths: Vec<PathBuf>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = paths;
    }

    // If another thread crashed while holding this lock, Rust marks the lock
    // "poisoned". Read the list anyway: it is only ever swapped out whole, so
    // it is never half-updated, and the panic hook must still get it.
    pub fn snapshot(&self) -> Vec<PathBuf> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Best-effort restore: logs failures instead of returning them, because
/// this runs inside Drop and the panic hook where erroring out is not an
/// option — every remaining channel must still be attempted.
pub fn restore_all(enable_paths: &[PathBuf]) {
    for path in enable_paths {
        match crate::hwmon::write_sysfs(path, FIRMWARE_AUTO) {
            Ok(()) => eprintln!("fand: restored firmware auto: {}", path.display()),
            Err(e) => eprintln!(
                "fand: FAILED to restore firmware auto on {}: {e}",
                path.display()
            ),
        }
    }
}

/// Construct BEFORE taking manual control of any channel; keep alive for
/// the daemon's whole lifetime. Drop hands every channel back to firmware.
pub struct FailsafeGuard {
    enable_paths: SharedPaths,
}

impl FailsafeGuard {
    pub fn new(enable_paths: SharedPaths) -> Self {
        Self { enable_paths }
    }
}

impl Drop for FailsafeGuard {
    fn drop(&mut self) {
        eprintln!("fand: restoring firmware-auto fan control");
        restore_all(&self.enable_paths.snapshot());
    }
}

/// On a crash in any thread: print the usual panic message, hand the fans
/// back to firmware, then stop the whole process.
///
/// Stopping everything matters. Normally a crash only kills the thread it
/// happens in. If a client thread crashed, the control loop would keep
/// running and keep saying it controls the fans, even though this hook has
/// just handed them to firmware. systemd restarts fand after the abort.
pub fn install_panic_hook(enable_paths: SharedPaths) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        eprintln!("fand: panic — restoring firmware-auto fan control");
        restore_all(&enable_paths.snapshot());
        std::process::abort();
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn guard_drop_writes_firmware_auto() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("pwm1_enable");
        let p2 = dir.path().join("pwm2_enable");
        fs::write(&p1, "1").unwrap();
        fs::write(&p2, "1").unwrap();

        drop(FailsafeGuard::new(SharedPaths::new(vec![
            p1.clone(),
            p2.clone(),
        ])));

        assert_eq!(fs::read_to_string(&p1).unwrap(), "5");
        assert_eq!(fs::read_to_string(&p2).unwrap(), "5");
    }

    #[test]
    fn guard_sees_path_updates_made_after_construction() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("pwm1_enable");
        let p2 = dir.path().join("pwm2_enable");
        fs::write(&p1, "1").unwrap();
        fs::write(&p2, "1").unwrap();

        let shared = SharedPaths::new(vec![p1.clone()]);
        let guard = FailsafeGuard::new(shared.clone());
        // Hot reload swaps the channel set: pwm1 out, pwm2 in.
        shared.set(vec![p2.clone()]);
        drop(guard);

        assert_eq!(fs::read_to_string(&p1).unwrap(), "1", "pwm1 no longer ours");
        assert_eq!(fs::read_to_string(&p2).unwrap(), "5");
    }

    #[test]
    fn restore_all_continues_past_failures() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope/pwm1_enable");
        let good = dir.path().join("pwm2_enable");
        fs::write(&good, "1").unwrap();

        // The unwritable path must not stop the good one from being restored.
        restore_all(&[missing, good.clone()]);
        assert_eq!(fs::read_to_string(&good).unwrap(), "5");
    }
}
