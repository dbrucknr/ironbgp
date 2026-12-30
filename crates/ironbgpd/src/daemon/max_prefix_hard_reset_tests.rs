// daemon/max_prefix_hard_reset_tests.rs — which NOTIFICATION ends a connection
// that exceeded its prefix limit, by RFC 8538 "N" bit.
//
// The daemon deletes the connection's routes with the Cease
// (`max_prefix_teardown_tests`). RFC 8538 §4 allows that, with the "N" bit
// exchanged, only for a Hard Reset: on any other NOTIFICATION "The BGP speaker
// generating the BGP NOTIFICATION message MUST also follow the rules for the
// Receiving Speaker", and so does the speaker that receives it.
//
// §3.1: "When sending a Hard Reset, the data portion of the NOTIFICATION
// message is encoded as follows: | ErrCode| Subcode| Data". Here the
// encapsulated message is Cease (6), "Maximum Number of Prefixes Reached" (1,
// RFC 4486 §4). §4: "A BGP speaker SHOULD NOT send a Hard Reset to a peer from
// which it has not received the "N" bit."
//
// §4 makes the exchange a matter of the "N" bit alone: neither speaker's
// Restart Time for the *peer's* routes enters into it.

use ironbgp_session::{
    message::{
        Capability, CeaseError, GracefulRestartFamily, NotificationError, NotificationMessage,
    },
    transport::TerminationReason,
};
use ironbgp_types::{AfiSafi, PeerType};

use super::gr_local::LocalRestartBits;
use super::issue_81_82_tests::support::{a, established_gr, p4, p6, v4_update, v6_update};
use super::last_feasible_tests::{AS_A, LOCAL_AS, PEER_A};
use super::{DaemonState, build_local_capabilities};

/// RFC 8538 §2: the "N" bit in the Restart Flags.
const N_BIT: u8 = 0x04;

/// The Graceful Restart capability in A's OPEN.
#[derive(Clone, Copy, Debug)]
enum PeerGr {
    Absent,
    WithoutNBit,
    NBit,
    /// RFC 4724 §3 Restart Time 0: A asks for nothing to be retained for it,
    /// and still retains ours as RFC 8538 §4 says.
    NBitNoRestartTime,
}

const PEERS: [PeerGr; 4] = [
    PeerGr::Absent,
    PeerGr::WithoutNBit,
    PeerGr::NBit,
    PeerGr::NBitNoRestartTime,
];

impl PeerGr {
    fn capabilities(self) -> Vec<Capability> {
        let mut capabilities = vec![
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ];
        let (restart_flags, restart_time) = match self {
            Self::Absent => return capabilities,
            Self::WithoutNBit => (0, 120),
            Self::NBit => (N_BIT, 120),
            Self::NBitNoRestartTime => (N_BIT, 0),
        };
        capabilities.push(Capability::GracefulRestart {
            restart_flags,
            restart_time,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .into_iter()
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .collect(),
        });
        capabilities
    }

    fn sent_n_bit(self) -> bool {
        matches!(self, Self::NBit | Self::NBitNoRestartTime)
    }
}

fn establish_a(state: &mut DaemonState, peer: PeerGr) {
    let capabilities = peer.capabilities();
    state.on_established(
        a(),
        PEER_A,
        PeerType::External,
        AS_A,
        90,
        &capabilities,
        None,
    );
}

/// A established with `peer`'s capability, this speaker advertising Graceful
/// Restart (and so the "N" bit) when `local_restart_time` is not zero, and A
/// limited to one prefix per family.
fn established(local_restart_time: u16, peer: PeerGr) -> DaemonState {
    let (mut state, _receivers, _fib) = established_gr();
    // As at bootstrap: the R and F bits are not read from this set.
    state.config_capabilities = build_local_capabilities(
        LOCAL_AS,
        local_restart_time,
        LocalRestartBits::RE_ESTABLISHING,
        None,
    );
    state.on_terminated(a(), TerminationReason::OperatorStop(None), false);
    establish_a(&mut state, peer);
    state.peer_max_prefixes_v4.insert(a(), 1);
    state.peer_max_prefixes_v6.insert(a(), 1);
    state
}

/// Takes A over its IPv4 or IPv6 limit and returns the NOTIFICATION.
fn exceed(state: &mut DaemonState, ipv6: bool) -> NotificationMessage {
    let (first, second) = if ipv6 {
        (
            v6_update("2001:db8:1::/48", &[]),
            v6_update("2001:db8:2::/48", &[]),
        )
    } else {
        (
            v4_update("10.0.0.0/8", &[]),
            v4_update("172.16.0.0/12", &[]),
        )
    };
    assert!(state.on_route_update(a(), first).is_none());
    state
        .on_route_update(a(), second)
        .expect("precondition: the limit is exceeded")
}

fn plain_cease() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
        data: vec![],
    }
}

fn hard_reset() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::HardReset),
        data: vec![6, 1],
    }
}

fn assert_routes_deleted(state: &DaemonState, context: &str) {
    for prefix in ["10.0.0.0/8", "172.16.0.0/12"] {
        assert!(state.rib.loc_rib.best(&p4(prefix)).is_none(), "{context}");
    }
    for prefix in ["2001:db8:1::/48", "2001:db8:2::/48"] {
        assert!(
            state.rib.loc_rib_v6.best(&p6(prefix)).is_none(),
            "{context}"
        );
    }
}

#[test]
fn the_cease_is_a_hard_reset_exactly_when_the_n_bit_was_exchanged() {
    for local_restart_time in [0, 120] {
        for peer in PEERS {
            for ipv6 in [false, true] {
                let context = format!("local {local_restart_time}, {peer:?}, ipv6 {ipv6}");
                let mut state = established(local_restart_time, peer);

                let sent = exceed(&mut state, ipv6);

                let exchanged = local_restart_time > 0 && peer.sent_n_bit();
                let expected = if exchanged {
                    hard_reset()
                } else {
                    plain_cease()
                };
                assert_eq!(sent, expected, "{context}");
                // Either way the routes go with the NOTIFICATION.
                assert_routes_deleted(&state, &context);
            }
        }
    }
}

/// The "N" bit that counts is the one in this session's OPEN, not one the peer
/// sent on an earlier session.
#[test]
fn the_n_bit_of_an_earlier_session_does_not_count() {
    for later in [PeerGr::Absent, PeerGr::WithoutNBit] {
        let mut state = established(120, PeerGr::NBit);
        state.on_terminated(a(), TerminationReason::OperatorStop(None), false);
        establish_a(&mut state, later);

        assert_eq!(exceed(&mut state, false), plain_cease(), "{later:?}");
    }
}
