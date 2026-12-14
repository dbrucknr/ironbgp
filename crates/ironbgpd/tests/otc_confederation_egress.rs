//! RFC 9234 §5 egress from a confederation, against the daemon binary and
//! real TCP peers (#527).
//!
//! RFC 9234 §5: "on egress from the AS Confederation, an UPDATE MUST NOT
//! contain an OTC Attribute with a value corresponding to any Member-AS Number
//! other than the AS Confederation Identifier", and "Once the OTC Attribute
//! has been set, it MUST be preserved unchanged (this also applies to an AS
//! Confederation)". So a route whose OTC is a Member-AS Number is not sent to
//! a peer outside the confederation at all.
//!
//! The daemon is Member-AS 65001 of confederation 65000, and its
//! configuration names a member peer in Member-AS 65010 (never connected:
//! being configured is what makes 65010 known). An external source, AS 65004
//! at `::1`, sends two IPv4 routes: one with OTC 65010, whose path does not
//! name 65010, and then a control with OTC 65004, its own AS. An external
//! receiver, AS 65002 at [`ROUTE_PEER`], must be sent the control with its
//! OTC unchanged, and never the member-OTC route.
//!
//! The oracle is the receiver's own byte stream. The controls arriving shows
//! the export path ran in this run; the member-OTC route is judged absent
//! only after the control, which the source sent later, has arrived, and
//! over a further quiet period, while the daemon still holds them (checked
//! through the management API). The daemon's counter of refusals confirms
//! the reason.
//!
//! Negative control: the same test against the binary built from `main`
//! before #527 fails on the absence check, the member-OTC route sent with
//! OTC 65010 (recorded in the PR). The unit-level mutant
//! `ConfiguredMembersIgnored` is the in-tree control
//! (`daemon/tests/otc_confederation.rs`).

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};

use common::*;
use futures::SinkExt as _;
use ironbgp_client::DaemonClient as _;
use ironbgp_session::message::{BgpMessage, PathAttribute, UpdateMessage};
use ironbgp_types::{AsPath, Asn, Origin};

const CONFEDERATION_ID: u32 = 65000;
const MEMBER_AS: u32 = 65010;
const SOURCE_AS: u16 = 65004;

/// The member-OTC route and the control. IPv4 only: a learned IPv6 route
/// needs its next hop resolved through the host's routing table, and a test
/// host need not have an IPv6 route to any documentation address. The unit
/// tests in `daemon/tests/otc_confederation.rs` cover IPv6 through the same
/// export check.
const MEMBER_OTC: [&str; 1] = ["198.51.100.0/24"];
const CONTROLS: [&str; 1] = ["203.0.113.0/24"];

fn announcement(prefix: &str, otc: u32) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(u32::from(SOURCE_AS))])),
            PathAttribute::OnlyToCustomer(Asn::new(otc)),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        ],
        announced: vec![prefix.parse().unwrap()],
    }
}

/// Every prefix `update` announces, with the OTC it carries.
fn record_otc(update: &UpdateMessage, sent: &mut BTreeMap<String, Option<u32>>) {
    let otc = update.attributes.iter().find_map(|a| match a {
        PathAttribute::OnlyToCustomer(asn) => Some(asn.as_u32()),
        _ => None,
    });
    let mut announced = Announced::new();
    collect(update, &mut announced);
    for prefix in announced {
        sent.insert(prefix, otc);
    }
}

#[tokio::test]
async fn a_configured_members_otc_does_not_leave_the_confederation() {
    let source = FakePeer::bind_v6().await;
    let receiver = RoutePeer::bind().await;
    let member_port = ClosedPort::bind();
    let accept =
        "import_default = \"accept\"\nexport_default = \"accept\"\nconnect_retry_time = 1\n";
    let mut site = receiver.site(accept);
    site.peers
        .push_str(&source.table_as(u32::from(SOURCE_AS), accept));
    let _ = write!(
        site.peers,
        "[[peers]]\naddress = \"127.0.0.1\"\nport = {}\nremote_as = {MEMBER_AS}\n\
         confederation_member = true\nconnect_retry_time = 1\n",
        member_port.port()
    );
    site.daemon_lines = format!("confederation_id = {CONFEDERATION_ID}\n");
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;

    let mut from = source.accept_as(SOURCE_AS).await;
    let mut to = receiver.accept(&daemon).await;
    // Both initial updates (empty tables) are over before anything is sent.
    let mut observed = Observed::default();
    to.observe_until_end_of_rib(&mut observed).await;

    // The member-OTC route first, then the control.
    for prefix in MEMBER_OTC {
        from.writer
            .send(BgpMessage::Update(announcement(prefix, MEMBER_AS)))
            .await
            .unwrap();
    }
    for prefix in CONTROLS {
        from.writer
            .send(BgpMessage::Update(announcement(
                prefix,
                u32::from(SOURCE_AS),
            )))
            .await
            .unwrap();
    }

    let mut sent = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while !CONTROLS.iter().all(|p| sent.contains_key(*p)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the controls never arrived: {sent:?}"
        );
        record_otc(&to.next_update().await, &mut sent);
    }
    // Then a quiet period: nothing more may come. (`observe` keeps no OTC,
    // so anything announced here is recorded with none, and fails below.)
    let quiet = to.observe(QUIET).await;
    for prefix in quiet.announced {
        sent.insert(prefix, None);
    }

    // The daemon holds every route: the absence is not a missing route.
    let held: Vec<String> = daemon
        .client
        .list_all_routes(None)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.prefix.to_string())
        .collect();
    for prefix in MEMBER_OTC.iter().chain(&CONTROLS) {
        assert!(
            held.iter().any(|h| h == prefix),
            "{prefix} not selected: {held:?}"
        );
    }

    let expected: BTreeMap<String, Option<u32>> = CONTROLS
        .iter()
        .map(|p| ((*p).to_string(), Some(u32::from(SOURCE_AS))))
        .collect();
    assert_eq!(
        sent, expected,
        "the receiver outside the confederation was sent a member's OTC (RFC 9234 section 5), \
         or a control changed"
    );

    let series = format!(
        "ironbgpd_bgp_otc_egress_blocked_total{{peer=\"{ROUTE_PEER}\",afi=\"ipv4\",reason=\"member_as\"}}"
    );
    assert_eq!(
        metric_value(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            daemon.metrics_port,
            &series
        )
        .await,
        Some(1.0),
        "{series}"
    );
}
