//! The daemon process seen from outside: resident memory, OS threads and open
//! file descriptors.
//!
//! Tokio tasks are not visible from here; the daemon exports no task metric
//! yet (#235). Threads and descriptors are what a leak of tasks that own
//! sockets would show up in.

use std::{
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub rss_kb: u64,
    pub threads: Option<u64>,
    pub fds: Option<u64>,
}

fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Reads `/proc` on Linux.
fn from_proc(pid: u32) -> Option<Sample> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
    };
    Some(Sample {
        rss_kb: field("VmRSS:")?,
        threads: field("Threads:"),
        fds: std::fs::read_dir(format!("/proc/{pid}/fd"))
            .ok()
            .map(|d| d.count() as u64),
    })
}

/// `ps` and `lsof`, for macOS.
fn from_tools(pid: u32) -> Option<Sample> {
    let pid = pid.to_string();
    let rss_kb = output("ps", &["-o", "rss=", "-p", &pid])?
        .trim()
        .parse()
        .ok()?;
    // `ps -M` prints a header and one line per thread.
    let threads =
        output("ps", &["-M", "-p", &pid]).map(|s| s.lines().count().saturating_sub(1) as u64);
    // One `f` line per open file; numeric ones are descriptors.
    let fds = output("lsof", &["-p", &pid, "-F", "f"]).map(|s| {
        s.lines()
            .filter(|l| {
                l.strip_prefix('f')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            })
            .count() as u64
    });
    Some(Sample {
        rss_kb,
        threads,
        fds,
    })
}

/// `None` if the process is gone.
#[must_use]
pub fn sample(pid: u32) -> Option<Sample> {
    from_proc(pid).or_else(|| from_tools(pid))
}

/// Samples a process once a second until dropped or retargeted.
pub struct Sampler {
    /// `(seconds since start, sample)`.
    pub series: Arc<Mutex<Vec<(f64, Sample)>>>,
    pid: Arc<Mutex<u32>>,
    task: JoinHandle<()>,
}

impl Sampler {
    #[must_use]
    pub fn start(pid: u32) -> Self {
        let series: Arc<Mutex<Vec<(f64, Sample)>>> = Arc::default();
        let target = Arc::new(Mutex::new(pid));
        let (store, from) = (Arc::clone(&series), Arc::clone(&target));
        let task = tokio::spawn(async move {
            let started = Instant::now();
            loop {
                let pid = *from.lock().unwrap();
                if let Ok(Some(s)) = tokio::task::spawn_blocking(move || sample(pid)).await {
                    store
                        .lock()
                        .unwrap()
                        .push((started.elapsed().as_secs_f64(), s));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Self {
            series,
            pid: target,
            task,
        }
    }

    /// Follows a restarted daemon.
    ///
    /// # Panics
    ///
    /// If the sampling task panicked while holding the lock.
    pub fn retarget(&self, pid: u32) {
        *self.pid.lock().unwrap() = pid;
    }

    /// The highest value of each measure.
    ///
    /// # Panics
    ///
    /// If the sampling task panicked while holding the lock.
    #[must_use]
    pub fn peaks(&self) -> Sample {
        let series = self.series.lock().unwrap();
        Sample {
            rss_kb: series.iter().map(|(_, s)| s.rss_kb).max().unwrap_or(0),
            threads: series.iter().filter_map(|(_, s)| s.threads).max(),
            fds: series.iter().filter_map(|(_, s)| s.fds).max(),
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_memory_threads_and_descriptors() {
        let s = sample(std::process::id()).expect("own process is visible");
        assert!(s.rss_kb > 0);
        assert!(s.threads.is_none_or(|t| t > 0));
        assert!(s.fds.is_none_or(|f| f > 0));
    }
}
