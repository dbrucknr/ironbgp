//! ── build_local_capabilities — RFC 4724 §3 graceful restart advertisement ────

use crate::daemon::gr_local::{ForwardingState, LocalRestartBits, RestartState, SessionHistory};
use crate::daemon::*;
use futures::{SinkExt, StreamExt};
use ironbgp_session::message::{BgpMessage, Capability, GracefulRestartFamily, OpenMessage};
use ironbgp_types::AfiSafi;

fn find_gr(caps: &[Capability]) -> Option<(u8, u16, Vec<GracefulRestartFamily>)> {
    caps.iter().find_map(|c| {
        if let Capability::GracefulRestart {
            restart_flags,
            restart_time,
            families,
        } = c
        {
            Some((*restart_flags, *restart_time, families.clone()))
        } else {
            None
        }
    })
}

#[test]
fn test_build_local_capabilities_gr_disabled() {
    let caps = build_local_capabilities(65001, 0, LocalRestartBits::RE_ESTABLISHING, None);
    let (flags, time, families) =
        find_gr(&caps).expect("GracefulRestart capability must be present");
    assert_eq!(flags, 0);
    assert_eq!(time, 0, "restart_time must be 0 when GR is disabled");
    assert!(families.is_empty(), "no families when restart_time = 0");
}

#[test]
fn test_build_local_capabilities_gr_enabled() {
    let caps = build_local_capabilities(65001, 120, LocalRestartBits::RE_ESTABLISHING, None);
    let (flags, time, families) =
        find_gr(&caps).expect("GracefulRestart capability must be present");
    // RFC 8538: N-bit (0x04) is set whenever gr_time > 0; R-bit (0x08) is not
    // set because we are not restarting.
    assert_eq!(
        flags, 0x04,
        "N-bit must be set, R-bit must be clear on normal startup"
    );
    assert_eq!(time, 120);
    assert_eq!(families.len(), 2);
    let v4 = families
        .iter()
        .find(|f| f.afi_safi == AfiSafi::IPV4_UNICAST)
        .expect("IPv4 unicast family must be present");
    assert!(
        v4.forwarding_preserved,
        "IPv4 must have forwarding_preserved=true"
    );
    let v6 = families
        .iter()
        .find(|f| f.afi_safi == AfiSafi::IPV6_UNICAST)
        .expect("IPv6 unicast family must be present");
    assert!(
        v6.forwarding_preserved,
        "IPv6 must have forwarding_preserved=true"
    );
}

#[test]
fn test_build_local_capabilities_gr_clamps_at_4095() {
    let caps = build_local_capabilities(65001, u16::MAX, LocalRestartBits::RE_ESTABLISHING, None);
    let (_, time, _) = find_gr(&caps).expect("GracefulRestart capability must be present");
    assert_eq!(
        time, 4095,
        "restart_time must be clamped to RFC 4724 maximum of 4095"
    );
}

/// A first OPEN to a peer, by whether the process counts as restarted.
fn first_open(restart: RestartState) -> LocalRestartBits {
    LocalRestartBits::for_open(
        SessionHistory::NeverEstablished,
        restart,
        ForwardingState::NotPreserved,
    )
}

/// RFC 4724 §4.1: the F bit "can be set only if the forwarding state has
/// indeed been preserved". A process with no earlier session with the peer
/// has preserved nothing, restarted or not.
#[test]
fn test_build_local_capabilities_f_bit_false_before_the_first_session() {
    for restart in [RestartState::Restarted, RestartState::NotRestarted] {
        let caps = build_local_capabilities(65001, 120, first_open(restart), None);
        let (_, _, families) = find_gr(&caps).expect("GracefulRestart must be present");
        assert_eq!(families.len(), 2);
        assert!(
            families.iter().all(|f| !f.forwarding_preserved),
            "{restart:?}"
        );
    }
}

/// RFC 8538 §4: "Once the session is re-established, both BGP speakers SHOULD
/// set their Forwarding State bit to 1."
#[test]
fn test_build_local_capabilities_f_bit_true_when_re_establishing() {
    let caps = build_local_capabilities(65001, 120, LocalRestartBits::RE_ESTABLISHING, None);
    let (_, _, families) = find_gr(&caps).expect("GracefulRestart must be present");
    assert_eq!(families.len(), 2);
    assert!(families.iter().all(|f| f.forwarding_preserved));
}

/// RFC 4724 §3: when `restarting = true`, the R-bit (0x08 in restart_flags)
/// must be set so peers know to stop their stale-route timers on re-establishment.
#[test]
fn test_build_local_capabilities_r_bit_set_when_restarting() {
    let caps = build_local_capabilities(
        65001,
        120,
        LocalRestartBits::for_open(
            SessionHistory::NeverEstablished,
            RestartState::Restarted,
            ForwardingState::NotPreserved,
        ),
        None,
    );
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart capability must be present");
    assert_eq!(
        flags & 0x08,
        0x08,
        "R-bit must be set when restarting = true"
    );
}

/// RFC 4724 §3: when `restarting = false` (normal startup), the R-bit must
/// not be set — we are not signalling a restart to peers.
#[test]
fn test_build_local_capabilities_r_bit_clear_on_normal_startup() {
    let caps = build_local_capabilities(65001, 120, LocalRestartBits::RE_ESTABLISHING, None);
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart capability must be present");
    assert_eq!(
        flags & 0x08,
        0x00,
        "R-bit must not be set on normal startup"
    );
}

/// RFC 4724 §3: R-bit must be ignored (stay 0x00) when `graceful_restart_time = 0`
/// even if `restarting = true` — there is no GR window to signal.
#[test]
fn test_build_local_capabilities_r_bit_ignored_when_gr_disabled() {
    let caps = build_local_capabilities(
        65001,
        0,
        LocalRestartBits::for_open(
            SessionHistory::NeverEstablished,
            RestartState::Restarted,
            ForwardingState::NotPreserved,
        ),
        None,
    );
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart capability must be present");
    assert_eq!(
        flags & 0x08,
        0x00,
        "R-bit must not be set when graceful_restart_time = 0"
    );
}

/// RFC 9234: when `role` is `Some`, `Capability::Role` must be present in
/// the output with the matching wire value.
#[test]
fn test_build_local_capabilities_includes_role_when_configured() {
    let caps = build_local_capabilities(
        65001,
        0,
        LocalRestartBits::RE_ESTABLISHING,
        Some(Role::Customer),
    );
    assert!(
        caps.iter()
            .any(|c| matches!(c, Capability::Role(Role::Customer))),
        "Capability::Role(Customer) must be present when role is configured"
    );
}

/// RFC 9234's own non-strict default: omitting `role` must omit the
/// capability entirely, not send some default/placeholder role value.
#[test]
fn test_build_local_capabilities_omits_role_when_none() {
    let caps = build_local_capabilities(65001, 0, LocalRestartBits::RE_ESTABLISHING, None);
    assert!(
        !caps.iter().any(|c| matches!(c, Capability::Role(_))),
        "Capability::Role must be absent when role is not configured"
    );
}

fn spawn_cfg(gr_time: u16, first_open_restart: RestartState) -> SpawnConfig {
    SpawnConfig {
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: std::net::Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        graceful_restart_time: gr_time,
        first_open_restart,
        confederation_id: None,
        first_open_forwarding: ForwardingState::NotPreserved.into(),
        md5_enforcement: Md5Enforcement::Required,
    }
}

/// The first OPEN of a session with a peer never established before.
fn first_caps(cfg: &SpawnConfig, role: Option<Role>) -> Vec<Capability> {
    cfg.capabilities(
        role,
        65001,
        SessionHistory::NeverEstablished,
        crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
    )
    .open
}

/// RFC 4724 §4.2: for a peer this process has had a session with, the R bit
/// "MUST NOT be set", even when this start counts as a restart; and the
/// forwarding state has been kept since that session.
#[test]
fn spawn_config_for_a_previously_established_peer() {
    let cfg = spawn_cfg(120, RestartState::Restarted);
    let caps = cfg.capabilities(
        None,
        65001,
        SessionHistory::EstablishedSinceStart,
        crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
    );
    for set in [&caps.open, &caps.reconnect] {
        let (flags, _, families) = find_gr(set).expect("GracefulRestart must be present");
        assert_eq!(flags & 0x08, 0, "R bit");
        assert!(families.iter().all(|f| f.forwarding_preserved), "F bit");
    }
}

/// RFC 4724 §4.1: a start that counts as a restart sets R on the first OPEN
/// to a peer, and clears it on the reconnections after that peer's first
/// session (§4.2). There is no time limit (#531, #174): the capabilities no
/// longer depend on how long the process has run.
#[test]
fn spawn_config_r_bit_set_on_the_first_open_after_a_restart() {
    let cfg = spawn_cfg(120, RestartState::Restarted);
    let (flags, _, _) = find_gr(&first_caps(&cfg, None)).expect("GracefulRestart must be present");
    assert_eq!(flags & 0x08, 0x08, "R on the first OPEN");
    let reconnect = cfg
        .capabilities(
            None,
            65001,
            SessionHistory::NeverEstablished,
            crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
        )
        .reconnect;
    let (flags, _, _) = find_gr(&reconnect).expect("GracefulRestart must be present");
    assert_eq!(flags & 0x08, 0, "R on a reconnection");
}

/// A start that does not count as a restart never sets R.
#[test]
fn spawn_config_r_bit_not_set_when_not_restarted() {
    let cfg = spawn_cfg(120, RestartState::NotRestarted);
    let caps = first_caps(&cfg, None);
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart must be present");
    assert_eq!(
        flags & 0x08,
        0x00,
        "R-bit must not be set when the start does not count as a restart"
    );
}

/// RFC 9234: `SpawnConfig::capabilities()` — the entry point used at every
/// session spawn — must carry `role` through to the output exactly like
/// `build_local_capabilities` does.
#[test]
fn spawn_config_capabilities_includes_role_when_configured() {
    let cfg = spawn_cfg(0, RestartState::NotRestarted);
    let caps = first_caps(&cfg, Some(Role::Provider));
    assert!(
        caps.iter()
            .any(|c| matches!(c, Capability::Role(Role::Provider))),
        "Capability::Role(Provider) must be present"
    );
}

/// The Graceful Restart capability of the first OPEN, on the wire.
fn first_open_gr_bytes(first_open_forwarding: ForwardingState) -> Vec<u8> {
    let mut cfg = spawn_cfg(300, RestartState::NotRestarted);
    cfg.first_open_forwarding = first_open_forwarding.into();
    let open = BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65001,
        hold_time: 90,
        bgp_id: std::net::Ipv4Addr::new(10, 0, 0, 1),
        capabilities: first_caps(&cfg, None),
    })
    .encode();
    // RFC 5492 §4: capability code 64 (RFC 4724 §3), length 10: two octets
    // of Restart Flags and Restart Time, then two <AFI, SAFI, Flags> tuples.
    let at = open
        .windows(2)
        .position(|w| w == [64, 10])
        .unwrap_or_else(|| panic!("no Graceful Restart capability in {open:02x?}"));
    open[at..at + 12].to_vec()
}

/// RFC 4724 §3, the bytes derived from the figure, not from the encoder:
/// Restart Flags are the top 4 bits, R the most significant, and RFC 8538 §2
/// puts "N" in the next one, so N alone is 0x4 and with Restart Time 300
/// (0x12c) the first two octets are 0x41 0x2c. Each family is AFI (2
/// octets), SAFI (1), then its Flags, whose most significant bit is F:
/// IPv4 unicast 00 01 01, IPv6 unicast 00 02 01.
#[test]
fn first_open_gr_capability_on_the_wire_by_forwarding_state() {
    assert_eq!(
        first_open_gr_bytes(ForwardingState::NotPreserved),
        [64, 10, 0x41, 0x2c, 0, 1, 1, 0x00, 0, 2, 1, 0x00],
        "F clear for both families"
    );
    assert_eq!(
        first_open_gr_bytes(ForwardingState::Preserved),
        [64, 10, 0x41, 0x2c, 0, 1, 1, 0x80, 0, 2, 1, 0x80],
        "F set for both families"
    );
}

/// ADR-027: `first_open_forwarding` governs the first OPEN only. The OPEN
/// that re-establishes a session this process had keeps F set (RFC 8538 §4),
/// and R is still decided by `restarting` alone.
#[test]
fn spawn_config_first_open_forwarding_reaches_the_first_open_only() {
    for (first_open_forwarding, expected) in [
        (ForwardingState::Preserved, true),
        (ForwardingState::NotPreserved, false),
    ] {
        let mut cfg = spawn_cfg(120, RestartState::NotRestarted);
        cfg.first_open_forwarding = first_open_forwarding.into();
        let caps = cfg.capabilities(
            None,
            65001,
            SessionHistory::NeverEstablished,
            crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
        );
        let (flags, _, families) = find_gr(&caps.open).expect("GracefulRestart must be present");
        assert_eq!(flags & 0x08, 0, "R bit, {first_open_forwarding:?}");
        assert!(
            families.iter().all(|f| f.forwarding_preserved == expected),
            "first OPEN, {first_open_forwarding:?}: {families:?}"
        );
        let (_, _, families) = find_gr(&caps.reconnect).expect("GracefulRestart must be present");
        assert!(
            families.iter().all(|f| f.forwarding_preserved),
            "reconnect OPEN, {first_open_forwarding:?}"
        );
    }
}

// ── RFC 5492 §3: a peer that refuses the Capabilities parameter ───────────────

/// Whether the second OPEN of the session `peer_session` builds carries the
/// Capabilities parameter, the peer having refused the first with OPEN Message
/// Error / Unsupported Optional Parameter.
async fn second_open_has_capabilities(
    local_as: u32,
    graceful_restart_time: u16,
    role: Option<config::PeerRole>,
) -> bool {
    use ironbgp_session::framing::BgpCodec;
    use ironbgp_session::message::{NotificationError, NotificationMessage, OpenMsgError};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut peer: config::PeerConfig =
        toml::from_str("address = \"127.0.0.1\"\nremote_as = 64496\n").unwrap();
    peer.port = addr.port();
    peer.role = role;
    let spawn = SpawnConfig {
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as,
        local_bgp_id: std::net::Ipv4Addr::new(192, 0, 2, 1),
        hold_time: 90,
        graceful_restart_time,
        first_open_restart: RestartState::NotRestarted,
        first_open_forwarding: ForwardingState::NotPreserved.into(),
        confederation_id: None,
        md5_enforcement: ironbgp_session::transport::tcp_md5::Md5Enforcement::Required,
    };
    let (session, _) = peer_session(
        &peer,
        &spawn,
        SessionHistory::NeverEstablished,
        crate::daemon::gr_local::Replay::NotCompletedBeforeSessions,
    );
    let handle = ironbgp_session::transport::spawn(session);
    handle.start().await;
    let mut carried = Vec::new();
    for _ in 0..2 {
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = tokio_util::codec::Framed::new(stream, BgpCodec::new());
            let Some(Ok(BgpMessage::Open(open))) = framed.next().await else {
                panic!("expected an OPEN");
            };
            framed
                .send(BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::OpenMessage(
                        OpenMsgError::UnsupportedOptionalParameter,
                    ),
                    data: vec![],
                }))
                .await
                .unwrap();
            !open.capabilities.is_empty()
        })
        .await
        .expect("the session never dialled");
        carried.push(accepted);
    }
    assert!(carried[0], "the first OPEN always carries them");
    carried[1]
}

/// The daemon's default peer gets the retry RFC 5492 §3 asks for. One whose
/// settings need a capability does not: Graceful Restart (RFC 4724 §4.2), a
/// Role (RFC 9234 §4.1), a four-octet AS number (RFC 6793 §4.2.1).
#[tokio::test]
async fn rfc5492_3_the_default_peer_is_retried_without_capabilities() {
    let (default, restart, role, wide_as) = tokio::join!(
        second_open_has_capabilities(64497, 0, None),
        second_open_has_capabilities(64497, 120, None),
        second_open_has_capabilities(64497, 0, Some(config::PeerRole::Customer)),
        second_open_has_capabilities(65536, 0, None),
    );
    assert!(!default, "default settings");
    assert!(restart, "Graceful Restart");
    assert!(role, "BGP Role");
    assert!(wide_as, "four-octet local AS");
}
