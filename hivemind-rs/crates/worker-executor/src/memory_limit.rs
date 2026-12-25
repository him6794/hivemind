//! The memory limit of the container or service this process runs in.
//!
//! The system's own figures describe the whole machine. A Worker in a container would plan a model for memory it
//! may not use, and the kernel would kill it while loading.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryLimit {
    pub limit_bytes: u64,
    /// What is in use and cannot be reclaimed. Cached file pages do not count: they give way.
    pub used_bytes: u64,
}

impl MemoryLimit {
    pub fn free_bytes(self) -> u64 {
        self.limit_bytes.saturating_sub(self.used_bytes)
    }
}

/// The tightest limit over this process, or `None` when nothing limits it.
pub(crate) fn current() -> Option<MemoryLimit> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    find(Path::new("/sys/fs/cgroup"), &groups)
}

fn find(root: &Path, groups: &str) -> Option<MemoryLimit> {
    let mut tightest: Option<MemoryLimit> = None;
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':').skip(1);
        let (Some(controllers), Some(path)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (base, limit_file, keys): (PathBuf, _, &[&str]) = if controllers.is_empty() {
            (
                root.to_owned(),
                "memory.max",
                &["anon", "slab_unreclaimable"],
            )
        } else if controllers.split(',').any(|name| name == "memory") {
            (root.join("memory"), "memory.limit_in_bytes", &["total_rss"])
        } else {
            continue;
        };
        // A parent's limit binds too. Inside a container the path may not exist and the root is the container's.
        for group in Path::new(path.trim_start_matches('/')).ancestors() {
            let dir = base.join(group);
            let Some(limit_bytes) = std::fs::read_to_string(dir.join(limit_file))
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
            else {
                continue;
            };
            let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            let used_bytes = stat
                .lines()
                .filter_map(|line| line.split_once(' '))
                .filter(|(key, _)| keys.contains(key))
                .filter_map(|(_, value)| value.trim().parse::<u64>().ok())
                .sum();
            let limit = MemoryLimit {
                limit_bytes,
                used_bytes,
            };
            if tightest.is_none_or(|known| limit.free_bytes() < known.free_bytes()) {
                tightest = Some(limit);
            }
        }
    }
    tightest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, limit: (&str, &str), stat: &str) {
        std::fs::create_dir_all(dir).expect("directory");
        std::fs::write(dir.join(limit.0), limit.1).expect("limit");
        std::fs::write(dir.join("memory.stat"), stat).expect("stat");
    }

    #[test]
    fn a_parents_tighter_limit_wins_and_file_cache_is_not_counted() {
        let root = tempfile::tempdir().expect("tempdir");
        let service = root.path().join("system.slice/worker.service");
        write(&service, ("memory.max", "max\n"), "anon 5\nfile 900\n");
        write(
            &root.path().join("system.slice"),
            ("memory.max", "1000\n"),
            "anon 200\nfile 700\nslab_unreclaimable 50\n",
        );
        let limit = find(root.path(), "0::/system.slice/worker.service\n").expect("limited");
        assert_eq!(limit.limit_bytes, 1000);
        assert_eq!(limit.free_bytes(), 750);
    }

    #[test]
    fn a_container_reads_its_own_root() {
        let root = tempfile::tempdir().expect("tempdir");
        write(root.path(), ("memory.max", "4096\n"), "anon 96\n");
        let limit = find(root.path(), "0::/not/visible/here\n").expect("limited");
        assert_eq!(limit.free_bytes(), 4000);
    }

    #[test]
    fn the_older_layout_is_read_and_no_limit_is_no_limit() {
        let root = tempfile::tempdir().expect("tempdir");
        write(
            &root.path().join("memory/docker"),
            ("memory.limit_in_bytes", "4096\n"),
            "rss 1\ntotal_rss 96\n",
        );
        let limit = find(root.path(), "5:cpu:/docker\n4:memory:/docker\n").expect("limited");
        assert_eq!(limit.free_bytes(), 4000);
        assert_eq!(find(root.path(), "0::/\n"), None);
    }
}
