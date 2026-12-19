//! The receiving router: everything the soak asks of it. Only FRR so far.
//! Another router needs, here: its table with attributes, at the run's route
//! count and in minutes; its record of the session; the next hop it gives a
//! blocked probe address; and a topology and configuration in `lab/soak`.

use std::io::BufReader;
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
/// The table's dump: bgpd writes it before the command returns.
const DUMP: Duration = Duration::from_secs(300);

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
