//! ── build_local_capabilities — RFC 4724 §3 graceful restart advertisement ────

use crate::daemon::gr_local::{ForwardingState, LocalRestartBits, RestartState, SessionHistory};
use crate::daemon::*;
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

fn spawn_cfg(gr_time: u16, configured_restarting: bool, age: std::time::Duration) -> SpawnConfig {
    SpawnConfig {
        close_drains: ironbgp_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: std::net::Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        graceful_restart_time: gr_time,
        configured_restarting,
        confederation_id: None,
        startup_instant: std::time::Instant::now().checked_sub(age).unwrap(),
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
/// "MUST NOT be set", even inside the restart window; and the forwarding state
/// has been kept since that session.
#[test]
fn spawn_config_for_a_previously_established_peer() {
    let cfg = spawn_cfg(120, true, std::time::Duration::from_secs(10));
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

/// Within the restart window, SpawnConfig::capabilities() must set R=1.
#[test]
fn spawn_config_r_bit_set_within_restart_window() {
    let cfg = spawn_cfg(120, true, std::time::Duration::from_secs(10));
    let caps = first_caps(&cfg, None);
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart must be present");
    assert_eq!(
        flags & 0x08,
        0x08,
        "R-bit must be set while within the 120 s restart window"
    );
}

/// After the restart window expires, SpawnConfig::capabilities() must clear R=0.
#[test]
fn spawn_config_r_bit_cleared_after_restart_window() {
    // Simulate 130 s elapsed for a 120 s window.
    let cfg = spawn_cfg(120, true, std::time::Duration::from_secs(130));
    let caps = first_caps(&cfg, None);
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart must be present");
    assert_eq!(
        flags & 0x08,
        0x00,
        "R-bit must be cleared after the 120 s restart window expires"
    );
}

/// configured_restarting=false must always yield R=0, regardless of elapsed time.
#[test]
fn spawn_config_r_bit_not_set_when_not_configured_restarting() {
    let cfg = spawn_cfg(120, false, std::time::Duration::from_secs(5));
    let caps = first_caps(&cfg, None);
    let (flags, _, _) = find_gr(&caps).expect("GracefulRestart must be present");
    assert_eq!(
        flags & 0x08,
        0x00,
        "R-bit must not be set when configured_restarting=false"
    );
}

/// RFC 9234: `SpawnConfig::capabilities()` — the entry point used at every
/// session spawn — must carry `role` through to the output exactly like
/// `build_local_capabilities` does.
#[test]
fn spawn_config_capabilities_includes_role_when_configured() {
    let cfg = spawn_cfg(0, false, std::time::Duration::from_secs(0));
    let caps = first_caps(&cfg, Some(Role::Provider));
    assert!(
        caps.iter()
            .any(|c| matches!(c, Capability::Role(Role::Provider))),
        "Capability::Role(Provider) must be present"
    );
}

/// The Graceful Restart capability of the first OPEN, on the wire.
fn first_open_gr_bytes(first_open_forwarding: ForwardingState) -> Vec<u8> {
    let mut cfg = spawn_cfg(300, false, std::time::Duration::from_secs(0));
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
        let mut cfg = spawn_cfg(120, false, std::time::Duration::from_secs(0));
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
