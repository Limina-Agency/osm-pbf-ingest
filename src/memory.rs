//! How much memory is left for page cache, to tell whether a mapped file can
//! stay there.

/// Whether `bytes` of mapped file can stay in page cache while the caller
/// goes on working: they take at most half of what the machine has available,
/// so the caller's own memory and the files it streams have the other half.
/// `false` where the system doesn't say.
pub(crate) fn stays_cached(bytes: u64) -> bool {
    available_bytes().is_some_and(|available| bytes <= available / 2)
}

#[cfg(not(target_os = "linux"))]
fn available_bytes() -> Option<u64> {
    None
}

/// `MemAvailable`, which counts the page cache, lowered to the room left under
/// a cgroup memory limit.
#[cfg(target_os = "linux")]
fn available_bytes() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let system = read("/proc/meminfo").as_deref().and_then(mem_available);
    let cgroup = read("/proc/self/cgroup").and_then(|groups| cgroup_room(&groups, read));
    match (system, cgroup) {
        (Some(system), Some(cgroup)) => Some(system.min(cgroup)),
        (system, cgroup) => system.or(cgroup),
    }
}

#[cfg(target_os = "linux")]
fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// The room under this process's cgroup memory limit, from its
/// `/proc/self/cgroup` lines: the limit less what the group uses besides page
/// cache. `None` without a limit. `read` reads a control file.
#[cfg(target_os = "linux")]
fn cgroup_room(groups: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    let number = |path: String| read(&path)?.trim().parse::<u64>().ok();
    let anonymous = |path: String, key: &str| {
        read(&path)?.lines().find_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == key).then(|| value.trim().parse::<u64>().ok())?
        })
    };
    groups.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let (id, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        let path = path.trim_end_matches('/');
        let (limit, used) = if id == "0" && controllers.is_empty() {
            let base = format!("/sys/fs/cgroup{path}");
            // "max", which is no number, stands for no limit.
            let limit = number(format!("{base}/memory.max"))?;
            (limit, anonymous(format!("{base}/memory.stat"), "anon"))
        } else if controllers.split(',').any(|name| name == "memory") {
            let base = format!("/sys/fs/cgroup/memory{path}");
            // No limit reads as one near 2^63.
            let limit =
                number(format!("{base}/memory.limit_in_bytes")).filter(|&limit| limit < 1 << 60)?;
            (limit, anonymous(format!("{base}/memory.stat"), "total_rss"))
        } else {
            return None;
        };
        Some(limit.saturating_sub(used.unwrap_or(0)))
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn mem_available_is_read_in_bytes() {
        let meminfo = "MemTotal:       16 kB\nMemFree:  1 kB\nMemAvailable:    12 kB\n";
        assert_eq!(mem_available(meminfo), Some(12 * 1024));
        assert_eq!(mem_available("MemTotal: 16 kB\n"), None);
    }

    #[test]
    fn a_cgroup_limit_leaves_what_its_anonymous_memory_does_not_take() {
        let v2 = |path: &str| match path {
            "/sys/fs/cgroup/job/memory.max" => Some("1000\n".to_string()),
            "/sys/fs/cgroup/job/memory.stat" => Some("anon 300\nfile 600\n".to_string()),
            _ => None,
        };
        assert_eq!(cgroup_room("0::/job\n", v2), Some(700));
        let v1 = |path: &str| match path {
            "/sys/fs/cgroup/memory/job/memory.limit_in_bytes" => Some("1000\n".to_string()),
            "/sys/fs/cgroup/memory/job/memory.stat" => Some("rss 1\ntotal_rss 400\n".to_string()),
            _ => None,
        };
        assert_eq!(
            cgroup_room("5:cpu:/x\n4:memory:/job\n0::/\n", v1),
            Some(600)
        );
    }

    #[test]
    fn no_limit_leaves_no_answer() {
        let v2 = |path: &str| path.ends_with("memory.max").then(|| "max\n".to_string());
        assert_eq!(cgroup_room("0::/\n", v2), None);
        let v1 = |path: &str| {
            path.ends_with("limit_in_bytes")
                .then(|| "9223372036854771712\n".to_string())
        };
        assert_eq!(cgroup_room("4:memory:/\n", v1), None);
    }

    #[test]
    fn a_file_stays_cached_when_it_takes_half_of_the_memory_at_most() {
        assert!(stays_cached(0));
        assert!(!stays_cached(u64::MAX));
    }
}
