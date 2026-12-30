//! RFC 8893 egress origin validation (`[daemon.rpki] reject_invalid_on_export`,
//! issue #552, ADR-090).
//!
//! Expectations from the RFC text, not from the code:
//!
//! - RFC 8893 §3: "BGP implementations supporting RPKI-based origin
//!   validation MUST provide the same policy configuration primitives for
//!   decisions based on the validation state available for use in ingress,
//!   redistribution, and egress policies. When applied to egress policy,
//!   validation state MUST be determined using the effective origin AS of
//!   the route as it will (or would) be announced to the peer."
//! - RFC 8893 §1: "Any AS_PATH modifications resulting in effective origin AS
//!   change MUST be taken into account", among them "confederation
//!   [RFC5065]".
//! - RFC 8893 §4: the validating policy SHOULD apply "after any existing
//!   non-validating outbound policies".
//! - RFC 8481 §5: "Absent specific operator configuration, policy MUST NOT be
//!   applied": off unless configured.
//! - RFC 6811 §4: when a VRP is added or deleted "the implementation MUST
//!   re-validate any affected prefixes".
//!
//! The path changes the daemon makes on export, by which the effective origin
//! is found (RFC 4271 §5.1.2, RFC 5065 §4.1, §5.3): toward an external peer
//! confederation segments are removed and the AS the peer sees (our AS, or
//! the Confederation Identifier for a member) is prepended; toward a
//! confederation member our Member-AS Number is prepended in an
//! `AS_CONFED_SEQUENCE`; toward an internal peer the path is unchanged. The
//! origin is then read by RFC 6811 §2. Where it is "the BGP speaker's own AS"
//! (an empty path, or one ending in a confederation segment), ADR-090 uses
//! the AS the route carries when it leaves us.
//!
//! The ASNs are documentation ASNs (RFC 5398), and the prefixes documentation
//! prefixes (RFC 5737, RFC 3849).

use std::collections::HashSet;
use std::time::Duration;

use ironbgp_types::AsPathSegment;
use proptest::prelude::*;

use super::*;

/// The AS Confederation Identifier, when we are a member of one.
const CONFED_ID: u32 = 64496;
/// Our AS; our Member-AS Number in a confederation.
const LOCAL: u32 = 64500;
/// Another member of the confederation.
const OTHER_MEMBER: u32 = 64501;
/// The external peer routes are learned from.
const SOURCE_AS: u32 = 64510;
/// The external peer routes are sent to.
const EXT_AS: u32 = 64511;
/// An AS on no session.
const FAR_AS: u32 = 64512;

const SOURCE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8));
const EXT: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11));
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
const MEMBER_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const RUNTIME: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 30));

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

fn peer_config(address: IpAddr, remote_as: u32, member: bool) -> config::PeerConfig {
    config::PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address,
        port: 179,
        remote_as,
        import_default: Some(config::ImportDefault::Accept),
        export_default: Some(config::ExportDefault::Accept),
        import_default_v6: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        send_rate_limit: None,
        automatic_retry_limit: None,
        role: None,
        confederation_member: member,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: None,
    }
}

/// The peers of a daemon in AS [`LOCAL`], with their session types: the
/// source, an external and an internal receiver, and in a confederation a
/// member.
fn peers(confederation: bool) -> Vec<(IpAddr, u32, PeerType)> {
    let mut peers = vec![
        (SOURCE, SOURCE_AS, PeerType::External),
        (EXT, EXT_AS, PeerType::External),
        (IBGP, LOCAL, PeerType::Internal),
    ];
    if confederation {
        peers.push((MEMBER_PEER, OTHER_MEMBER, PeerType::ConfedMember));
    }
    peers
}

/// A daemon in AS [`LOCAL`], a member of confederation [`CONFED_ID`] when
/// `confederation`, every peer Established with IPv4 and IPv6 unicast, and,
/// when `rov` is given, egress validation against it installed as startup
/// installs it.
fn daemon(confederation: bool, rov: Option<&ironbgp_rpki::RtrHandle>) -> (DaemonState, Receivers) {
    let peers = peers(confederation);
    let mut senders = HashMap::new();
    let mut receivers = HashMap::new();
    for &(ip, ..) in &peers {
        let (tx, rx) = mpsc::channel(256);
        senders.insert(ip, tx);
        receivers.insert(ip, rx);
    }
    let configs: Vec<_> = peers
        .iter()
        .map(|&(ip, asn, kind)| peer_config(ip, asn, kind == PeerType::ConfedMember))
        .collect();
    let mut state = DaemonState::new(
        LOCAL,
        Ipv4Addr::new(192, 0, 2, 100),
        None,
        None,
        confederation.then_some(CONFED_ID),
        &configs,
        senders,
        vec![],
    );
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::100".parse().unwrap());
    if let Some(rtr) = rov {
        state.install_rpki_export_terms(rtr);
    }
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    for &(ip, asn, kind) in &peers {
        let IpAddr::V4(id) = ip else { unreachable!() };
        state.on_established(ip, id, kind, asn, 90, &caps, None);
    }
    drain_all(&mut receivers);
    (state, receivers)
}

/// An announcement of `prefix` (IPv4 or IPv6) with `path`, as a peer sends it.
fn learned(prefix: &str, path: AsPath) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(path),
    ];
    if prefix.contains(':') {
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6("2001:db8::8".parse().unwrap()),
            prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
        }));
        UpdateMessage {
            withdrawn: vec![],
            attributes,
            announced: vec![],
        }
    } else {
        attributes.push(PathAttribute::NextHop("192.0.2.8".parse().unwrap()));
        UpdateMessage {
            withdrawn: vec![],
            attributes,
            announced: vec![nlri(prefix)],
        }
    }
}

/// Originates `prefix` here, with the empty AS_PATH of a local route.
fn originate(state: &mut DaemonState, prefix: &str) {
    if prefix.contains(':') {
        state.originate_route_v6(
            RouteBuilder::new(nlri_v6(prefix), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V6("2001:db8::100".parse().unwrap()))
                .build(),
        );
    } else {
        state.originate_route(
            RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 100)))
                .build(),
        );
    }
}

/// The route `peer` holds for `prefix` in its Adj-RIB-Out, as it was sent.
fn sent_path(state: &DaemonState, peer: IpAddr, prefix: &str) -> Option<AsPath> {
    if prefix.contains(':') {
        state.adj_ribs_out_v6[&peer]
            .get(&nlri_v6(prefix))
            .map(|r| (*r.as_path).clone())
    } else {
        state.adj_ribs_out[&peer]
            .get(&nlri(prefix))
            .map(|r| (*r.as_path).clone())
    }
}

/// What `peer` was told since the last call, from the UPDATEs on its queue:
/// the prefixes announced and those withdrawn, both families, as strings.
#[derive(Debug, Default)]
struct Wire {
    announced: HashSet<String>,
    withdrawn: HashSet<String>,
}

fn read_wire(rx: &mut mpsc::Receiver<UpdateMessage>, wire: &mut Wire) {
    while let Ok(msg) = rx.try_recv() {
        record(&msg, wire);
    }
}

fn record(msg: &UpdateMessage, wire: &mut Wire) {
    for n in &msg.announced {
        wire.announced.insert(n.to_string());
        wire.withdrawn.remove(&n.to_string());
    }
    for n in &msg.withdrawn {
        wire.withdrawn.insert(n.to_string());
        wire.announced.remove(&n.to_string());
    }
    for attribute in &msg.attributes {
        match attribute {
            PathAttribute::MpReachNlri(mp) => {
                for p in &mp.prefixes {
                    if let Prefix::V6(n) = p {
                        wire.announced.insert(n.to_string());
                        wire.withdrawn.remove(&n.to_string());
                    }
                }
            }
            PathAttribute::MpUnreachNlri(mp) => {
                for p in &mp.prefixes {
                    if let Prefix::V6(n) = p {
                        wire.withdrawn.insert(n.to_string());
                        wire.announced.remove(&n.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

// ── An independent model of the RFC 6811 §2 and RFC 8893 verdict ─────────────

/// A path segment, for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Seq(Vec<u32>),
    ConfedSeq(Vec<u32>),
}

/// RFC 4271 §5.1.2 and RFC 5065 §4.1, §5.3: the path `kind` is sent.
fn path_toward(kind: PeerType, path: &[Seg], confederation: bool) -> Vec<Seg> {
    let public = if confederation { CONFED_ID } else { LOCAL };
    match kind {
        PeerType::External => {
            let mut out: Vec<Seg> = path
                .iter()
                .filter(|s| !matches!(s, Seg::ConfedSeq(_)))
                .cloned()
                .collect();
            match out.first_mut() {
                Some(Seg::Seq(asns)) => asns.insert(0, public),
                _ => out.insert(0, Seg::Seq(vec![public])),
            }
            out
        }
        PeerType::ConfedMember => {
            let mut out = path.to_vec();
            match out.first_mut() {
                Some(Seg::ConfedSeq(asns)) => asns.insert(0, LOCAL),
                _ => out.insert(0, Seg::ConfedSeq(vec![LOCAL])),
            }
            out
        }
        PeerType::Internal | PeerType::Local => path.to_vec(),
    }
}

/// RFC 6811 §2, Route Origin ASN, with ADR-090's own AS. (A final `AS_SET`,
/// whose origin is "NONE", is never imported: RFC 9774 §3.)
fn origin_of(path: &[Seg], confederation: bool) -> Option<u32> {
    let own = if confederation { CONFED_ID } else { LOCAL };
    match path.last() {
        None | Some(Seg::ConfedSeq(_)) => Some(own),
        Some(Seg::Seq(asns)) => asns.last().copied(),
    }
}

/// A VRP for the model: prefix bits as a `u128` left-aligned in `width` bits.
#[derive(Debug, Clone, Copy)]
struct Vrp {
    bits: u128,
    len: u8,
    max_len: u8,
    asn: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Validity {
    Valid,
    Invalid,
    NotFound,
}

/// RFC 6811 §2: Covered when a VRP's prefix contains the route's; Matched
/// when also its ASN is the route's origin (never "NONE", never 0) and the
/// route is no longer than its maximum length.
fn validity(vrps: &[Vrp], route_bits: u128, route_len: u8, origin: Option<u32>) -> Validity {
    let prefix = |bits: u128, len: u8| {
        if len == 0 {
            0
        } else {
            bits >> (128 - u32::from(len))
        }
    };
    let covering: Vec<&Vrp> = vrps
        .iter()
        .filter(|v| v.len <= route_len && prefix(v.bits, v.len) == prefix(route_bits, v.len))
        .collect();
    if covering.is_empty() {
        return Validity::NotFound;
    }
    let matched = covering
        .iter()
        .any(|v| origin.is_some_and(|o| o == v.asn && v.asn != 0) && route_len <= v.max_len);
    if matched {
        Validity::Valid
    } else {
        Validity::Invalid
    }
}

fn to_as_path(path: &[Seg]) -> AsPath {
    let asns = |v: &[u32]| v.iter().copied().map(Asn::new).collect::<Vec<_>>();
    AsPath::from_segments(
        path.iter()
            .map(|s| match s {
                Seg::Seq(v) => AsPathSegment::Sequence(asns(v)),
                Seg::ConfedSeq(v) => AsPathSegment::ConfedSequence(asns(v)),
            })
            .collect(),
    )
}

// ── Named cases ──────────────────────────────────────────────────────────────

fn source_path() -> Vec<Seg> {
    vec![Seg::Seq(vec![SOURCE_AS])]
}

/// Six routes per family, learned from `SOURCE` or originated, that the VRPs
/// of [`plain_vrps`] make Valid, Invalid and NotFound.
fn plain_cases() -> Vec<(&'static str, bool, Validity)> {
    // (prefix, originated, its validity for the origin any peer is sent)
    vec![
        ("198.51.100.0/26", false, Validity::Valid),
        ("198.51.100.64/26", false, Validity::Invalid),
        ("198.51.100.128/26", false, Validity::NotFound),
        ("203.0.113.0/26", true, Validity::Valid),
        ("203.0.113.64/26", true, Validity::Invalid),
        ("203.0.113.128/26", true, Validity::NotFound),
        ("2001:db8:1::/48", false, Validity::Valid),
        ("2001:db8:2::/48", false, Validity::Invalid),
        ("2001:db8:3::/48", false, Validity::NotFound),
        ("2001:db8:11::/48", true, Validity::Valid),
        ("2001:db8:12::/48", true, Validity::Invalid),
        ("2001:db8:13::/48", true, Validity::NotFound),
    ]
}

/// ROAs naming the right origin for the Valid routes of [`plain_cases`]
/// (`SOURCE_AS` for learned, our AS for originated) and another AS for the
/// Invalid ones. The NotFound ones are covered by none.
fn plain_vrps() -> ironbgp_rpki::RtrHandle {
    ironbgp_rpki::for_testing(
        [
            (Ipv4Addr::new(198, 51, 100, 0), 26, 26, SOURCE_AS),
            (Ipv4Addr::new(198, 51, 100, 64), 26, 26, FAR_AS),
            (Ipv4Addr::new(203, 0, 113, 0), 26, 26, LOCAL),
            (Ipv4Addr::new(203, 0, 113, 64), 26, 26, FAR_AS),
        ],
        [
            ("2001:db8:1::".parse().unwrap(), 48, 48, SOURCE_AS),
            ("2001:db8:2::".parse().unwrap(), 48, 48, FAR_AS),
            ("2001:db8:11::".parse().unwrap(), 48, 48, LOCAL),
            ("2001:db8:12::".parse().unwrap(), 48, 48, FAR_AS),
        ],
    )
}

/// The routes of [`plain_cases`], announced or originated, and what the
/// external and the internal receiver hold of them.
fn run_plain(rov: Option<&ironbgp_rpki::RtrHandle>) -> HashMap<(IpAddr, &'static str), bool> {
    let (mut state, mut receivers) = daemon(false, rov);
    for (prefix, originated, _) in plain_cases() {
        if originated {
            originate(&mut state, prefix);
        } else {
            state.on_route_update(SOURCE, learned(prefix, to_as_path(&source_path())));
        }
    }
    state.flush_pending();
    let mut held = HashMap::new();
    for peer in [EXT, IBGP] {
        let mut wire = Wire::default();
        read_wire(receivers.get_mut(&peer).unwrap(), &mut wire);
        for (prefix, ..) in plain_cases() {
            let in_adj = sent_path(&state, peer, prefix).is_some();
            assert_eq!(
                in_adj,
                wire.announced.contains(prefix),
                "{peer} {prefix}: the Adj-RIB-Out and the wire disagree"
            );
            held.insert((peer, prefix), in_adj);
        }
    }
    held
}

/// RFC 8893 §3: with egress validation configured, a route Invalid for the
/// origin the peer would be sent is withheld; Valid and NotFound ones are
/// sent. Learned and originated routes, both families, an external and an
/// internal peer. Without it (RFC 8481 §5), every route is sent: that is the
/// control showing the scenario reaches each peer at all.
#[test]
fn egress_validation_withholds_invalid_routes_learned_and_originated_in_both_families() {
    let without = run_plain(None);
    assert!(
        without.values().all(|&sent| sent),
        "without egress validation every route is sent: {without:?}"
    );

    let with = run_plain(Some(&plain_vrps()));
    for (prefix, originated, validity) in plain_cases() {
        for peer in [EXT, IBGP] {
            assert_eq!(
                with[&(peer, prefix)],
                validity != Validity::Invalid,
                "{peer} {prefix} ({validity:?}, originated: {originated})"
            );
        }
    }
}

/// Negative control: with the term not installed (`Mutant::NoEgressRovTerm`)
/// the check above sees Invalid routes sent.
#[test]
fn the_egress_check_fails_when_the_term_is_not_installed() {
    let _mutant = crate::daemon::mutants::activate(crate::daemon::mutants::Mutant::NoEgressRovTerm);
    let with = run_plain(Some(&plain_vrps()));
    let invalid_sent = plain_cases()
        .into_iter()
        .filter(|&(prefix, _, v)| v == Validity::Invalid && with[&(EXT, prefix)])
        .count();
    assert_eq!(
        invalid_sent, 4,
        "every Invalid route reaches the external peer"
    );
}

/// RFC 8893 §1, §3: in a confederation the effective origin is what the
/// peer is sent after the confederation's path changes. Toward an external
/// peer an originated route carries the Confederation Identifier (RFC 5065
/// §5.3), so a ROA for the identifier makes it Valid and one for our
/// Member-AS Number makes it Invalid; validating the Loc-RIB's empty path
/// with the Member-AS Number would get both backwards. A route a member
/// originated (a path of one `AS_CONFED_SEQUENCE`) leaves with the
/// identifier as its origin too. Toward the member and the internal peer,
/// whose paths still end in no AS of ours, ADR-090's own AS is the
/// identifier. Both families.
#[test]
fn egress_validation_judges_the_origin_a_confederation_sends() {
    let vrps = ironbgp_rpki::for_testing(
        [
            (Ipv4Addr::new(203, 0, 113, 0), 26, 26, CONFED_ID),
            (Ipv4Addr::new(203, 0, 113, 64), 26, 26, LOCAL),
            (Ipv4Addr::new(198, 51, 100, 0), 26, 26, CONFED_ID),
            (Ipv4Addr::new(198, 51, 100, 64), 26, 26, OTHER_MEMBER),
        ],
        [
            ("2001:db8:11::".parse().unwrap(), 48, 48, CONFED_ID),
            ("2001:db8:12::".parse().unwrap(), 48, 48, LOCAL),
            ("2001:db8:1::".parse().unwrap(), 48, 48, CONFED_ID),
            ("2001:db8:2::".parse().unwrap(), 48, 48, OTHER_MEMBER),
        ],
    );
    let member_originated = vec![Seg::ConfedSeq(vec![OTHER_MEMBER])];
    // (prefix, originated here, sent to EXT, sent to IBGP, sent to the member)
    let cases = [
        ("203.0.113.0/26", true, true, true, true),
        ("203.0.113.64/26", true, false, false, false),
        ("2001:db8:11::/48", true, true, true, true),
        ("2001:db8:12::/48", true, false, false, false),
        // Learned from the member: never sent back to it.
        ("198.51.100.0/26", false, true, true, false),
        ("198.51.100.64/26", false, false, false, false),
        ("2001:db8:1::/48", false, true, true, false),
        ("2001:db8:2::/48", false, false, false, false),
    ];
    for rov in [None, Some(&vrps)] {
        let (mut state, _receivers) = daemon(true, rov);
        for (prefix, originated, ..) in cases {
            if originated {
                originate(&mut state, prefix);
            } else {
                state.on_route_update(MEMBER_PEER, learned(prefix, to_as_path(&member_originated)));
            }
        }
        state.flush_pending();
        for (prefix, originated, ext, ibgp, member) in cases {
            for (peer, expected) in [(EXT, ext), (IBGP, ibgp), (MEMBER_PEER, member)] {
                let held = sent_path(&state, peer, prefix);
                let expected = if rov.is_none() {
                    // The control: every route reaches every peer but its source.
                    peer != MEMBER_PEER || originated
                } else {
                    expected
                };
                assert_eq!(
                    held.is_some(),
                    expected,
                    "{peer} {prefix}, rov: {}",
                    rov.is_some()
                );
                if peer == EXT
                    && let Some(path) = held
                {
                    assert_eq!(
                        path.origin_as(Asn::new(0)).map(Asn::as_u32),
                        Some(CONFED_ID),
                        "{prefix}: the external peer is sent the identifier as the origin"
                    );
                }
            }
        }
    }
}

/// RFC 6811 §4 and RFC 8893: when the VRPs change, what a peer was sent is
/// judged again. A NotFound route that a new ROA makes Invalid is withdrawn;
/// a ROA for its origin then makes it Valid, and it is sent again. Learned
/// and originated, both families, through the task `install_rpki` spawns.
#[tokio::test]
async fn egress_validation_follows_vrp_changes_with_withdrawals_and_announcements() {
    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
    let (state, mut receivers) = daemon(false, None);
    let state = Arc::new(RwLock::new(state));
    let reeval = install_rpki(
        rtr.clone(),
        RovPolicy {
            import: false,
            export: true,
        },
        &state,
    )
    .await;
    assert!(
        reeval.is_some(),
        "egress validation alone needs the re-evaluation task"
    );

    let prefixes = [
        "198.51.100.0/26",
        "2001:db8:1::/48",
        "203.0.113.0/26",
        "2001:db8:11::/48",
    ];
    {
        let mut guard = state.write().await;
        for prefix in prefixes {
            if prefix.starts_with("203") || prefix.contains(":11:") {
                originate(&mut guard, prefix);
            } else {
                guard.on_route_update(SOURCE, learned(prefix, to_as_path(&source_path())));
            }
        }
        guard.flush_pending();
    }
    let rx = receivers.get_mut(&EXT).unwrap();
    let mut wire = Wire::default();
    read_wire(rx, &mut wire);
    for prefix in prefixes {
        assert!(
            wire.announced.contains(prefix),
            "NotFound {prefix} is sent: {wire:?}"
        );
    }

    // ROAs for another AS: each route becomes Invalid.
    rtr.insert_roa_v4(Ipv4Addr::new(198, 51, 100, 0), 26, 26, FAR_AS);
    rtr.insert_roa_v4(Ipv4Addr::new(203, 0, 113, 0), 26, 26, FAR_AS);
    rtr.insert_roa_v6("2001:db8:1::".parse().unwrap(), 48, 48, FAR_AS);
    rtr.insert_roa_v6("2001:db8:11::".parse().unwrap(), 48, 48, FAR_AS);
    wait_for(rx, &mut wire, |w| {
        prefixes.iter().all(|p| w.withdrawn.contains(*p))
    })
    .await
    .unwrap_or_else(|w| panic!("not every Invalid route was withdrawn: {w:?}"));

    // ROAs for the origin each is sent with: Valid, so sent again.
    rtr.insert_roa_v4(Ipv4Addr::new(198, 51, 100, 0), 26, 26, SOURCE_AS);
    rtr.insert_roa_v4(Ipv4Addr::new(203, 0, 113, 0), 26, 26, LOCAL);
    rtr.insert_roa_v6("2001:db8:1::".parse().unwrap(), 48, 48, SOURCE_AS);
    rtr.insert_roa_v6("2001:db8:11::".parse().unwrap(), 48, 48, LOCAL);
    wait_for(rx, &mut wire, |w| {
        prefixes.iter().all(|p| w.announced.contains(*p))
    })
    .await
    .unwrap_or_else(|w| panic!("not every Valid route was sent again: {w:?}"));
}

/// Reads `rx` into `wire` until `done` holds of it, or five seconds pass
/// without it; the wait is on the UPDATEs themselves (TESTING.md lesson 7).
async fn wait_for(
    rx: &mut mpsc::Receiver<UpdateMessage>,
    wire: &mut Wire,
    done: impl Fn(&Wire) -> bool,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done(wire) {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(msg)) => record(&msg, wire),
            Ok(None) => return Err(format!("queue closed: {wire:?}")),
            Err(_) => return Err(format!("{wire:?}")),
        }
    }
    Ok(())
}

/// A peer added at run time (`AddPeer`) gets the egress term as a startup
/// peer does: an Invalid originated route is withheld from it in both
/// families, a Valid one sent.
#[test]
fn a_peer_added_at_run_time_gets_egress_validation() {
    let (mut state, _receivers) = daemon(false, Some(&plain_vrps()));
    let (tx, _rx) = mpsc::channel(256);
    assert!(state.add_peer(&peer_config(RUNTIME, FAR_AS, false), tx));
    let IpAddr::V4(id) = RUNTIME else {
        unreachable!()
    };
    state.on_established(
        RUNTIME,
        id,
        PeerType::External,
        FAR_AS,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        None,
    );
    for prefix in [
        "203.0.113.0/26",
        "203.0.113.64/26",
        "2001:db8:11::/48",
        "2001:db8:12::/48",
    ] {
        originate(&mut state, prefix);
    }
    state.flush_pending();
    for (prefix, sent) in [
        ("203.0.113.0/26", true),
        ("203.0.113.64/26", false),
        ("2001:db8:11::/48", true),
        ("2001:db8:12::/48", false),
    ] {
        assert_eq!(
            sent_path(&state, RUNTIME, prefix).is_some(),
            sent,
            "{prefix}"
        );
    }
}

/// RFC 8481 §5: off unless configured. The file's setting reaches the
/// policy startup installs: `false` (also when absent) adds no export term,
/// `true` adds one to every peer's IPv4 and IPv6 export policy, after the
/// terms already there.
#[tokio::test]
async fn egress_validation_is_installed_only_when_configured() {
    for (line, export) in [
        ("", false),
        ("reject_invalid_on_export = false", false),
        ("reject_invalid_on_export = true", true),
    ] {
        let text = format!(
            "[daemon]\nlocal_as = {LOCAL}\nbgp_id = \"192.0.2.100\"\n\
             [daemon.rpki]\nhost = \"192.0.2.10\"\nreject_invalid = false\n{line}\n\
             [[peers]]\naddress = \"{EXT}\"\nremote_as = {EXT_AS}\nrole = \"provider\"\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n"
        );
        let cfg: config::Config = toml::from_str(&text).unwrap();
        let rpki = cfg.daemon.rpki.clone().unwrap();
        assert_eq!(
            RovPolicy::of(&rpki),
            RovPolicy {
                import: false,
                export
            },
            "{line:?}"
        );

        // Filtering on the VRPs needs them: not ready without them.
        assert_eq!(
            crate::daemon::bootstrap::requirements(&cfg).rpki,
            if export {
                crate::supervision::health::Need::Required
            } else {
                crate::supervision::health::Need::Optional
            },
            "{line:?}"
        );

        let (spawn_fn, _sessions) = super::run_with::make_mock_spawn();
        let (state, ..) = build_daemon(&cfg, spawn_fn).await;
        let before = {
            let guard = state.read().await;
            (
                guard.export_policies[&EXT].len(),
                guard.export_policies_v6[&EXT].len(),
            )
        };
        let health = crate::supervision::health::Health::new();
        let mut supervisor = crate::supervision::Supervisor::new(health.clone());
        crate::daemon::bootstrap::attach_rpki(
            plain_vrps(),
            tokio::spawn(std::future::pending::<()>()),
            &rpki,
            crate::supervision::health::Need::Optional,
            &state,
            &health,
            &mut supervisor,
        )
        .await;
        let guard = state.read().await;
        let added = usize::from(export);
        assert_eq!(
            (
                guard.export_policies[&EXT].len(),
                guard.export_policies_v6[&EXT].len()
            ),
            (before.0 + added, before.1 + added),
            "{line:?}"
        );
        assert_eq!(guard.rov_reject_export.is_some(), export, "{line:?}");
        // Ingress is the other setting's: untouched.
        assert!(guard.rov_reject.is_none());
    }
}

// ── The property ─────────────────────────────────────────────────────────────

/// Where a route of the property comes from.
#[derive(Debug, Clone)]
enum Source {
    Originated,
    /// From `SOURCE`: `SOURCE_AS`, then `more`. No `AS_SET`: RFC 9774 §3 has
    /// import treat a path with one as a withdrawal.
    External {
        more: Vec<u32>,
    },
    /// From the member, which originated it or learned it from `beyond`.
    Member {
        beyond: Option<Vec<u32>>,
    },
}

impl Source {
    fn path(&self) -> Vec<Seg> {
        match self {
            Source::Originated => vec![],
            Source::External { more } => {
                let mut seq = vec![SOURCE_AS];
                seq.extend(more);
                vec![Seg::Seq(seq)]
            }
            Source::Member { beyond } => {
                let mut path = vec![Seg::ConfedSeq(vec![OTHER_MEMBER])];
                if let Some(beyond) = beyond {
                    path.push(Seg::Seq(beyond.clone()));
                }
                path
            }
        }
    }

    fn peer(&self) -> Option<IpAddr> {
        match self {
            Source::Originated => None,
            Source::External { .. } => Some(SOURCE),
            Source::Member { .. } => Some(MEMBER_PEER),
        }
    }
}

/// ASNs a path or a VRP may name: none of ours, so import keeps the route;
/// VRPs may also name ours, and 0, which matches nothing (RFC 6811 §2).
const PATH_ASNS: [u32; 3] = [FAR_AS, 64513, 64514];
const VRP_ASNS: [u32; 7] = [0, CONFED_ID, LOCAL, OTHER_MEMBER, SOURCE_AS, FAR_AS, 64513];

fn path_asns(max: usize) -> impl Strategy<Value = Vec<u32>> {
    prop::collection::vec(prop::sample::select(PATH_ASNS.to_vec()), 0..=max)
}

fn origin_source(confederation: bool) -> impl Strategy<Value = Source> {
    let external = path_asns(2).prop_map(|more| Source::External { more });
    let member =
        prop::option::of(path_asns(2).prop_filter("a sequence has members", |s| !s.is_empty()))
            .prop_map(|beyond| Source::Member { beyond });
    if confederation {
        prop_oneof![Just(Source::Originated), external, member].boxed()
    } else {
        prop_oneof![Just(Source::Originated), external].boxed()
    }
}

/// Up to three VRPs that cover, or do not cover, the route's prefix: the
/// route is `198.51.100.0/25` or `2001:db8:100::/56`; each VRP is that
/// prefix's /24 or /48, the route's own prefix, or the other half.
fn vrps() -> impl Strategy<Value = Vec<(u8, u8, u32)>> {
    // (which prefix: 0 = covering, 1 = the route's, 2 = disjoint; extra max
    // length; asn)
    prop::collection::vec(
        (0u8..3, 0u8..3, prop::sample::select(VRP_ASNS.to_vec())),
        0..=3,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// For any origin of a route (originated; learned from an external peer,
    /// with a path of any length; learned from a confederation
    /// member), any VRPs around its prefix, either family, with or without a
    /// confederation: each receiving peer holds the route exactly when the
    /// model says the peer would be sent it without egress validation and
    /// the route is not Invalid for the origin of the path the peer is sent.
    /// The path the daemon sends has the origin the model expects.
    #[test]
    fn a_peer_holds_a_route_unless_it_is_invalid_for_the_origin_it_would_be_sent(
        (confederation, from, raw_vrps) in
            any::<bool>().prop_flat_map(|c| (Just(c), origin_source(c), vrps())),
        v6 in any::<bool>(),
    ) {
        let (route, route_len, family_bits): (&str, u8, u8) = if v6 {
            ("2001:db8:100::/56", 56, 128)
        } else {
            ("198.51.100.0/25", 25, 32)
        };
        let base: u128 = if v6 {
            u128::from("2001:db8:100::".parse::<Ipv6Addr>().unwrap())
        } else {
            u128::from(u32::from(Ipv4Addr::new(198, 51, 100, 0))) << 96
        };
        let other_half: u128 = base | (1u128 << (128 - u32::from(route_len)));
        let covering_len = if v6 { 48 } else { 24 };
        let model_vrps: Vec<Vrp> = raw_vrps
            .iter()
            .map(|&(which, extra, asn)| {
                let (bits, len) = match which {
                    0 => (base, covering_len),
                    1 => (base, route_len),
                    _ => (other_half, route_len),
                };
                Vrp { bits, len, max_len: (len + extra * 4).min(family_bits), asn }
            })
            .collect();
        let rtr = if v6 {
            ironbgp_rpki::for_testing(
                std::iter::empty(),
                model_vrps.iter().map(|v| (Ipv6Addr::from(v.bits), v.len, v.max_len, v.asn)),
            )
        } else {
            ironbgp_rpki::for_testing(
                model_vrps
                    .iter()
                    .map(|v| (Ipv4Addr::from((v.bits >> 96) as u32), v.len, v.max_len, v.asn)),
                std::iter::empty(),
            )
        };

        let run = |rov: Option<&ironbgp_rpki::RtrHandle>| {
            let (mut state, _rx) = daemon(confederation, rov);
            match from.peer() {
                None => originate(&mut state, route),
                Some(peer) => {
                    state.on_route_update(peer, learned(route, to_as_path(&from.path())));
                }
            }
            state.flush_pending();
            peers(confederation)
                .into_iter()
                .map(|(peer, _, kind)| (peer, kind, sent_path(&state, peer, route)))
                .collect::<Vec<_>>()
        };
        let without = run(None);
        let with = run(Some(&rtr));
        for ((peer, kind, sent_without), (_, _, sent_with)) in without.into_iter().zip(with) {
            // The control: without egress validation every peer but the
            // source is sent the route, so the verdict below is not vacuous.
            prop_assert_eq!(
                sent_without.is_some(),
                Some(peer) != from.peer(),
                "{} ({:?}) without egress validation", peer, kind
            );
            let toward = path_toward(kind, &from.path(), confederation);
            let origin = origin_of(&toward, confederation);
            if let Some(path) = &sent_without {
                // The model's path change is the daemon's.
                prop_assert_eq!(path, &to_as_path(&toward), "{} ({:?})", peer, kind);
            }
            let invalid = validity(&model_vrps, base, route_len, origin) == Validity::Invalid;
            prop_assert_eq!(
                sent_with.is_some(),
                sent_without.is_some() && !invalid,
                "{} ({:?}): origin {:?}, VRPs {:?}", peer, kind, origin, model_vrps
            );
        }
    }
}

// ── A route a re-evaluation withdrew leaves no interval behind (#673) ────────

/// A route is sent to `EXT`, new VRPs make it Invalid, and the re-evaluation
/// walk withdraws it. A Valid route for the prefix then arrives, inside
/// `EXT`'s `advertisement_interval`. RFC 4271 §9.2.1.1 separates UPDATEs that
/// a withdrawal has reset here (`crates/ironbgpd/RFC.md`), so it is sent at
/// once. Returns the prefixes for which it was not.
fn held_after_a_reevaluation_withdrew() -> Vec<&'static str> {
    let mut held = vec![];
    for prefix in ["198.51.100.0/25", "2001:db8:51::/48"] {
        let rtr = ironbgp_rpki::for_testing([], []);
        let (mut state, mut rx) = daemon(false, Some(&rtr));
        state.set_advertisement_interval(EXT, 30);
        let mut wire = |state: &mut DaemonState| {
            state.flush_pending();
            let mut wire = Wire::default();
            read_wire(rx.get_mut(&EXT).unwrap(), &mut wire);
            wire
        };
        let path = |asns: &[u32]| learned(prefix, to_as_path(&[Seg::Seq(asns.to_vec())]));

        state.on_route_update(SOURCE, path(&[SOURCE_AS]));
        assert!(wire(&mut state).announced.contains(prefix));
        if prefix.contains(':') {
            rtr.insert_roa_v6("2001:db8:51::".parse().unwrap(), 48, 48, FAR_AS);
        } else {
            rtr.insert_roa_v4(Ipv4Addr::new(198, 51, 100, 0), 25, 25, FAR_AS);
        }
        state.reevaluate_all_exports();
        // The premise: the walk withdrew it.
        assert!(wire(&mut state).withdrawn.contains(prefix));

        state.on_route_update(SOURCE, path(&[SOURCE_AS, FAR_AS]));
        if !wire(&mut state).announced.contains(prefix) {
            held.push(prefix);
        }
    }
    held
}

#[test]
fn a_valid_route_is_not_held_after_a_reevaluation_withdrew_the_invalid_one() {
    assert_eq!(held_after_a_reevaluation_withdrew(), Vec::<&str>::new());
}

/// With the stamp alone deciding (`MraiTrustsStamp`), the valid route is not
/// held either. Until #180 the re-evaluation walk withdrew without the gate
/// and left the stamp, which then held it, in both families; since #180 the
/// walk decides through the gate, whose withdrawal clears the stamp.
#[test]
fn a_reevaluation_withdrawal_clears_the_stamp() {
    let _mutant = crate::daemon::mutants::activate(crate::daemon::mutants::Mutant::MraiTrustsStamp);
    assert_eq!(held_after_a_reevaluation_withdrew(), Vec::<&str>::new());
}
