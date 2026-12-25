//! The receiving router: everything the soak asks of it. Only FRR so far.
//! Another router needs, here: its table with attributes, at the run's route
//! count and in minutes; its record of the session; the next hop it gives a
//! blocked probe address; and a topology and configuration in `lab/soak`.

use std::io::BufReader;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use super::model::{Comparison, HELD, List, net};
use super::mrt;
use super::records::{Checkpoint, RouterRead, Set};
use crate::exec::{docker_exec, now};
use crate::frr::Frr;
use crate::judge::model::SPEAKER_V4;
use crate::judge::router::{Kind, Router as Judge};
use crate::router::Receiver;

const COMMAND: Duration = Duration::from_secs(30);
/// The table's dump: how long bgpd may take to write it.
const DUMP: Duration = Duration::from_secs(300);

/// Waits, in the router's container, until no process there holds `$1` open,
/// seen on two reads a second apart, for at most `$2` seconds.
///
/// The dump command returning says nothing about the file. bgpd opens it
/// within the command, but writes it later from an event of its own, and
/// closes it only once both families are in (`bgp_dump_set` and
/// `bgp_dump_interval_func` in FRR's `bgpd/bgp_dump.c`). Read before then, it
/// ends early on a whole record and looks like a table missing routes: at a
/// million routes, most of them (2026-12-21). The event opens the file again
/// before writing, so one read that finds it closed could fall in between.
const UNTIL_CLOSED: &str = r#"f=$1; end=$(( $(date +%s) + $2 )); closed=0
while [ "$closed" -lt 2 ]; do
  if ls -l /proc/[0-9]*/fd 2>/dev/null | awk -v f="$f" '$NF == f { h = 1 } END { exit !h }'; then
    closed=0
  else
    closed=$((closed + 1))
  fi
  if [ "$closed" -lt 2 ]; then
    if [ "$(date +%s)" -ge "$end" ]; then echo "still being written after $2 s: $f" >&2; exit 1; fi
    sleep 1
  fi
done"#;

pub struct Router {
    pub container: String,
}

impl Router {
    /// # Errors
    ///
    /// When the soak cannot use this kind of router yet.
    #[allow(clippy::needless_pass_by_value)]
    pub fn supported(kind: Kind) -> Result<(), String> {
        if kind == Kind::Frr {
            return Ok(());
        }
        Err(format!(
            "the soak has no way yet to read {kind:?}'s full table (tools/ironbgp-lab/src/soak/router.rs says what it needs): use --router frr"
        ))
    }

    async fn vtysh(&self, commands: &[&str], timeout: Duration) -> Result<String, String> {
        let mut args = vec!["vtysh"];
        for c in commands {
            args.extend(["-c", c]);
        }
        Ok(docker_exec(&self.container, &args, timeout).await?.stdout)
    }

    /// What the router says it is.
    ///
    /// # Errors
    ///
    /// When it cannot be asked or does not say.
    pub async fn version(&self) -> Result<String, String> {
        let frr = Frr {
            container: self.container.clone(),
        };
        Ok(frr.version().await?.value)
    }

    /// Which session the router has, now.
    pub async fn session(&self) -> RouterRead {
        let frr = Frr {
            container: self.container.clone(),
        };
        let r = frr.session_identity(super::judge::speaker()).await;
        let mut read = RouterRead {
            t: now(),
            error: None,
            state: String::new(),
            established_count: 0,
            local_port: 0,
            remote_port: 0,
            uptime_secs: 0,
        };
        match r {
            Err(e) => read.error = Some(e),
            Ok(o) => {
                read.t = o.at;
                read.state = o.value.state;
                read.established_count = o.value.established_count;
                read.local_port = o.value.local_port;
                read.remote_port = o.value.remote_port;
                read.uptime_secs = o.value.uptime_secs;
            }
        }
        read
    }

    /// The router's table, written by bgpd itself to `tables/<name>` of the
    /// run directory, and compared with the list.
    ///
    /// # Errors
    ///
    /// When it cannot be written or read whole.
    pub async fn compare(&self, dir: &Path, name: &str, list: List) -> Result<Checkpoint, String> {
        let there = format!("/tables/{name}");
        self.vtysh(
            &[
                "configure terminal",
                &format!("dump bgp routes-mrt {there}"),
            ],
            DUMP,
        )
        .await?;
        let within = DUMP.as_secs().to_string();
        docker_exec(
            &self.container,
            &["sh", "-c", UNTIL_CLOSED, "sh", &there, &within],
            DUMP + COMMAND,
        )
        .await?;
        docker_exec(&self.container, &["chmod", "644", &there], COMMAND).await?;
        let path = dir.join("tables").join(name);
        tokio::task::spawn_blocking(move || {
            let file =
                std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut c = Comparison::new(&list);
            mrt::read(
                BufReader::with_capacity(1 << 20, file),
                SPEAKER_V4,
                |net, route| c.route(net, route),
            )?;
            Ok(c.finish())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Whether the router's kernel discards packets to `addr`: a block of a
    /// probe address that has taken effect.
    ///
    /// # Errors
    ///
    /// When it cannot be asked.
    pub async fn discards(&self, addr: Ipv4Addr) -> Result<bool, String> {
        let net = format!("{addr}/32");
        let args = ["ip", "-4", "route", "show", "type", "blackhole", &net];
        let out = docker_exec(&self.container, &args, COMMAND).await?.stdout;
        Ok(!out.trim().is_empty())
    }

    /// The router's view, for the evidence. Not its table: at millions of
    /// routes its JSON is gigabytes, and the checkpoints have it.
    pub async fn diagnostics(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for (file, cmd) in [
            ("router-summary.json", "show bgp summary json"),
            ("router-neighbor.json", "show bgp neighbors json"),
            ("router-memory.txt", "show memory bgpd"),
            ("router-config.txt", "show running-config"),
        ] {
            out.push((
                file,
                self.vtysh(&[cmd], COMMAND).await.unwrap_or_else(|e| e),
            ));
        }
        out
    }

    /// Fault: one route refused from now on.
    ///
    /// # Errors
    ///
    /// When the router refuses the change.
    pub async fn refuse_one(&self) -> Result<(), String> {
        self.vtysh(
            &[
                "configure terminal",
                &format!("ip prefix-list REFUSED seq 5 permit {}", net(Set::Bulk, 3)),
                "route-map SOAK-IN deny 5",
                "match ip address prefix-list REFUSED",
            ],
            COMMAND,
        )
        .await
        .map(|_| ())
    }

    /// Fault: forwards to the held probe address for a second.
    ///
    /// # Errors
    ///
    /// When the rule cannot be added or removed.
    pub async fn leak(&self) -> Result<(), String> {
        // By a rule, beside the route: FRR puts its own back when it is gone.
        let script = format!(
            "ip route add {HELD}/32 dev eth3 table 100 && ip rule add to {HELD}/32 table 100 && sleep 1 && ip rule del to {HELD}/32 table 100"
        );
        docker_exec(&self.container, &["sh", "-c", &script], COMMAND)
            .await
            .map(|_| ())
    }

    /// Fault: resets the session.
    ///
    /// # Errors
    ///
    /// When the router refuses.
    pub async fn reset(&self) -> Result<(), String> {
        Judge {
            kind: Kind::Frr,
            container: self.container.clone(),
            bmp: None,
            junos: None,
            short_read: None,
        }
        .clear()
        .await
    }
}

// `UNTIL_CLOSED` runs in the router's Linux container and reads `/proc`, so
// these run it on a Linux host only.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use super::UNTIL_CLOSED;

    /// A process that holds `path` open for `secs`, as bgpd holds its dump. One
    /// process, so that killing it ends the hold: the shell becomes the `sleep`.
    fn holder(path: &std::path::Path, secs: u32) -> Child {
        let child = Command::new("sh")
            .args(["-c", "exec 3>>\"$1\"; exec sleep \"$2\"", "sh"])
            .arg(path)
            .arg(secs.to_string())
            .spawn()
            .unwrap();
        // Until it has the file open.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_dir(format!("/proc/{}/fd", child.id()))
            .unwrap()
            .any(|fd| std::fs::read_link(fd.unwrap().path()).is_ok_and(|l| l == path))
        {
            assert!(
                Instant::now() < deadline,
                "the holder never opened the file"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    /// A file of its own for each test, in a directory removed first.
    fn file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("soak-router-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("table.mrt")
    }

    fn wait(path: &std::path::Path, within: u32) -> (bool, Duration) {
        let start = Instant::now();
        let ok = Command::new("sh")
            .args(["-c", UNTIL_CLOSED, "sh"])
            .arg(path)
            .arg(within.to_string())
            .status()
            .unwrap()
            .success();
        (ok, start.elapsed())
    }

    /// The defect of 2026-12-21: the table was read while bgpd still wrote it.
    #[test]
    fn the_wait_ends_only_once_the_writer_has_closed_the_file() {
        let path = file("closed");
        let mut child = holder(&path, 4);
        let (ok, took) = wait(&path, 60);
        let _ = child.wait();
        assert!(ok);
        assert!(
            took >= Duration::from_secs(3),
            "returned while the file was open: {took:?}"
        );
    }

    /// Its control: a file nobody holds is waited for only the two reads.
    #[test]
    fn a_file_nobody_holds_is_not_waited_for() {
        let path = file("nobody");
        std::fs::write(&path, b"").unwrap();
        let (ok, took) = wait(&path, 60);
        assert!(ok);
        assert!(took < Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn a_file_held_past_the_limit_is_an_error() {
        let path = file("limit");
        let mut child = holder(&path, 10);
        let (ok, took) = wait(&path, 2);
        let _ = child.kill();
        let _ = child.wait();
        assert!(!ok);
        assert!(took < Duration::from_secs(6), "{took:?}");
    }
}
