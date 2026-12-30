//! How much memory the daemon is using, and how much of the system's it holds.
//!
//! The process's resident size alone can't tell a leak from an allocator that
//! keeps freed memory. Next to what is allocated it can: a leak raises both,
//! and memory that was freed and kept raises only the resident size.

/// What the daemon has allocated and not freed, in bytes, by its allocator's
/// count.
#[cfg(not(feature = "dhat-heap"))]
fn allocated() -> Option<usize> {
    use tikv_jemalloc_ctl::{epoch, stats};
    // The counts are a snapshot, taken when the epoch advances.
    epoch::advance().ok()?;
    stats::allocated::read().ok()
}

/// A heap-profiling build does not allocate from jemalloc, so its count would
/// describe nothing.
#[cfg(feature = "dhat-heap")]
fn allocated() -> Option<usize> {
    None
}

/// The physical memory the process holds, in bytes, by the kernel's count.
///
/// Not jemalloc's `stats.resident`: that is an upper bound, which counts pages
/// that were never touched. It was 28 MB for an idle daemon that held 20 MB.
fn resident() -> Option<usize> {
    resident_in(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// `VmRSS` in the text of `/proc/<pid>/status` (proc(5)), which is in units
/// of 1,024 bytes whatever its "kB" says.
fn resident_in(status: &str) -> Option<usize> {
    let value = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kib: usize = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// Publishes both. Called by the heartbeat, without the state lock: the
/// allocator's snapshot visits each of its arenas.
pub(crate) fn publish_metrics() {
    publish(allocated(), resident());
}

/// What can't be read has no series, rather than a wrong one.
fn publish(allocated: Option<usize>, resident: Option<usize>) {
    if let Some(bytes) = allocated {
        crate::metrics::set_memory_allocated(bytes);
    }
    if let Some(bytes) = resident {
        crate::metrics::set_memory_resident(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::{publish, resident_in};

    /// A size that can't be read is not published as 0, and does not keep the
    /// other from being published.
    #[test]
    fn what_cannot_be_read_has_no_series() {
        const ALLOCATED: &str = "ironbgpd_memory_allocated_bytes";
        const RESIDENT: &str = "ironbgpd_memory_resident_bytes";
        for (allocated, resident, expected) in [
            (None, None, vec![]),
            (Some(3), None, vec![ALLOCATED]),
            (None, Some(5), vec![RESIDENT]),
        ] {
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            metrics::with_local_recorder(&recorder, || publish(allocated, resident));
            let published: Vec<_> = recorder
                .snapshotter()
                .snapshot()
                .into_vec()
                .into_iter()
                .map(|(key, ..)| key.key().name().to_owned())
                .collect();
            assert_eq!(published, expected);
        }
    }

    /// Memory that is reserved is allocated at once, and resident only when it
    /// has been written to. That tells the two counts apart.
    #[cfg(all(target_os = "linux", not(feature = "dhat-heap")))]
    #[test]
    fn the_counts_follow_what_is_allocated_and_what_is_touched() {
        in_own_process(
            "the_counts_follow_what_is_allocated_and_what_is_touched",
            check_the_counts,
        );
    }

    /// Runs `body`, the test `name` of this module, in a process that runs no
    /// other test. Both counts are of the whole process, so what tests beside
    /// it allocate and free would be counted as well.
    #[cfg(all(target_os = "linux", not(feature = "dhat-heap")))]
    fn in_own_process(name: &str, body: fn()) {
        const CHILD: &str = "IRONBGPD_ISOLATED_TEST";
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, m)| m);
        let test = format!("{module}::{name}");
        if std::env::var(CHILD).is_ok_and(|v| v == test) {
            body();
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test.as_str(), "--exact", "--test-threads=1"])
            .env(CHILD, &test)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // A name that matches no test also ends well.
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{test} in its own process:\n{stdout}\n{stderr}"
        );
    }

    #[cfg(all(target_os = "linux", not(feature = "dhat-heap")))]
    fn check_the_counts() {
        use super::{allocated, resident};

        const HELD: usize = 256 << 20;
        // Far more than the test harness allocates or frees meanwhile.
        const NOISE: usize = 64 << 20;
        let counts = || (allocated().unwrap(), resident().unwrap());

        let (allocated_before, resident_before) = counts();
        let mut held: Vec<u8> = std::hint::black_box(Vec::with_capacity(HELD));
        let (allocated_reserved, resident_reserved) = counts();
        held.resize(HELD, 1);
        std::hint::black_box(&held);
        let (_, resident_touched) = counts();
        drop(held);
        let (allocated_freed, _) = counts();

        assert!(allocated_reserved + NOISE >= allocated_before + HELD);
        assert!(resident_reserved <= resident_before + NOISE);
        assert!(resident_touched + NOISE >= resident_before + HELD);
        assert!(allocated_freed + HELD <= allocated_reserved + NOISE);
    }

    #[test]
    fn the_resident_size_is_read_from_the_kernels_text() {
        let status =
            "Name:\tironbgpd\nVmHWM:\t   30000 kB\nVmRSS:\t   19832 kB\nRssAnon:\t 9000 kB\n";
        assert_eq!(resident_in(status), Some(19_832 * 1024));
        // A kernel thread has no such line; the rest never happens.
        for status in ["Name:\tkthreadd\n", "VmRSS:\t kB\n", "VmRSS:\t12 MB\n", ""] {
            assert_eq!(resident_in(status), None, "{status:?}");
        }
    }
}
