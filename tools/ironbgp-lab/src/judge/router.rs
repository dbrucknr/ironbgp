//! The receiving router, FRR, Cisco XRd or Juniper vJunos: the only part of the judge that
//! differs between them. The ledger, the session capture and its decoder,
//! and the verdicts are the same for both.
//!
//! - **FRR** (`lab/frr-judge`): its own JSON (`rib.rs`).
//! - **XRd** (`lab/xrd-judge`): its BMP stream to a listener in this
//!   process, Loc-RIB (RFC 9069) as the selected table and the pre-policy
//!   Adj-RIB-In (RFC 7854) as what it received (`bmp.rs`); and what it
//!   installed, from `show route`, `show cef` and `show bgp`
//!   ([`Router::installed`]).
//! - **vJunos-router** (`lab/vjunos-judge`): Junos's own JSON over SSH
//!   (`junos.rs`), the forwarding table included.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::AsyncReadExt;

use super::bmp;
use super::junos;
use super::limit::{self, Counted, Held};
use super::model::{Family, Net, PeerRoute, SPEAKER_V4, SPEAKER_V6};
use super::rib::{self, Rib};
use super::run::TSHARK_IMAGE;
use super::wire;
use crate::evidence::RunDir;
use crate::exec::{docker_exec, now, run_ok};

/// The AS the router claims in `corrected-peer` (RFC 6996 private use):
/// not the 64497 the speaker is configured to expect.
pub const WRONG_AS: u32 = 64511;

/// Which router the lab runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, clap::ValueEnum)]
pub enum Kind {
    Frr,
    Xrd,
    Vjunos,
}

/// The line of `show version` with the software and its version, or its first
/// line if none looks like that: what the router says, in its own words.
fn version_line(kind: Kind, text: &str) -> Result<String, String> {
    let marker = match kind {
        Kind::Frr => "FRRouting ",
        Kind::Xrd => "Cisco IOS XR Software",
        Kind::Vjunos => "Junos: ",
    };
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty());
    lines()
        .find(|l| l.starts_with(marker))
        .or_else(|| lines().next())
        // FRR adds the container's name and the kernel in brackets.
        .map(|l| l.split(" (").next().unwrap_or(l).to_owned())
        .ok_or_else(|| "show version said nothing".to_owned())
}

/// Where XRd's BMP client connects: the management network's gateway, the
/// runner's own address on it (`lab/xrd-judge/topology.clab.yml`).
pub const BMP_LISTEN: &str = "198.51.100.254:11019";

/// The router of one run.
pub struct Router {
    pub kind: Kind,
    pub container: String,
    /// `XRd` only.
    pub bmp: Option<BmpListener>,
    /// vJunos only.
    pub junos: Option<junos::Cli>,
    /// vJunos: the `short-read` control, applied to the final read.
    pub short_read: Option<u64>,
}

/// Per family: the session state, and the prefixes the router counts as
/// received from the speaker when Established.
pub type Summary = BTreeMap<Family, (String, u64)>;

/// Whether a summary shows the session Established in every family.
#[must_use]
pub fn all_established(s: &Summary) -> bool {
    Family::ALL
        .iter()
        .all(|f| s.get(f).is_some_and(|x| x.0 == "Established"))
}

/// What one read of the router says about the session while the host is
/// down: `Some(true)` when it is no longer Established, `Some(false)` when
/// it still is, `None` when the read failed. A failed read is no evidence
/// of the session's state, so it never counts as the router's detection.
#[must_use]
pub fn reports_down(read: &Result<Summary, String>) -> Option<bool> {
    read.as_ref().ok().map(|s| !all_established(s))
}

/// The router's tables: per family, what it selected and what it received
/// but refused.
pub type Tables = (
    BTreeMap<Family, Rib>,
    BTreeMap<Family, BTreeMap<Net, PeerRoute>>,
);

impl Router {
    /// XR's answer to `cmd`, whatever it says: a sampled prefix XR does not
    /// hold is answered with a `% ...` line, which is an observation here,
    /// not a refused command.
    async fn show(&self, cmd: &str) -> Result<String, String> {
        Ok(docker_exec(
            &self.container,
            &["/pkg/bin/xr_cli", cmd],
            Duration::from_secs(900),
        )
        .await?
        .stdout)
    }

    /// Junos's CLI. Every vJunos run has one.
    fn junos(&self) -> Result<&junos::Cli, String> {
        self.junos
            .as_ref()
            .ok_or_else(|| "no SSH connection to the router".to_owned())
    }

    /// vJunos: the session, if Junos lists the neighbour.
    ///
    /// # Errors
    ///
    /// When Junos cannot be asked or its answer not read.
    pub async fn junos_neighbor(&self) -> Result<Option<junos::Neighbor>, String> {
        let text = self
            .junos()?
            .json(&format!("show bgp neighbor {SPEAKER_V4}"))
            .await?;
        junos::parse_neighbor(&text)
    }

    async fn cli(&self, cmd: &str) -> Result<String, String> {
        let args: Vec<&str> = match self.kind {
            Kind::Frr => vec!["vtysh", "-c", cmd],
            Kind::Xrd => vec!["/pkg/bin/xr_cli", cmd],
            Kind::Vjunos => return self.junos()?.raw(cmd).await,
        };
        let out = docker_exec(&self.container, &args, Duration::from_secs(900))
            .await?
            .stdout;
        // xr_cli exits 0 when XR rejects a command; its answer says so.
        if self.kind == Kind::Xrd && out.lines().any(|l| l.starts_with("% ")) {
            return Err(format!("router rejected {cmd:?}: {}", out.trim()));
        }
        Ok(out)
    }

    /// What the router says it is, on one line.
    ///
    /// # Errors
    ///
    /// When the router cannot be asked or its answer names no version.
    pub async fn version(&self) -> Result<String, String> {
        version_line(self.kind, &self.cli("show version").await?)
    }

    /// Session state and prefix counts per family.
    ///
    /// # Errors
    ///
    /// When the router cannot be asked or its answer not read.
    pub async fn summary(&self) -> Result<Summary, String> {
        match self.kind {
            Kind::Frr => {
                let s = rib::parse_summary(&self.cli("show bgp summary json").await?)?;
                let mut out = Summary::new();
                if let Some(x) = s.ipv4 {
                    out.insert(Family::Ipv4, x);
                }
                if let Some(x) = s.ipv6 {
                    out.insert(Family::Ipv6, x);
                }
                Ok(out)
            }
            Kind::Xrd => {
                let mut out = Summary::new();
                for f in Family::ALL {
                    let text = self
                        .cli(&format!("show bgp {} unicast summary", f.name()))
                        .await?;
                    if let Some(x) = parse_xr_summary(&text) {
                        out.insert(f, x);
                    }
                }
                Ok(out)
            }
            Kind::Vjunos => Ok(self
                .junos_neighbor()
                .await?
                .map(|n| {
                    n.accepted
                        .iter()
                        .map(|(f, c)| (*f, (n.state.clone(), *c)))
                        .collect()
                })
                .unwrap_or_default()),
        }
    }

    /// Whether the session is Established in both families.
    pub async fn established(&self) -> bool {
        self.summary().await.is_ok_and(|s| all_established(&s))
    }

    /// Resets the session with a Cease NOTIFICATION (`clear bgp`).
    ///
    /// # Errors
    ///
    /// When the router refuses or cannot be asked.
    pub async fn clear(&self) -> Result<(), String> {
        if self.kind == Kind::Vjunos {
            return self
                .junos()?
                .act(
                    &format!("clear bgp neighbor {SPEAKER_V4}"),
                    "Cleared 1 connections",
                )
                .await;
        }
        self.cli(&format!("clear bgp {SPEAKER_V4}"))
            .await
            .map(|_| ())
    }

    /// How many sessions the router counts with the speaker since its BGP
    /// started.
    ///
    /// # Errors
    ///
    /// When the router cannot be asked or its answer not read.
    pub async fn sessions_so_far(&self) -> Result<usize, String> {
        match self.kind {
            Kind::Frr => {
                let text = self
                    .cli(&format!("show bgp neighbors {SPEAKER_V4} json"))
                    .await?;
                let v: serde_json::Value =
                    serde_json::from_str(&text).map_err(|e| format!("neighbor JSON: {e}"))?;
                v.get(SPEAKER_V4.to_string())
                    .and_then(|n| n.get("connectionsEstablished"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| "no connectionsEstablished".to_owned())
            }
            Kind::Xrd => {
                let text = self.cli(&format!("show bgp neighbor {SPEAKER_V4}")).await?;
                parse_connections(&text).ok_or_else(|| "no Connections established".to_owned())
            }
            Kind::Vjunos => {
                let n = self
                    .junos_neighbor()
                    .await?
                    .ok_or("Junos lists no such neighbour")?;
                Ok(n.flaps + usize::from(n.state == "Established"))
            }
        }
    }

    /// Has the router bring its table in line with what the speaker has for
    /// it, the session staying up: `clear bgp ... soft in`, which asks with a
    /// ROUTE-REFRESH (RFC 2918) where nothing is kept.
    ///
    /// # Errors
    ///
    /// When the router refuses or cannot be asked.
    pub async fn refresh_in(&self) -> Result<(), String> {
        match self.kind {
            Kind::Frr => self.cli(&format!("clear bgp {SPEAKER_V4} soft in")).await,
            Kind::Xrd => {
                self.cli(&format!("clear bgp ipv4 unicast {SPEAKER_V4} soft in"))
                    .await
            }
            Kind::Vjunos => {
                self.junos()?
                    .raw(&format!("clear bgp neighbor {SPEAKER_V4} soft-inbound"))
                    .await
            }
        }
        .map(|_| ())
    }

    /// `limit-counts`: the limit that ends the session changed from one that
    /// counts `old` routes to one that counts `new`.
    ///
    /// # Errors
    ///
    /// When the router refuses the change, or has only one statement.
    pub async fn count_instead(&self, old: Counted, new: Counted) -> Result<(), String> {
        match self.kind {
            Kind::Frr => {
                let mut args = vec![
                    "vtysh",
                    "-c",
                    "configure terminal",
                    "-c",
                    "router bgp 64497",
                ];
                let line = limit::frr_line(new);
                for af in ["address-family ipv4 unicast", "address-family ipv6 unicast"] {
                    args.extend(["-c", af, "-c", &line, "-c", "exit-address-family"]);
                }
                docker_exec(&self.container, &args, Duration::from_secs(30))
                    .await
                    .map(|_| ())
            }
            Kind::Xrd => Err("XR has one limit statement".into()),
            Kind::Vjunos => {
                self.junos()?
                    .configure(&limit::junos_change(old, new))
                    .await
            }
        }
    }

    /// What the router holds from the speaker, per family, read while the
    /// scenario goes on: the selected routes, and the forwarding table where
    /// the lab has one. XR's come from its CLI, not BMP, whose advertisement
    /// interval would put them 15 s behind.
    ///
    /// # Errors
    ///
    /// When the router cannot be asked or a reply is not whole.
    pub async fn held(&self) -> Result<BTreeMap<Family, Held>, String> {
        let mut out = BTreeMap::new();
        if self.kind == Kind::Xrd {
            for f in Family::ALL {
                let afi = f.name();
                let rib = self.show(&format!("show route {afi} bgp")).await?;
                let cef = self.show(&format!("show cef {afi}")).await?;
                let rib_count = self.show(&format!("show route {afi} summary")).await?;
                let cef_count = self.show(&format!("show cef {afi} summary")).await?;
                out.insert(f, xr_held(f, &rib, &cef, &rib_count, &cef_count)?);
            }
            return Ok(out);
        }
        let (ribs, _) = self.read(None, "held").await?;
        for (f, rib) in ribs {
            let fib = if self.kind == Kind::Vjunos {
                let cli = self.junos()?;
                let table = cli.json(&junos::forwarding_command(f)).await?;
                let summary = cli.json(&junos::forwarding_summary_command(f)).await?;
                Some(junos::discarded(f, &table, &summary)?.0)
            } else {
                None
            };
            out.insert(
                f,
                Held {
                    selected: rib.routes.into_keys().collect(),
                    stale: rib.stale.len(),
                    fib,
                },
            );
        }
        Ok(out)
    }

    /// Restarts the router's BGP process. FRR: bgpd is killed (SIGKILL)
    /// and watchfrr starts it again with its configuration. XRd: `process
    /// restart bgp`. vJunos: `restart routing`, the routing process (rpd),
    /// which is BGP's.
    ///
    /// # Errors
    ///
    /// When the router refuses or cannot be asked.
    pub async fn restart_bgp(&self) -> Result<(), String> {
        match self.kind {
            Kind::Frr => docker_exec(
                &self.container,
                &["sh", "-c", "kill -KILL $(cat /var/run/frr/bgpd.pid)"],
                Duration::from_secs(30),
            )
            .await
            .map(|_| ()),
            Kind::Xrd => self.cli("process restart bgp").await.map(|_| ()),
            Kind::Vjunos => {
                self.junos()?
                    .act("restart routing", "Routing protocols process started")
                    .await
            }
        }
    }

    /// Shuts the speaker's neighbour down at the router (the lost-session
    /// negative control).
    ///
    /// # Errors
    ///
    /// When the router refuses or cannot be asked.
    pub async fn shutdown_neighbor(&self) -> Result<(), String> {
        match self.kind {
            Kind::Frr => docker_exec(
                &self.container,
                &[
                    "vtysh",
                    "-c",
                    "configure terminal",
                    "-c",
                    "router bgp 64497",
                    "-c",
                    &format!("neighbor {SPEAKER_V4} shutdown"),
                ],
                Duration::from_secs(30),
            )
            .await
            .map(|_| ()),
            Kind::Xrd => {
                self.configure(&format!(
                    "router bgp 64497\n neighbor {SPEAKER_V4}\n  shutdown\n !\n!\n"
                ))
                .await
            }
            Kind::Vjunos => {
                self.junos()?
                    .configure(&format!(
                        "set protocols bgp group speaker neighbor {SPEAKER_V4} shutdown"
                    ))
                    .await
            }
        }
    }

    /// Reads the router's tables. FRR: `show bgp ... json`. XRd: the BMP
    /// stream so far, folded (`bmp.rs`).
    ///
    /// # Errors
    ///
    /// When the router or its stream cannot be read.
    pub async fn read(&self, mut dir: Option<&mut RunDir>, tag: &str) -> Result<Tables, String> {
        let mut ribs = BTreeMap::new();
        let mut filtered = BTreeMap::new();
        match self.kind {
            Kind::Frr => {
                for f in Family::ALL {
                    let afi = f.name();
                    let text = self
                        .cli(&format!("show bgp {afi} unicast detail json"))
                        .await?;
                    if let Some(d) = dir.as_deref_mut() {
                        d.write(&format!("router/{tag}-rib-{afi}.json"), &text);
                    }
                    ribs.insert(f, rib::parse_rib(&text)?);
                    let text = self
                        .cli(&format!(
                            "show bgp {afi} unicast neighbors {SPEAKER_V4} filtered-routes detail json"
                        ))
                        .await?;
                    if let Some(d) = dir.as_deref_mut() {
                        d.write(&format!("router/{tag}-filtered-{afi}.json"), &text);
                    }
                    filtered.insert(f, rib::parse_filtered(&text)?);
                }
            }
            Kind::Xrd => {
                let l = self.bmp.as_ref().ok_or("no BMP listener")?;
                let mut t = l.tables(tag).await?;
                if tag == "final" {
                    // Loc-RIB as it stands; then XR's pre-policy view, which
                    // XRd 25.2 gives only without Loc-RIB monitoring.
                    let before = l.bytes();
                    self.pre_policy_mode().await?;
                    l.wait_dump(before).await?;
                    let p = l.tables(&format!("{tag}-pre")).await?;
                    t.pre_policy = p.pre_policy;
                    t.problems.extend(p.problems);
                    t.peer_down += p.peer_down;
                    t.route_monitoring += p.route_monitoring;
                }
                if let Some(d) = dir {
                    d.write_json(
                        &format!("router/{tag}-bmp.json"),
                        &serde_json::json!({
                            "connections": l.connections(),
                            "bytes": l.bytes(),
                            "route_monitoring": t.route_monitoring,
                            "peer_up": t.peer_up,
                            "peer_down": t.peer_down,
                            "end_of_rib": t.end_of_rib,
                            "loc_rib": t.loc_rib.len(),
                            "pre_policy": t.pre_policy.len(),
                            "problems": t.problems,
                        }),
                    );
                }
                if !t.problems.is_empty() {
                    return Err(format!("BMP: {}", t.problems.join("; ")));
                }
                return Ok(xr_tables(&t));
            }
            Kind::Vjunos => {
                let cli = self.junos()?;
                for f in Family::ALL {
                    let afi = f.name();
                    let mut all = cli.json(&junos::table_command(f)).await?;
                    if let (Some(how), "final") = (self.short_read, tag) {
                        all = junos::shorten(&all, how)?;
                    }
                    if let Some(d) = dir.as_deref_mut() {
                        d.write(&format!("router/{tag}-rib-{afi}.json"), &all);
                    }
                    let received = cli.json(&junos::received_command(f)).await?;
                    if let Some(d) = dir.as_deref_mut() {
                        d.write(&format!("router/{tag}-received-{afi}.json"), &received);
                    }
                    let (rib, refused) = junos::tables(f, &all, &received)?;
                    ribs.insert(f, rib);
                    filtered.insert(f, refused);
                }
            }
        }
        Ok((ribs, filtered))
    }

    /// `corrected-peer` (#164): the router's OPEN to the speaker carries the
    /// wrong AS, 64511 (`local-as 64511 no-prepend replace-as` on the
    /// neighbour), which the speaker must refuse (RFC 4271 §6.2: "If the
    /// Autonomous System field of the OPEN message is unacceptable, then the
    /// Error Subcode MUST be set to Bad Peer AS"); `wrong = false` removes
    /// it again. Either change resets the session at the router.
    ///
    /// # Errors
    ///
    /// When the router refuses the change.
    pub async fn wrong_peer_as(&self, wrong: bool) -> Result<(), String> {
        match self.kind {
            Kind::Frr => {
                let line = if wrong {
                    format!("neighbor {SPEAKER_V4} local-as {WRONG_AS} no-prepend replace-as")
                } else {
                    format!("no neighbor {SPEAKER_V4} local-as {WRONG_AS}")
                };
                docker_exec(
                    &self.container,
                    &[
                        "vtysh",
                        "-c",
                        "configure terminal",
                        "-c",
                        "router bgp 64497",
                        "-c",
                        &line,
                    ],
                    Duration::from_secs(30),
                )
                .await
                .map(|_| ())
            }
            Kind::Xrd => {
                let line = if wrong {
                    format!("local-as {WRONG_AS} no-prepend replace-as")
                } else {
                    "no local-as".to_owned()
                };
                self.configure(&format!(
                    "router bgp 64497\n neighbor {SPEAKER_V4}\n  {line}\n !\n!\n"
                ))
                .await
            }
            Kind::Vjunos => {
                let what = format!("protocols bgp group speaker neighbor {SPEAKER_V4} local-as");
                self.junos()?
                    .configure(&if wrong {
                        format!("set {what} {WRONG_AS}")
                    } else {
                        format!("delete {what}")
                    })
                    .await
            }
        }
    }

    /// XRd: applies configuration lines and commits (XR's ZTP helper, as
    /// `lab/xrd/measure.py` does).
    async fn configure(&self, lines: &str) -> Result<(), String> {
        let quoted = serde_json::to_string(lines).map_err(|e| e.to_string())?;
        let script = format!("source /pkg/bin/ztp_helper.sh && xrapply_string {quoted}");
        docker_exec(
            &self.container,
            &["bash", "-c", &script],
            Duration::from_secs(120),
        )
        .await?;
        let failed = self.cli("show configuration failed").await?;
        if failed.contains("!!%") {
            return Err(format!("XR refused {lines:?}: {}", failed.trim()));
        }
        Ok(())
    }

    /// XRd: BMP route monitoring switched from Loc-RIB (and post-policy) to
    /// the pre-policy Adj-RIB-In, which XR then sends in full.
    async fn pre_policy_mode(&self) -> Result<(), String> {
        self.configure(
            "no bmp server all\nbmp server all\n route-monitoring inbound pre-policy\n!\n",
        )
        .await
    }

    /// XRd: startup configuration XR refused, if any. A refused line can
    /// leave the router without its neighbour or BMP, so a run stops on it
    /// rather than wait for a session that cannot come.
    ///
    /// # Errors
    ///
    /// When XR cannot be asked yet (still booting).
    pub async fn failed_startup_config(&self) -> Result<Option<String>, String> {
        let text = self.cli("show configuration failed startup").await?;
        let refused: Vec<&str> = text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with("!!") && !l.starts_with("---"))
            .collect();
        Ok((!refused.is_empty()).then_some(text))
    }

    /// XRd: once both families have been Established for `secs` (XR's
    /// Up/Down column), how many connections XR has established with the
    /// speaker (`show bgp neighbor`: "Connections established N").
    ///
    /// # Errors
    ///
    /// When XR cannot be asked or its answer not read.
    ///
    /// vJunos: the same from `show bgp neighbor` (its flaps and one), once
    /// the link's IPv6 address is in use too (`junos::has_direct`).
    pub async fn stable_for(&self, secs: u64) -> Result<Option<usize>, String> {
        if self.kind == Kind::Vjunos {
            let link = self
                .junos()?
                .json("show route 2001:db8:100::/64 exact table inet6.0 detail")
                .await?;
            return Ok(match self.junos_neighbor().await? {
                Some(n)
                    if n.state == "Established" && n.since >= secs && junos::has_direct(&link)? =>
                {
                    Some(n.flaps + 1)
                }
                _ => None,
            });
        }
        for f in Family::ALL {
            let text = self
                .cli(&format!("show bgp {} unicast summary", f.name()))
                .await?;
            match parse_xr_up(&text) {
                Some(up) if up >= secs => {}
                _ => return Ok(None),
            }
        }
        let text = self.cli(&format!("show bgp neighbor {SPEAKER_V4}")).await?;
        parse_connections(&text)
            .map(Some)
            .ok_or_else(|| format!("no \"Connections established\" in:\n{text}"))
    }

    /// XRd only: seconds since the BMP stream last carried anything.
    #[must_use]
    pub fn bmp_quiet(&self) -> Option<f64> {
        self.bmp.as_ref().map(BmpListener::quiet)
    }

    /// XRd only: what it installed, per family, against the accepted routes
    /// the ledger expects. Counts: BGP routes in `show route <afi> summary`
    /// and, in `show cef <afi> summary`, CEF's routes from the RIB less the
    /// RIB's routes that are not BGP's. Then `samples` prefixes, spread over
    /// the table, each in `show bgp`, `show route` and `show cef` with the
    /// speaker's address as next hop.
    ///
    /// vJunos: the whole forwarding table (`junos::installed`).
    ///
    /// # Errors
    ///
    /// Per family, why the installed state is not the expected one.
    pub async fn installed(
        &self,
        f: Family,
        accepted: &BTreeSet<Net>,
        samples: usize,
        dir: &mut RunDir,
    ) -> Result<String, String> {
        let afi = f.name();
        if self.kind == Kind::Vjunos {
            let cli = self.junos()?;
            let table = cli.json(&junos::forwarding_command(f)).await?;
            let summary = cli.json(&junos::forwarding_summary_command(f)).await?;
            dir.write(&format!("router/installed-{afi}.json"), &table);
            dir.write(&format!("router/installed-{afi}-summary.json"), &summary);
            return junos::installed(f, accepted, &table, &summary);
        }
        let rib_text = self.cli(&format!("show route {afi} summary")).await?;
        let cef_text = self.cli(&format!("show cef {afi} summary")).await?;
        dir.write(
            &format!("router/installed-{afi}-route-summary.txt"),
            &rib_text,
        );
        dir.write(
            &format!("router/installed-{afi}-cef-summary.txt"),
            &cef_text,
        );
        let (rib_bgp, rib_total) = parse_route_summary(&rib_text)?;
        let cef_rib = parse_cef_summary(&cef_text)?;
        let cef_bgp = cef_rib.checked_sub(rib_total - rib_bgp);
        let want = accepted.len() as u64;
        let mut problems = Vec::new();
        if rib_bgp != want {
            problems.push(format!("RIB holds {rib_bgp} BGP routes, want {want}"));
        }
        if cef_bgp != Some(want) {
            problems.push(format!(
                "CEF holds {cef_bgp:?} BGP routes ({cef_rib} from the RIB, {} non-BGP), want {want}",
                rib_total - rib_bgp
            ));
        }
        let hop = match f {
            Family::Ipv4 => SPEAKER_V4.to_string(),
            Family::Ipv6 => SPEAKER_V6.to_string(),
        };
        let picked = spread(accepted, samples);
        let mut text = String::new();
        for p in &picked {
            let bgp = self.show(&format!("show bgp {afi} unicast {p}")).await?;
            let route = self.show(&format!("show route {afi} {p}")).await?;
            let cef = self.show(&format!("show cef {afi} {p}")).await?;
            let _ = writeln!(
                text,
                "=== {p}\n--- show bgp\n{bgp}\n--- show route\n{route}\n--- show cef\n{cef}"
            );
            if let Err(e) = sample_ok(p, &hop, &bgp, &route, &cef) {
                problems.push(e);
            }
        }
        dir.write(&format!("router/installed-{afi}-samples.txt"), &text);
        if problems.is_empty() {
            Ok(format!(
                "RIB and CEF hold {want} BGP routes; {} sampled prefixes in BGP, RIB and CEF via {hop}",
                picked.len()
            ))
        } else {
            Err(problems.into_iter().take(10).collect::<Vec<_>>().join("; "))
        }
    }
}

/// XR's two tables, each with as many of the speaker's prefixes as XR's own
/// count of it: a list that is an error, or cut short, is not an empty table.
fn xr_held(
    f: Family,
    rib: &str,
    cef: &str,
    rib_count: &str,
    cef_count: &str,
) -> Result<Held, String> {
    let (selected, fib) = (xr_prefixes(f, rib), xr_prefixes(f, cef));
    let (bgp, total) = parse_route_summary(rib_count)?;
    let in_cef = parse_cef_summary(cef_count)?.checked_sub(total - bgp);
    if selected.len() as u64 != bgp || Some(fib.len() as u64) != in_cef {
        return Err(format!(
            "{}: {} routes listed where XR counts {bgp}, and {} in CEF where it counts {in_cef:?}: not the whole table",
            f.name(),
            selected.len(),
            fib.len()
        ));
    }
    Ok(Held {
        selected,
        stale: 0,
        fib: Some(fib),
    })
}

/// The scenarios' prefixes of `f` named in `show route <afi> bgp` or `show
/// cef <afi>`: the lab's own ranges, 198.18.0.0/15 and 2001:db8::/32 less
/// the link's 2001:db8:100::/48.
fn xr_prefixes(f: Family, text: &str) -> BTreeSet<Net> {
    let range = |s: &str| Net::parse(s).expect("a valid range");
    let (within, link) = match f {
        Family::Ipv4 => (range("198.18.0.0/15"), None),
        Family::Ipv6 => (range("2001:db8::/32"), Some(range("2001:db8:100::/48"))),
    };
    text.split_whitespace()
        .filter_map(|w| Net::parse(w).ok())
        .filter(|p| within.covers(p) && !link.is_some_and(|l| l.covers(p)))
        .collect()
}

/// `n` prefixes evenly spaced over `set` (all of them if fewer).
pub(crate) fn spread(set: &BTreeSet<Net>, n: usize) -> Vec<Net> {
    let v: Vec<Net> = set.iter().copied().collect();
    if v.len() <= n {
        return v;
    }
    (0..n).map(|i| v[i * v.len() / n]).collect()
}

/// One sampled prefix: BGP has it from the speaker as best path, the RIB
/// has it from BGP, and CEF has it, each with the speaker's address as next
/// hop.
fn sample_ok(p: &Net, hop: &str, bgp: &str, route: &str, cef: &str) -> Result<(), String> {
    if !(bgp.contains(&format!("{hop} from {SPEAKER_V4}")) && bgp.contains("best")) {
        return Err(format!(
            "{p}: `show bgp` has no best path from {SPEAKER_V4} via {hop}"
        ));
    }
    if !(route.contains("Known via \"bgp") && route.contains(hop)) {
        return Err(format!("{p}: `show route` has no BGP route via {hop}"));
    }
    if !(cef.contains(&p.to_string()) && cef.contains(&format!("via {hop}"))) {
        return Err(format!("{p}: `show cef` has no entry via {hop}"));
    }
    Ok(())
}

/// The speaker's row of `show bgp <afi> unicast summary`: the last column
/// is a prefix count when Established, else the state's name.
fn parse_xr_summary(text: &str) -> Option<(String, u64)> {
    let me = SPEAKER_V4.to_string();
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() >= 10 && f[0] == me {
            let last = f[9..].join(" ");
            Some(match last.parse::<u64>() {
                Ok(n) => ("Established".to_owned(), n),
                Err(_) => (last, 0),
            })
        } else {
            None
        }
    })
}

/// Seconds the speaker's session has been Established, from the Up/Down
/// column of `show bgp <afi> unicast summary` (`hh:mm:ss`; longer forms such
/// as `1d02h` count as long enough). None unless Established.
fn parse_xr_up(text: &str) -> Option<u64> {
    let me = SPEAKER_V4.to_string();
    let f: Vec<&str> = text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|f| f.len() >= 10 && f[0] == me)?;
    f[9].parse::<u64>().ok()?;
    let parts: Vec<u64> = f[8].split(':').filter_map(|x| x.parse().ok()).collect();
    match parts[..] {
        [h, m, s] => Some(h * 3600 + m * 60 + s),
        _ => Some(u64::MAX),
    }
}

/// "Connections established N; dropped M" in `show bgp neighbor`.
fn parse_connections(text: &str) -> Option<usize> {
    let rest = text.split("Connections established ").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// (BGP routes, all routes) in `show route <afi> summary`.
fn parse_route_summary(text: &str) -> Result<(u64, u64), String> {
    let num = |prefix: &str| {
        text.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let skip = prefix.split_whitespace().count();
            (l.starts_with(prefix) && f.len() > skip)
                .then(|| f[skip].parse::<u64>().ok())
                .flatten()
        })
    };
    match (num("bgp 64497"), num("Total")) {
        (Some(b), Some(t)) => Ok((b, t)),
        // No BGP route installed: XR lists no bgp line.
        (None, Some(t)) => Ok((0, t)),
        _ => Err(format!("`show route summary` has no Total line:\n{text}")),
    }
}

/// CEF's routes from the RIB (`N rib, M lsd` in `show cef <afi> summary`).
fn parse_cef_summary(text: &str) -> Result<u64, String> {
    text.lines()
        .find_map(|l| {
            let l = l.trim();
            let (n, rest) = l.split_once(' ')?;
            rest.starts_with("rib,").then(|| n.parse().ok()).flatten()
        })
        .ok_or_else(|| format!("`show cef summary` has no rib count:\n{text}"))
}

/// A listener for XRd's BMP client: every connection's bytes go to a file
/// of their own (`bmp/conn-N.raw`), read again whole for each fold.
pub struct BmpListener {
    dir: PathBuf,
    conns: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    /// `now()` of the last byte, as f64 bits.
    last: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for BmpListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl BmpListener {
    /// Binds [`BMP_LISTEN`] and accepts connections until dropped.
    ///
    /// # Errors
    ///
    /// When the address cannot be bound (the management network is not up).
    pub async fn start(dir: &Path) -> Result<Self, String> {
        let dir = dir.join("bmp");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let listener = tokio::net::TcpListener::bind(BMP_LISTEN)
            .await
            .map_err(|e| format!("BMP listener on {BMP_LISTEN}: {e}"))?;
        let conns = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let last = Arc::new(AtomicU64::new(now().to_bits()));
        let (n_conns, n_bytes, last_at, conn_dir) =
            (conns.clone(), bytes.clone(), last.clone(), dir.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = n_conns.fetch_add(1, Ordering::SeqCst) + 1;
                let path = conn_dir.join(format!("conn-{n}.raw"));
                let (n_bytes, last_at) = (n_bytes.clone(), last_at.clone());
                tokio::spawn(async move {
                    let Ok(mut file) = std::fs::File::create(&path) else {
                        return;
                    };
                    let mut buf = vec![0u8; 1 << 20];
                    while let Ok(got) = sock.read(&mut buf).await {
                        if got == 0 {
                            break;
                        }
                        if std::io::Write::write_all(&mut file, &buf[..got]).is_err() {
                            break;
                        }
                        n_bytes.fetch_add(got as u64, Ordering::SeqCst);
                        last_at.store(now().to_bits(), Ordering::SeqCst);
                    }
                });
            }
        });
        Ok(Self {
            dir,
            conns,
            bytes,
            last,
            task,
        })
    }

    #[must_use]
    pub fn connections(&self) -> u64 {
        self.conns.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn quiet(&self) -> f64 {
        now() - f64::from_bits(self.last.load(Ordering::SeqCst))
    }

    /// Waits for a dump after `before` bytes: until the stream has grown and
    /// then been quiet for longer than XR's route-monitoring advertisement
    /// interval (15 s, `show bgp bmp server`), at most 600 s.
    async fn wait_dump(&self, before: u64) -> Result<(), String> {
        let deadline = now() + 600.0;
        loop {
            if self.bytes() > before && self.quiet() >= 20.0 {
                return Ok(());
            }
            if now() > deadline {
                return Err(format!(
                    "BMP: no complete pre-policy dump within 600 s ({} bytes after the switch)",
                    self.bytes() - before
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// The tables the latest connection describes. A new BMP session
    /// starts with a full dump (RFC 7854 §3.3), so earlier ones are not
    /// needed.
    async fn tables(&self, tag: &str) -> Result<bmp::Tables, String> {
        let n = self.connections();
        if n == 0 {
            return Err("XRd never connected to the BMP listener".into());
        }
        let raw = std::fs::read(self.dir.join(format!("conn-{n}.raw")))
            .map_err(|e| format!("BMP stream: {e}"))?;
        let (msgs, tail) = bmp::split(&raw)?;
        let pcap = self.dir.join(format!("{tag}-bgp.pcap"));
        {
            let mut f =
                std::io::BufWriter::new(std::fs::File::create(&pcap).map_err(|e| e.to_string())?);
            bmp::bgp_pcap(&msgs, &mut f)?;
            std::io::Write::flush(&mut f).map_err(|e| e.to_string())?;
        }
        let cap = decode_bmp_pcap(&self.dir, tag).await?;
        let mut t = bmp::fold(&msgs, &cap);
        if tail > 0 {
            // A message still arriving is not an error, but a read that
            // ends mid-message is not the whole table.
            t.problems
                .push(format!("BMP stream ends {tail} bytes into a message"));
        }
        Ok(t)
    }
}

/// XR's tables from its BMP view: Loc-RIB as what it selected, and what its
/// pre-policy Adj-RIB-In holds besides as what it refused.
fn xr_tables(t: &bmp::Tables) -> Tables {
    let mut ribs = BTreeMap::new();
    let mut filtered = BTreeMap::new();
    for f in Family::ALL {
        let routes: BTreeMap<Net, PeerRoute> = t
            .loc_rib
            .iter()
            .filter(|(p, _)| p.family() == f)
            .map(|(p, r)| (*p, r.clone()))
            .collect();
        // Received but not selected: refused by the import
        // policy (the lab has one peer, so nothing else can
        // displace the speaker's route).
        let refused: BTreeMap<Net, PeerRoute> = t
            .pre_policy
            .iter()
            .filter(|(p, _)| p.family() == f && !routes.contains_key(p))
            .map(|(p, r)| (*p, r.clone()))
            .collect();
        ribs.insert(
            f,
            Rib {
                routes,
                unselected: Vec::new(),
                stale: std::collections::BTreeSet::new(),
            },
        );
        filtered.insert(f, refused);
    }
    (ribs, filtered)
}

/// tshark's decoding of `{tag}-bgp.pcap` in `dir`, which [`bmp::bgp_pcap`]
/// wrote.
async fn decode_bmp_pcap(dir: &Path, tag: &str) -> Result<wire::Capture, String> {
    let mount = format!("{}:/c:ro", dir.display());
    let name = format!("/c/{tag}-bgp.pcap");
    let out = run_ok(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            &name,
            // RFC 9069 §5.4.1: "Loc-RIB Route Monitoring messages MUST
            // use a 4-byte ASN encoding"; the A flag is clear on the
            // pre-policy stream too (checked in bmp::split's callers).
            "-o",
            "bgp.asn_len:4",
            "-Y",
            "bgp",
            "-T",
            "json",
            "--no-duplicate-keys",
            "-J",
            "frame ip tcp bgp",
        ],
        Duration::from_secs(3600),
    )
    .await?;
    wire::decode(out.stdout.as_bytes())
}

/// One family's table and refused routes as [`Router::read`] saved them under
/// `tag` in a run directory, for a router read by its CLI's JSON. For
/// `ironbgp-lab rejudge`.
///
/// # Errors
///
/// A file that is missing or does not parse, or a router read over BMP, whose
/// tables are not saved ([`recorded_xr_tables`]).
pub fn recorded_family(
    run_dir: &Path,
    kind: Kind,
    tag: &str,
    f: Family,
) -> Result<(Rib, BTreeMap<Net, PeerRoute>), String> {
    let afi = f.name();
    let read = |what: &str| {
        let name = format!("router/{tag}-{what}-{afi}.json");
        std::fs::read_to_string(run_dir.join(&name)).map_err(|e| format!("{name}: {e}"))
    };
    let tables = match kind {
        Kind::Frr => rib::parse_rib(&read("rib")?)
            .and_then(|rib| Ok((rib, rib::parse_filtered(&read("filtered")?)?))),
        Kind::Vjunos => junos::tables(f, &read("rib")?, &read("received")?),
        Kind::Xrd => Err("XRd's tables are its BMP stream".into()),
    };
    tables.map_err(|e| format!("router/{tag}, {afi}: {e}"))
}

/// XR's tables as a recorded run's BMP stream (`bmp/` of its run
/// directory) gave them at its final read: Loc-RIB from `final-bgp.pcap`
/// and the pre-policy view from `final-pre-bgp.pcap`, each folded with the
/// stream's messages up to the last one that pcap holds. Messages without
/// a PDU after that one (a Peer Down) are not in either, so a stream that
/// ends in one is read as before it. For `ironbgp-lab rejudge`.
///
/// # Errors
///
/// A stream or pcap that cannot be read, or what the BMP view could not
/// read (`bmp::Tables::problems`).
pub async fn recorded_xr_tables(bmp_dir: &Path) -> Result<Tables, String> {
    let n = (1..10_000)
        .take_while(|i| bmp_dir.join(format!("conn-{i}.raw")).exists())
        .last()
        .ok_or("no BMP stream recorded")?;
    let raw = std::fs::read(bmp_dir.join(format!("conn-{n}.raw"))).map_err(|e| e.to_string())?;
    let (msgs, _) = bmp::split(&raw)?;
    let read = |cap: &wire::Capture| {
        let upto = cap
            .msgs
            .iter()
            .map(|m| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let i = (m.t - f64::from(bmp::T0)).round() as usize;
                i + 1
            })
            .max()
            .unwrap_or(0)
            .min(msgs.len());
        bmp::fold(&msgs[..upto], cap)
    };
    let mut t = read(&decode_bmp_pcap(bmp_dir, "final").await?);
    let p = read(&decode_bmp_pcap(bmp_dir, "final-pre").await?);
    t.pre_policy = p.pre_policy;
    t.problems.extend(p.problems);
    if !t.problems.is_empty() {
        return Err(format!("BMP: {}", t.problems.join("; ")));
    }
    Ok(xr_tables(&t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_routers_own_line() {
        let frr = "\nFRRouting 10.7.1_git (router) on Linux(7.2).\nCopyright\n";
        assert_eq!(
            version_line(Kind::Frr, frr).unwrap(),
            "FRRouting 10.7.1_git"
        );
        let junos = "Hostname: r\nModel: x\nJunos: 26.2R1\n";
        assert_eq!(version_line(Kind::Vjunos, junos).unwrap(), "Junos: 26.2R1");
        assert_eq!(version_line(Kind::Xrd, "\nOther 1\nb").unwrap(), "Other 1");
        assert!(version_line(Kind::Xrd, " \n").is_err());
    }

    #[test]
    fn a_failed_read_is_not_the_routers_detection() {
        // Codex on #615: a CLI error must not be read as "session down".
        assert_eq!(reports_down(&Err("vtysh: timeout".into())), None);
        let mut s = Summary::new();
        for f in Family::ALL {
            s.insert(f, ("Established".into(), 1));
        }
        assert_eq!(reports_down(&Ok(s.clone())), Some(false));
        s.insert(Family::Ipv6, ("Active".into(), 0));
        assert_eq!(reports_down(&Ok(s)), Some(true));
        // An empty summary (no neighbor row) is a session down, not an error.
        assert_eq!(reports_down(&Ok(Summary::new())), Some(true));
    }

    #[test]
    fn xr_summary_row() {
        // `show bgp ipv4 unicast summary` as XRd 25.2 prints it (spacing
        // from the xrd lab's runs).
        let up = "Neighbor        Spk    AS MsgRcvd MsgSent   TblVer  InQ OutQ  Up/Down  St/PfxRcd\n198.51.100.2      0 64496      12       5      101    0    0 00:01:02         42\n";
        assert_eq!(parse_xr_summary(up), Some(("Established".into(), 42)));
        let idle = "198.51.100.2      0 64496       0       0        0    0    0 00:00:10 Idle\n";
        assert_eq!(parse_xr_summary(idle), Some(("Idle".into(), 0)));
        assert_eq!(parse_xr_summary("nothing"), None);
    }

    #[test]
    fn xr_uptime_and_connections() {
        let up =
            "198.51.100.2      0 64496      12       5      101    0    0 00:01:02         42\n";
        assert_eq!(parse_xr_up(up), Some(62));
        let idle = "198.51.100.2      0 64496       0       0        0    0    0 00:00:10 Idle\n";
        assert_eq!(parse_xr_up(idle), None);
        let long =
            "198.51.100.2      0 64496      12       5      101    0    0 1d02h         42\n";
        assert_eq!(parse_xr_up(long), Some(u64::MAX));
        assert_eq!(
            parse_connections("  Connections established 2; dropped 1\n"),
            Some(2)
        );
        assert_eq!(parse_connections("nothing"), None);
    }

    #[test]
    fn route_and_cef_summaries() {
        let rib = "Route Source                     Routes     Backup     Deleted     Memory(bytes)\nconnected                        1          0          0           240\nlocal                            1          0          0           240\nbgp 64497                        1000       0          0           240000\nTotal                            1002       0          0           240480\n";
        assert_eq!(parse_route_summary(rib).unwrap(), (1000, 1002));
        let none = "local                            1          0          0           240\nTotal                            2          0          0           480\n";
        assert_eq!(parse_route_summary(none).unwrap(), (0, 2));
        let cef = "  Prefixes: 1010 total\n    1002 rib, 0 lsd, 0:0 aib, 0 internal, 8 default, 0 lsm, 0 ipv6\n";
        assert_eq!(parse_cef_summary(cef).unwrap(), 1002);
        assert!(parse_cef_summary("").is_err());
    }

    #[test]
    fn a_list_short_of_xrs_count_is_not_an_empty_table() {
        let rib = "B    198.18.0.1/32 [20/0] via 198.51.100.2, 00:00:05\nB    198.18.0.2/32 [20/0] via 198.51.100.2, 00:00:05\n";
        let cef = "198.18.0.1/32  198.51.100.2/32  <recursive>\n198.18.0.2/32  198.51.100.2/32  <recursive>\n";
        let routes = |bgp: u64| format!("bgp 64497   {bgp} 0 0 0\nTotal   {} 0 0 0\n", bgp + 2);
        let in_cef = |n: u64| format!("    {n} rib, 0 lsd, 2 aib\n");
        let held = |rib: &str, cef: &str, bgp: u64, n: u64| {
            xr_held(Family::Ipv4, rib, cef, &routes(bgp), &in_cef(n))
        };
        let h = held(rib, cef, 2, 4).unwrap();
        assert_eq!((h.selected.len(), h.fib.unwrap().len()), (2, 2));
        // Nothing held, and XR counts nothing.
        let gone = held("% No matching routes found\n", "", 0, 2).unwrap();
        assert!(gone.selected.is_empty() && gone.fib.unwrap().is_empty());
        // A refused command, and a reply cut short, in either table.
        assert!(held("% Invalid input\n", cef, 2, 4).is_err());
        assert!(held(rib, "", 2, 4).is_err());
        assert!(held(rib.lines().next().unwrap(), cef, 2, 4).is_err());
        assert!(xr_held(Family::Ipv4, "", "", "", "").is_err());
    }

    #[test]
    fn samples_spread_and_judge() {
        let set: BTreeSet<Net> = (0..10)
            .map(|i| Net::parse(&format!("198.18.0.{i}/32")).unwrap())
            .collect();
        assert_eq!(spread(&set, 3).len(), 3);
        assert_eq!(spread(&set, 30).len(), 10);
        let p = Net::parse("198.18.0.1/32").unwrap();
        let bgp = "Paths: (1 available, best #1)\n  64496\n    198.51.100.2 from 198.51.100.2 (198.51.100.2)\n      Origin IGP, localpref 100, valid, external, best, group-best\n";
        let route = "Routing entry for 198.18.0.1/32\n  Known via \"bgp 64497\", distance 20\n  Routing Descriptor Blocks\n    198.51.100.2, from 198.51.100.2, BGP external\n";
        let cef = "198.18.0.1/32, version 7, internal 0x5000001\n   via 198.51.100.2/32, 3 dependencies, recursive\n";
        assert!(sample_ok(&p, "198.51.100.2", bgp, route, cef).is_ok());
        assert!(sample_ok(&p, "198.51.100.2", bgp, route, "%  Prefix not found").is_err());
        assert!(sample_ok(&p, "198.51.100.2", "", route, cef).is_err());
    }
}
