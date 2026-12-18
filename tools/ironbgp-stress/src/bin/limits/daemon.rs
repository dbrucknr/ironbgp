//! ironbgpd as the harness runs it: one eBGP peer (the receiver), originated
//! routes only, sessions held until the controller has replayed. Optionally
//! under a memory cap of its own.

use std::{
    net::SocketAddr,
    num::NonZeroU32,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use ironbgp_client::{DaemonClient as _, IronbgpClient};

use crate::{
    host::{self, ChildGuard},
    workload::Afi,
};

pub const ASN: u32 = 65_002;
const BGP_PORT: u16 = 1179;
const GRPC_PORT: u16 = 59_372;
const METRICS_PORT: u16 = 59_374;
/// The next hop of its IPv6 routes (`daemon.local_ipv6`).
pub const LOCAL_IPV6: &str = "2001:db8:ffff::1";

pub struct Settings<'a> {
    pub binary: &'a Path,
    pub afi: Afi,
    pub peer: SocketAddr,
    pub peer_asn: u32,
    /// `max_originated_routes_v4` or `_v6`.
    pub limit: Option<u32>,
    /// Runs it in a cgroup with this much memory and no swap.
    pub memory_cap_mib: Option<u32>,
    /// More `[daemon]` lines.
    pub extra: &'a [String],
    pub dir: &'a Path,
}

impl Settings<'_> {
    fn toml(&self) -> String {
        let mut s = format!(
            "[daemon]\nlocal_as = {ASN}\nbgp_id = \"10.255.255.1\"\nbgp_port = {BGP_PORT}\n\
             grpc_port = {GRPC_PORT}\nmetrics_port = {METRICS_PORT}\nfib_install = false\n\
             graceful_restart_time = 300\nreplay_timeout = 120\nrestart_marker = \"{}\"\n",
            self.dir.join("restart-marker").display()
        );
        let mut line = |l: &str| {
            s.push_str(l);
            s.push('\n');
        };
        if let Some(limit) = self.limit {
            let family = match self.afi {
                Afi::Ipv4 => "v4",
                Afi::Ipv6 => "v6",
            };
            line(&format!("max_originated_routes_{family} = {limit}"));
        }
        if self.afi == Afi::Ipv6 {
            line(&format!("local_ipv6 = \"{LOCAL_IPV6}\""));
        }
        for l in self.extra {
            line(l);
        }
        // Sessions are lost on purpose. Damping would double the wait before
        // each new one, up to a minute, and the runs with it.
        line(&format!(
            "\n[[peers]]\naddress = \"{}\"\nport = {}\nremote_as = {}\n\
             import_default = \"reject\"\nexport_default = \"accept\"\n\
             connect_retry_time = 5\nmax_idle_hold_time = 5",
            self.peer.ip(),
            self.peer.port(),
            self.peer_asn
        ));
        s
    }
}

pub struct Daemon {
    /// Where its output goes.
    log: PathBuf,
    child: ChildGuard,
    /// The systemd scope holding its memory cap.
    scope: Option<String>,
    started: Instant,
    exit: Option<String>,
}

impl Daemon {
    /// Starts ironbgpd and waits until its API answers.
    pub async fn start(s: &Settings<'_>) -> Result<Self, String> {
        let config: PathBuf = s.dir.join("ironbgpd.toml");
        std::fs::write(&config, s.toml()).map_err(|e| e.to_string())?;
        let log_path = s.dir.join("ironbgpd.log");
        // Appended to, so that the control can add a line of its own.
        let _ = std::fs::remove_file(&log_path);
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| e.to_string())?;
        let scope = s
            .memory_cap_mib
            .map(|_| format!("ironbgp-limits-{}.scope", std::process::id()));
        let mut command = match (&scope, s.memory_cap_mib) {
            (Some(unit), Some(mib)) => {
                // In a scope, systemd-run becomes the daemon: same process.
                let mut c = Command::new("systemd-run");
                c.args(["--user", "--scope", "--quiet", "--unit", unit]);
                c.args(["-p", &format!("MemoryMax={mib}M"), "-p", "MemorySwapMax=0"]);
                c.arg("--").arg(s.binary);
                c
            }
            _ => Command::new(s.binary),
        };
        let child = command
            .arg(&config)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .spawn()
            .map_err(|e| format!("{}: {e}", s.binary.display()))?;
        let mut daemon = Self {
            log: log_path,
            child: ChildGuard(child),
            scope,
            started: Instant::now(),
            exit: None,
        };
        let mut client = connect()?;
        while daemon.exit().is_none() {
            let answer = tokio::time::timeout(Duration::from_secs(2), client.list_peers()).await;
            if matches!(answer, Ok(Ok(_))) {
                return Ok(daemon);
            }
            if daemon.started.elapsed() > Duration::from_secs(20) {
                return Err("ironbgpd did not answer its API within 20 s".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!(
            "ironbgpd did not start ({}): see ironbgpd.log",
            daemon.exit().unwrap_or_default()
        ))
    }

    pub fn pid(&self) -> u32 {
        self.child.0.id()
    }

    /// How it ended, once it has.
    pub fn exit(&mut self) -> Option<String> {
        if self.exit.is_none()
            && let Ok(Some(status)) = self.child.0.try_wait()
        {
            let how = status.signal().map_or_else(
                || status.to_string(),
                |signal| format!("killed by signal {signal}"),
            );
            self.exit = Some(how);
        }
        self.exit.clone()
    }

    /// Whether it was killed for reaching its memory cap, by systemd's account
    /// of its scope, which can come a moment after the exit.
    pub async fn ran_out_of_memory(&self) -> bool {
        let Some(scope) = &self.scope else {
            return false;
        };
        for _ in 0..50 {
            if scope_result(scope).as_deref() == Some("oom-kill") {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    pub fn rss_mib(&self) -> Option<f64> {
        mib(host::proc_status_kib(self.pid(), "VmRSS:")?)
    }

    pub fn peak_mib(&self) -> Option<f64> {
        mib(host::proc_status_kib(self.pid(), "VmHWM:")?)
    }

    pub fn cpu_secs(&self) -> f64 {
        host::proc_cpu_secs(self.pid()).unwrap_or(f64::NAN)
    }

    /// The lines of its log that report an error or a panic.
    pub fn errors(&self) -> Result<Vec<String>, String> {
        let log = std::fs::read(&self.log).map_err(|e| format!("its log: {e}"))?;
        Ok(errors_in(&String::from_utf8_lossy(&log)))
    }

    /// Adds an error to its log, for the negative control.
    pub fn plant_error(&self) {
        use std::io::Write as _;
        let log = std::fs::File::options().append(true).open(&self.log);
        let line = b"2026-12-18T00:00:00.000000Z ERROR limits: planted\n";
        log.and_then(|mut f| f.write_all(line))
            .expect("its log can be written");
    }

    /// SIGKILL, for the negative controls.
    pub fn kill(&mut self) {
        let _ = self.child.0.kill();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.0.kill();
        let _ = self.child.0.wait();
        if let Some(scope) = &self.scope {
            // A scope whose process was killed stays listed as failed.
            let _ = systemctl(&["reset-failed", scope]);
        }
    }
}

#[allow(clippy::cast_precision_loss, clippy::unnecessary_wraps)]
fn mib(kib: u64) -> Option<f64> {
    Some(kib as f64 / 1024.0)
}

fn systemctl(args: &[&str]) -> Option<String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// systemd's account of why the scope ended, such as `oom-kill`.
fn scope_result(scope: &str) -> Option<String> {
    systemctl(&["show", "-p", "Result", "--value", scope]).filter(|r| !r.is_empty())
}

/// Lines at level ERROR, and Rust's own report of a panic. `tracing` puts the
/// level after the time; the word in a message is not an error.
fn errors_in(log: &str) -> Vec<String> {
    let lines = log
        .lines()
        .filter(|l| l.split_whitespace().nth(1) == Some("ERROR") || l.contains("panicked at "));
    lines.map(str::to_string).collect()
}

/// A new connection to the API.
pub fn connect() -> Result<IronbgpClient, String> {
    IronbgpClient::connect(format!("http://127.0.0.1:{GRPC_PORT}")).map_err(|e| e.to_string())
}

/// Tells the daemon the replay is complete, which releases its sessions.
pub async fn complete_replay() -> Result<(), String> {
    let mut c = connect()?;
    let page = c.originated_routes_page(NonZeroU32::MIN, None).await;
    let page = page.map_err(|e| e.to_string())?;
    let id = page.daemon_instance_id.ok_or("no daemon instance id")?;
    let done = c.complete_replay(&id).await;
    done.map(|_| ()).map_err(|e| format!("CompleteReplay: {e}"))
}

/// New routes the daemon says it refused for its limit, since it started.
pub async fn refused(afi: Afi) -> Result<u64, String> {
    let text = host::scrape_metrics(METRICS_PORT).await?;
    let name = format!(
        "ironbgpd_originated_routes_refused_total{{afi=\"{}\"}}",
        afi.label()
    );
    let count = host::metric(&text, &name).ok_or_else(|| format!("no {name} in its metrics"))?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(count as u64)
}

#[cfg(test)]
mod tests {
    use super::errors_in;

    #[test]
    fn errors_and_panics_are_found_and_the_word_alone_is_not() {
        let log = "\
2026-12-18T20:33:56.716048Z  INFO ironbgpd::supervision: daemon ready
2026-12-18T20:34:16.792237Z  WARN ironbgpd::session: NOTIFICATION sent reason=\"ERROR\"
2026-12-18T20:34:17.000000Z ERROR ironbgpd::fib: lost
thread 'tokio-rt-worker' (7) panicked at crates/ironbgpd/src/x.rs:1:2:
";
        let found = errors_in(log);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("lost") && found[1].contains("panicked"));
    }
}
