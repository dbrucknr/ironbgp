// daemon/stalled_peer_tests.rs — a peer whose outbound channel overflowed is
// reset at once, whatever made the daemon send to it.
//
// An UPDATE that does not fit the channel is dropped, so the peer's table is
// wrong until its session is reset and the table is sent again. RFC 4271 §3.1
// gives a speaker no other way to withdraw a route than an UPDATE that
// withdraws or replaces it, or closing the connection, "which implicitly
// removes all routes the pair of speakers had advertised to each other".
// RFC 4486 §4 lets a speaker that "runs out of resources" reset the session
// with Cease / "Out of Resources".
//
// The management API changes `DaemonState` from outside the event loop, which
// is what sends the reset, so these tests run the real loop and a real session
// over loopback TCP, and give the loop nothing else to react to.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pathvector_policy::DefaultAction;
use pathvector_rib::{Route, RouteBuilder};
use pathvector_session::message::{
    BgpMessage, CeaseError, NotificationError, PathAttribute, UpdateMessage,
};
use pathvector_session::transport::{SessionCommand, SessionEvent, TerminationReason};
use pathvector_types::{AsPath, Asn, NextHop, Nlri, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};

use super::session_restart_tests::{Daemon, PeerConn};
use super::{DaemonState, run_event_loop};
use crate::config;

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const TIMEOUT: Duration = Duration::from_secs(5);

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

/// A route as the origination service builds one.
fn originated(prefix: &str) -> Route<Ipv4Addr> {
    RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Internal)
        .build()
}

// ── The peer ─────────────────────────────────────────────────────────────

/// The prefixes the peer holds from the current session.
type Table = BTreeSet<Nlri<Ipv4Addr>>;

fn apply(table: &mut Table, update: &UpdateMessage) {
    for prefix in &update.withdrawn {
        table.remove(prefix);
    }
    table.extend(update.announced.iter().copied());
}

fn is_end_of_rib(update: &UpdateMessage) -> bool {
    update.withdrawn.is_empty() && update.attributes.is_empty() && update.announced.is_empty()
}

async fn next_update(conn: &mut PeerConn) -> UpdateMessage {
    loop {
        match conn.recv().await {
            BgpMessage::Update(update) => return update,
            BgpMessage::Keepalive => {}
            other => panic!("expected an UPDATE, got {other:?}"),
        }
    }
}

/// Accepts the session's next dial and returns the table the daemon dumps.
async fn connect(daemon: &Daemon) -> (PeerConn, Table) {
    let (stream, _) = tokio::time::timeout(TIMEOUT, daemon.listener.accept())
        .await
        .expect("the session never dialled the peer")
        .unwrap();
    let mut conn = PeerConn::handshake(stream).await;
    let mut table = Table::new();
    loop {
        let update = next_update(&mut conn).await;
        if is_end_of_rib(&update) {
            return (conn, table);
        }
        apply(&mut table, &update);
    }
}

/// Brings the session up, originates two prefixes, applies `change` while the
/// peer's outbound channel has no room, and checks that the peer is reset and
/// ends up with `expected`. The peer sends nothing after the handshake.
async fn assert_recovers(change: impl FnOnce(&mut DaemonState), expected: &[&str]) {
    let daemon = Daemon::start(None, None).await;
    let (mut conn, mut table) = connect(&daemon).await;
    assert!(table.is_empty());

    daemon
        .state
        .write()
        .await
        .originate_routes(vec![originated("10.1.0.0/16"), originated("10.2.0.0/16")]);
    while table.len() < 2 {
        apply(&mut table, &next_update(&mut conn).await);
    }

    {
        let mut state = daemon.state.write().await;
        // Every free slot of the channel, as a peer that has stopped reading
        // leaves it. Released after the change: the peer is reading again.
        let sender = state.update_senders[&PEER].clone();
        let _full: Vec<_> =
            std::iter::from_fn(|| sender.clone().try_reserve_owned().ok()).collect();
        change(&mut state);
    }

    assert_eq!(
        conn.notification().await.error,
        NotificationError::Cease(CeaseError::OutOfResources),
    );
    drop(conn);

    let (_conn, table) = connect(&daemon).await;
    assert_eq!(table, expected.iter().map(|p| nlri(p)).collect::<Table>());
}

#[tokio::test]
async fn overflow_from_an_origination_resets_the_peer() {
    assert_recovers(
        |s| s.originate_route(originated("10.3.0.0/16")),
        &["10.1.0.0/16", "10.2.0.0/16", "10.3.0.0/16"],
    )
    .await;
}

#[tokio::test]
async fn overflow_from_a_withdrawal_leaves_no_stale_route() {
    assert_recovers(
        |s| s.withdraw_originated_route(nlri("10.1.0.0/16")),
        &["10.2.0.0/16"],
    )
    .await;
}

#[tokio::test]
async fn overflow_from_an_export_policy_change_leaves_no_stale_route() {
    assert_recovers(|s| s.set_export_default(PEER, DefaultAction::Reject), &[]).await;
}

// ── Inside the event loop ────────────────────────────────────────────────

/// `Terminated` returns from its handler before the end of the batch, and
/// withdrawing the dead peer's routes can overflow another peer's channel.
#[tokio::test]
async fn overflow_from_a_session_teardown_resets_the_other_peer() {
    let source = Ipv4Addr::new(10, 0, 0, 2);
    let slow = Ipv4Addr::new(10, 0, 0, 3);
    let peer = |address: Ipv4Addr, remote_as| config::PeerConfig {
        address: IpAddr::V4(address),
        port: 179,
        remote_as,
        import_default: Some(config::ImportDefault::Accept),
        export_default: Some(config::ExportDefault::Accept),
        import_default_v6: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        role: None,
        confederation_member: false,
        stale_route_time: config::StaleRouteTime::default(),
        blackhole_authorized_prefixes: None,
    };
    let (source_tx, _source_rx) = mpsc::channel(64);
    let (slow_tx, mut slow_rx) = mpsc::channel(64);
    let mut state = DaemonState::new(
        65001,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None,
        &[peer(source, 65002), peer(slow, 65003)],
        HashMap::from([
            (IpAddr::V4(source), source_tx),
            (IpAddr::V4(slow), slow_tx.clone()),
        ]),
        vec![],
    );
    for (address, asn) in [(source, 65002), (slow, 65003)] {
        state.on_established(
            IpAddr::V4(address),
            address,
            PeerType::External,
            asn,
            90,
            &[],
            None,
        );
    }
    let announce = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(source),
        ],
        announced: vec![nlri("10.9.0.0/16")],
    };
    assert!(
        state
            .on_route_update(IpAddr::V4(source), announce)
            .is_none()
    );
    state.flush_pending();
    while slow_rx.try_recv().is_ok() {}
    let _full: Vec<_> = std::iter::from_fn(|| slow_tx.clone().try_reserve_owned().ok()).collect();

    let (slow_commands_tx, mut slow_commands) = mpsc::channel(8);
    let stop_senders = Arc::new(Mutex::new(HashMap::from([(
        IpAddr::V4(slow),
        slow_commands_tx,
    )])));
    // Kept open, so the loop is idle after the event rather than finished.
    let (event_tx, event_rx) = mpsc::channel(1);
    tokio::spawn(run_event_loop(
        event_rx,
        Arc::new(RwLock::new(state)),
        stop_senders,
        None,
    ));
    event_tx
        .send((
            IpAddr::V4(source),
            SessionEvent::Terminated(TerminationReason::Unclean),
        ))
        .await
        .unwrap();

    let command = tokio::time::timeout(TIMEOUT, slow_commands.recv())
        .await
        .expect("the stalled peer was not reset")
        .unwrap();
    assert!(
        matches!(
            &command,
            SessionCommand::AutomaticStop(n)
                if n.error == NotificationError::Cease(CeaseError::OutOfResources)
        ),
        "expected AutomaticStop(Out of Resources), got {command:?}"
    );
}
