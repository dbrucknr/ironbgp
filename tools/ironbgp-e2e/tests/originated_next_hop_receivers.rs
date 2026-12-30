//! The acceptance checks of #280, observed in the BGP table of a receiving FRR
//! and BIRD, for IPv4 and IPv6: what an eBGP peer is sent as `NEXT_HOP` for a
//! route given to `OriginateRoute`. Topology and configuration:
//! [`ironbgp_e2e::receiving_next_hop`]; results are recorded in
//! `PRODUCTION_READINESS.md`.
//!
//! The expected values come from the issue's acceptance checklist and from
//! these clauses, not from what the daemon does:
//!
//! - RFC 4271 §5.1.3, to "an external peer, X, ... one IP hop away": "By
//!   default ... the BGP speaker SHOULD use the IP address of the interface
//!   that the speaker uses to establish the BGP connection to peer X". A
//!   locally originated route may instead carry a "third party" address
//!   "provided that peer X shares a common subnet with this address": the
//!   requested next hop here is on the subnet both share. Preservation is a
//!   configured choice (ADR-018), so what is asserted for it is the
//!   checklist's "the receiver gets the requested next hop".
//! - RFC 4271 §5.1.3: "A route originated by a BGP speaker SHALL NOT be
//!   advertised to a peer using an address of that peer as NEXT_HOP." Where
//!   the requested next hop is the peer's, it gets the default instead, the
//!   speaker's own address on the session.
//! - RFC 4760 §3: the rules for the `MP_REACH_NLRI` next hop "are the same as
//!   the rules for the information carried in the NEXT_HOP BGP attribute (see
//!   Section 5.1.3 of [BGP-4])". RFC 2545 §3: the field holds "the global IPv6
//!   address of the next hop, potentially followed by the link-local IPv6
//!   address". The global address is asserted; the link-local one is printed
//!   (`OBSERVED`) and not asserted, as the checklist does not ask for it.
//!
//! Each test prints an `OBSERVED` line per value it checks, for the record.

use std::net::IpAddr;

use ironbgp_client::types::NextHopRequirement::{Exact, ExportPolicy};
use ironbgp_e2e::receiving_next_hop::{
    Admission, Family, NextHopHarness, Received, ReceiverKind, is_failed_precondition,
};

/// Documentation prefixes (RFC 5737, RFC 3849), one per role in a test.
struct Prefixes {
    refused: &'static str,
    policy: &'static str,
    own: &'static str,
    exact: &'static str,
    /// A host route, as a block is.
    block: &'static str,
    control: &'static str,
    sentinel: &'static str,
}

const fn prefixes(family: Family) -> Prefixes {
    match family {
        Family::V4 => Prefixes {
            refused: "192.0.2.0/26",
            policy: "192.0.2.64/26",
            own: "192.0.2.128/26",
            exact: "198.51.100.0/26",
            block: "198.51.100.200/32",
            control: "198.51.100.64/26",
            sentinel: "203.0.113.0/26",
        },
        Family::V6 => Prefixes {
            refused: "2001:db8:1::/48",
            policy: "2001:db8:2::/48",
            own: "2001:db8:3::/48",
            exact: "2001:db8:4::/48",
            block: "2001:db8:7::80/128",
            control: "2001:db8:5::/48",
            sentinel: "2001:db8:6::/48",
        },
    }
}

fn observed(kind: ReceiverKind, family: Family, what: &str, router: IpAddr, got: &Received) {
    eprintln!(
        "OBSERVED {kind:?} {family:?} {what}: at {router}: next hop {}, link-local {}, communities {:?}",
        got.next_hop,
        got.link_local
            .map_or_else(|| "none".to_owned(), |address| address.to_string()),
        got.communities
    );
}

/// Checklist items 1, 2 and 3 and the `preserve` half of 5.
///
/// The preserving and the rewriting router are both established and admitted
/// by export policy.
///
/// 3. An exact request that the rewriting router would get with another next
///    hop fails with `FAILED_PRECONDITION`; it is not listed, and no router
///    holds it or ever received it, while routes originated after it arrive.
/// 1. A default request: the rewriting router gets ironbgpd's own address
///    on the session (for IPv6 also its `local_ipv6`), not the requested one.
/// 2. The same route: the preserving router gets the requested next hop.
/// 5. A default request whose next hop is the preserving router's own
///    address: that router gets ironbgpd's address, never its own.
async fn rewrite_preserve_and_refusal(kind: ReceiverKind, family: Family) {
    let mut h = NextHopHarness::start(kind, family, Admission::Accept, false).await;
    let p = prefixes(family);
    let requested = h.unassigned;
    eprintln!(
        "OBSERVED {kind:?} {family:?} topology: ironbgpd {} ({}), preserving {}, rewriting {}, requested {requested}",
        h.daemon, h.daemon_image, h.preserving.address, h.rewriting.address
    );

    let refused = h
        .originate(p.refused, requested, Exact)
        .await
        .expect_err("an exact next hop the rewriting peer would not get must be refused");
    assert!(is_failed_precondition(&refused), "{refused}");
    eprintln!("OBSERVED {kind:?} {family:?} exact refusal: {refused}");
    assert_eq!(
        h.listed(p.refused).await,
        None,
        "a refused route was committed"
    );

    h.originate(p.policy, requested, ExportPolicy)
        .await
        .expect("originate");
    let at_rewriting = h.rewriting.wait_received(p.policy).await;
    observed(
        kind,
        family,
        "default rewrite",
        h.rewriting.address,
        &at_rewriting,
    );
    assert_eq!(
        at_rewriting.next_hop, h.daemon,
        "default eBGP rewrite: the session's local address"
    );
    let at_preserving = h.preserving.wait_received(p.policy).await;
    observed(
        kind,
        family,
        "preserve",
        h.preserving.address,
        &at_preserving,
    );
    assert_eq!(
        at_preserving.next_hop, requested,
        "preserve: the requested next hop"
    );

    let own = h.preserving.address;
    h.originate(p.own, own, ExportPolicy)
        .await
        .expect("originate");
    let at_owner = h.preserving.wait_received(p.own).await;
    observed(kind, family, "own address, preserve", own, &at_owner);
    assert_ne!(at_owner.next_hop, own, "RFC 4271 5.1.3 SHALL NOT");
    assert_eq!(at_owner.next_hop, h.daemon, "the default in its place");
    let at_other = h.rewriting.wait_received(p.own).await;
    observed(
        kind,
        family,
        "own address, rewrite",
        h.rewriting.address,
        &at_other,
    );
    assert_eq!(at_other.next_hop, h.daemon);

    // Both later routes arrived, so the refused one is not merely late.
    for router in [&h.preserving, &h.rewriting] {
        assert!(
            router.ever_received(p.policy),
            "the log oracle sees nothing"
        );
        assert_eq!(router.received(p.refused), None, "{}", router.address);
        assert!(!router.ever_received(p.refused), "{}", router.address);
    }
    assert_eq!(h.listed(p.refused).await, None);
}

/// The community a block carries: what a peer that blocks by community matches.
const BLOCK: (u16, u16) = (64496, 666);

/// Checklist item 4 and the exact half of 5, and a block as a controller
/// sends one: a host route with an explicit next hop and a community.
///
/// Only the preserving router is admitted by export policy; the rewriting one
/// is established but rejected.
///
/// 5. An exact request whose next hop is the preserving router's own address
///    fails: that router would be sent ironbgpd's address instead. Nothing
///    is listed or received.
/// 4. An exact request for another next hop succeeds, and the preserving
///    router gets exactly that next hop.
///
/// The block arrives with both the requested next hop and its community, and
/// no other: RFC 1997, "All routes with this attribute belong to the
/// communities listed in the attribute", and ironbgpd has no policy here that
/// would change the list. The routes without one arrive without one.
async fn exact_preservation_and_own_address(kind: ReceiverKind, family: Family) {
    let mut h = NextHopHarness::start(kind, family, Admission::Reject, false).await;
    let p = prefixes(family);
    let requested = h.unassigned;
    let own = h.preserving.address;

    let refused = h
        .originate(p.own, own, Exact)
        .await
        .expect_err("an exact next hop that is the peer's own address must be refused");
    assert!(is_failed_precondition(&refused), "{refused}");
    eprintln!("OBSERVED {kind:?} {family:?} exact own-address refusal: {refused}");
    assert_eq!(h.listed(p.own).await, None, "a refused route was committed");

    let advertised = h
        .originate(p.exact, requested, Exact)
        .await
        .expect("an exact next hop toward a preserving peer must be accepted");
    eprintln!("OBSERVED {kind:?} {family:?} exact response: {advertised:?}");
    let at_preserving = h.preserving.wait_received(p.exact).await;
    observed(kind, family, "exact preserve", own, &at_preserving);
    assert_eq!(
        at_preserving.next_hop, requested,
        "exactly the requested next hop"
    );
    assert_eq!(at_preserving.communities, [], "none was asked for");

    h.originate_with(p.block, requested, Exact, &[BLOCK])
        .await
        .expect("a block toward a preserving peer must be accepted");
    let block = h.preserving.wait_received(p.block).await;
    observed(kind, family, "block", own, &block);
    assert_eq!(
        (block.next_hop, block.communities.as_slice()),
        (requested, [BLOCK].as_slice()),
        "a block keeps its next hop and its community"
    );

    let listed = h
        .listed(p.exact)
        .await
        .expect("an accepted route is listed");
    assert!(listed.next_hop_required, "{listed:?}");
    assert_eq!(listed.next_hop, Some(requested));

    assert!(
        h.preserving.ever_received(p.exact),
        "the log oracle sees nothing"
    );
    assert_eq!(h.preserving.received(p.own), None);
    assert!(!h.preserving.ever_received(p.own));
    assert_eq!(h.listed(p.own).await, None);
}

/// Checklist item 6.
///
/// An exact route is accepted while the only admitted peer preserves. Then an
/// export change admits the rewriting router, and a session with the late
/// router (default rewrite) comes up. Each would send it with ironbgpd's
/// address, so neither may ever receive it, while a route originated before
/// the changes (`control`) and one after (`sentinel`) reach both: the export
/// change and the new session did take effect, and anything they sent has
/// arrived. The preserving router keeps the exact next hop throughout.
async fn exact_withheld_after_later_export_and_session(kind: ReceiverKind, family: Family) {
    let mut h = NextHopHarness::start(kind, family, Admission::Reject, true).await;
    let p = prefixes(family);
    let requested = h.unassigned;

    h.originate(p.exact, requested, Exact)
        .await
        .expect("an exact next hop toward a preserving peer must be accepted");
    h.originate(p.control, requested, ExportPolicy)
        .await
        .expect("originate");
    let at_preserving = h.preserving.wait_received(p.exact).await;
    assert_eq!(at_preserving.next_hop, requested);
    assert_eq!(h.rewriting.received(p.control), None, "export is rejected");

    h.admit_rewriting_peer().await;
    h.add_late_peer().await;
    h.originate(p.sentinel, requested, ExportPolicy)
        .await
        .expect("originate");

    let late = h.late.as_ref().expect("late router");
    for (router, what) in [(&h.rewriting, "export change"), (late, "later session")] {
        for prefix in [p.control, p.sentinel] {
            let got = router.wait_received(prefix).await;
            observed(kind, family, what, router.address, &got);
            assert_eq!(got.next_hop, h.daemon, "{what}: the default rewrite");
        }
        assert!(
            router.ever_received(p.control),
            "the log oracle sees nothing"
        );
        assert_eq!(router.received(p.exact), None, "{what}: exact route sent");
        assert!(!router.ever_received(p.exact), "{what}: exact route sent");
        eprintln!("OBSERVED {kind:?} {family:?} {what}: exact route never received");
    }

    let still = h.preserving.received(p.exact).expect("still held");
    observed(
        kind,
        family,
        "exact after changes",
        h.preserving.address,
        &still,
    );
    assert_eq!(still.next_hop, requested);
    let listed = h.listed(p.exact).await.expect("still listed");
    assert!(listed.next_hop_required);
}

macro_rules! matrix {
    ($($name:ident: $scenario:ident($kind:ident, $family:ident);)*) => {$(
        #[tokio::test]
        async fn $name() {
            $scenario(ReceiverKind::$kind, Family::$family).await;
        }
    )*};
}

matrix! {
    frr_v4_rewrite_preserve_and_refusal: rewrite_preserve_and_refusal(Frr, V4);
    frr_v6_rewrite_preserve_and_refusal: rewrite_preserve_and_refusal(Frr, V6);
    bird_v4_rewrite_preserve_and_refusal: rewrite_preserve_and_refusal(Bird, V4);
    bird_v6_rewrite_preserve_and_refusal: rewrite_preserve_and_refusal(Bird, V6);
    frr_v4_exact_preservation_and_own_address: exact_preservation_and_own_address(Frr, V4);
    frr_v6_exact_preservation_and_own_address: exact_preservation_and_own_address(Frr, V6);
    bird_v4_exact_preservation_and_own_address: exact_preservation_and_own_address(Bird, V4);
    bird_v6_exact_preservation_and_own_address: exact_preservation_and_own_address(Bird, V6);
    frr_v4_exact_withheld_after_later_export_and_session: exact_withheld_after_later_export_and_session(Frr, V4);
    frr_v6_exact_withheld_after_later_export_and_session: exact_withheld_after_later_export_and_session(Frr, V6);
    bird_v4_exact_withheld_after_later_export_and_session: exact_withheld_after_later_export_and_session(Bird, V4);
    bird_v6_exact_withheld_after_later_export_and_session: exact_withheld_after_later_export_and_session(Bird, V6);
}
