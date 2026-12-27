//! Issue #258, ADR-079: the session-up and session-down lines.
//!
//! Expectations come from the convention in ADR-079 and from the RFC names,
//! not from the code: RFC 4486 §3 names Cease subcode 2 "Administrative
//! Shutdown"; RFC 4271 §4.5 names code 4 "Hold Timer Expired" and a zero
//! subcode "Unspecific". A session ended by this daemon on request is INFO;
//! any other end is WARN.

use std::net::{IpAddr, Ipv4Addr};

use ironbgp_session::message::{
    Capability, CeaseError, GracefulRestartFamily, NotificationError, NotificationMessage,
};
use ironbgp_session::transport::{SESSION_LOG_TARGET, TerminationReason};
use ironbgp_types::{AfiSafi, PeerType};
use tracing::Level;

use super::session_log::{RoutesKept, session_down};
use super::tests::make_state;
use super::{DaemonState, handle_session_terminated};
use crate::log_capture::{Line, capture_all};

/// A documentation address (RFC 5737) and AS (RFC 5398).
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
const PEER_AS: u32 = 64496;
const LOCAL_AS: u32 = 64497;

fn established() -> DaemonState {
    let (mut state, _receivers) = make_state(LOCAL_AS, &[(PEER, PEER_AS)]);
    state.on_established(
        PEER,
        Ipv4Addr::new(192, 0, 2, 10),
        PeerType::External,
        PEER_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
    );
    state
}

/// The one session-down line logged when the session ends for `reason`.
fn session_down_line(reason: TerminationReason) -> Line {
    let mut state = established();
    let (captured, _guard) = capture_all();
    handle_session_terminated(&mut state, PEER, reason);
    captured.one("session down")
}

fn assert_identifies_the_peer(line: &Line) {
    assert_eq!(line.target, SESSION_LOG_TARGET, "{line:?}");
    assert_eq!(line.field("peer"), Some("192.0.2.10"), "{line:?}");
    assert_eq!(line.field("peer_as"), Some("64496"), "{line:?}");
}

#[test]
fn session_up_is_logged_at_info_with_the_peer_and_what_was_negotiated() {
    let (mut state, _receivers) = make_state(LOCAL_AS, &[(PEER, PEER_AS)]);
    let (captured, _guard) = capture_all();
    state.on_established(
        PEER,
        Ipv4Addr::new(192, 0, 2, 10),
        PeerType::External,
        PEER_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
    );

    let line = captured.one("session established");
    assert_eq!(line.level, Level::INFO);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("hold_time"), Some("90"));
    assert_eq!(line.field("peer_bgp_id"), Some("192.0.2.10"));
    assert_eq!(line.field("local_address"), Some("192.0.2.1"));
}

/// The peer's Cease: WARN, with the code, subcode and their RFC 4486 names.
#[test]
fn session_down_by_a_received_notification_is_warn_with_its_names() {
    let line = session_down_line(TerminationReason::Notification(NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![],
    }));

    assert_eq!(line.level, Level::WARN);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("reason"), Some("notification"));
    assert_eq!(line.field("error_code"), Some("6"));
    assert_eq!(line.field("error_subcode"), Some("2"));
    assert_eq!(
        line.field("notification"),
        Some("Cease/Administrative Shutdown")
    );
    assert_eq!(line.field("routes"), Some("withdrawn"));
}

/// A peer's maximum-prefix Cease inside a Hard Reset (RFC 8538 §3.1 and §5.1),
/// and one that carries nothing: the line gives the reason where there is one,
/// and the limit RFC 4486 §4 lets it state.
#[test]
fn session_down_by_a_hard_reset_names_the_reason_it_carries() {
    for (data, named, limit) in [
        (
            vec![6, 1, 0, 1, 1, 0, 0, 0, 100],
            "Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)",
            Some("IPv4 unicast 100"),
        ),
        (vec![], "Cease/Hard Reset (no reason given)", None),
    ] {
        let line = session_down_line(TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::HardReset),
            data,
        }));

        assert_eq!(line.level, Level::WARN);
        assert_identifies_the_peer(&line);
        assert_eq!(line.field("error_code"), Some("6"));
        assert_eq!(line.field("error_subcode"), Some("9"));
        assert_eq!(line.field("notification"), Some(named));
        assert_eq!(line.field("prefix_limit"), limit);
    }
}

/// This side's Hold Timer expired: WARN, named by RFC 4271 §4.5.
#[test]
fn session_down_by_a_sent_notification_is_warn_with_its_names() {
    let line = session_down_line(TerminationReason::NotificationSent(NotificationMessage {
        error: NotificationError::HoldTimerExpired,
        data: vec![],
    }));

    assert_eq!(line.level, Level::WARN);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("reason"), Some("notification_sent"));
    assert_eq!(line.field("error_code"), Some("4"));
    assert_eq!(line.field("error_subcode"), Some("0"));
    assert_eq!(
        line.field("notification"),
        Some("Hold Timer Expired/Unspecific")
    );
}

/// The connection was lost with no NOTIFICATION: WARN, and no code.
#[test]
fn session_down_by_a_lost_connection_is_warn_without_a_code() {
    let line = session_down_line(TerminationReason::Unclean);

    assert_eq!(line.level, Level::WARN);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("reason"), Some("unclean"));
    assert_eq!(line.field("error_code"), None);
    assert_eq!(line.field("notification"), None);
}

/// A stop this daemon was asked for: INFO, nothing to look into.
#[test]
fn session_down_on_request_is_info() {
    let line = session_down_line(TerminationReason::OperatorStop(None));

    assert_eq!(line.level, Level::INFO);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("reason"), Some("operator_stop"));
    assert_eq!(line.field("routes"), Some("withdrawn"));
}

/// Graceful Restart helper mode: the line says the routes are kept as
/// stale, in which families, and for how long.
#[test]
fn session_down_into_graceful_restart_names_the_kept_families_and_time() {
    let (captured, _guard) = capture_all();
    session_down(
        PEER,
        Some(PEER_AS),
        &TerminationReason::Unclean,
        RoutesKept::Stale {
            restart_time: 120,
            ipv4: true,
            ipv6: false,
        },
    );

    let line = captured.one("session down");
    assert_eq!(line.level, Level::WARN);
    assert_identifies_the_peer(&line);
    assert_eq!(line.field("routes"), Some("stale_ipv4"));
    assert_eq!(line.field("restart_time"), Some("120"));
}

/// What `on_established` logs at WARN for a peer whose OPEN has `theirs` as
/// its Graceful Restart capability, when ours has a Restart Time of `ours`.
fn warned_at_session_up(ours: u16, theirs: Option<Capability>) -> Vec<Line> {
    let (mut state, _receivers) = make_state(LOCAL_AS, &[(PEER, PEER_AS)]);
    state
        .config_capabilities
        .retain(|c| !matches!(c, Capability::GracefulRestart { .. }));
    state
        .config_capabilities
        .push(graceful_restart(ours, &[AfiSafi::IPV4_UNICAST]));
    let mut open = vec![Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
    open.extend(theirs);
    let (captured, _guard) = capture_all();
    state.on_established(
        PEER,
        Ipv4Addr::new(192, 0, 2, 10),
        PeerType::External,
        PEER_AS,
        90,
        &open,
        Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
    );
    // The session was set up, so a WARN that is missing was not sent.
    captured.one("session established");
    captured
        .lines()
        .into_iter()
        .filter(|l| l.level == Level::WARN)
        .collect()
}

fn graceful_restart(restart_time: u16, families: &[AfiSafi]) -> Capability {
    Capability::GracefulRestart {
        restart_flags: 0,
        restart_time,
        families: families
            .iter()
            .map(|&afi_safi| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: false,
            })
            .collect(),
    }
}

/// RFC 4724 §4.2's retention is the procedure of a peer that "supports
/// procedures for the Receiving Speaker", which it says by sending the
/// capability (§3). One that did not send it keeps nothing.
#[test]
fn a_peer_without_the_graceful_restart_capability_is_warned_about() {
    let warned = warned_at_session_up(120, None);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert_eq!(
        warned[0].message,
        "peer sent no Graceful Restart capability (RFC 4724): it will drop our routes as soon \
         as the session is lost"
    );
    assert_eq!(warned[0].field("peer"), Some("192.0.2.10"));
    // We asked it to keep nothing.
    assert!(warned_at_session_up(0, None).is_empty());
}

/// RFC 4724 §3: "When a sender of this capability does not include any <AFI,
/// SAFI> in the capability, it means that the sender is not capable of
/// preserving its forwarding state during BGP restart, but supports procedures
/// for the Receiving Speaker (as defined in Section 4.2 of this document). In
/// that case, the value of the "Restart Time" field advertised by the sender
/// is irrelevant." So it keeps our routes, and there is nothing to warn about.
/// Nor with a family listed: the Restart Time is the sender's estimate for its
/// own restart.
#[test]
fn a_peer_that_sent_the_capability_is_not_warned_about_whatever_its_restart_time() {
    for families in [&[][..], &[AfiSafi::IPV4_UNICAST]] {
        for restart_time in [0, 1, 120] {
            let warned = warned_at_session_up(120, Some(graceful_restart(restart_time, families)));
            assert!(
                warned.is_empty(),
                "{families:?}, {restart_time} s: {warned:?}"
            );
        }
    }
}
