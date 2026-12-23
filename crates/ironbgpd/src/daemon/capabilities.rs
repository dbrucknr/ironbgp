// daemon/capabilities.rs — SpawnConfig and BGP capability advertisement.
use super::family_gate::Negotiated;
use super::gr_local::{
    FirstOpenForwarding, ForwardingState, LocalRestartBits, Replay, RestartState, SessionHistory,
    StoreRead, first_open_forwarding, first_open_restart,
};
#[allow(clippy::wildcard_imports)]
use super::*;
use ironbgp_session::transport::listener::ListenerKeyError;

pub(super) struct SpawnConfig {
    pub(super) local_as: u32,
    pub(super) local_bgp_id: Ipv4Addr,
    pub(super) hold_time: u16,
    /// RFC 4724 §3 Restart Time, advertised in every OPEN.
    pub(super) graceful_restart_time: u16,
    /// The R bit of every OPEN to a peer this process has not yet had an
    /// Established session with: whether this start counts as a restart, see
    /// [`first_open_restart`] (ADR-027's amendment, #531).
    pub(super) first_open_restart: RestartState,
    /// The F bit of every OPEN to a peer this process has not yet had an
    /// Established session with, for each way the replay hold can end: see
    /// [`first_open_forwarding`] (ADR-027, ADR-073 and its amendment).
    pub(super) first_open_forwarding: FirstOpenForwarding,
    /// RFC 5065 Confederation Identifier, if this daemon is a confederation
    /// Member-AS. Threaded into [`SessionConfig::confederation_member`]
    /// resolution at each session spawn via `effective_confederation_member`.
    pub(super) confederation_id: Option<u32>,
    /// `[daemon] tcp_md5_enforcement`, applied to every dynamically added
    /// peer that has an `md5_password`.
    pub(super) md5_enforcement: Md5Enforcement,
    /// Where every session's closing connection is drained once it retires:
    /// the daemon's one [`DaemonState::close_drains`](super::DaemonState),
    /// so that shutdown waits for all of them (ADR-058).
    pub(super) close_drains: CloseDrains,
}

/// The TCP MD5 keys for inbound connections, shared between the peer-set
/// management (static setup, `AddPeer`, `RemovePeer`) and the BGP listeners,
/// which install them on the listening sockets. `P` is the OS adapter; tests
/// pass a fake.
pub(super) type Md5Keys<P = KernelTcpMd5> = Arc<ListenerKeys<P>>;

/// Configures `peer`'s key for inbound connections and logs the outcome.
///
/// Called before the peer is added to `incoming_senders`, so the listener
/// never hands over a connection from the peer before its key is on the
/// listening socket. A key that cannot be installed is logged at error
/// level and returned; until [`remove_listener_key`] forgets it, the listener
/// rejects the peer's inbound connections (see [`ListenerKeys::set_peer`]).
/// A peer in the config file is kept all the same, `AddPeer` is refused.
/// Outbound connections are governed separately, by the session's own
/// [`TcpMd5Auth`].
pub(super) fn set_listener_key<P: TcpMd5Port>(
    keys: &ListenerKeys<P>,
    peer: IpAddr,
    auth: TcpMd5Auth,
) -> Result<(), ListenerKeyError> {
    match keys.set_peer(peer, auth) {
        Ok(ListenerProtection::Enforced) => {
            tracing::debug!(%peer, "TCP MD5 key installed on the BGP listener");
        }
        Ok(ListenerProtection::Deferred) => {
            tracing::debug!(
                %peer,
                "TCP MD5 key will be installed when the BGP listener for its address family binds"
            );
        }
        // `ListenerKeys` has already logged a warning.
        Ok(ListenerProtection::Unenforced(_)) => {}
        Err(e) => {
            tracing::error!(%peer, "{e}");
            return Err(e);
        }
    }
    Ok(())
}

/// Removes `peer`'s key from the BGP listeners, logging a failure.
pub(super) fn remove_listener_key<P: TcpMd5Port>(keys: &ListenerKeys<P>, peer: IpAddr) {
    if let Err(e) = keys.remove_peer(peer) {
        tracing::warn!(%peer, error = %e, "failed to remove TCP MD5 key from the BGP listener");
    }
}

/// The session's TCP MD5 settings for `peer`, or `None` if it has no
/// `md5_password`.
pub(super) fn session_tcp_md5(
    peer: &config::PeerConfig,
    enforcement: Md5Enforcement,
) -> Option<TcpMd5Auth> {
    peer.md5_password
        .as_ref()
        .map(|p| TcpMd5Auth::new(p.into(), enforcement))
}

/// Logs one warning at startup per peer whose MD5 key may go unenforced.
pub(super) fn warn_if_md5_best_effort(enforcement: Md5Enforcement, peers: &[config::PeerConfig]) {
    if enforcement != Md5Enforcement::BestEffort {
        return;
    }
    for peer in peers.iter().filter(|p| p.md5_password.is_some()) {
        tracing::warn!(
            peer = %peer.address,
            "tcp_md5_enforcement = \"best-effort\": if this host cannot enforce TCP MD5, \
             the session will connect WITHOUT authentication"
        );
    }
}

impl SpawnConfig {
    /// The first-open F bit `cfg` asks for: `forwarding_state_after_restart`
    /// and a planned restart (ADR-027), `forwarding_state_after_crash =
    /// "store"` and the originated-route store read intact (ADR-073), or
    /// `forwarding_state_after_crash = "replay"` and `CompleteReplay` before
    /// any session (ADR-073's amendment).
    pub(super) fn first_open_forwarding(cfg: &config::Config) -> FirstOpenForwarding {
        let store = if cfg.originated_store.preserved {
            StoreRead::Intact
        } else {
            StoreRead::NotIntact
        };
        let decide = |replay| {
            first_open_forwarding(
                cfg.daemon.forwarding_state_after_restart,
                cfg.previous_stop,
                cfg.daemon.forwarding_state_after_crash,
                store,
                replay,
            )
        };
        FirstOpenForwarding {
            otherwise: decide(Replay::NotCompletedBeforeSessions),
            replayed: decide(Replay::CompletedBeforeSessions),
        }
    }

    /// The first-open R bit `cfg` asks for: the restart marker found at
    /// startup, or `restarting = true` (ADR-027's amendment), see
    /// [`first_open_restart`].
    pub(super) fn first_open_restart(cfg: &config::Config) -> RestartState {
        first_open_restart(cfg.daemon.restarting, cfg.restart_detection)
    }

    /// Build the capabilities for a session being spawned right now with a
    /// peer of the given `history`.
    ///
    /// Until that peer has had an Established session with this process, the
    /// R bit is [`Self::first_open_restart`], however long that takes; after
    /// it, R is clear (RFC 4724 §4.2).
    ///
    /// `role` is per-peer (not part of `SpawnConfig` itself, which is shared
    /// across every session) — pass `peer.role.map(Into::into)` from the
    /// `PeerConfig` being spawned. `None` omits the Role capability entirely,
    /// matching RFC 9234's own non-strict default.
    ///
    /// `advertised_as` is the AS number to place in the `FourByteAsn`
    /// capability for this specific peer — see
    /// [`super::effective_session_as`] (RFC 5065 §4: Confederation
    /// Identifier for `External` peers, Member-AS Number otherwise).
    pub(super) fn capabilities(
        &self,
        role: Option<Role>,
        advertised_as: u32,
        history: SessionHistory,
        replay: Replay,
    ) -> SessionCapabilities {
        SessionCapabilities::new(
            advertised_as,
            self.graceful_restart_time,
            LocalRestartBits::for_open(
                history,
                self.first_open_restart,
                self.first_open_forwarding.for_replay(replay),
            ),
            role,
        )
    }
}

/// The two capability sets a session is spawned with.
pub(super) struct SessionCapabilities {
    /// For [`SessionConfig::capabilities`].
    pub(super) open: Vec<Capability>,
    /// For [`SessionHandle::set_reconnect_capabilities`], once the session has
    /// been Established.
    pub(super) reconnect: Vec<Capability>,
}

impl SessionCapabilities {
    fn new(
        local_as: u32,
        graceful_restart_time: u16,
        bits: LocalRestartBits,
        role: Option<Role>,
    ) -> Self {
        let build = |bits| build_local_capabilities(local_as, graceful_restart_time, bits, role);
        Self {
            open: build(bits),
            reconnect: build(LocalRestartBits::RE_ESTABLISHING),
        }
    }
}

/// Build the capability list advertised in an OPEN message.
///
/// Called from both peer registration paths (static config and runtime
/// `AddPeer`) so they always advertise identical capabilities.
///
/// `bits` are the RFC 4724 §3 Restart State and Forwarding State bits; see
/// [`LocalRestartBits`].
///
/// `role` is this peer's configured RFC 9234 BGP Role, if any. `None` omits
/// the Role capability — matching the RFC's own non-strict default of not
/// requiring Role negotiation at all.
pub(super) fn build_local_capabilities(
    local_as: u32,
    graceful_restart_time: u16,
    bits: LocalRestartBits,
    role: Option<Role>,
) -> Vec<Capability> {
    // RFC 4724 §3: with restart_time > 0, list the families so peers hold our
    // routes across a session loss.  With 0, send an empty family list — peers
    // still send EOR markers but withdraw our routes immediately.
    // RFC 4724 §3: Restart State (R) bit (0x08).
    // RFC 8538 §2: Notification (N) bit (0x04) — set whenever we advertise
    // a non-zero restart_time, signalling that we support the RFC 8538
    // notification mode (non-HardReset NOTIFICATIONs preserve GR windows).
    let restart_flags: u8 = if graceful_restart_time > 0 {
        let r_bit: u8 = match bits.restart() {
            RestartState::Restarted => 0x08,
            RestartState::NotRestarted => 0x00,
        };
        r_bit | 0x04 // N-bit always set when we participate in GR
    } else {
        0x00
    };
    let forwarding_preserved = bits.forwarding() == ForwardingState::Preserved;
    let gr_families = if graceful_restart_time > 0 {
        vec![
            GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved,
            },
            GracefulRestartFamily {
                afi_safi: AfiSafi::IPV6_UNICAST,
                forwarding_preserved,
            },
        ]
    } else {
        vec![]
    };
    let mut caps = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::RouteRefresh,
        Capability::FourByteAsn(local_as),
        Capability::ExtendedMessage,
        Capability::GracefulRestart {
            restart_flags,
            restart_time: graceful_restart_time.min(4095),
            families: gr_families,
        },
    ];
    if let Some(role) = role {
        caps.push(Capability::Role(role));
    }
    caps
}

impl DaemonState {
    /// Records whether the session just Established began with an OPEN of ours
    /// without capabilities, for `PeerState` and the gauge (ADR-107). Before
    /// `on_session_established`, whose `WatchPeers` event reads it.
    pub(super) fn record_open_form(&mut self, peer: IpAddr, without_capabilities: bool) {
        let rib = self.rib_mut();
        if without_capabilities {
            rib.opened_without_capabilities.insert(peer);
        } else {
            rib.opened_without_capabilities.remove(&peer);
        }
        crate::metrics::set_session_without_capabilities(peer, without_capabilities);
    }
}

/// Whether IPv4 unicast is negotiated with a peer whose OPEN carried
/// `peer_capabilities` (ADR-055, #426).
///
/// RFC 4760 §8: "To have a bi-directional exchange of routing information
/// for a particular <AFI, SAFI> between a pair of BGP speakers, each such
/// speaker MUST advertise to the other [...] the capability to support that
/// particular <AFI, SAFI> route." RFC 5492 §3: "If either peer has not
/// advertised it, the capability cannot be used." Routes in the base UPDATE
/// fields are "implicitly associated with <AFI=IPv4, SAFI=Unicast>"
/// (RFC 4724 §3), so that MUST covers them, and the IPv4 End-of-RIB.
///
/// A peer that lists any Multiprotocol capability negotiates IPv4 unicast
/// only if one of them is <1, 1>. A peer that lists none is a base BGP-4
/// speaker, whose only family is IPv4 unicast: it is treated as negotiated,
/// the rule the session applies to our own OPEN (`advertised_family` in
/// `ironbgp-session`). Our side is not checked: every OPEN we send lists
/// <1, 1> (`build_local_capabilities`), except one sent without capabilities
/// because the peer refused them (RFC 5492 §3). The session then reports none
/// for the peer either, which gives IPv4 unicast and nothing else.
pub(super) fn negotiates_ipv4_unicast(peer_capabilities: &[Capability]) -> bool {
    let mut families = peer_capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::MultiProtocol(f) => Some(*f),
            _ => None,
        })
        .peekable();
    families.peek().is_none() || families.any(|f| f == AfiSafi::IPV4_UNICAST)
}

/// The families negotiated with a peer whose OPEN carried
/// `peer_capabilities`. IPv6 unicast needs its Multiprotocol capability (RFC
/// 4760 §8); IPv4 unicast is [`negotiates_ipv4_unicast`]'s.
pub(super) fn negotiated_families(peer_capabilities: &[Capability]) -> Negotiated {
    Negotiated {
        ipv4_unicast: negotiates_ipv4_unicast(peer_capabilities),
        ipv6_unicast: peer_capabilities.contains(&Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)),
    }
}

/// The TTL of `peer`'s session (ADR-065): `ttl_security_hops` (RFC 5082
/// GTSM), else `ebgp_multihop`, else 1 for an eBGP or confederation-member
/// session and the operating system's default for iBGP.
///
/// Validation refuses a value outside its range and the two keys together,
/// so neither reaches here; if one did, the session would get the default
/// for its type and the error is logged.
pub(super) fn session_ttl(peer: &config::PeerConfig, peer_type: PeerType) -> SessionTtl {
    let default = match peer_type {
        // `Local` (locally originated routes) is never a session's type.
        PeerType::Internal | PeerType::Local => SessionTtl::OsDefault,
        PeerType::External | PeerType::ConfedMember => SessionTtl::SINGLE_HOP,
    };
    let chosen = match (peer.ttl_security_hops, peer.ebgp_multihop) {
        (Some(hops), None) => u8::try_from(hops)
            .ok()
            .and_then(GtsmHops::new)
            .map(SessionTtl::Gtsm),
        (None, Some(ttl)) => u8::try_from(ttl)
            .ok()
            .and_then(std::num::NonZeroU8::new)
            .map(SessionTtl::Hops),
        (None, None) => Some(default),
        (Some(_), Some(_)) => None,
    };
    chosen.unwrap_or_else(|| {
        tracing::error!(
            peer = %peer.address,
            ebgp_multihop = ?peer.ebgp_multihop,
            ttl_security_hops = ?peer.ttl_security_hops,
            "invalid TTL settings reached the session (validation should have refused them); \
             using {default}"
        );
        default
    })
}

/// The session `peer` is spawned with, and the capabilities it reconnects
/// with once it has been Established: for the static peers, `AddPeer`, and the replacement of a dead
/// session task (ADR-032), which must not differ.
pub(super) fn peer_session(
    peer: &config::PeerConfig,
    cfg: &SpawnConfig,
    history: SessionHistory,
    replay: Replay,
) -> (SessionConfig, Vec<Capability>) {
    let confed_member = effective_confederation_member(peer, cfg.confederation_id);
    let peer_type = config_peer_type(cfg.local_as, peer.remote_as, confed_member);
    let public_as = effective_session_as(cfg.local_as, cfg.confederation_id, peer_type);
    let SessionCapabilities { open, reconnect } = cfg.capabilities(
        effective_role(peer, cfg.local_as),
        public_as,
        history,
        replay,
    );
    let session_cfg = SessionConfig {
        ttl: session_ttl(peer, peer_type),
        close_drains: cfg.close_drains.clone(),
        local_as: cfg.local_as,
        public_as,
        local_bgp_id: cfg.local_bgp_id,
        hold_time: peer.hold_time.unwrap_or(cfg.hold_time),
        capabilities: open,
        required_capabilities: vec![],
        peer_as: Some(peer.remote_as),
        confederation_member: confed_member,
        peer_addr: SocketAddr::new(peer.address, peer.port),
        tcp_md5: session_tcp_md5(peer, cfg.md5_enforcement),
        connect_retry_time: peer.connect_retry(),
        idle_hold: peer.idle_hold_policy(),
        // RFC 9687 §6 RECOMMENDS enabling it without configuration.
        send_hold_time: SendHoldTime::RECOMMENDED,
    };
    (session_cfg, reconnect)
}

#[cfg(test)]
mod session_ttl_tests {
    use std::num::NonZeroU8;

    use ironbgp_session::transport::ttl::{GtsmHops, SessionTtl};
    use ironbgp_types::PeerType;

    use super::session_ttl;
    use crate::config::Config;

    fn peer(extra: &str) -> crate::config::PeerConfig {
        let text = format!(
            "[daemon]\nlocal_as = 65001\nbgp_id = \"192.0.2.1\"\n\
             [[peers]]\naddress = \"198.51.100.1\"\nremote_as = 64496\n{extra}\n"
        );
        toml::from_str::<Config>(&text).unwrap().peers.remove(0)
    }

    /// ADR-065: eBGP and confederation members default to a single hop, iBGP
    /// to the OS default; each key overrides that whatever the type.
    #[test]
    fn defaults_and_overrides() {
        let plain = peer("");
        assert_eq!(
            session_ttl(&plain, PeerType::External),
            SessionTtl::SINGLE_HOP
        );
        assert_eq!(
            session_ttl(&plain, PeerType::ConfedMember),
            SessionTtl::SINGLE_HOP
        );
        assert_eq!(
            session_ttl(&plain, PeerType::Internal),
            SessionTtl::OsDefault
        );
        assert_eq!(
            session_ttl(&peer("ebgp_multihop = 2"), PeerType::External),
            SessionTtl::Hops(NonZeroU8::new(2).unwrap())
        );
        assert_eq!(
            session_ttl(&peer("ttl_security_hops = 1"), PeerType::External),
            SessionTtl::Gtsm(GtsmHops::new(1).unwrap())
        );
        assert_eq!(
            session_ttl(&peer("ttl_security_hops = 2"), PeerType::Internal),
            SessionTtl::Gtsm(GtsmHops::new(2).unwrap())
        );
    }

    /// `peer_session`, which static peers, `AddPeer` and a replaced session
    /// task all use, gives the session this TTL.
    #[test]
    fn the_spawned_session_gets_it() {
        let spawn = super::SpawnConfig {
            close_drains: ironbgp_session::transport::CloseDrains::default(),
            local_as: 65001,
            local_bgp_id: std::net::Ipv4Addr::new(192, 0, 2, 1),
            hold_time: 90,
            graceful_restart_time: 0,
            first_open_restart: super::RestartState::NotRestarted,
            first_open_forwarding: super::ForwardingState::NotPreserved.into(),
            confederation_id: None,
            md5_enforcement: ironbgp_session::transport::tcp_md5::Md5Enforcement::Required,
        };
        let session = |extra: &str, remote_as: u32| {
            let mut p = peer(extra);
            p.remote_as = remote_as;
            super::peer_session(
                &p,
                &spawn,
                super::SessionHistory::NeverEstablished,
                super::Replay::NotCompletedBeforeSessions,
            )
            .0
            .ttl
        };
        assert_eq!(session("", 64496), SessionTtl::SINGLE_HOP);
        assert_eq!(session("", 65001), SessionTtl::OsDefault, "iBGP");
        assert_eq!(
            session("ebgp_multihop = 2", 64496),
            SessionTtl::Hops(NonZeroU8::new(2).unwrap())
        );
        assert_eq!(
            session("ttl_security_hops = 1", 64496),
            SessionTtl::Gtsm(GtsmHops::new(1).unwrap())
        );
    }

    /// Values validation refuses fall back to the type's default rather than
    /// to something weaker or stronger than configured.
    #[test]
    fn invalid_values_fall_back_to_the_default() {
        for extra in [
            "ebgp_multihop = 0",
            "ttl_security_hops = 0",
            "ttl_security_hops = 255",
            "ebgp_multihop = 2\nttl_security_hops = 1",
        ] {
            assert_eq!(
                session_ttl(&peer(extra), PeerType::External),
                SessionTtl::SINGLE_HOP,
                "{extra}"
            );
        }
    }
}

#[cfg(test)]
mod negotiates_ipv4_unicast_tests {
    use super::negotiates_ipv4_unicast;
    use ironbgp_session::message::Capability;
    use ironbgp_types::AfiSafi;

    /// Expectations from RFC 4760 §8, RFC 5492 §3 and RFC 4724 §3 (see the
    /// function's doc comment), and ADR-055 for an OPEN with no
    /// Multiprotocol capability.
    #[test]
    fn follows_the_multiprotocol_capabilities_the_peer_listed() {
        let mp = Capability::MultiProtocol;
        let cases: [(&str, Vec<Capability>, bool); 6] = [
            ("no capabilities at all: base BGP-4", vec![], true),
            (
                "capabilities, none Multiprotocol",
                vec![Capability::RouteRefresh, Capability::FourByteAsn(64496)],
                true,
            ),
            ("MP(1,1) only", vec![mp(AfiSafi::IPV4_UNICAST)], true),
            (
                "MP(2,1) and MP(1,1)",
                vec![mp(AfiSafi::IPV6_UNICAST), mp(AfiSafi::IPV4_UNICAST)],
                true,
            ),
            ("MP(2,1) only", vec![mp(AfiSafi::IPV6_UNICAST)], false),
            (
                "MP(1,2) only: IPv4 multicast is another family",
                vec![mp(AfiSafi::IPV4_MULTICAST)],
                false,
            ),
        ];
        for (case, caps, want) in cases {
            assert_eq!(negotiates_ipv4_unicast(&caps), want, "{case}");
        }
    }
}
