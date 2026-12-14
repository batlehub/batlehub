//! The memory limit this process runs under (RFC 0058 §4.1): the cgroup v2
//! `memory.max` of the container, read once at startup, so each pod, proxy
//! or worker, sees its own with no chart change.

use std::path::Path;

/// Where cgroup v2 exposes the container's limit.
pub(crate) const CGROUP_MEMORY_MAX: &str = "/sys/fs/cgroup/memory.max";

/// The limit in `path`, `None` for `max` (no limit), an absent file (no
/// cgroup v2) or anything unreadable.
pub(crate) fn read_cgroup_limit(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_number_and_max_is_no_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.max");
        std::fs::write(&path, "1073741824\n").unwrap();
        assert_eq!(read_cgroup_limit(&path), Some(1_073_741_824));
        std::fs::write(&path, "max\n").unwrap();
        assert_eq!(read_cgroup_limit(&path), None);
        assert_eq!(read_cgroup_limit(&dir.path().join("absent")), None);
    }
}
