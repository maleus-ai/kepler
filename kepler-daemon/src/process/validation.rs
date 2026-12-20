//! Process validation for reconnection and lifecycle management

use std::time::Duration;
use tracing::{debug, error, info, trace, warn};

/// Validate that a process with the given PID is still running.
///
/// This is used during daemon restart to verify that a previously-recorded
/// process is still alive before attempting to reconnect to it.
///
/// # Arguments
/// * `pid` - The process ID to check
/// * `expected_start_time` - Optional expected start time (Unix timestamp) for
///   additional validation against PID reuse
///
/// # Returns
/// * `true` if the process exists (and optionally matches the start time)
/// * `false` if the process doesn't exist or has been reused
pub fn validate_running_process(pid: u32, expected_start_time: Option<i64>) -> bool {
    if !kepler_unix::process_tree::process_is_alive(pid) {
        trace!("Process {} does not exist", pid);
        return false;
    }

    // Query UID and start time in a single sysinfo refresh
    let Some(info) = kepler_unix::process_tree::get_process_info(pid) else {
        trace!("Cannot query process info for PID {}, rejecting", pid);
        return false;
    };

    let daemon_uid = kepler_unix::process_tree::get_daemon_uid();
    if !owner_is_acceptable(daemon_uid, info.owner_id) {
        trace!(
            "Process {} owned by UID {} but daemon runs as UID {}",
            pid, info.owner_id, daemon_uid
        );
        return false;
    }

    // Every service is spawned as the leader of its own process group, and the
    // orphan kill signals that group: a PID that leads no group is not ours.
    #[cfg(unix)]
    if !leads_own_process_group(pid) {
        trace!("Process {} does not lead its own process group, rejecting", pid);
        return false;
    }

    // Validate start time - CRITICAL for daemon restart safety
    if let Some(expected_ts) = expected_start_time {
        let diff = (expected_ts - info.start_time).abs();
        if diff > 1 {  // Tight 1-second tolerance
            trace!(
                "Process {} start time mismatch: expected {}, got {} (diff {}s) - likely PID reuse",
                pid, expected_ts, info.start_time, diff
            );
            return false;
        }
    } else {
        // No expected start time provided - warn but allow for backwards compatibility
        warn!("No expected_start_time for PID {} - state may be incomplete", pid);
    }

    true
}

/// Whether a process owned by `owner_uid` can be one the daemon spawned.
///
/// A root daemon runs services under other identities (the config owner by
/// default, or an explicit `user:`), so any owner is acceptable there and PID
/// reuse is ruled out by the start time and process-group checks. A non-root
/// daemon can only have spawned processes under its own UID.
fn owner_is_acceptable(daemon_uid: u32, owner_uid: u32) -> bool {
    daemon_uid == 0 || owner_uid == daemon_uid
}

#[cfg(unix)]
fn leads_own_process_group(pid: u32) -> bool {
    let pid = nix::unistd::Pid::from_raw(pid as i32);
    nix::unistd::getpgid(Some(pid)).is_ok_and(|pgid| pgid == pid)
}

/// Kill a process by PID.
///
/// This is used during daemon restart to kill orphaned processes that were
/// previously managed by the daemon. Sends SIGTERM first, waits briefly,
/// then sends SIGKILL if the process is still alive.
///
/// # Arguments
/// * `pid` - The process ID to kill
///
/// # Returns
/// * `true` if the process was killed or doesn't exist
/// * `false` if the process couldn't be killed
pub async fn kill_process_by_pid(pid: u32) -> bool {
    if !kepler_unix::process_tree::process_is_alive(pid) {
        // Process doesn't exist, nothing to kill
        return true;
    }

    info!("Killing orphaned process group {} (SIGTERM)", pid);

    // Send SIGTERM to the entire process group for graceful shutdown
    if let Err(e) = kepler_unix::process_tree::signal_process_tree(pid, 15) {
        warn!("Failed to send SIGTERM to process group {}: {}", pid, e);
        return false;
    }

    // Wait up to 5 seconds for graceful shutdown
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;

        if !kepler_unix::process_tree::process_is_alive(pid) {
            debug!("Process group {} terminated gracefully", pid);
            return true;
        }
    }

    // Process still alive, send SIGKILL to the entire process group
    warn!("Process group {} did not respond to SIGTERM, sending SIGKILL", pid);
    if let Err(e) = kepler_unix::process_tree::force_kill_process_tree(pid) {
        warn!("Failed to send SIGKILL to process group {}: {}", pid, e);
        return false;
    }

    // Wait a bit for SIGKILL to take effect
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Verify process is gone
    if !kepler_unix::process_tree::process_is_alive(pid) {
        debug!("Process group {} killed with SIGKILL", pid);
        true
    } else {
        error!("Process {} survived SIGKILL", pid);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_daemon_accepts_processes_of_any_owner() {
        assert!(owner_is_acceptable(0, 0));
        assert!(owner_is_acceptable(0, 502));
    }

    #[test]
    fn non_root_daemon_accepts_only_its_own_processes() {
        assert!(owner_is_acceptable(502, 502));
        assert!(!owner_is_acceptable(502, 0));
        assert!(!owner_is_acceptable(502, 503));
    }

    #[cfg(unix)]
    fn spawn_sleeper(own_group: bool) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        if own_group {
            cmd.process_group(0);
        }
        cmd.spawn().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn accepts_a_live_group_leader_with_a_matching_start_time() {
        let mut child = spawn_sleeper(true);
        let started_at = chrono::Utc::now().timestamp();
        let valid = validate_running_process(child.id(), Some(started_at));
        let _ = child.kill();
        let _ = child.wait();
        assert!(valid);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_process_that_leads_no_group() {
        let mut child = spawn_sleeper(false);
        let started_at = chrono::Utc::now().timestamp();
        let valid = validate_running_process(child.id(), Some(started_at));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!valid);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_start_time_mismatch() {
        let mut child = spawn_sleeper(true);
        let started_at = chrono::Utc::now().timestamp() - 3600;
        let valid = validate_running_process(child.id(), Some(started_at));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!valid);
    }
}
