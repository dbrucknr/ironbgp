//! What the judge expects, derived only from the driver's ledger and the
//! RFCs, never from ironbgpd.
//!
//! The ledger is the controller's own record: every change it asked for,
//! with the host time just before the RPC that carried it. Folding it, last
//! request wins (RFC 4271 §9.2.1.1: "If new routes are selected multiple
//! times while awaiting the expiration of MinRouteAdvertisementIntervalTimer,
//! the last route selected SHALL be advertised"), gives the state the router
//! must end in. The route an eBGP peer must receive for a requested route is
//! derived here from RFC 4271, independently of the daemon's own export code.
//!
//! Prefixes are parsed by the judge itself (`Net`), not with ironbgp's types,
//! so a defect in the daemon's prefix handling cannot sit on both sides of a
//! comparison.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The speaker's AS (RFC 5398 documentation range).
pub const SPEAKER_AS: u32 = 64496;
/// The speaker's address on the link: the IPv4 NEXT_HOP an eBGP peer gets.
pub const SPEAKER_V4: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);
/// The speaker's `local_ipv6`: the global IPv6 next hop an eBGP peer gets.
pub const SPEAKER_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0x100, 0, 0, 0, 0, 2);
/// The router's address, the speaker's only peer.
pub const ROUTER_V4: &str = "198.51.100.1";

/// The router's import policy refuses these (lab/frr-judge/router/frr.conf,
/// `JUDGE-REFUSE-V4` and `JUDGE-REFUSE-V6`, `le` the full length). The two
/// must agree; the refusal verdict fails if a refused route is accepted or an
/// accepted one refused, so a drift between them shows.
pub const REFUSED: [&str; 2] = ["198.18.255.0/24", "2001:db8:ff00::/40"];

/// An address family. Every verdict is judged per family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Ipv4,
    Ipv6,
}

impl Family {
    pub const ALL: [Family; 2] = [Family::Ipv4, Family::Ipv6];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Family::Ipv4 => "ipv4",
            Family::Ipv6 => "ipv6",
        }
    }
}

/// A prefix with its host bits clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Net {
    pub addr: IpAddr,
    pub len: u8,
}

impl Net {
    /// Parses `address/length`. Host bits must be clear: every producer the
    /// judge reads (its own generator, tshark, FRR) writes canonical
    /// prefixes, so anything else is a parsing mistake to report, not fix.
    ///
    /// # Errors
    ///
    /// When the text is not a canonical prefix.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (a, l) = s.split_once('/').ok_or_else(|| format!("{s:?}: no /"))?;
        let addr = IpAddr::from_str(a).map_err(|e| format!("{s:?}: {e}"))?;
        let len: u8 = l.parse().map_err(|e| format!("{s:?}: {e}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        if len > max {
            return Err(format!("{s:?}: length over {max}"));
        }
        let n = Net { addr, len };
        if n.masked() != addr {
            return Err(format!("{s:?}: host bits set"));
        }
        Ok(n)
    }

    fn bits(addr: IpAddr) -> u128 {
        match addr {
            IpAddr::V4(a) => u128::from(u32::from(a)),
            IpAddr::V6(a) => u128::from(a),
        }
    }

    /// The first and last address of the prefix, as integers (IPv4 in the
    /// low 32 bits).
    #[must_use]
    pub fn range(&self) -> (u128, u128) {
        let width = if self.addr.is_ipv4() { 32 } else { 128 };
        let host = width - u32::from(self.len);
        let low = Self::bits(self.masked());
        let span = if host >= 128 {
            u128::MAX
        } else {
            (1u128 << host) - 1
        };
        (low, low | span)
    }

    /// The address with its host bits clear.
    #[must_use]
    pub fn masked(&self) -> IpAddr {
        let width = if self.addr.is_ipv4() { 32 } else { 128 };
        let host = width - u32::from(self.len);
        let mask: u128 = if host >= 128 {
            0
        } else {
            (u128::MAX >> (128 - width)) & !((1u128 << host) - 1)
        };
        let v = Self::bits(self.addr) & mask;
        match self.addr {
            #[allow(clippy::cast_possible_truncation)]
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::from(v as u32)),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::from(v)),
        }
    }

    #[must_use]
    pub fn family(&self) -> Family {
        if self.addr.is_ipv4() {
            Family::Ipv4
        } else {
            Family::Ipv6
        }
    }

    /// Whether `other` lies inside this prefix (`le` the full length).
    #[must_use]
    pub fn covers(&self, other: &Net) -> bool {
        other.family() == self.family()
            && other.len >= self.len
            && Net {
                addr: other.addr,
                len: self.len,
            }
            .masked()
                == self.addr
    }

    /// The `i`th prefix of length `len` inside `self`.
    ///
    /// # Panics
    ///
    /// When `i` does not fit.
    #[must_use]
    pub fn nth(&self, len: u8, i: u128) -> Net {
        let width: u32 = if self.addr.is_ipv4() { 32 } else { 128 };
        assert!(len >= self.len && u32::from(len) <= width);
        let room = u32::from(len - self.len);
        assert!(
            room >= 128 || i < (1u128 << room),
            "{i} does not fit in {self}/{len}"
        );
        let shift = width - u32::from(len);
        let v = Self::bits(self.addr) | if shift >= 128 { 0 } else { i << shift };
        let addr = match self.addr {
            #[allow(clippy::cast_possible_truncation)]
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::from(v as u32)),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::from(v)),
        };
        Net { addr, len }
    }
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

impl Serialize for Net {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Net {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Net::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Whether the router's import policy refuses `p`.
#[must_use]
pub fn refused(p: &Net) -> bool {
    REFUSED
        .iter()
        .any(|r| Net::parse(r).is_ok_and(|r| r.covers(p)))
}

/// ORIGIN (RFC 4271 §5.1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Igp,
    Egp,
    Incomplete,
}

/// What the controller asks for, for one route.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Attrs {
    pub origin: Origin,
    /// RFC 1997 communities, as `u32` (`AS << 16 | value`).
    #[serde(default)]
    pub communities: Vec<u32>,
    /// RFC 8092 large communities.
    #[serde(default)]
    pub large: Vec<[u32; 3]>,
    #[serde(default)]
    pub med: Option<u32>,
    /// Asked for, but never to be sent to an eBGP peer (RFC 4271 §5.1.5).
    #[serde(default)]
    pub local_pref: Option<u32>,
}

impl Attrs {
    #[must_use]
    pub fn plain() -> Self {
        Attrs {
            origin: Origin::Igp,
            communities: Vec::new(),
            large: Vec::new(),
            med: None,
            local_pref: None,
        }
    }
}

/// A route as an eBGP peer holds it: the fields the judge compares.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct PeerRoute {
    pub origin: Origin,
    /// AS_PATH as text: AS_SEQUENCE members separated by spaces, an AS_SET in
    /// braces (FRR's and the usual notation).
    pub as_path: String,
    /// The global next hop (for IPv6, the link-local one RFC 2545 §3 allows
    /// beside it is not compared).
    pub next_hop: IpAddr,
    pub med: Option<u32>,
    /// On the wire only: the router's own table always has one.
    pub local_pref: Option<u32>,
    pub communities: BTreeSet<u32>,
    pub large: BTreeSet<[u32; 3]>,
    /// Anything else the route carried: attribute type codes on the wire,
    /// or a repeated large community (RFC 8092 §3 forbids sending one).
    pub other: Vec<String>,
}

/// The route an eBGP peer must receive for `attrs`, from RFC 4271:
/// - §5.1.2: the speaker prepends its own AS; a locally originated route has
///   an empty AS_PATH before that, so the peer gets exactly `64496`.
/// - §5.1.3 (2): to an external peer one hop away the speaker uses "the IP
///   address of the interface that the speaker uses to establish the BGP
///   connection" (198.51.100.2); for IPv6, RFC 2545 §3 and RFC 4760 carry the
///   speaker's global address (`local_ipv6`, 2001:db8:100::2).
/// - §5.1.5: "A BGP speaker MUST NOT include this attribute \[LOCAL_PREF\] in
///   UPDATE messages it sends to external peers".
/// - §5.1.4: MULTI_EXIT_DISC as asked. The clause bars only one "received from
///   a neighboring AS" from being "propagated to other neighboring ASes", and
///   every route here is originated by the speaker (#530).
/// - RFC 1997 and RFC 8092: communities as asked (as sets).
#[must_use]
pub fn peer_route(family: Family, attrs: &Attrs) -> PeerRoute {
    PeerRoute {
        origin: attrs.origin,
        as_path: SPEAKER_AS.to_string(),
        next_hop: match family {
            Family::Ipv4 => IpAddr::V4(SPEAKER_V4),
            Family::Ipv6 => IpAddr::V6(SPEAKER_V6),
        },
        med: attrs.med,
        local_pref: None,
        communities: attrs.communities.iter().copied().collect(),
        large: attrs.large.iter().copied().collect(),
        other: Vec::new(),
    }
}

/// One line of the ledger.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    /// Order of the requests; entries of one RPC share `t`.
    pub seq: u64,
    /// Host time, seconds since the epoch, just before the RPC was sent.
    pub t: f64,
    /// The scenario step that made it.
    pub phase: String,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum What {
    Announce {
        prefix: Net,
        attrs: Attrs,
    },
    Withdraw {
        prefix: Net,
    },
    /// The speaker's export policy toward the router: its default action,
    /// the only export policy the API sets (`SetExportDefault`).
    ExportPolicy {
        accept: bool,
    },
    /// Something the scenario did that is not a request for a route state
    /// (a session reset, a daemon restart, a controller disconnect). The
    /// judge does not use it; it explains the evidence.
    Note {
        text: String,
    },
    /// The lab cut the link between the speaker and the router
    /// (`up: false`, recorded once the cut is in place) or restored it
    /// (`up: true`, recorded before it is restored). Nothing crosses the
    /// link in between, so the judge does not count that time against the
    /// speaker (`Expected::outages`).
    Link {
        up: bool,
    },
    /// The lab held the controller's replay from `since` to this entry's
    /// time, to read the router's table while the session was down
    /// (`run::reads_outage`). A real controller replays at once; the read
    /// takes longer the larger the table (12 s at FRR with 625,000 routes),
    /// so the judge does not count that time against the speaker
    /// (`Expected::pauses`).
    Paused {
        since: f64,
    },
    /// The answer to the RPC that carried the entries `seqs` (inclusive
    /// ranges), recorded once it came, with the host time then: `ok` when
    /// the call succeeded, not when it failed or the driver cancelled it. A
    /// request answered `ok` was in the daemon's table by `t`, so this is
    /// what "acknowledged" means to `judge.wire.coverage` (`coverage.rs`).
    /// Ledgers written before it have none; see `coverage::answers`.
    Answered {
        seqs: Vec<[u64; 2]>,
        ok: bool,
    },
    /// The entries `seqs` (inclusive ranges) are decisions the controller
    /// made without telling the daemon (`Driver::decide`): made while the
    /// session was down, for a process that never held them. A replay tells
    /// the new process the announcements among them; a withdrawal reaches
    /// it only if the controller asks for it again. ADR-103 ("What a
    /// controller that only replays gets"): until then the router keeps its
    /// stale copy, and the next session's End-of-RIB removes it
    /// (`Expected::untold`).
    Untold {
        seqs: Vec<[u64; 2]>,
    },
}

/// What the router must hold for a prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum State {
    Absent,
    Present(PeerRoute),
}

/// One effective change: what the router must come to hold from `t` on.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change {
    pub t: f64,
    pub seq: u64,
    pub state: State,
}

/// The ledger folded: per prefix, the states the router must reach, in
/// order. A request that does not change the effective state (re-announcing
/// the same route, withdrawing an absent one) still appears: it is a request
/// the daemon must not turn into an UPDATE.
#[derive(Debug, Default)]
pub struct Expected {
    pub changes: BTreeMap<Net, Vec<Change>>,
    /// How many route requests the ledger holds, per family.
    pub requests: BTreeMap<Family, usize>,
    /// When the lab had cut the link: from each `Link { up: false }` to the
    /// next `Link { up: true }` (or forever, if it was never restored).
    pub outages: Vec<(f64, f64)>,
    /// When the lab held the controller's replay (`What::Paused`).
    pub pauses: Vec<(f64, f64)>,
    /// The requests the controller decided without telling the daemon
    /// (`What::Untold`), by `seq`.
    pub untold: BTreeSet<u64>,
}

impl Expected {
    /// Folds the ledger in `seq` order. The export policy starts at accept
    /// (lab/common/speaker/ironbgpd.toml, `export_default = "accept"`). While
    /// it rejects, every prefix's effective state is absent; when it accepts
    /// again, each prefix's last request is in force again.
    #[must_use]
    pub fn fold(entries: &[Entry]) -> Self {
        let mut sorted: Vec<&Entry> = entries.iter().collect();
        sorted.sort_by_key(|e| e.seq);
        let mut accept = true;
        let mut cut: Option<f64> = None;
        let mut asked: BTreeMap<Net, Option<Attrs>> = BTreeMap::new();
        let mut out = Expected::default();
        let effective = |accept: bool, p: &Net, a: &Option<Attrs>| match (accept, a) {
            (true, Some(a)) => State::Present(peer_route(p.family(), a)),
            _ => State::Absent,
        };
        for e in sorted {
            match &e.what {
                What::Announce { prefix, attrs } => {
                    asked.insert(*prefix, Some(attrs.clone()));
                    *out.requests.entry(prefix.family()).or_default() += 1;
                    out.changes.entry(*prefix).or_default().push(Change {
                        t: e.t,
                        seq: e.seq,
                        state: effective(accept, prefix, &Some(attrs.clone())),
                    });
                }
                What::Withdraw { prefix } => {
                    asked.insert(*prefix, None);
                    *out.requests.entry(prefix.family()).or_default() += 1;
                    out.changes.entry(*prefix).or_default().push(Change {
                        t: e.t,
                        seq: e.seq,
                        state: State::Absent,
                    });
                }
                What::ExportPolicy { accept: a } => {
                    if *a == accept {
                        continue;
                    }
                    accept = *a;
                    for (p, req) in &asked {
                        let state = effective(accept, p, req);
                        let list = out.changes.entry(*p).or_default();
                        if list.last().is_some_and(|c| c.state != state) {
                            list.push(Change {
                                t: e.t,
                                seq: e.seq,
                                state,
                            });
                        }
                    }
                }
                What::Link { up: false } => {
                    if cut.is_none() {
                        cut = Some(e.t);
                    }
                }
                What::Link { up: true } => {
                    if let Some(c) = cut.take() {
                        out.outages.push((c, e.t));
                    }
                }
                What::Paused { since } => out.pauses.push((*since, e.t)),
                What::Untold { seqs } => {
                    for [a, b] in seqs {
                        out.untold.extend(*a..=*b);
                    }
                }
                What::Note { .. } | What::Answered { .. } => {}
            }
        }
        if let Some(c) = cut {
            out.outages.push((c, f64::INFINITY));
        }
        out
    }

    /// The end state: every prefix whose last effective change is present.
    #[must_use]
    pub fn end(&self, family: Family) -> BTreeMap<Net, PeerRoute> {
        self.changes
            .iter()
            .filter(|(p, _)| p.family() == family)
            .filter_map(|(p, c)| match c.last().map(|c| &c.state) {
                Some(State::Present(r)) => Some((*p, r.clone())),
                _ => None,
            })
            .collect()
    }
}

/// Reads a ledger written as JSON lines.
///
/// # Errors
///
/// When a line does not parse.
pub fn read_ledger(text: &str) -> Result<Vec<Entry>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| serde_json::from_str(l).map_err(|e| format!("ledger line {}: {e}", i + 1)))
        .collect()
}

/// `AS:value` for a standard community.
#[must_use]
pub fn community(asn: u16, value: u16) -> u32 {
    (u32::from(asn) << 16) | u32::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Net {
        Net::parse(s).unwrap()
    }

    fn entry(seq: u64, t: f64, what: What) -> Entry {
        Entry {
            seq,
            t,
            phase: String::new(),
            what,
        }
    }

    #[test]
    fn prefixes_must_be_canonical() {
        assert!(Net::parse("198.18.0.0/16").is_ok());
        assert!(Net::parse("198.18.0.1/16").is_err());
        assert!(Net::parse("2001:db8::/32").is_ok());
        assert!(Net::parse("2001:db8::1/32").is_err());
        assert!(Net::parse("0.0.0.0/0").is_ok());
        assert!(Net::parse("10.0.0.0/33").is_err());
        assert!(Net::parse("10.0.0.0").is_err());
    }

    #[test]
    fn covering_and_nth() {
        let r = n("198.18.255.0/24");
        assert!(r.covers(&n("198.18.255.7/32")));
        assert!(r.covers(&r));
        assert!(!r.covers(&n("198.18.254.0/24")));
        assert!(!r.covers(&n("198.18.0.0/16")));
        assert!(!r.covers(&n("2001:db8::/32")));
        assert_eq!(n("100.64.0.0/10").nth(32, 258).to_string(), "100.64.1.2/32");
        assert_eq!(
            n("2001:db8:1::/48").nth(64, 3).to_string(),
            "2001:db8:1:3::/64"
        );
        assert!(refused(&n("198.18.255.9/32")));
        assert!(refused(&n("2001:db8:ff12::/48")));
        assert!(!refused(&n("2001:db8:fe00::/48")));
    }

    #[test]
    fn the_last_request_wins_and_the_peer_route_follows_rfc_4271() {
        let asked = Attrs {
            local_pref: Some(300),
            med: Some(5),
            communities: vec![community(64496, 2), community(64496, 1)],
            ..Attrs::plain()
        };
        let p = n("198.18.0.1/32");
        let q = n("2001:db8:1::/48");
        let e = Expected::fold(&[
            entry(2, 2.0, What::Withdraw { prefix: p }),
            entry(
                1,
                1.0,
                What::Announce {
                    prefix: p,
                    attrs: asked.clone(),
                },
            ),
            entry(
                3,
                3.0,
                What::Announce {
                    prefix: q,
                    attrs: asked.clone(),
                },
            ),
        ]);
        assert!(e.end(Family::Ipv4).is_empty(), "the withdrawal came last");
        let v6 = e.end(Family::Ipv6);
        let r = &v6[&q];
        assert_eq!(r.as_path, "64496");
        assert_eq!(r.next_hop, IpAddr::V6(SPEAKER_V6));
        assert_eq!(r.local_pref, None, "RFC 4271 §5.1.5");
        assert_eq!(r.med, Some(5), "RFC 4271 §5.1.4: set here, so sent (#530)");
        assert_eq!(r.communities.len(), 2);
        assert_eq!(e.requests[&Family::Ipv4], 2);
    }

    #[test]
    fn a_rejecting_export_policy_empties_the_end_state_and_accept_restores_it() {
        let p = n("198.18.0.1/32");
        let reject = Expected::fold(&[
            entry(
                1,
                1.0,
                What::Announce {
                    prefix: p,
                    attrs: Attrs::plain(),
                },
            ),
            entry(2, 2.0, What::ExportPolicy { accept: false }),
            entry(
                3,
                3.0,
                What::Announce {
                    prefix: n("198.18.0.2/32"),
                    attrs: Attrs::plain(),
                },
            ),
        ]);
        assert!(reject.end(Family::Ipv4).is_empty());
        assert_eq!(
            reject.changes[&p].len(),
            2,
            "present, then absent at the policy change"
        );
        let again = Expected::fold(&[
            entry(
                1,
                1.0,
                What::Announce {
                    prefix: p,
                    attrs: Attrs::plain(),
                },
            ),
            entry(2, 2.0, What::ExportPolicy { accept: false }),
            entry(3, 3.0, What::Withdraw { prefix: p }),
            entry(
                4,
                4.0,
                What::Announce {
                    prefix: n("198.18.0.2/32"),
                    attrs: Attrs::plain(),
                },
            ),
            entry(5, 5.0, What::ExportPolicy { accept: true }),
        ]);
        let end = again.end(Family::Ipv4);
        assert_eq!(
            end.keys().copied().collect::<Vec<_>>(),
            vec![n("198.18.0.2/32")]
        );
    }

    #[test]
    fn the_ledger_round_trips() {
        let e = entry(
            7,
            1.5,
            What::Announce {
                prefix: n("2001:db8::/32"),
                attrs: Attrs {
                    large: vec![[64496, 1, 2]],
                    ..Attrs::plain()
                },
            },
        );
        let line = serde_json::to_string(&e).unwrap();
        let back = read_ledger(&line).unwrap();
        assert_eq!(back[0].what, e.what);
    }

    #[test]
    fn link_cuts_fold_into_outages_and_change_no_route() {
        let p = n("198.18.0.1/32");
        let ann = |seq, t| {
            entry(
                seq,
                t,
                What::Announce {
                    prefix: p,
                    attrs: Attrs::plain(),
                },
            )
        };
        let e = Expected::fold(&[
            ann(0, 1.0),
            entry(1, 2.0, What::Link { up: false }),
            ann(2, 3.0),
            entry(3, 4.0, What::Link { up: true }),
            entry(4, 6.0, What::Link { up: false }),
        ]);
        // The second cut is never restored: it lasts to the end.
        assert_eq!(e.outages, vec![(2.0, 4.0), (6.0, f64::INFINITY)]);
        assert_eq!(e.changes[&p].len(), 2);
        let line = serde_json::to_string(&entry(5, 1.0, What::Link { up: true })).unwrap();
        assert_eq!(read_ledger(&line).unwrap()[0].what, What::Link { up: true });
    }

    // ---- Survivors of cargo-mutants (#617). ----

    /// Every bit of an address counts, the top one of IPv6 too: a prefix
    /// with its own bits only parses, one with a host bit set does not, and
    /// coverage compares the prefix's bits alone.
    #[test]
    fn prefixes_at_the_top_of_the_address_space_parse_and_cover() {
        for p in [
            "8000::/1",
            "ff00::/8",
            "ffff:ffff::/32",
            "128.0.0.0/1",
            "255.255.255.255/32",
        ] {
            assert_eq!(n(p).to_string(), p);
        }
        assert!(Net::parse("ff00::1/8").is_err());
        assert!(Net::parse("8000::/0").is_err());
        assert!(n("ff00::/8").covers(&n("ff02::1/128")));
        assert!(!n("ff00::/8").covers(&n("fe80::/64")));
    }

    /// `nth` refuses an index that does not fit in the prefix, rather than
    /// carrying into the bits of the prefix itself.
    #[test]
    fn nth_stays_inside_its_prefix() {
        let r = n("198.18.255.0/24");
        assert_eq!(r.nth(32, 255).to_string(), "198.18.255.255/32");
        assert!(std::panic::catch_unwind(|| r.nth(32, 256)).is_err());
        let r6 = n("2001:db8:ff00::/40");
        assert_eq!(r6.nth(48, 255).to_string(), "2001:db8:ffff::/48");
        assert!(std::panic::catch_unwind(|| r6.nth(48, 256)).is_err());
    }
}
