//! What a load harness needs to know of the host and the processes on it:
//! memory and CPU of a process, the memory guard, and percentiles.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    time::sleep,
};

pub fn proc_status_kib(pid: u32, field: &str) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    s.lines()
        .find(|l| l.starts_with(field))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// User plus system CPU seconds of `pid`.
#[allow(clippy::cast_precision_loss)]
pub fn proc_cpu_secs(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / 100.0)
}

pub fn mem_available_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    s.lines()
        .find(|l| l.starts_with("MemAvailable:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Kills the daemon under test if `MemAvailable` falls below the limit.
pub struct Guard {
    pub dut_pid: Arc<AtomicU32>,
    pub tripped: Arc<AtomicBool>,
    pub min_avail_kib: Arc<AtomicU32>,
}

impl Guard {
    pub fn start(min_gib: u64) -> Self {
        let dut_pid = Arc::new(AtomicU32::new(0));
        let tripped = Arc::new(AtomicBool::new(false));
        let min_avail_kib = Arc::new(AtomicU32::new(u32::MAX));
        let limit_kib = min_gib * 1024 * 1024;
        {
            let (dut_pid, tripped, min_avail_kib) = (
                Arc::clone(&dut_pid),
                Arc::clone(&tripped),
                Arc::clone(&min_avail_kib),
            );
            tokio::spawn(async move {
                loop {
                    if let Some(avail) = mem_available_kib() {
                        min_avail_kib
                            .fetch_min(u32::try_from(avail).unwrap_or(u32::MAX), Ordering::Relaxed);
                        if avail < limit_kib && !tripped.swap(true, Ordering::Relaxed) {
                            let pid = dut_pid.load(Ordering::Relaxed);
                            eprintln!(
                                "MEMORY GUARD: MemAvailable {} MiB < {} GiB; killing pid {pid}",
                                avail / 1024,
                                limit_kib / 1024 / 1024
                            );
                            if pid != 0 {
                                let _ = std::process::Command::new("kill")
                                    .args(["-9", &pid.to_string()])
                                    .status();
                            }
                        }
                    }
                    sleep(Duration::from_millis(250)).await;
                }
            });
        }
        Self {
            dut_pid,
            tripped,
            min_avail_kib,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        if self.tripped.load(Ordering::Relaxed) {
            Err("memory guard tripped: MemAvailable fell below the limit".into())
        } else {
            Ok(())
        }
    }
}

/// Owns an ironbgpd process: dropping it kills and reaps the process, so no
/// early return or `?` can leave a daemon running that holds the ports and
/// answers the next run. Dropping a bare `std::process::Child` does neither.
pub struct ChildGuard(pub std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn cpu_power_settings() -> String {
    let read = |f: &str| {
        std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu0/cpufreq/{f}"))
            .map_or_else(|_| "unknown".into(), |s| s.trim().to_string())
    };
    format!(
        "governor {}, EPP {}",
        read("scaling_governor"),
        read("energy_performance_preference")
    )
}

/// Nearest-rank quantile of `v` (sorted in place); `None` if empty.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn quantile(v: &mut [f64], q: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let rank = ((q * v.len() as f64) - 1e-9).ceil().max(1.0) as usize;
    Some(v[rank.min(v.len()) - 1])
}

/// ironbgpd's `/metrics` on loopback.
pub async fn scrape_metrics(port: u16) -> Result<String, String> {
    let fut = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| e.to_string())?;
        s.write_all(b"GET /metrics HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .map_err(|e| e.to_string())?;
        let mut body = String::new();
        s.read_to_string(&mut body)
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(body)
    };
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .map_err(|_| "metrics: no answer within 30 s".to_string())?
}

/// The value of the series written exactly as `name`, labels included.
pub fn metric(text: &str, name: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with(name) && l[name.len()..].starts_with(' '))?
        .rsplit(' ')
        .next()?
        .parse()
        .ok()
}
