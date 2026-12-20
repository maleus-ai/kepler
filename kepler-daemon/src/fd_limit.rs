//! Raising the daemon's own open-descriptor limit at startup.
//!
//! The daemon holds descriptors for every loaded config (log store, sockets,
//! file watchers) and for every running child (capture pipes). launchd starts
//! daemons with a soft `RLIMIT_NOFILE` of 256, which a handful of configs
//! exhausts, after which every spawn fails with EMFILE.

/// Soft limit the daemon raises itself to, when the hard limit allows it.
///
/// Matches Darwin's `OPEN_MAX`: `posix_spawn_file_actions_adddup2` rejects a
/// descriptor numbered at or above it with EBADF, so on macOS a process
/// holding more descriptors than this cannot spawn children with piped stdio
/// whatever its limit. The same value leaves ample room on Linux.
pub const NOFILE_TARGET: u64 = 10240;

/// The soft limit to set, given the current soft and hard limits: `target`
/// capped by `hard`, or `None` when the soft limit is already at least that.
/// Never lowers the soft limit.
pub fn raised_soft_limit(soft: u64, hard: u64, target: u64) -> Option<u64> {
    let wanted = target.min(hard);
    (wanted > soft).then_some(wanted)
}

/// Raise the soft `RLIMIT_NOFILE` of the current process to [`NOFILE_TARGET`]
/// (capped by the hard limit). Returns the previous and new soft limits when
/// it changed anything.
///
/// # Errors
///
/// Returns the `getrlimit`/`setrlimit` error.
#[cfg(unix)]
pub fn raise_nofile_limit() -> nix::Result<Option<(u64, u64)>> {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};

    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE)?;
    match raised_soft_limit(soft, hard, NOFILE_TARGET) {
        Some(new_soft) => {
            setrlimit(Resource::RLIMIT_NOFILE, new_soft, hard)?;
            Ok(Some((soft, new_soft)))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_a_low_soft_limit_to_the_target() {
        assert_eq!(raised_soft_limit(256, u64::MAX, NOFILE_TARGET), Some(NOFILE_TARGET));
    }

    #[test]
    fn caps_the_raise_at_the_hard_limit() {
        assert_eq!(raised_soft_limit(256, 4096, NOFILE_TARGET), Some(4096));
    }

    #[test]
    fn never_lowers_a_higher_soft_limit() {
        assert_eq!(raised_soft_limit(65536, u64::MAX, NOFILE_TARGET), None);
        assert_eq!(raised_soft_limit(NOFILE_TARGET, u64::MAX, NOFILE_TARGET), None);
    }

    #[test]
    fn leaves_the_limit_alone_when_hard_is_already_reached() {
        assert_eq!(raised_soft_limit(1024, 1024, NOFILE_TARGET), None);
    }

    #[cfg(unix)]
    #[test]
    fn raised_limit_is_in_effect() {
        use nix::sys::resource::{getrlimit, Resource};

        raise_nofile_limit().unwrap();
        let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        assert!(soft >= NOFILE_TARGET.min(hard));
    }
}
