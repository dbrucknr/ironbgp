//! What Juniper vJunos-router holds, read from Junos's own structured
//! output (`| display json`) over SSH: the routing table, the routes as
//! received before the import policy, the session, and the forwarding table
//! (`lab/vjunos-judge/README.md`).
//!
//! **Completeness.** Junos's CLI exits 0 whatever happens, so the exit
//! status says only whether SSH carried the reply. A read counts as whole
//! when all of these hold; anything else is an error, which fails the run:
//!
//! 1. the reply is one JSON document, closed, with nothing after it, for the
//!    table asked for (`parse_table`; a refused command answers with text);
//! 2. the document holds as many destinations, routes, active routes and
//!    hidden routes as Junos's own header of that table says it has. The
//!    table is asked for with every protocol and every hidden route, so that
//!    the header and the body count the same things;
//! 3. the routes as received ([`tables`]) are those of the speaker in the
//!    table: the two replies, made apart, name the same prefixes.
//!
//! Nothing of ironbgp's own codec is used: Junos decoded the session, and
//! this module reads what it printed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde_json::Value;

use super::model::{Family, Net, Origin, PeerRoute, SPEAKER_V4};
use super::rib::Rib;
use crate::exec::{run, run_ok};

/// The placeholder in `router/vjunos.conf` that the run's public key replaces.
pub const KEY_PLACEHOLDER: &str = "LAB_SSH_PUBLIC_KEY";

/// The reason Junos gives for a route its import policy refused.
const REFUSED_BY_POLICY: &str = "Rejected by import policy";

/// Junos's name of `f`'s unicast table.
#[must_use]
pub fn table(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "inet.0",
        Family::Ipv6 => "inet6.0",
    }
}

/// Junos's name of `f` in the forwarding table commands.
fn inet(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "inet",
        Family::Ipv6 => "inet6",
    }
}

/// Junos's name of `f`'s unicast NLRI.
fn nlri(f: Family) -> &'static str {
    match f {
        Family::Ipv4 => "inet-unicast",
        Family::Ipv6 => "inet6-unicast",
    }
}

/// The commands [`tables`] reads.
#[must_use]
pub fn table_command(f: Family) -> String {
    format!("show route table {} all detail", table(f))
}

#[must_use]
pub fn received_command(f: Family) -> String {
    format!(
        "show route receive-protocol bgp {SPEAKER_V4} table {} all detail",
        table(f)
    )
}

/// The least time between two SSH connections' starts. Junos refuses new
/// ones past a limit per minute (150 by default), and refuses them until the
/// count falls: a scenario that asks every fraction of a second whether the
/// session is back would lose the router for the rest of the run.
const PACE: Duration = Duration::from_millis(500);

/// The router's CLI over SSH, with a key made for the run.
#[derive(Debug)]
pub struct Cli {
    address: String,
    key: PathBuf,
    /// When the next connection may start.
    next: tokio::sync::Mutex<tokio::time::Instant>,
}

impl Cli {
    #[must_use]
    pub fn new(address: String, key: PathBuf) -> Self {
        Self {
            address,
            key,
            next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }

    /// Waits for this connection's turn, `PACE` after the last one's.
    async fn turn(&self) {
        let mut next = self.next.lock().await;
        tokio::time::sleep_until(*next).await;
        *next = tokio::time::Instant::now() + PACE;
    }

    /// Makes the run's key at `key` and returns its public half.
    ///
    /// # Errors
    ///
    /// When `ssh-keygen` fails.
    pub async fn make_key(key: &Path) -> Result<String, String> {
        let path = key.display().to_string();
        run_ok(
            "ssh-keygen",
            &[
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "ironbgp-lab",
                "-f",
                &path,
            ],
            Duration::from_secs(30),
        )
        .await?;
        std::fs::read_to_string(key.with_extension("pub"))
            .map(|s| s.trim().to_owned())
            .map_err(|e| format!("{path}.pub: {e}"))
    }

    /// Junos's answer to `cmd`: its standard output.
    ///
    /// # Errors
    ///
    /// When SSH does not carry the whole reply (status 255 when the
    /// connection is lost), or Junos writes to standard error.
    pub async fn raw(&self, cmd: &str) -> Result<String, String> {
        let key = self.key.display().to_string();
        let who = format!("lab@{}", self.address);
        self.turn().await;
        let o = run(
            "ssh",
            &[
                "-F",
                "/dev/null",
                "-i",
                &key,
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "BatchMode=yes",
                // The router is made for the run, with host keys of its own.
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                &who,
                cmd,
            ],
            Duration::from_secs(900),
        )
        .await?;
        if !o.success() {
            return Err(format!(
                "ssh {cmd:?} exited {:?}: {}",
                o.status,
                o.stderr.trim()
            ));
        }
        if !o.stderr.trim().is_empty() {
            return Err(format!("Junos on {cmd:?}: {}", o.stderr.trim()));
        }
        Ok(o.stdout)
    }

    /// `cmd`'s answer as JSON text, unparsed.
    ///
    /// # Errors
    ///
    /// As [`Cli::raw`].
    pub async fn json(&self, cmd: &str) -> Result<String, String> {
        self.raw(&format!("{cmd} | display json | no-more")).await
    }

    /// An operational command that changes something: its answer must hold
    /// `done`, since a refused one exits 0 too.
    ///
    /// # Errors
    ///
    /// When it does not.
    pub async fn act(&self, cmd: &str, done: &str) -> Result<(), String> {
        did(&self.raw(cmd).await?, done).map_err(|e| format!("Junos on {cmd:?}: {e}"))
    }

    /// Applies configuration statements and commits them.
    ///
    /// # Errors
    ///
    /// When Junos refuses a statement or the commit.
    pub async fn configure(&self, statements: &str) -> Result<(), String> {
        self.act(
            &format!("configure; {statements}; commit and-quit"),
            "commit complete",
        )
        .await
    }
}

/// Whether `out`, a command's answer, says it did it (`done`) and holds no
/// error line.
fn did(out: &str, done: &str) -> Result<(), String> {
    let refused = out.lines().any(|l| l.trim_start().starts_with("error:"));
    if out.contains(done) && !refused {
        Ok(())
    } else {
        Err(out.trim().to_owned())
    }
}

/// One element of Junos's JSON: `{"data": ...}`, or `{}` when empty.
#[derive(Debug, Deserialize)]
struct Cell {
    #[serde(default)]
    data: Value,
}

/// The text of an element that must appear exactly once.
fn one<'a>(cells: &'a [Cell], what: &str) -> Result<&'a str, String> {
    match cells {
        [c] => c
            .data
            .as_str()
            .ok_or_else(|| format!("{what}: {:?} is not text", c.data)),
        _ => Err(format!("{what}: {} values, want one", cells.len())),
    }
}

fn number(cells: &[Cell], what: &str) -> Result<usize, String> {
    let s = one(cells, what)?;
    s.parse().map_err(|_| format!("{what}: {s:?}"))
}

#[derive(Deserialize)]
struct RouteReply {
    #[serde(rename = "route-information")]
    info: Vec<RouteInformation>,
}

#[derive(Deserialize)]
struct RouteInformation {
    #[serde(rename = "route-table", default)]
    tables: Vec<RouteTable>,
}

#[derive(Deserialize)]
struct RouteTable {
    #[serde(rename = "table-name")]
    name: Vec<Cell>,
    #[serde(rename = "destination-count")]
    destinations: Vec<Cell>,
    #[serde(rename = "total-route-count")]
    total: Vec<Cell>,
    #[serde(rename = "active-route-count")]
    active: Vec<Cell>,
    #[serde(rename = "hidden-route-count")]
    hidden: Vec<Cell>,
    /// Absent when the table is empty.
    #[serde(default)]
    rt: Vec<Rt>,
}

#[derive(Deserialize)]
struct Rt {
    #[serde(rename = "rt-destination")]
    destination: Vec<Cell>,
    #[serde(rename = "rt-prefix-length")]
    length: Vec<Cell>,
    #[serde(rename = "rt-entry-count")]
    count: Vec<Cell>,
    #[serde(rename = "rt-entry")]
    entries: Vec<Entry>,
}

/// One route's elements by name. A name given twice in one object is an
/// error: JSON readers keep one of the two silently, and either could be
/// the wrong one.
#[derive(Debug)]
struct Entry(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Entry;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a route's elements")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Entry, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((k, v)) = m.next_entry::<String, Value>()? {
                    if out.contains_key(&k) {
                        return Err(A::Error::custom(format!("{k} given twice")));
                    }
                    out.insert(k, v);
                }
                Ok(Entry(out))
            }
        }
        d.deserialize_map(V)
    }
}

impl Entry {
    /// The text of element `k`, if there is one; more than one is an error.
    fn text(&self, k: &str) -> Result<Option<&str>, String> {
        let Some(v) = self.0.get(k) else {
            return Ok(None);
        };
        match v.as_array().map(Vec::as_slice) {
            Some([x]) => Ok(x.get("data").and_then(Value::as_str)),
            Some(a) => Err(format!("{k}: {} values, want one", a.len())),
            None => Err(format!("{k}: not a list")),
        }
    }

    fn is_active(&self) -> Result<bool, String> {
        Ok(self.text("active-tag")? == Some("*"))
    }

    fn is_hidden(&self) -> bool {
        self.0.contains_key("hidden-reason")
    }

    fn is_stale(&self) -> Result<bool, String> {
        Ok(self
            .text("bgp-rt-flag")?
            .is_some_and(|f| f.split_whitespace().any(|w| w == "Stale")))
    }

    /// ORIGIN, AS_PATH, MED (`med`: the element that holds it), communities
    /// and large communities as Junos prints them, with `next_hop` given.
    fn route(&self, med: &str, next_hop: IpAddr) -> Result<PeerRoute, String> {
        let mut other = Vec::new();
        let attrs = self
            .0
            .get("bgp-path-attributes")
            .and_then(|v| v.pointer("/0"))
            .and_then(Value::as_object)
            .ok_or("no bgp-path-attributes")?;
        // Anything Junos lists beside the AS path (an aggregator, an
        // attribute it does not know) is something the speaker never sends.
        other.extend(
            attrs
                .keys()
                .filter(|k| *k != "attr-as-path-effective")
                .cloned(),
        );
        let path = attrs
            .get("attr-as-path-effective")
            .and_then(|v| v.pointer("/0/attr-value/0/data"))
            .and_then(Value::as_str)
            .ok_or("no AS path")?;
        // "64496 I": the path, then the origin. An empty path is the origin
        // alone.
        let (as_path, origin) = path.trim().rsplit_once(' ').unwrap_or(("", path.trim()));
        let origin = match origin {
            "I" => Origin::Igp,
            "E" => Origin::Egp,
            "?" => Origin::Incomplete,
            o => return Err(format!("origin {o:?} in {path:?}")),
        };
        let med = self
            .text(med)?
            .map(|m| m.parse::<u32>().map_err(|_| format!("MED {m:?}")))
            .transpose()?;
        let mut communities = BTreeSet::new();
        let mut large = BTreeSet::new();
        for c in self
            .0
            .get("communities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| x.get("community"))
            .filter_map(Value::as_array)
            .flatten()
        {
            let c = c
                .get("data")
                .and_then(Value::as_str)
                .ok_or("a community without text")?;
            match parse_community(c) {
                Some(Community::Standard(v)) => {
                    communities.insert(v);
                }
                Some(Community::Large(v)) => {
                    large.insert(v);
                }
                None => other.push(format!("community {c}")),
            }
        }
        Ok(PeerRoute {
            origin,
            as_path: as_path.trim().to_owned(),
            next_hop,
            med,
            // As at FRR: whether a LOCAL_PREF came over the wire is judged
            // from the capture.
            local_pref: None,
            communities,
            large,
            other,
        })
    }
}

#[derive(Debug, PartialEq)]
enum Community {
    Standard(u32),
    Large([u32; 3]),
}

/// `64496:666`, or `large:64496:1:2`. Anything else (a well-known name, an
/// extended community) is `None`.
fn parse_community(c: &str) -> Option<Community> {
    let parts: Vec<&str> = c.split(':').collect();
    match parts[..] {
        [a, b] => {
            let (a, b): (u16, u16) = (a.parse().ok()?, b.parse().ok()?);
            Some(Community::Standard((u32::from(a) << 16) | u32::from(b)))
        }
        ["large", a, b, d] => Some(Community::Large([
            a.parse().ok()?,
            b.parse().ok()?,
            d.parse().ok()?,
        ])),
        _ => None,
    }
}

/// One table's routes, by prefix, as Junos printed them.
struct Parsed {
    routes: BTreeMap<Net, Vec<Entry>>,
    /// Junos's own count of the table's routes, every protocol.
    total: usize,
}

/// Reads one `show route ... all detail | display json` reply about `name`.
/// `whole`: the command asked for the whole table, so the body must hold
/// what the header counts.
fn parse_table(text: &str, name: &str, whole: bool) -> Result<Parsed, String> {
    let reply: RouteReply = serde_json::from_str(text).map_err(|e| {
        format!(
            "{name}: not one whole JSON reply ({} bytes): {e}",
            text.len()
        )
    })?;
    let mut tables: Vec<RouteTable> = reply.info.into_iter().flat_map(|i| i.tables).collect();
    let t = match tables.len() {
        1 => tables.remove(0),
        n => return Err(format!("{name}: {n} tables in the reply, want one")),
    };
    let got = one(&t.name, "table-name")?;
    if got != name {
        return Err(format!("asked for {name}, answered with {got}"));
    }
    let total = number(&t.total, "total-route-count")?;
    let mut routes = BTreeMap::new();
    let (mut n, mut active, mut hidden) = (0, 0, 0);
    for rt in t.rt {
        let key = format!(
            "{}/{}",
            one(&rt.destination, "rt-destination")?,
            one(&rt.length, "rt-prefix-length")?
        );
        let p = Net::parse(&key)?;
        let says = number(&rt.count, "rt-entry-count")?;
        if says != rt.entries.len() {
            return Err(format!(
                "{name}: {p} has {} route(s), Junos counts {says}",
                rt.entries.len()
            ));
        }
        for e in &rt.entries {
            n += 1;
            active += usize::from(e.is_active().map_err(|e| format!("{p}: {e}"))?);
            hidden += usize::from(e.is_hidden());
        }
        if routes.insert(p, rt.entries).is_some() {
            return Err(format!("{name}: {p} listed twice"));
        }
    }
    if whole {
        for (what, says, holds) in [
            (
                "destinations",
                number(&t.destinations, "destination-count")?,
                routes.len(),
            ),
            ("routes", total, n),
            (
                "active routes",
                number(&t.active, "active-route-count")?,
                active,
            ),
            (
                "hidden routes",
                number(&t.hidden, "hidden-route-count")?,
                hidden,
            ),
        ] {
            if says != holds {
                return Err(format!(
                    "{name}: the reply holds {holds} {what}, Junos counts {says}: not the whole table"
                ));
            }
        }
    }
    Ok(Parsed { routes, total })
}

/// What Junos selected from the speaker and what its import policy refused,
/// for one family, from [`table_command`]'s and [`received_command`]'s
/// replies.
///
/// A selected route's attributes are those of the routing table; its next
/// hop is the one received, since the import policy replaced it with
/// `discard`. A selected route that does not discard, or whose attributes
/// differ from those received, says so in `other`, which no expected route
/// has. A route hidden for any reason but the import policy's, one held and
/// not selected, and one from another source are `unselected`.
///
/// # Errors
///
/// When either reply is not whole, or the two do not name the same routes.
pub fn tables(
    f: Family,
    table_text: &str,
    received_text: &str,
) -> Result<(Rib, BTreeMap<Net, PeerRoute>), String> {
    let name = table(f);
    let all = parse_table(table_text, name, true)?;
    let mut received = parse_table(received_text, name, false)?;
    if received.total != all.total {
        return Err(format!(
            "{name}: {} routes at the first read, {} at the second: it changed in between",
            all.total, received.total
        ));
    }
    let speaker = SPEAKER_V4.to_string();
    let mut rib = Rib::default();
    let mut refused = BTreeMap::new();
    for (p, entries) in all.routes {
        let ctx = |e: String| format!("{name}: {p}: {e}");
        for e in entries {
            if e.text("protocol-name").map_err(ctx)? != Some("BGP") {
                continue;
            }
            if e.text("gateway").map_err(ctx)? != Some(&speaker) {
                rib.unselected.push(format!("{p} (not from the speaker)"));
                continue;
            }
            let r = received
                .routes
                .remove(&p)
                .ok_or_else(|| ctx("in the table, not among the routes received".into()))?;
            let [r] = &r[..] else {
                return Err(ctx(format!("received {} times", r.len())));
            };
            let hop =
                r.0.get("nh")
                    .and_then(|v| v.pointer("/0/to/0/data"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| ctx("no next hop received".into()))?
                    .parse::<IpAddr>()
                    .map_err(|e| ctx(e.to_string()))?;
            let was = r.route("med", hop).map_err(ctx)?;
            let mut now = e.route("metric", hop).map_err(ctx)?;
            if now != was {
                now.other.push(format!("received as {was:?}"));
            }
            if e.is_stale().map_err(ctx)? {
                rib.stale.insert(p);
            }
            match (
                e.is_active().map_err(ctx)?,
                e.text("hidden-reason").map_err(ctx)?,
            ) {
                (true, None) => {
                    let nh =
                        e.0.get("nhh")
                            .and_then(|v| v.pointer("/0/nh-type/0/data"))
                            .and_then(Value::as_str);
                    if nh != Some("Discard") {
                        now.other.push(format!("next hop type {nh:?}, not Discard"));
                    }
                    rib.routes.insert(p, now);
                }
                (false, Some(REFUSED_BY_POLICY)) => {
                    refused.insert(p, now);
                }
                (_, Some(why)) => rib.unselected.push(format!("{p} (hidden: {why})")),
                (false, None) => rib.unselected.push(p.to_string()),
            }
        }
    }
    if let Some(p) = received.routes.keys().next() {
        return Err(format!(
            "{name}: {} route(s) received and not in the table, e.g. {p}",
            received.routes.len()
        ));
    }
    Ok((rib, refused))
}

/// The session as `show bgp neighbor <speaker> | display json` gives it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Neighbor {
    pub state: String,
    /// Per family on the session: prefixes the import policy accepted.
    pub accepted: BTreeMap<Family, u64>,
    /// The hold time in use.
    pub hold: Option<f64>,
    /// How often the session has gone down since BGP started.
    pub flaps: usize,
    /// Seconds since it last came up or went down.
    pub since: u64,
    /// The TCP connection's ports, Junos's side and the speaker's, while
    /// there is one.
    pub ports: Option<(u16, u16)>,
}

/// Parses the neighbour's JSON. `None` when Junos lists no such neighbour.
///
/// # Errors
///
/// When the text is not that JSON.
pub fn parse_neighbor(text: &str) -> Result<Option<Neighbor>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("show bgp neighbor: {e}"))?;
    let peers = v
        .pointer("/bgp-information/0")
        .ok_or("show bgp neighbor: no bgp-information")?
        .get("bgp-peer")
        .and_then(Value::as_array);
    let text = |p: &Value, k: &str| -> Option<String> {
        p.pointer(&format!("/{k}/0/data"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut best: Option<Neighbor> = None;
    for p in peers.into_iter().flatten() {
        let addr = text(p, "peer-address").ok_or("show bgp neighbor: no peer-address")?;
        // "198.51.100.2+35106" once connected.
        if addr.split('+').next() != Some(&SPEAKER_V4.to_string()) {
            continue;
        }
        // "198.51.100.1+179", the port only while connected.
        let port =
            |k: &str| -> Option<u16> { text(p, k)?.split_once('+').and_then(|x| x.1.parse().ok()) };
        let state = text(p, "peer-state").ok_or("show bgp neighbor: no peer-state")?;
        let on_session = text(p, "nlri-type-session").unwrap_or_default();
        let mut accepted = BTreeMap::new();
        for f in Family::ALL {
            if !on_session.split_whitespace().any(|n| n == nlri(f)) {
                continue;
            }
            let n = p
                .get("bgp-rib")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|r| text(r, "name").as_deref() == Some(table(f)))
                .and_then(|r| text(r, "accepted-prefix-count"))
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| format!("show bgp neighbor: no count for {}", table(f)))?;
            accepted.insert(f, n);
        }
        let n = Neighbor {
            accepted,
            hold: text(p, "active-holdtime").and_then(|h| h.parse().ok()),
            flaps: text(p, "flap-count")
                .and_then(|n| n.parse().ok())
                .ok_or("show bgp neighbor: no flap-count")?,
            since: p
                .pointer("/elapsed-time/0/attributes/junos:seconds")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok())
                .ok_or("show bgp neighbor: no elapsed-time")?,
            ports: port("local-address").zip(port("peer-address")),
            state,
        };
        // While two connections collide Junos can list both.
        if best.is_none() || n.state == "Established" {
            best = Some(n);
        }
    }
    Ok(best)
}

/// Whether `show route <prefix> exact | display json` has a directly
/// connected route: the address on that link is in use. Junos brings an
/// IPv4-carried session up before duplicate address detection has finished
/// on the link's IPv6 address, and until then hides every IPv6 route
/// ("Protocol nexthop is not on the interface").
///
/// # Errors
///
/// When the text is not that JSON.
pub fn has_direct(text: &str) -> Result<bool, String> {
    let v: RouteReply = serde_json::from_str(text).map_err(|e| format!("show route: {e}"))?;
    let mut found = false;
    for e in v
        .info
        .iter()
        .flat_map(|i| &i.tables)
        .flat_map(|t| &t.rt)
        .flat_map(|r| &r.entries)
    {
        found |= e.text("protocol-name")? == Some("Direct") && e.is_active()?;
    }
    Ok(found)
}

/// The commands [`installed`] reads.
#[must_use]
pub fn forwarding_command(f: Family) -> String {
    format!(
        "show route forwarding-table family {} table default",
        inet(f)
    )
}

#[must_use]
pub fn forwarding_summary_command(f: Family) -> String {
    format!("{} summary", forwarding_command(f))
}

/// The command [`discards`] reads: the forwarding table's entries within `p`.
#[must_use]
pub fn discards_command(p: &Net) -> String {
    format!("{} matching {p}", forwarding_command(p.family()))
}

/// Whether the forwarding table holds a route from the routing process (type
/// `user`) for exactly `p`, with a discard next hop. The reply has no count
/// to check it by, so only a route that is there is evidence: a reply without
/// it says `false`.
///
/// # Errors
///
/// When the text is not that JSON, as a refused command's is not.
pub fn discards(text: &str, p: &Net) -> Result<bool, String> {
    let v: Value = serde_json::from_str(text)
        .map_err(|e| format!("forwarding table: not one JSON reply: {e}"))?;
    let info = v
        .pointer("/forwarding-table-information/0")
        .ok_or("forwarding table: no forwarding-table-information")?;
    let is = |v: &Value, at: &str, want: &str| v.pointer(at).and_then(Value::as_str) == Some(want);
    let (table, net) = (format!("default.{}", inet(p.family())), p.to_string());
    Ok(info
        .get("route-table")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| is(t, "/table-name/0/data", &table))
        .filter_map(|t| t.get("rt-entry").and_then(Value::as_array))
        .flatten()
        .any(|e| {
            is(e, "/rt-destination/0/data", &net)
                && is(e, "/destination-type/0/data", "user")
                && is(e, "/nh/0/nh-type/0/data", "dscd")
        }))
}

/// The forwarding table's routes from the routing process (type `user`)
/// with a discard next hop, and any other that is neither the default route
/// nor Junos's own multicast group.
///
/// # Errors
///
/// When a reply is not whole: the table must hold as many `user` routes as
/// its summary counts.
pub fn discarded(
    f: Family,
    table_text: &str,
    summary_text: &str,
) -> Result<(BTreeSet<Net>, Vec<String>), String> {
    let parse = |what: &str, text: &str| -> Result<Value, String> {
        let v: Value =
            serde_json::from_str(text).map_err(|e| format!("{what}: not one JSON reply: {e}"))?;
        let tables = v
            .pointer("/forwarding-table-information/0/route-table")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{what}: no table"))?;
        match &tables[..] {
            [t] if t.pointer("/table-name/0/data").and_then(Value::as_str)
                == Some(&format!("default.{}", inet(f))) =>
            {
                Ok(t.clone())
            }
            _ => Err(format!(
                "{what}: {} table(s), not default.{}",
                tables.len(),
                inet(f)
            )),
        }
    };
    let get = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
    let table = parse("forwarding table", table_text)?;
    let summary = parse("forwarding table summary", summary_text)?;
    let counted: usize = summary
        .get("route-table-summary")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|x| get(x, "/route-table-type/0/data").as_deref() == Some("user"))
        .map_or(Some(0), |x| {
            get(x, "/route-count/0/data").and_then(|n| n.parse().ok())
        })
        .ok_or("forwarding table summary: no count")?;
    let mut discard = BTreeSet::new();
    let mut other = Vec::new();
    let mut held = 0;
    for e in table
        .get("rt-entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if get(e, "/destination-type/0/data").as_deref() != Some("user") {
            continue;
        }
        held += 1;
        let to = get(e, "/rt-destination/0/data").ok_or("forwarding table: no destination")?;
        let kind = get(e, "/nh/0/nh-type/0/data").ok_or("forwarding table: no next hop type")?;
        if to == "default" {
            continue;
        }
        let p = Net::parse(&to)?;
        // Junos's own all-routers group, ff02::2, is type `user` too. No
        // unicast route of a scenario is multicast (RFC 4291 §2.7).
        if p.addr.is_multicast() && kind == "mcst" {
            continue;
        }
        if kind == "dscd" {
            discard.insert(p);
        } else {
            other.push(format!("{p} ({kind})"));
        }
    }
    if held != counted {
        return Err(format!(
            "the forwarding table reply holds {held} user routes, Junos counts {counted}: not the whole table"
        ));
    }
    Ok((discard, other))
}

/// Compares the forwarding table's routes from the routing process (type
/// `user`) with `accepted`: exactly those prefixes discard, and the only
/// other routes are the lab's default route to the sink and Junos's own
/// multicast group.
///
/// # Errors
///
/// When a reply is not whole (the table must hold as many `user` routes as
/// its summary counts), or the routes are not those.
pub fn installed(
    f: Family,
    accepted: &BTreeSet<Net>,
    table_text: &str,
    summary_text: &str,
) -> Result<String, String> {
    let (discard, other) = discarded(f, table_text, summary_text)?;
    let missing: Vec<String> = accepted
        .difference(&discard)
        .map(ToString::to_string)
        .collect();
    let extra: Vec<String> = discard
        .difference(accepted)
        .map(ToString::to_string)
        .collect();
    let mut problems = Vec::new();
    for (what, list) in [
        ("missing", &missing),
        ("extra", &extra),
        ("not discarding", &other),
    ] {
        if !list.is_empty() {
            problems.push(format!(
                "{} {what}, e.g. {}",
                list.len(),
                list.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if problems.is_empty() {
        Ok(format!(
            "the forwarding table discards exactly the {} accepted routes",
            accepted.len()
        ))
    } else {
        Err(format!("forwarding table: {}", problems.join("; ")))
    }
}

/// One probed address and whether a block must stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Target {
    pub addr: IpAddr,
    pub blocked: bool,
}

/// An address the scenarios never announce a route for, inside the ranges
/// the sink answers for: the control that shows the path works.
fn control(f: Family) -> IpAddr {
    match f {
        Family::Ipv4 => "198.19.255.1".parse().expect("an address"),
        Family::Ipv6 => "2001:db8:7fff:ffff::1".parse().expect("an address"),
    }
}

/// The first usable address of `p`.
pub(crate) fn address_in(p: &Net) -> IpAddr {
    match p.addr {
        IpAddr::V4(a) if p.len < 32 => IpAddr::V4((u32::from(a) | 1).into()),
        IpAddr::V6(a) if p.len < 128 => IpAddr::V6((u128::from(a) | 1).into()),
        a => a,
    }
}

/// Up to `samples` addresses under an accepted route, which the router must
/// discard, and up to `samples` under a prefix requested at some point and
/// now refused or withdrawn with no accepted route over it, which it must
/// forward, with one no scenario
/// announces. `asked`: every prefix of the ledger.
#[must_use]
pub fn targets(
    f: Family,
    accepted: &BTreeSet<Net>,
    asked: &BTreeSet<Net>,
    samples: usize,
) -> Vec<Target> {
    let mut by_len: BTreeMap<u8, BTreeSet<IpAddr>> = BTreeMap::new();
    for p in accepted {
        by_len.entry(p.len).or_default().insert(p.addr);
    }
    let covered = |a: IpAddr| {
        by_len
            .iter()
            .any(|(len, nets)| nets.contains(&Net { addr: a, len: *len }.masked()))
    };
    let blocked = super::router::spread(accepted, samples)
        .into_iter()
        .map(|p| Target {
            addr: address_in(&p),
            blocked: true,
        });
    let open: BTreeSet<Net> = asked
        .iter()
        .filter(|p| !covered(address_in(p)))
        .copied()
        .collect();
    let open = super::router::spread(&open, samples)
        .into_iter()
        .map(|p| address_in(&p))
        .chain([control(f)])
        .map(|addr| Target {
            addr,
            blocked: false,
        });
    let set: BTreeSet<Target> = blocked.chain(open).collect();
    set.into_iter().collect()
}

/// Judges `fping -q -c N`'s report (`<address> : xmt/rcv/%loss = 3/0/100%`)
/// against `targets`: no answer from a blocked address, an answer from every
/// other one.
///
/// # Errors
///
/// When an address was not probed, or a probe passed a block or was lost
/// without one.
pub fn judge_probes(targets: &[Target], report: &str) -> Result<String, String> {
    let mut got: BTreeMap<IpAddr, (u32, u32)> = BTreeMap::new();
    for l in report.lines() {
        let Some((a, rest)) = l.split_once(" : ") else {
            continue;
        };
        let Ok(a) = a.trim().parse::<IpAddr>() else {
            continue;
        };
        let counts = rest
            .split_once("= ")
            .and_then(|(_, c)| {
                let mut it = c.split('/');
                Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .ok_or_else(|| format!("fping: {l:?}"))?;
        got.insert(a, counts);
    }
    let mut problems = Vec::new();
    for t in targets {
        match (got.get(&t.addr), t.blocked) {
            (None | Some((0, _)), _) => problems.push(format!("{} was not probed", t.addr)),
            (Some((_, r)), true) if *r > 0 => {
                problems.push(format!("{} answered {r} probe(s) through a block", t.addr));
            }
            (Some((s, 0)), false) => {
                problems.push(format!(
                    "{} answered none of {s} probes, with no block",
                    t.addr
                ));
            }
            _ => {}
        }
    }
    let blocked = targets.iter().filter(|t| t.blocked).count();
    if problems.is_empty() {
        Ok(format!(
            "{blocked} address(es) under a block discarded, {} without one answered",
            targets.len() - blocked
        ))
    } else {
        Err(format!(
            "{} problem(s): {}",
            problems.len(),
            problems
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ))
    }
}

/// A short reply, for the `short-read` control: `1` cuts the text in half;
/// `2` takes out the table's last route and leaves the JSON well formed,
/// which only Junos's own counts can show.
///
/// # Errors
///
/// When there is no route to take out.
pub fn shorten(text: &str, how: u64) -> Result<String, String> {
    if how == 1 {
        let mut at = text.len() / 2;
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        return Ok(text[..at].to_owned());
    }
    let mut v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    v.pointer_mut("/route-information/0/route-table/0/rt")
        .and_then(Value::as_array_mut)
        .and_then(Vec::pop)
        .ok_or("short-read: no route to take out")?;
    Ok(v.to_string())
}

/// The replies are Junos 26.2R1's own, from a `low` run of
/// `lab/vjunos-judge` (lab addresses only). What they must be read as comes
/// from that run's ledger, through the judge's model (`peer_route`).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::model::{Attrs, REFUSED, community, peer_route};

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/vjunos-26.2R1")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    fn replies(f: Family) -> (String, String) {
        (
            fixture(&format!("rib-{}.json", f.name())),
            fixture(&format!("received-{}.json", f.name())),
        )
    }

    fn n(s: &str) -> Net {
        Net::parse(s).unwrap()
    }

    /// The last state the ledger asked for, per prefix.
    fn asked(f: Family) -> BTreeMap<Net, PeerRoute> {
        let v4 = [
            "198.18.0.0/32",
            "198.18.0.1/32",
            "198.18.0.2/32",
            "198.18.1.0/24",
            "198.18.2.0/28",
            "198.18.255.0/32",
        ];
        let v6 = [
            "2001:db8:1000::/64",
            "2001:db8:1000:1::/64",
            "2001:db8:1000:2::/64",
            "2001:db8:1100::/48",
            "2001:db8:1200::/56",
            "2001:db8:ff00::/48",
        ];
        let c = |values: &[u16]| values.iter().map(|v| community(64496, *v)).collect();
        let attrs = [
            (Some(0), c(&[100, 1001, 666]), vec![[64496, 1, 0]]),
            (None, c(&[101, 1000]), vec![]),
            (None, c(&[102, 1001]), vec![[64496, 1, 2]]),
            (None, c(&[103, 1002, 666]), vec![]),
            (Some(4), c(&[104, 1001]), vec![[64496, 1, 4]]),
            (Some(0), c(&[100, 1003, 666]), vec![[64496, 3, 0]]),
        ];
        let prefixes = if f == Family::Ipv4 { v4 } else { v6 };
        prefixes
            .iter()
            .zip(attrs)
            .enumerate()
            .map(|(i, (p, (med, communities, large)))| {
                let a = Attrs {
                    origin: if i == 4 {
                        Origin::Incomplete
                    } else {
                        Origin::Igp
                    },
                    med,
                    communities,
                    large,
                    local_pref: None,
                };
                (n(p), peer_route(f, &a))
            })
            .collect()
    }

    /// `text` with `change` made to the JSON.
    fn edit(text: &str, change: impl FnOnce(&mut Value)) -> String {
        let mut v: Value = serde_json::from_str(text).unwrap();
        change(&mut v);
        v.to_string()
    }

    fn table_of(v: &mut Value) -> &mut Value {
        v.pointer_mut("/route-information/0/route-table/0").unwrap()
    }

    /// The first (only) route of `addr` in a reply.
    fn entry_of<'a>(v: &'a mut Value, addr: &str) -> &'a mut Value {
        table_of(v)["rt"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| r["rt-destination"][0]["data"] == addr)
            .unwrap()
            .pointer_mut("/rt-entry/0")
            .unwrap()
    }

    fn remove(v: &mut Value, addr: &str) {
        table_of(v)["rt"]
            .as_array_mut()
            .unwrap()
            .retain(|r| r["rt-destination"][0]["data"] != addr);
    }

    #[test]
    fn a_whole_read_is_the_ledgers_table_and_its_refused_routes() {
        for f in Family::ALL {
            let (all, received) = replies(f);
            let (rib, refused) = tables(f, &all, &received).unwrap();
            let (want_refused, want): (BTreeMap<_, _>, BTreeMap<_, _>) = asked(f)
                .into_iter()
                .partition(|(p, _)| crate::judge::model::refused(p));
            assert_eq!(rib.routes, want);
            assert_eq!(refused, want_refused);
            assert_eq!(refused.len(), 1);
            assert!(rib.unselected.is_empty() && rib.stale.is_empty());
        }
    }

    /// Cut at any byte, either reply is refused.
    #[test]
    fn a_reply_cut_anywhere_is_not_a_table() {
        let (all, received) = replies(Family::Ipv4);
        for (text, first) in [(&all, true), (&received, false)] {
            let text = text.trim_end();
            for at in (0..text.len()).step_by(61).chain([text.len() - 1]) {
                let cut = &text[..at];
                let r = if first {
                    tables(Family::Ipv4, cut, &received)
                } else {
                    tables(Family::Ipv4, &all, cut)
                };
                assert!(r.unwrap_err().contains("not one whole JSON reply"), "{at}");
            }
        }
        // Nothing may follow the document either, and Junos answers a
        // refused command, with status 0, with text.
        for bad in [
            format!("{all}{all}"),
            format!("{all}error: timeout"),
            "\nerror: syntax error, expecting <command>: bogus\n".to_owned(),
            String::new(),
        ] {
            assert!(tables(Family::Ipv4, &bad, &received).is_err());
        }
    }

    /// Well-formed replies that lack a route, or hold one more than Junos
    /// counts: each of the header's counts is compared.
    #[test]
    fn a_well_formed_reply_that_is_short_is_not_a_table() {
        let (all, received) = replies(Family::Ipv4);
        let err = |a: &str, r: &str| tables(Family::Ipv4, a, r).unwrap_err();
        for addr in ["198.18.0.1", "198.18.255.0", "203.0.113.0"] {
            let short = edit(&all, |v| remove(v, addr));
            assert!(err(&short, &received).contains("not the whole table"));
        }
        let short = shorten(&all, 2).unwrap();
        assert!(err(&short, &received).contains("not the whole table"));
        assert!(err(&shorten(&all, 1).unwrap(), &received).contains("not one whole JSON"));
        for k in [
            "destination-count",
            "total-route-count",
            "active-route-count",
            "hidden-route-count",
        ] {
            let more = edit(&all, |v| table_of(v)[k][0]["data"] = "14".into());
            assert!(err(&more, &received).contains("not the whole table"), "{k}");
            let none = edit(&all, |v| {
                table_of(v).as_object_mut().unwrap().remove(k);
            });
            assert!(tables(Family::Ipv4, &none, &received).is_err(), "{k}");
        }
        // The received routes: one missing, one extra, the table changed.
        let short = edit(&received, |v| remove(v, "198.18.0.1"));
        assert!(err(&all, &short).contains("not among the routes received"));
        let extra = edit(&received, |v| {
            let t = table_of(v)["rt"].as_array_mut().unwrap();
            let mut r = t[0].clone();
            r["rt-destination"][0]["data"] = "198.18.77.0".into();
            t.push(r);
        });
        assert!(err(&all, &extra).contains("not in the table"));
        let moved = edit(&received, |v| {
            table_of(v)["total-route-count"][0]["data"] = "14".into();
        });
        assert!(err(&all, &moved).contains("it changed in between"));
        // Another table's answer, and no table at all.
        assert!(tables(Family::Ipv6, &all, &received).is_err());
        let empty = r#"{"route-information":[{"attributes":{}}]}"#;
        assert!(err(empty, &received).contains("0 tables"));
    }

    /// An element given twice cannot be read either way.
    #[test]
    fn a_repeated_element_is_refused() {
        let (all, received) = replies(Family::Ipv4);
        let twice = received.replacen(
            r#""med":[{"data":"0"}]"#,
            r#""med":[{"data":"0"}],"med":[{"data":"0"}]"#,
            1,
        );
        assert_ne!(twice, received);
        let e = tables(Family::Ipv4, &all, &twice).unwrap_err();
        assert!(e.contains("med given twice"), "{e}");
        let two = received.replacen(
            r#""med":[{"data":"0"}]"#,
            r#""med":[{"data":"0"},{"data":"9"}]"#,
            1,
        );
        let e = tables(Family::Ipv4, &all, &two).unwrap_err();
        assert!(e.contains("med: 2 values"), "{e}");
    }

    /// Each attribute, changed where Junos prints it, makes the route read
    /// differ from the one expected.
    #[test]
    fn a_wrong_attribute_shows() {
        let (all, received) = replies(Family::Ipv4);
        let p = n("198.18.0.0/32");
        let want = asked(Family::Ipv4)[&p].clone();
        let read = |change: &dyn Fn(&mut Value, &str)| {
            let a = edit(&all, |v| change(entry_of(v, "198.18.0.0"), "metric"));
            let r = edit(&received, |v| change(entry_of(v, "198.18.0.0"), "med"));
            tables(Family::Ipv4, &a, &r).unwrap().0.routes[&p].clone()
        };
        assert_eq!(read(&|_, _| ()), want);
        let path = "/bgp-path-attributes/0/attr-as-path-effective/0/attr-value/0/data";
        let r = read(&|e, _| *e.pointer_mut(path).unwrap() = "64496 64500 I".into());
        assert_eq!(r.as_path, "64496 64500");
        let r = read(&|e, _| *e.pointer_mut(path).unwrap() = "64496 E".into());
        assert_eq!(r.origin, Origin::Egp);
        let r = read(&|e, med| e[med][0]["data"] = "7".into());
        assert_eq!(r.med, Some(7));
        let r = read(&|e, med| {
            e.as_object_mut().unwrap().remove(med);
        });
        assert_eq!(r.med, None);
        let add = |c: &'static str| {
            read(&move |e, _| {
                e["communities"][0]["community"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"data": c}));
            })
        };
        assert!(add("64496:13").communities.contains(&community(64496, 13)));
        assert!(add("large:64496:9:9").large.contains(&[64496, 9, 9]));
        assert_eq!(add("no-export").other, ["community no-export"]);
        let r = read(&|e, _| {
            e["bgp-path-attributes"][0]["attr-aggregator"] = serde_json::json!([{}]);
        });
        assert_eq!(r.other, ["attr-aggregator"]);
        // The next hop, as received.
        let r = edit(&received, |v| {
            entry_of(v, "198.18.0.0")["nh"][0]["to"][0]["data"] = "198.51.100.9".into();
        });
        let (rib, _) = tables(Family::Ipv4, &all, &r).unwrap();
        assert_eq!(rib.routes[&p].next_hop.to_string(), "198.51.100.9");
        // The table and the received route disagree.
        let r = edit(&received, |v| {
            entry_of(v, "198.18.0.0")["med"][0]["data"] = "7".into();
        });
        let (rib, _) = tables(Family::Ipv4, &all, &r).unwrap();
        assert!(rib.routes[&p].other[0].starts_with("received as"));
    }

    /// What the router did with the route: accepted without discarding,
    /// hidden for another reason, not selected, from elsewhere, stale.
    #[test]
    fn what_junos_did_with_a_route_shows() {
        let (all, received) = replies(Family::Ipv4);
        let p = n("198.18.0.1/32");
        let read = |change: &dyn Fn(&mut Value), active: usize, hidden: usize| {
            let a = edit(&all, |v| {
                change(entry_of(v, "198.18.0.1"));
                let t = table_of(v);
                t["active-route-count"][0]["data"] = active.to_string().into();
                t["hidden-route-count"][0]["data"] = hidden.to_string().into();
            });
            tables(Family::Ipv4, &a, &received).unwrap()
        };
        let (rib, _) = read(
            &|e| e["nhh"][0]["nh-type"][0]["data"] = "Router".into(),
            12,
            1,
        );
        assert!(rib.routes[&p].other[0].contains("not Discard"));
        let (rib, refused) = read(
            &|e| {
                e["active-tag"] = serde_json::json!([{}]);
                e["hidden-reason"] =
                    serde_json::json!([{"data": "Protocol nexthop is not on the interface"}]);
            },
            11,
            2,
        );
        assert!(!rib.routes.contains_key(&p) && !refused.contains_key(&p));
        assert!(rib.unselected[0].contains("Protocol nexthop"));
        let (rib, _) = read(&|e| e["active-tag"] = serde_json::json!([{}]), 11, 1);
        assert_eq!(rib.unselected, ["198.18.0.1/32"]);
        let (rib, _) = read(
            &|e| e["bgp-rt-flag"][0]["data"] = "Stale Accepted".into(),
            12,
            1,
        );
        assert_eq!(rib.stale, BTreeSet::from([p]));
        let a = edit(&all, |v| {
            entry_of(v, "198.18.0.1")["gateway"][0]["data"] = "198.51.100.9".into();
        });
        let r = edit(&received, |v| remove(v, "198.18.0.1"));
        let (rib, _) = tables(Family::Ipv4, &a, &r).unwrap();
        assert!(rib.unselected[0].contains("not from the speaker"));
    }

    #[test]
    fn the_session_is_read_from_the_neighbour() {
        let text = fixture("neighbor-established.json");
        let got = parse_neighbor(&text).unwrap().unwrap();
        assert_eq!(
            got,
            Neighbor {
                state: "Established".into(),
                accepted: BTreeMap::from([(Family::Ipv4, 2), (Family::Ipv6, 1)]),
                hold: Some(90.0),
                flaps: 0,
                since: 1,
                ports: Some((179, 35106)),
            }
        );
        let unconnected = text.replace("198.51.100.2+35106", "198.51.100.2");
        assert_eq!(parse_neighbor(&unconnected).unwrap().unwrap().ports, None);
        // A session without IPv6 has no IPv6 entry, so it is not up in both.
        let v4 = edit(&text, |v| {
            v["bgp-information"][0]["bgp-peer"][0]["nlri-type-session"][0]["data"] =
                "inet-unicast".into();
        });
        let got = parse_neighbor(&v4).unwrap().unwrap();
        assert_eq!(got.accepted.len(), 1);
        // While two connections collide, the Established one counts.
        let two = edit(&text, |v| {
            let peers = v["bgp-information"][0]["bgp-peer"].as_array_mut().unwrap();
            let mut idle = peers[0].clone();
            idle["peer-state"][0]["data"] = "OpenConfirm".into();
            peers.insert(0, idle.clone());
            peers.push(idle);
        });
        assert_eq!(parse_neighbor(&two).unwrap().unwrap().state, "Established");
        let other = text.replace("198.51.100.2+", "198.51.100.22+");
        assert_eq!(parse_neighbor(&other).unwrap(), None);
        assert!(parse_neighbor(&text[..text.len() / 2]).is_err());
        assert!(parse_neighbor("error: the routing subsystem is not running").is_err());
        assert!(parse_neighbor("{}").is_err());
    }

    /// The link's own route says its IPv6 address is in use.
    #[test]
    fn a_direct_route_shows_the_address_in_use() {
        assert!(has_direct(&fixture("rib-ipv6.json")).unwrap());
        let none = edit(&fixture("rib-ipv6.json"), |v| {
            for a in ["2001:db8:100::", "2001:db8:200::", "2001:db8:300::"] {
                remove(v, a);
            }
        });
        assert!(!has_direct(&none).unwrap());
        assert!(!has_direct(r#"{"route-information":[{}]}"#).unwrap());
        assert!(has_direct("error: x").is_err());
    }

    #[test]
    fn the_forwarding_table_discards_exactly_the_accepted_routes() {
        for f in Family::ALL {
            let t = fixture(&format!("forwarding-{}.json", f.name()));
            let s = fixture(&format!("forwarding-{}-summary.json", f.name()));
            let accepted: BTreeSet<Net> = asked(f)
                .into_keys()
                .filter(|p| !crate::judge::model::refused(p))
                .collect();
            installed(f, &accepted, &t, &s).unwrap();
            let mut more = accepted.clone();
            more.insert(control_net(f));
            let e = installed(f, &more, &t, &s).unwrap_err();
            assert!(e.contains("1 missing"), "{e}");
            let mut fewer = accepted.clone();
            fewer.pop_first();
            let e = installed(f, &fewer, &t, &s).unwrap_err();
            assert!(e.contains("1 extra"), "{e}");
            let entry = |v: &mut Value, change: &dyn Fn(&mut Vec<Value>, usize)| {
                let r = v
                    .pointer_mut("/forwarding-table-information/0/route-table/0/rt-entry")
                    .and_then(Value::as_array_mut)
                    .unwrap();
                let at = r
                    .iter()
                    .position(|x| {
                        x["destination-type"][0]["data"] == "user"
                            && x["nh"][0]["nh-type"][0]["data"] == "dscd"
                    })
                    .unwrap();
                change(r, at);
            };
            let forwards = edit(&t, |v| {
                entry(v, &|r, at| {
                    r[at]["nh"][0]["nh-type"][0]["data"] = "ucst".into();
                });
            });
            let e = installed(f, &accepted, &forwards, &s).unwrap_err();
            assert!(e.contains("1 not discarding"), "{e}");
            // Cut, or a route short of Junos's own count.
            assert!(installed(f, &accepted, &t[..t.len() - 9], &s).is_err());
            let short = edit(&t, |v| {
                entry(v, &|r, at| {
                    r.remove(at);
                });
            });
            let e = installed(f, &fewer, &short, &s).unwrap_err();
            assert!(e.contains("not the whole table"), "{e}");
            let other = if f == Family::Ipv4 {
                Family::Ipv6
            } else {
                Family::Ipv4
            };
            assert!(installed(other, &accepted, &t, &s).is_err());
        }
    }

    #[test]
    fn one_address_is_discarded_only_by_its_own_discard_route() {
        let t = fixture("forwarding-ipv4.json");
        let says = |text: &str, p: &str| discards(text, &n(p)).unwrap();
        assert!(says(&t, "198.18.0.0/32"));
        for (p, why) in [
            ("198.18.1.1/32", "only its /24 is there"),
            ("203.0.113.10/32", "a neighbour's address, resolved"),
            ("0.0.0.0/32", "discarded by Junos itself, by no route"),
            ("198.18.0.9/32", "absent"),
        ] {
            assert!(!says(&t, p), "{p}: {why}");
        }
        let forwards = t.replace("\"dscd\"", "\"ucst\"");
        assert!(!says(&forwards, "198.18.0.0/32"));
        // Another table's answer; and none, which holds no such route.
        let other = t.replace("default.inet", "other.inet");
        assert!(!says(&other, "198.18.0.0/32"));
        let none = r#"{"forwarding-table-information":[{"attributes":{}}]}"#;
        assert!(!says(none, "198.18.0.0/32"));
        for bad in [
            &t[..t.trim_end().len() - 1],
            "error: syntax error",
            "{}",
            "",
        ] {
            assert!(discards(bad, &n("198.18.0.0/32")).is_err(), "{bad:?}");
        }
        assert_eq!(
            discards_command(&n("203.0.113.10/32")),
            "show route forwarding-table family inet table default matching 203.0.113.10/32"
        );
    }

    fn control_net(f: Family) -> Net {
        let addr = control(f);
        Net {
            addr,
            len: if addr.is_ipv4() { 32 } else { 128 },
        }
    }

    #[test]
    fn probes_are_aimed_by_the_longest_cover_and_judged_both_ways() {
        let accepted = BTreeSet::from([n("198.18.0.0/24"), n("198.18.9.0/32")]);
        let asked = BTreeSet::from([
            n("198.18.0.0/24"),
            n("198.18.0.7/32"), // withdrawn, under the /24: still blocked
            n("198.18.4.0/24"), // withdrawn
            n("198.18.9.0/32"),
            n("198.18.255.3/32"), // refused
        ]);
        let t = targets(Family::Ipv4, &accepted, &asked, 10);
        let got: Vec<(String, bool)> = t.iter().map(|t| (t.addr.to_string(), t.blocked)).collect();
        let want = [
            ("198.18.0.1", true),
            ("198.18.4.1", false),
            ("198.18.9.0", true),
            ("198.18.255.3", false),
            ("198.19.255.1", false),
        ];
        assert_eq!(got, want.map(|(a, b)| (a.to_owned(), b)));

        let line =
            |a: &str, got: u32| format!("{a} : xmt/rcv/%loss = 3/{got}/0%, min/avg/max = 1/1/1\n");
        let report = |got: [u32; 5]| -> String {
            want.iter().zip(got).map(|((a, _), g)| line(a, g)).collect()
        };
        assert!(judge_probes(&t, &report([0, 3, 0, 3, 1])).is_ok());
        let e = judge_probes(&t, &report([1, 3, 0, 3, 3])).unwrap_err();
        assert!(e.contains("through a block"), "{e}");
        let e = judge_probes(&t, &report([0, 3, 0, 3, 0])).unwrap_err();
        assert!(e.contains("answered none"), "{e}");
        assert!(judge_probes(&t, "").unwrap_err().contains("not probed"));
    }

    /// Junos refuses SSH connections past 150 in a minute: no minute may
    /// start more, however fast and from how many places the CLI is asked.
    #[tokio::test(start_paused = true)]
    async fn connections_stay_under_junos_rate_limit() {
        let cli = std::sync::Arc::new(Cli::new(String::new(), PathBuf::new()));
        let start = tokio::time::Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let cli = cli.clone();
            tasks.spawn(async move {
                let mut at = Vec::new();
                for _ in 0..100 {
                    cli.turn().await;
                    at.push(start.elapsed());
                }
                at
            });
        }
        let mut at: Vec<Duration> = tasks.join_all().await.into_iter().flatten().collect();
        at.sort_unstable();
        let minute = Duration::from_secs(60);
        for (i, t) in at.iter().enumerate() {
            let n = at[i..].iter().take_while(|u| **u < *t + minute).count();
            assert!(n <= 150, "{n} connections in the minute from {t:?}");
        }
    }

    #[test]
    fn communities_and_errors_are_recognised() {
        assert_eq!(
            parse_community("64496:666"),
            Some(Community::Standard(community(64496, 666)))
        );
        assert_eq!(
            parse_community("large:1:2:4294967295"),
            Some(Community::Large([1, 2, u32::MAX]))
        );
        for c in ["target:64496:1", "no-export", "70000:1", "large:1:2"] {
            assert_eq!(parse_community(c), None, "{c}");
        }
        // Junos exits 0 in every one of these.
        let done = "commit complete";
        assert!(did("Entering configuration mode\ncommit complete\n", done).is_ok());
        for bad in [
            "",
            "Entering configuration mode\n\nerror: syntax error: bad\n",
            "error: syntax error: bad\ncommit complete\n",
        ] {
            assert!(did(bad, done).is_err(), "{bad:?}");
        }
        assert!(did("Cleared 0 connections\n", "Cleared 1 connections").is_err());
    }

    /// The lab's own configuration refuses the ranges the judge expects
    /// refused, and no others, and discards what it accepts.
    #[test]
    fn the_labs_import_policy_agrees_with_the_model() {
        let conf = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/vjunos-judge/router/vjunos.conf"),
        )
        .unwrap();
        let filters: Vec<&str> = conf
            .lines()
            .filter_map(|l| l.trim().strip_prefix("route-filter "))
            .filter_map(|l| l.strip_suffix(" orlonger;"))
            .collect();
        assert_eq!(filters, REFUSED);
        assert!(conf.contains("next-hop discard;"));
    }
}
