// daemon/ingress.rs — checks a received announcement must pass *before* import
// policy, as pure values.
//
// This module decides; it never touches a RIB. Three layers, kept apart
// (issue #138):
//
// 1. Verdict (here, pure): `IngressGate` looks at an announcement's prefix,
//    AS_PATH and next hop and returns `Option<IngressDrop>`.
//    `IngressDrop::disposition` maps the reason to what must happen to the
//    peer's route.
// 2. RIB (`import.rs`, `route.rs`): applies the disposition to the Adj-RIB-In
//    and Loc-RIB — the same reconciliation an import-policy rejection uses
//    (issue #80).
// 3. Side effects (FIB, outbound UPDATEs) stay with the caller of
//    `process_update`.
//
// Both arrival (`process_update`) and soft reconfiguration
// (`reapply_import_policy`) ask the same gate, so a route is judged the same
// way however it reaches the Loc-RIB.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Instant;

use ironbgp_rib::Route;
use ironbgp_session::message::{MpReachNlri, MpUnreachNlri, PathAttribute, UpdateMessage};
use ironbgp_sys::fib::OwnAddresses;
use ironbgp_types::{AfiSafi, AsPath, Asn, IpAddress, NextHop, Nlri};

use super::family_gate::{Discard, DiscardLog, Kind, LogLine, SUMMARY_INTERVAL};

/// Why an announcement is not usable as received, before import policy runs.
///
/// Each reason carries the RFC clause that rejects the route and, through
/// [`disposition`](Self::disposition), what the older route from the same peer
/// for the same NLRI must become. In every case that older route must leave
/// service: RFC 4271 §9, "the new route SHALL replace the older route in the
/// Adj-RIB-In, thus implicitly withdrawing the older route from service".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngressDrop {
    /// AS 0 in AS_PATH. RFC 7607 §2 prohibits it and delegates the handling
    /// of such an UPDATE to RFC 7606, i.e. treat-as-withdraw.
    AsZero,
    /// An AS_SET or AS_CONFED_SET in AS_PATH. RFC 9774 §3: "MUST use the
    /// "treat-as-withdraw" error handling behavior". The session decoder
    /// already does this for wire input; the daemon holds the rule too for a
    /// session implementation that does not use that decoder.
    AsSet,
    /// The local AS, or the local AS Confederation Identifier, appears in
    /// AS_PATH. RFC 4271 §9.1.2: "the BGP route should be excluded from the
    /// Phase 2 decision function"; RFC 5065 §4: the Confederation Identifier
    /// is treated "in the same fashion as if it had received a path
    /// containing its own AS number".
    AsLoop,
    /// NEXT_HOP is not "a valid IP host address" (RFC 4271 §6.3): unspecified,
    /// loopback, multicast or broadcast. RFC 7606 §3(e) replaces the session
    /// reset with treat-as-withdraw for NEXT_HOP errors.
    NextHopSyntax,
    /// NEXT_HOP is an address of the receiving speaker's own (RFC 4271 §6.3
    /// (a)): on this session, or any other the host has.
    /// "The route SHOULD be ignored" and no session reset is specified, so
    /// RFC 7606 §3(e) does not apply.
    NextHopOwnAddress,
    /// The prefix itself cannot be a unicast destination
    /// ([`is_unicast_destination`]). RFC 4271 §6.3: "If a prefix in the NLRI
    /// field is semantically incorrect (e.g., an unexpected multicast IP
    /// address), an error SHOULD be logged locally, and the prefix SHOULD be
    /// ignored." It concerns that prefix alone: the others of its UPDATE
    /// stand, and the session stays up.
    NlriSemantic,
}

/// What an [`IngressDrop`] does to the peer's older route for the same NLRI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// RFC 7606 §2: handled "just as if they had been listed in the WITHDRAWN
    /// ROUTES field", "thus causing them to be removed from the Adj-RIB-In".
    /// The route leaves the Adj-RIB-In and the Loc-RIB.
    TreatAsWithdraw,
    /// A well-formed route that may not be used. It replaces the older route
    /// in the Adj-RIB-In (RFC 4271 §9) but is not a Phase 2 input (§9.1.1,
    /// §9.1.2), so the peer has no Loc-RIB candidate. Like a policy
    /// rejection, it stays in the Adj-RIB-In for soft reconfiguration.
    Ineligible,
}

impl IngressDrop {
    /// The treatment this reason requires.
    pub(crate) const fn disposition(self) -> Disposition {
        match self {
            Self::AsZero | Self::AsSet | Self::NextHopSyntax => Disposition::TreatAsWithdraw,
            Self::AsLoop | Self::NextHopOwnAddress | Self::NlriSemantic => Disposition::Ineligible,
        }
    }

    /// Short reason for logs, with the clause it comes from.
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::AsZero => "AS_PATH contains reserved AS 0 (RFC 7607)",
            Self::AsSet => "AS_PATH contains AS_SET or AS_CONFED_SET (RFC 9774)",
            Self::AsLoop => {
                "AS_PATH contains the local AS or confederation ID (RFC 4271 §9.1.2 / RFC 5065 §4)"
            }
            Self::NextHopSyntax => "NEXT_HOP is not a valid host address (RFC 4271 §6.3)",
            Self::NextHopOwnAddress => "NEXT_HOP is the receiver's own address (RFC 4271 §6.3 (a))",
            Self::NlriSemantic => "prefix is multicast or reserved (RFC 4271 §6.3)",
        }
    }

    /// The reason that governs when two apply to one route: treat-as-withdraw
    /// removes the route outright, so it wins over an ineligible verdict.
    pub(crate) fn most_severe(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(x), Some(y)) => Some(if x.disposition() == Disposition::TreatAsWithdraw {
                x
            } else {
                y
            }),
            (x, None) => x,
            (None, y) => y,
        }
    }
}

/// The local identity an announcement is checked against: our AS, our
/// Confederation Identifier, our address toward the sending peer, and the
/// host's other addresses.
///
/// Built once per UPDATE (or per re-evaluation pass) from daemon state; holds
/// no RIB reference, so every check is a pure function of its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IngressGate {
    local_as: Asn,
    confederation_id: Option<Asn>,
    local_v4: Option<Ipv4Addr>,
    local_v6: Option<Ipv6Addr>,
    own_addresses: Arc<OwnAddresses>,
}

impl IngressGate {
    /// `local_v4` is the daemon's address toward the peer under check (RFC
    /// 4271 §6.3 (a) compares NEXT_HOP with "the IP address of the receiving
    /// speaker"); `local_v6` is the daemon's IPv6 address. `None` disables the
    /// own-address check for that family.
    pub(crate) fn new(
        local_as: u32,
        confederation_id: Option<u32>,
        local_v4: Option<Ipv4Addr>,
        local_v6: Option<Ipv6Addr>,
    ) -> Self {
        Self {
            local_as: Asn::new(local_as),
            confederation_id: confederation_id.map(Asn::new),
            local_v4,
            local_v6,
            own_addresses: Arc::default(),
        }
    }

    /// The host's addresses, as the kernel had them when last read. RFC 4271
    /// §6.3 (a) rules out "the IP address of the receiving speaker", which has
    /// more than the one on this session.
    pub(crate) fn with_own_addresses(mut self, own: &Arc<OwnAddresses>) -> Self {
        self.own_addresses = Arc::clone(own);
        self
    }

    fn is_own(&self, addr: IpAddr) -> bool {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::OnlySessionAddressIsOwn) {
            return false;
        }
        self.own_addresses.contains(addr)
    }

    /// Checks an AS_PATH. Shared by every NLRI of an UPDATE, so
    /// `process_update` evaluates it once per UPDATE. AS 0 and set segments
    /// take precedence over a loop: theirs is the stronger
    /// (treat-as-withdraw) verdict.
    pub(crate) fn check_as_path(&self, as_path: &AsPath) -> Option<IngressDrop> {
        if as_path.contains(Asn::ZERO) {
            Some(IngressDrop::AsZero)
        } else if as_path.contains_as_set() {
            Some(IngressDrop::AsSet)
        } else if as_path.contains(self.local_as)
            || self.confederation_id.is_some_and(|id| as_path.contains(id))
        {
            Some(IngressDrop::AsLoop)
        } else {
            None
        }
    }

    /// Checks a next hop. A syntactically invalid address is reported as
    /// such even when it also equals our own address.
    pub(crate) fn check_next_hop(&self, next_hop: &NextHop) -> Option<IngressDrop> {
        match *next_hop {
            NextHop::V4(addr) => {
                if is_valid_host_v4(addr) {
                    (self.local_v4 == Some(addr) || self.is_own(addr.into()))
                        .then_some(IngressDrop::NextHopOwnAddress)
                } else {
                    Some(IngressDrop::NextHopSyntax)
                }
            }
            NextHop::V6(addr) => self.check_global_v6(addr),
            // RFC 2545 §3: the link-local address is interface-scoped, so only
            // its syntax (not multicast) is checked; the global one is
            // checked as for `V6`.
            NextHop::V6WithLinkLocal { global, link_local } => {
                if link_local.is_multicast() {
                    Some(IngressDrop::NextHopSyntax)
                } else {
                    self.check_global_v6(global)
                }
            }
        }
    }

    fn check_global_v6(&self, addr: Ipv6Addr) -> Option<IngressDrop> {
        if is_valid_host_v6(addr) {
            (self.local_v6 == Some(addr) || self.is_own(addr.into()))
                .then_some(IngressDrop::NextHopOwnAddress)
        } else {
            Some(IngressDrop::NextHopSyntax)
        }
    }

    /// Checks an announced prefix of a unicast family.
    pub(crate) fn check_nlri<A: IpAddress>(nlri: &Nlri<A>) -> Option<IngressDrop> {
        if mutant(Mutant::SemanticNlriAccepted) {
            return None;
        }
        (!is_unicast_destination(nlri)).then_some(IngressDrop::NlriSemantic)
    }

    /// Checks a stored route: its prefix, AS_PATH and next hop. Used when a
    /// route comes from the Adj-RIB-In (re-evaluation) rather than from a
    /// fresh UPDATE.
    pub(crate) fn check_route<A: IpAddress>(&self, route: &Route<A>) -> Option<IngressDrop> {
        let nlri = if mutant(Mutant::IgnoredNlriNotRechecked) {
            None
        } else {
            Self::check_nlri(&route.nlri)
        };
        IngressDrop::most_severe(
            self.check_as_path(&route.as_path),
            IngressDrop::most_severe(
                route
                    .next_hop
                    .as_ref()
                    .and_then(|nh| self.check_next_hop(nh)),
                nlri,
            ),
        )
    }
}

/// Whether `nlri` can be the destination of a unicast route.
///
/// Not when it lies in IPv4 class D (224.0.0.0/4, multicast) or class E
/// (240.0.0.0/4, "reserved for future addressing modes": RFC 1112 §4; not
/// forwardable: RFC 6890 Table 15), or in IPv6 multicast (ff00::/8, RFC 4291
/// §2.4). A shorter prefix that merely covers one of these, a default route
/// included, is an ordinary aggregate.
///
/// Only the prefix's own bits are looked at, so 224.0.0.0/2 is 192.0.0.0/2:
/// "the value of the trailing bits is irrelevant" (RFC 4271 §4.3).
fn is_unicast_destination<A: IpAddress>(nlri: &Nlri<A>) -> bool {
    let bits = nlri.masked().prefix().ip().to_u128();
    if A::BITS == 32 {
        // Classes D and E are the addresses that begin 111.
        bits >> 29 != 0b111
    } else {
        bits >> 120 != 0xff
    }
}

/// The announced prefixes of one family that one UPDATE had ignored as
/// [`IngressDrop::NlriSemantic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IgnoredNlri {
    family: AfiSafi,
    prefixes: usize,
    /// The first of them, for the log.
    first: String,
}

impl IgnoredNlri {
    /// Adds `nlri` of `family` to `ignored`.
    pub(crate) fn add<A: IpAddress>(ignored: &mut Option<Self>, family: AfiSafi, nlri: &Nlri<A>) {
        match ignored {
            Some(i) => i.prefixes += 1,
            None => {
                *ignored = Some(Self {
                    family,
                    prefixes: 1,
                    first: nlri.to_string(),
                });
            }
        }
    }

    /// Counts and logs these prefixes from `peer`: RFC 4271 §6.3's "an error
    /// SHOULD be logged locally". Every prefix is counted. The log has the
    /// session's first UPDATE with one, per family, and then a summary at most
    /// every [`SUMMARY_INTERVAL`], so a peer cannot flood it.
    pub(crate) fn report(&self, log: &mut DiscardLog, peer: IpAddr, now: Instant) {
        if !mutant(Mutant::IgnoredNlriUncounted) {
            crate::metrics::on_nlri_ignored(peer, "semantic", self.prefixes);
        }
        let discard = Discard {
            family: self.family,
            kind: Kind::Announcement,
            prefixes: self.prefixes,
        };
        match log.record(peer, discard, now) {
            LogLine::First => tracing::warn!(
                %peer,
                afi_safi = %self.family,
                prefix = %self.first,
                prefixes = self.prefixes,
                "ignoring announcement: {}; further ones are summarised at most every {}s",
                IngressDrop::NlriSemantic.describe(),
                SUMMARY_INTERVAL.as_secs()
            ),
            LogLine::Summary { parts, prefixes } => tracing::warn!(
                %peer,
                afi_safi = %self.family,
                last_prefix = %self.first,
                updates = parts,
                prefixes,
                "still ignoring announcements: {}",
                IngressDrop::NlriSemantic.describe()
            ),
            LogLine::Quiet => {}
        }
    }
}

// Negative controls: see `super::mutants`.

#[cfg(test)]
use super::mutants::{Mutant, active as mutant};

#[cfg(not(test))]
#[derive(Clone, Copy)]
enum Mutant {
    SemanticNlriAccepted,
    IgnoredNlriNotRechecked,
    IgnoredNlriUncounted,
}

#[cfg(not(test))]
const fn mutant(_: Mutant) -> bool {
    false
}

/// A route-reflection loop (RFC 4456 §8) found in a received UPDATE.
///
/// Both attributes belong to the whole UPDATE, so the verdict covers every
/// route it announces. RFC 4456 §8 says such a route "SHOULD be ignored", but
/// the peer has still replaced its older route for each announced NLRI (RFC
/// 4271 §3.1 (b): "a replacement route with the same NLRI can be advertised"
/// is one of the three ways a route is "withdrawn from service"). The daemon
/// therefore handles the announcements with [`treat_as_withdraw`] (issue #308).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReflectionLoop {
    /// "A router that recognizes the ORIGINATOR_ID attribute SHOULD ignore a
    /// route received with its BGP Identifier as the ORIGINATOR_ID."
    OriginatorId,
    /// "If the local CLUSTER_ID is found in the CLUSTER_LIST, the
    /// advertisement received SHOULD be ignored."
    ClusterList,
}

impl ReflectionLoop {
    /// Checks an UPDATE's attributes against our BGP Identifier and, on a
    /// route reflector, our CLUSTER_ID.
    ///
    /// `cluster_id` is `None` when this speaker reflects nothing: it then has
    /// no CLUSTER_ID, and only the ORIGINATOR_ID check applies (issue #356).
    ///
    /// Only the first ORIGINATOR_ID and the first CLUSTER_LIST count: RFC
    /// 7606 §3(g) says that for an attribute that "appears more than once in
    /// an UPDATE message, then all the occurrences of the attribute other than
    /// the first one SHALL be discarded".
    ///
    /// The caller decides whether the check applies at all: RFC 7606 §7.9 /
    /// §7.10 discard both attributes when they come from an external
    /// neighbor, so only UPDATEs from internal peers reach this.
    pub(crate) fn find(
        attributes: &[PathAttribute],
        local_bgp_id: Ipv4Addr,
        cluster_id: Option<u32>,
    ) -> Option<Self> {
        let originator = attributes.iter().find_map(|a| match a {
            PathAttribute::OriginatorId(id) => Some(*id),
            _ => None,
        });
        let cluster_list = attributes.iter().find_map(|a| match a {
            PathAttribute::ClusterList(list) => Some(list),
            _ => None,
        });
        if originator == Some(local_bgp_id) {
            Some(Self::OriginatorId)
        } else if cluster_id
            .zip(cluster_list)
            .is_some_and(|(id, list)| list.contains(&id))
        {
            Some(Self::ClusterList)
        } else {
            None
        }
    }

    /// Short reason for logs, with the clause it comes from.
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::OriginatorId => "ORIGINATOR_ID is our BGP Identifier (RFC 4456 §8)",
            Self::ClusterList => "CLUSTER_LIST contains our CLUSTER_ID (RFC 4456 §8)",
        }
    }
}

/// Rewrites `msg` so that every route it announces is withdrawn instead, as
/// RFC 7606 §2 defines treat-as-withdraw: "as though all contained routes had
/// been withdrawn just as if they had been listed in the WITHDRAWN ROUTES field
/// (or in the MP_UNREACH_NLRI attribute if appropriate) of the UPDATE message".
///
/// The WITHDRAWN ROUTES field and every MP_UNREACH_NLRI are kept: RFC 4271 §9
/// removes withdrawn routes whatever the UPDATE's attributes say. The classic
/// NLRI move to WITHDRAWN ROUTES and each MP_REACH_NLRI becomes an
/// MP_UNREACH_NLRI of the same AFI/SAFI. Every other attribute is dropped, as
/// it described only the routes that are no longer being installed.
pub(crate) fn treat_as_withdraw(msg: UpdateMessage) -> UpdateMessage {
    let UpdateMessage {
        mut withdrawn,
        attributes,
        announced,
    } = msg;
    withdrawn.extend(announced);
    let attributes = attributes
        .into_iter()
        .filter_map(|attr| match attr {
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi, prefixes, ..
            }) => Some(PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi,
                prefixes,
            })),
            unreach @ PathAttribute::MpUnreachNlri(_) => Some(unreach),
            _ => None,
        })
        .collect();
    UpdateMessage {
        withdrawn,
        attributes,
        announced: vec![],
    }
}

/// RFC 4271 §6.3: "Syntactic correctness means that the NEXT_HOP attribute
/// represents a valid IP host address." The same test origination applies
/// (issue #686): not 0.0.0.0/8, 127/8, multicast, the limited broadcast or
/// 240/4 ([`crate::originated_next_hop::InvalidNextHopV4`] cites each).
fn is_valid_host_v4(addr: Ipv4Addr) -> bool {
    crate::originated_next_hop::host_next_hop_v4(addr).is_ok()
}

/// RFC 4291 §2.5.2 (unspecified) and §2.7 (multicast): neither identifies a
/// host. A bare link-local global next hop is accepted because GoBGP and BIRD
/// both use one legitimately in single-hop sessions.
fn is_valid_host_v6(addr: Ipv6Addr) -> bool {
    !addr.is_unspecified() && !addr.is_multicast()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL_AS: u32 = 65001;
    const CONFED_ID: u32 = 65100;
    const OWN_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
    const OWN_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);

    fn gate() -> IngressGate {
        IngressGate::new(LOCAL_AS, Some(CONFED_ID), Some(OWN_V4), Some(OWN_V6))
    }

    fn path(asns: &[u32]) -> AsPath {
        AsPath::from_sequence(asns.iter().copied().map(Asn::new).collect())
    }

    /// RFC 4271 §9.1.2 / RFC 5065 §4.
    #[test]
    fn local_as_and_confederation_id_are_loops() {
        assert_eq!(
            gate().check_as_path(&path(&[65002, LOCAL_AS])),
            Some(IngressDrop::AsLoop)
        );
        assert_eq!(
            gate().check_as_path(&path(&[65002, CONFED_ID, 65003])),
            Some(IngressDrop::AsLoop)
        );
        assert_eq!(gate().check_as_path(&path(&[65002, 65003])), None);
    }

    /// Without a confederation the Confederation Identifier is not special.
    #[test]
    fn confederation_id_is_ignored_when_not_configured() {
        let gate = IngressGate::new(LOCAL_AS, None, None, None);
        assert_eq!(gate.check_as_path(&path(&[CONFED_ID])), None);
    }

    /// RFC 7607 §2: AS 0 is a malformed path; it outranks a loop.
    #[test]
    fn as_zero_outranks_a_loop() {
        assert_eq!(
            gate().check_as_path(&path(&[0, LOCAL_AS])),
            Some(IngressDrop::AsZero)
        );
    }

    /// RFC 9774 §3: either set type, treat-as-withdraw, outranking a loop.
    #[test]
    fn as_sets_are_treat_as_withdraw() {
        use ironbgp_types::AsPathSegment;
        for segment in [
            AsPathSegment::Set(vec![Asn::new(LOCAL_AS)]),
            AsPathSegment::ConfedSet(vec![Asn::new(65002)]),
        ] {
            let verdict = gate().check_as_path(&AsPath::from_segments(vec![segment]));
            assert_eq!(verdict, Some(IngressDrop::AsSet));
        }
        assert_eq!(
            IngressDrop::AsSet.disposition(),
            Disposition::TreatAsWithdraw
        );
    }

    /// RFC 4271 §6.3 syntactic + RFC 1122 §3.2.1.3.
    #[test]
    fn invalid_v4_host_addresses_are_syntactic_errors() {
        for addr in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(224, 0, 0, 5),
            Ipv4Addr::BROADCAST,
            // Issue #686: RFC 1122 §3.2.1.3 (b) "{ 0, <Host-number> } ...
            // MUST NOT be sent"; RFC 1112 §4 class E, "reserved".
            Ipv4Addr::new(0, 1, 2, 3),
            Ipv4Addr::new(240, 0, 0, 1),
        ] {
            assert_eq!(
                gate().check_next_hop(&NextHop::V4(addr)),
                Some(IngressDrop::NextHopSyntax),
                "{addr}"
            );
        }
        for addr in [
            Ipv4Addr::new(192, 0, 2, 1),
            Ipv4Addr::new(169, 254, 0, 1),
            Ipv4Addr::new(223, 255, 255, 255),
        ] {
            assert_eq!(gate().check_next_hop(&NextHop::V4(addr)), None, "{addr}");
        }
    }

    /// RFC 4271 §6.3 (a): our own address is semantically, not syntactically,
    /// incorrect — a different clause with a different consequence.
    #[test]
    fn own_address_is_semantic() {
        assert_eq!(
            gate().check_next_hop(&NextHop::V4(OWN_V4)),
            Some(IngressDrop::NextHopOwnAddress)
        );
        assert_eq!(
            gate().check_next_hop(&NextHop::V6(OWN_V6)),
            Some(IngressDrop::NextHopOwnAddress)
        );
        let no_local = IngressGate::new(LOCAL_AS, None, None, None);
        assert_eq!(no_local.check_next_hop(&NextHop::V4(OWN_V4)), None);
    }

    /// RFC 4291 §2.5.2 / §2.7, and RFC 2545 §3's link-local companion.
    #[test]
    fn invalid_v6_host_addresses_are_syntactic_errors() {
        for nh in [
            NextHop::V6(Ipv6Addr::UNSPECIFIED),
            NextHop::V6("ff02::1".parse().unwrap()),
            NextHop::V6WithLinkLocal {
                global: "2001:db8::1".parse().unwrap(),
                link_local: "ff02::1".parse().unwrap(),
            },
            NextHop::V6WithLinkLocal {
                global: Ipv6Addr::UNSPECIFIED,
                link_local: "fe80::1".parse().unwrap(),
            },
        ] {
            assert_eq!(
                gate().check_next_hop(&nh),
                Some(IngressDrop::NextHopSyntax),
                "{nh:?}"
            );
        }
        assert_eq!(
            gate().check_next_hop(&NextHop::V6WithLinkLocal {
                global: "2001:db8::1".parse().unwrap(),
                link_local: "fe80::1".parse().unwrap(),
            }),
            None
        );
    }

    /// RFC 7606 §3(e) vs RFC 4271 §6.3 "SHOULD be ignored": the dispositions
    /// differ, and treat-as-withdraw wins when both apply.
    #[test]
    fn dispositions_and_precedence() {
        assert_eq!(
            IngressDrop::AsZero.disposition(),
            Disposition::TreatAsWithdraw
        );
        assert_eq!(
            IngressDrop::NextHopSyntax.disposition(),
            Disposition::TreatAsWithdraw
        );
        assert_eq!(IngressDrop::AsLoop.disposition(), Disposition::Ineligible);
        assert_eq!(
            IngressDrop::NextHopOwnAddress.disposition(),
            Disposition::Ineligible
        );
        for (a, b, want) in [
            (
                Some(IngressDrop::AsLoop),
                Some(IngressDrop::NextHopSyntax),
                Some(IngressDrop::NextHopSyntax),
            ),
            (
                Some(IngressDrop::NextHopSyntax),
                Some(IngressDrop::AsLoop),
                Some(IngressDrop::NextHopSyntax),
            ),
            (Some(IngressDrop::AsLoop), None, Some(IngressDrop::AsLoop)),
            (None, Some(IngressDrop::AsZero), Some(IngressDrop::AsZero)),
            (None, None, None),
        ] {
            assert_eq!(IngressDrop::most_severe(a, b), want);
        }
    }

    // ── RFC 4456 §8 reflection loops (issue #308) ──────────────────────────

    const OUR_ID: Ipv4Addr = Ipv4Addr::new(1, 2, 3, 4);
    const OUR_CLUSTER: u32 = 42;

    fn find(attributes: &[PathAttribute]) -> Option<ReflectionLoop> {
        ReflectionLoop::find(attributes, OUR_ID, Some(OUR_CLUSTER))
    }

    /// RFC 4456 §8: "SHOULD ignore a route received with its BGP Identifier
    /// as the ORIGINATOR_ID"; "If the local CLUSTER_ID is found in the
    /// CLUSTER_LIST, the advertisement received SHOULD be ignored" — found
    /// anywhere in the list, not only at its head.
    #[test]
    fn our_originator_id_or_cluster_id_is_a_reflection_loop() {
        assert_eq!(
            find(&[PathAttribute::OriginatorId(OUR_ID)]),
            Some(ReflectionLoop::OriginatorId)
        );
        assert_eq!(
            find(&[PathAttribute::ClusterList(vec![7, OUR_CLUSTER, 9])]),
            Some(ReflectionLoop::ClusterList)
        );
        assert_eq!(
            find(&[
                PathAttribute::OriginatorId(Ipv4Addr::new(9, 9, 9, 9)),
                PathAttribute::ClusterList(vec![7, 9]),
            ]),
            None
        );
        assert_eq!(find(&[]), None);
    }

    /// RFC 4456 §8: the ORIGINATOR_ID check is for any "router that recognizes
    /// the ORIGINATOR_ID attribute"; with the CLUSTER_LIST, "an RR can identify"
    /// a loop, and a speaker that reflects nothing is not one.
    #[test]
    fn without_a_cluster_id_only_the_originator_id_is_checked() {
        let cluster_list = PathAttribute::ClusterList(vec![OUR_CLUSTER, u32::from(OUR_ID)]);
        assert_eq!(
            ReflectionLoop::find(
                &[cluster_list.clone(), PathAttribute::OriginatorId(OUR_ID)],
                OUR_ID,
                None
            ),
            Some(ReflectionLoop::OriginatorId)
        );
        assert_eq!(ReflectionLoop::find(&[cluster_list], OUR_ID, None), None);
    }

    /// RFC 7606 §3(g): every occurrence of a repeated attribute "other than
    /// the first one SHALL be discarded", so a later copy carrying our
    /// identity is not a loop, and a first copy carrying it is.
    #[test]
    fn only_the_first_of_a_repeated_attribute_counts() {
        let other = Ipv4Addr::new(9, 9, 9, 9);
        assert_eq!(
            find(&[
                PathAttribute::OriginatorId(other),
                PathAttribute::OriginatorId(OUR_ID),
            ]),
            None
        );
        assert_eq!(
            find(&[
                PathAttribute::OriginatorId(OUR_ID),
                PathAttribute::OriginatorId(other),
            ]),
            Some(ReflectionLoop::OriginatorId)
        );
        assert_eq!(
            find(&[
                PathAttribute::ClusterList(vec![7]),
                PathAttribute::ClusterList(vec![OUR_CLUSTER]),
            ]),
            None
        );
    }

    /// RFC 7606 §2: announced routes are handled "as if they had been listed
    /// in the WITHDRAWN ROUTES field (or in the MP_UNREACH_NLRI attribute if
    /// appropriate)"; RFC 4271 §9: listed withdrawals are removed regardless.
    #[test]
    fn treat_as_withdraw_moves_every_announcement_to_its_withdrawal_field() {
        use ironbgp_types::{AfiSafi, Nlri};
        let w4: Nlri<Ipv4Addr> = "198.51.100.0/24".parse().unwrap();
        let a4: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        let mp4: Nlri<Ipv4Addr> = "203.0.113.0/24".parse().unwrap();
        let a6: Nlri<Ipv6Addr> = "2001:db8:1::/48".parse().unwrap();
        let w6: Nlri<Ipv6Addr> = "2001:db8:2::/48".parse().unwrap();
        let msg = UpdateMessage {
            withdrawn: vec![w4],
            attributes: vec![
                PathAttribute::Origin(ironbgp_types::Origin::Igp),
                PathAttribute::OriginatorId(OUR_ID),
                PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    next_hop: NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)),
                    prefixes: vec![ironbgp_session::message::Prefix::V4(mp4)],
                }),
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(OWN_V6),
                    prefixes: vec![ironbgp_session::message::Prefix::V6(a6)],
                }),
                PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    prefixes: vec![ironbgp_session::message::Prefix::V6(w6)],
                }),
            ],
            announced: vec![a4],
        };

        let out = treat_as_withdraw(msg);

        assert_eq!(out.withdrawn, vec![w4, a4]);
        assert!(out.announced.is_empty());
        assert_eq!(
            out.attributes,
            vec![
                PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    prefixes: vec![ironbgp_session::message::Prefix::V4(mp4)],
                }),
                PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    prefixes: vec![ironbgp_session::message::Prefix::V6(a6)],
                }),
                PathAttribute::MpUnreachNlri(MpUnreachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    prefixes: vec![ironbgp_session::message::Prefix::V6(w6)],
                }),
            ]
        );
    }
}
