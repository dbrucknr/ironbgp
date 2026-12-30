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
    /// A second peer, of the same AS.
    pub second: Option<SocketAddr>,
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
        // The bursts lose sessions on purpose. Damping would double the wait
        // before each new one, up to a minute, and the runs with it.
        for peer in std::iter::once(self.peer).chain(self.second) {
            line(&format!(
                "\n[[peers]]\naddress = \"{}\"\nport = {}\nremote_as = {}\n\
                 import_default = \"reject\"\nexport_default = \"accept\"\n\
                 connect_retry_time = 5\nmax_idle_hold_time = 5",
                peer.ip(),
                peer.port(),
                self.peer_asn
            ));
        }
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

    /// When each Established session ended by its log, and the line that says
    /// so. A receiver that has stopped reading can't tell either.
    pub fn session_ends(&self) -> Result<Vec<(Duration, String)>, String> {
        let log = std::fs::read(&self.log).map_err(|e| format!("its log: {e}"))?;
        session_ends_in(&String::from_utf8_lossy(&log))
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

fn session_ends_in(log: &str) -> Result<Vec<(Duration, String)>, String> {
    let downs = log.lines().filter(|l| l.contains(": session down peer="));
    downs
        .map(|l| {
            let stamp = l.split_whitespace().next().unwrap_or_default();
            let at = unix_time(stamp).ok_or_else(|| format!("no time in its log: {l}"))?;
            Ok((at, l.to_string()))
        })
        .collect()
}

/// The time since 1970 of a UTC stamp such as `2026-12-18T20:58:37.961688Z`.
fn unix_time(stamp: &str) -> Option<Duration> {
    let (date, time) = stamp.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|x| x.parse::<u64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut time = time.splitn(3, ':');
    let hours: u64 = time.next()?.parse().ok()?;
    let minutes: u64 = time.next()?.parse().ok()?;
    let seconds: f64 = time.next()?.parse().ok()?;
    if year < 1970 || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    // Days before 1 January and before the month, the leap day counted in the
    // year that begins in March.
    let y = if month > 2 { year } else { year - 1 };
    let leaps = |y: u64| y / 4 - y / 100 + y / 400;
    let before_month = [306, 337, 0, 31, 61, 92, 122, 153, 184, 214, 245, 275];
    let days = y * 365 + leaps(y) + before_month[usize::try_from(month).ok()? - 1] + day - 1;
    // 1 March of year 0 to 1 January 1970.
    let days = days.checked_sub(719_468)?;
    Some(
        Duration::from_secs(days * 86_400 + hours * 3600 + minutes * 60)
            + Duration::try_from_secs_f64(seconds).ok()?,
    )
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
    use super::{errors_in, session_ends_in, unix_time};
    use std::time::Duration;

    /// Seconds from `date -u -d <stamp> +%s`.
    #[test]
    fn a_log_s_time_is_read_as_utc() {
        for (stamp, secs) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T12:00:00Z", 951_825_600),
            ("2000-03-01T00:00:00Z", 951_868_800),
            ("2026-12-18T20:58:37Z", 1_797_627_517),
            ("2027-01-01T00:00:00Z", 1_798_761_600),
        ] {
            assert_eq!(unix_time(stamp), Some(Duration::from_secs(secs)), "{stamp}");
        }
        assert_eq!(
            unix_time("1970-01-01T00:00:01.5Z"),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(unix_time("thread"), None);
    }

    #[test]
    fn session_ends_are_found_with_their_time() {
        let log = "\
2026-12-18T20:58:37.960926Z  WARN session{peer=127.0.0.2}: ironbgpd::session: NOTIFICATION sent
2026-12-18T20:58:38.500000Z  WARN ironbgpd::session: session down peer=127.0.0.2 reason=\"x\"
";
        let ends = session_ends_in(log).expect("it has times");
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].0, Duration::from_millis(1_797_627_518_500));
        assert!(ends[0].1.contains("reason=\"x\""));
    }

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
