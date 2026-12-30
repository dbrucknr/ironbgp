use super::*;

// ── RPKI ROV (Phase 2) ───────────────────────────────────────────────────

#[test]
fn test_install_rpki_import_terms_adds_one_term_per_peer_v4_and_v6() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, _) = make_state(
        65001,
        &[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)],
    );
    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());

    state.install_rpki_import_terms(&rtr);

    for ip in [peer_a, peer_b] {
        assert_eq!(state.import_policies[&IpAddr::V4(ip)].len(), 1);
        assert_eq!(state.import_policies_v6[&IpAddr::V4(ip)].len(), 1);
    }
}

#[test]
fn test_rov_accepts_route_with_valid_roa() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    let rtr = ironbgp_rpki::for_testing(
        [(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 65002)],
        std::iter::empty(),
    );
    state.install_rpki_import_terms(&rtr);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    assert!(state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_some());
}

#[test]
fn test_rov_rejects_route_with_invalid_roa_wrong_origin_asn() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    // ROA authorizes AS 99999 for this prefix, not AS 65002 — the peer's
    // announcement will be Invalid.
    let rtr = ironbgp_rpki::for_testing(
        [(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999)],
        std::iter::empty(),
    );
    state.install_rpki_import_terms(&rtr);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    assert!(state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_none());
}

#[test]
fn test_rov_accepts_route_with_no_covering_roa() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    // Empty ROA table — every prefix is NotFound, which must be accepted
    // by default, not treated the same as Invalid.
    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
    state.install_rpki_import_terms(&rtr);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    assert!(state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_some());
}

#[test]
fn test_rov_not_installed_invalid_route_still_accepted() {
    // Regression guard: without calling install_rpki_import_terms (the
    // `reject_invalid = false` config path), ROV must have zero effect —
    // an Invalid route is accepted exactly as it would be in Phase 1.
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    assert!(state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_some());
}

#[test]
fn test_reevaluate_all_import_policies_closes_fail_open_window() {
    // Gap 3: a route accepted while the RTR cache was still empty (the
    // window before the first sync completes) must get correctly
    // rejected once the cache actually reflects it as Invalid, without
    // needing a session reset. reevaluate_all_import_policies is what
    // makes that happen.
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
    state.install_rpki_import_terms(&rtr);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    // Accepted now: the cache is empty, so this reads as NotFound.
    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );
    assert!(state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_some());

    // The cache now learns of a ROA that makes this exact route Invalid
    // (covers 10.0.0.0/8, but authorizes a different ASN).
    rtr.insert_roa_v4(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999);
    state.reevaluate_all_import_policies();

    assert!(
        state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_none(),
        "route must be rejected once the cache reflects it as Invalid"
    );
}

#[test]
fn test_reevaluate_all_import_policies_does_not_duplicate_terms() {
    // Regression guard: reevaluate_all_import_policies must never touch
    // the installed Policy itself (unlike set_import_default, which
    // replaces it) — calling it repeatedly must not grow the term list.
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
    state.install_rpki_import_terms(&rtr);

    let before = state.import_policies[&peer_ip].len();
    state.reevaluate_all_import_policies();
    state.reevaluate_all_import_policies();
    assert_eq!(state.import_policies[&peer_ip].len(), before);
    assert_eq!(state.import_policies_v6[&peer_ip].len(), before);
}

#[test]
fn test_on_route_update_propagates_to_other_established_peer() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut receivers) = make_state(
        65001,
        &[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)],
    );

    state.on_established(
        IpAddr::V4(peer_a),
        peer_a,
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    state.on_established(
        IpAddr::V4(peer_b),
        peer_b,
        PeerType::External,
        65003,
        90,
        &[],
        None,
    );
    drain_all(&mut receivers);

    state.on_route_update(
        IpAddr::V4(peer_a),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(peer_a),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );
    state.flush_pending();

    let msg = receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .expect("peer_b should receive UPDATE for the new route");
    assert_eq!(msg.announced, vec![nlri("10.0.0.0/8")]);
}

#[test]
fn test_on_route_update_withdraw_removes_route_from_rib() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, _) = make_state(65001, &[(peer_ip, 65002)]);
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );
    assert_eq!(state.rib.loc_rib.len(), 1);

    state.on_route_update(
        peer_ip,
        UpdateMessage {
            withdrawn: vec![nlri("10.0.0.0/8")],
            attributes: vec![],
            announced: vec![],
        },
    );
    assert_eq!(state.rib.loc_rib.len(), 0);
}

// ── RPKI ROV for peers added at runtime (issue #194) ─────────────────────
//
// RFC 6811 §3 leaves the use of the validation state to route policy, so
// `reject_invalid` is the operator's policy and must cover every session,
// however it was configured. RFC 6811 §4: when a mapping is added or deleted
// "the implementation MUST re-validate any affected prefixes and run the BGP
// decision process if needed."

const STARTUP_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
const RUNTIME_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));

/// How a peer reaches the daemon after startup.
#[derive(Debug, Clone, Copy)]
enum Arrival {
    /// `AddPeer` for an address that was never configured.
    Added,
    /// `RemovePeer` then `AddPeer` for a peer present at startup.
    ReAdded,
}

fn peer_config(address: IpAddr, remote_as: u32) -> config::PeerConfig {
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
        confederation_member: false,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: None,
    }
}

/// A daemon with one startup peer, with `rtr` wired in by the same
/// `install_rpki` that production startup calls.
async fn daemon_with_rpki(
    rtr: &ironbgp_rpki::RtrHandle,
    reject_invalid: bool,
) -> Arc<RwLock<DaemonState>> {
    let (state, _) = make_state(65001, &[(STARTUP_PEER, 65002)]);
    let state = Arc::new(RwLock::new(state));
    install_rpki(rtr.clone(), RovPolicy::import(reject_invalid), &state).await;
    state
}

/// Brings a peer in at runtime and returns its address, AS number and the
/// receiver that keeps its outbound channel open.
fn arrive(
    state: &mut DaemonState,
    arrival: Arrival,
) -> (IpAddr, u32, mpsc::Receiver<UpdateMessage>) {
    let (ip, asn) = match arrival {
        Arrival::Added => (RUNTIME_PEER, 65003),
        Arrival::ReAdded => {
            assert!(state.remove_peer(STARTUP_PEER));
            (STARTUP_PEER, 65002)
        }
    };
    let (tx, rx) = mpsc::channel(64);
    assert!(state.add_peer(&peer_config(ip, asn), tx));
    (ip, asn, rx)
}

/// Establishes `ip` and announces 10.0.0.0/8 and 2001:db8::/32 from `asn`.
fn establish_and_announce(state: &mut DaemonState, ip: IpAddr, asn: u32) {
    state.on_established(
        ip,
        must_v4(ip),
        PeerType::External,
        asn,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        None,
    );
    let path = AsPath::from_sequence(vec![Asn::new(asn)]);
    state.on_route_update(
        ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(path.clone()),
                PathAttribute::NextHop(must_v4(ip)),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );
    state.on_route_update(
        ip,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(path),
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6("2001:db8:ffff::1".parse().unwrap()),
                    prefixes: vec![Prefix::V6(nlri_v6("2001:db8::/32"))],
                }),
            ],
            announced: vec![],
        },
    );
}

/// Whether the announced prefixes are in the (IPv4, IPv6) Loc-RIB.
fn installed(state: &DaemonState) -> (bool, bool) {
    (
        state.rib.loc_rib.best(&nlri("10.0.0.0/8")).is_some(),
        state
            .rib
            .loc_rib_v6
            .best(&nlri_v6("2001:db8::/32"))
            .is_some(),
    )
}

/// ROAs naming AS 99999 for both announced prefixes, so any other origin AS
/// is Invalid (RFC 6811 §2: Covered, but not Matched).
fn invalidating_roas() -> ironbgp_rpki::RtrHandle {
    ironbgp_rpki::for_testing(
        [(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999)],
        [("2001:db8::".parse().unwrap(), 32, 32, 99999)],
    )
}

#[tokio::test]
async fn runtime_peer_rejects_invalid_routes() {
    for arrival in [Arrival::Added, Arrival::ReAdded] {
        let state = daemon_with_rpki(&invalidating_roas(), true).await;
        let mut state = state.write().await;
        let (ip, asn, _rx) = arrive(&mut state, arrival);

        establish_and_announce(&mut state, ip, asn);

        assert_eq!(
            installed(&state),
            (false, false),
            "{arrival:?}: Invalid routes must be rejected in both families"
        );
    }
}

#[tokio::test]
async fn runtime_peer_routes_are_revalidated_on_a_later_roa_change() {
    for arrival in [Arrival::Added, Arrival::ReAdded] {
        let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
        let state = daemon_with_rpki(&rtr, true).await;
        let _rx = {
            let mut guard = state.write().await;
            let (ip, asn, rx) = arrive(&mut guard, arrival);
            establish_and_announce(&mut guard, ip, asn);
            assert_eq!(
                installed(&guard),
                (true, true),
                "{arrival:?}: NotFound routes are accepted"
            );
            rx
        };

        rtr.insert_roa_v4(Ipv4Addr::new(10, 0, 0, 0), 8, 8, 99999);
        rtr.insert_roa_v6("2001:db8::".parse().unwrap(), 32, 32, 99999);

        // Only the task `install_rpki` spawned reacts to the change.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while installed(&*state.read().await) != (false, false) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{arrival:?}: routes still installed after the ROA change"));
    }
}

#[tokio::test]
async fn runtime_peer_has_no_rov_term_when_reject_invalid_is_false() {
    for arrival in [Arrival::Added, Arrival::ReAdded] {
        let state = daemon_with_rpki(&invalidating_roas(), false).await;
        let mut state = state.write().await;
        let (ip, asn, _rx) = arrive(&mut state, arrival);
        assert_eq!(state.import_policies[&ip].len(), 0, "{arrival:?}");
        assert_eq!(state.import_policies_v6[&ip].len(), 0, "{arrival:?}");

        establish_and_announce(&mut state, ip, asn);

        // RFC 6811 §2: a route MUST NOT be excluded for its validation state
        // "unless explicitly configured to do so".
        assert_eq!(installed(&state), (true, true), "{arrival:?}");
    }
}

/// Every term a startup peer gets, a runtime peer with the same configuration
/// gets too: RFC 9234 ingress terms and the RFC 6811 reject term, on eBGP and
/// iBGP sessions.
#[tokio::test]
async fn runtime_and_startup_peers_get_the_same_import_terms() {
    let ebgp_with_role = config::PeerConfig {
        role: Some(config::PeerRole::Customer),
        ..peer_config(STARTUP_PEER, 65002)
    };
    let ibgp = peer_config(STARTUP_PEER, 65001);
    let rtr = invalidating_roas();

    for startup_config in [ebgp_with_role, ibgp] {
        let runtime_config = config::PeerConfig {
            address: RUNTIME_PEER,
            ..startup_config.clone()
        };
        let (tx, _startup_rx) = mpsc::channel(64);
        let state = DaemonState::new(
            65001,
            Ipv4Addr::new(10, 0, 0, 1),
            None,
            None,
            None,
            std::slice::from_ref(&startup_config),
            HashMap::from([(STARTUP_PEER, tx)]),
            vec![],
        );
        let state = Arc::new(RwLock::new(state));
        install_rpki(rtr.clone(), RovPolicy::import(true), &state).await;
        let mut state = state.write().await;
        let (tx, _runtime_rx) = mpsc::channel(64);
        assert!(state.add_peer(&runtime_config, tx));

        let remote_as = startup_config.remote_as;
        assert_eq!(
            state.import_policies[&RUNTIME_PEER].len(),
            state.import_policies[&STARTUP_PEER].len(),
            "IPv4 terms for a peer in AS {remote_as}"
        );
        assert_eq!(
            state.import_policies_v6[&RUNTIME_PEER].len(),
            state.import_policies_v6[&STARTUP_PEER].len(),
            "IPv6 terms for a peer in AS {remote_as}"
        );
    }
}

// ── The operator's setting decides (issue #550) ──────────────────────────
//
// RFC 8481 §5 (updating RFC 6811): "Once routes are evaluated and have their
// state set, the operator should be in complete control of any policy
// applied based on the evaluation state. Absent specific operator
// configuration, policy MUST NOT be applied." Configuring a cache is not
// choosing a policy, so `[daemon.rpki]` without `reject_invalid` is refused,
// and the value written decides, at startup and for a peer added later.
//
// RFC 7999 §3.3: "An operator MUST ensure that origin validation techniques
// [...] do not inadvertently block legitimate announcements carrying the
// BLACKHOLE community." That holds whatever the setting.

const OP_LOCAL_AS: u32 = 64496;
const OP_STARTUP: (IpAddr, u32) = (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)), 64497);
const OP_RUNTIME: (IpAddr, u32) = (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3)), 64498);
/// The only AS the ROAs authorize; neither peer is it.
const OP_ROA_AS: u32 = 64511;
/// What one peer announces, in (IPv4, IPv6) pairs. Each peer has its own
/// prefixes, so that one peer's route in the Loc-RIB cannot stand in for the
/// other's.
#[derive(Clone, Copy)]
struct Announced {
    /// Covered by a ROA for another AS: RFC 6811 §2 Invalid.
    invalid: (&'static str, &'static str),
    /// Covered by no ROA: NotFound, accepted under either setting.
    not_found: (&'static str, &'static str),
    /// Inside the authorized BLACKHOLE scope and longer than the ROA's
    /// maxLength: Invalid as unicast, a legitimate blackhole request when
    /// tagged.
    blackhole: (&'static str, &'static str),
}

const OP_ANNOUNCED: [Announced; 2] = [
    Announced {
        invalid: ("198.51.100.0/25", "2001:db8:100:1::/64"),
        not_found: ("203.0.113.0/25", "2001:db8:200:1::/64"),
        blackhole: ("198.51.100.77/32", "2001:db8:100::77/128"),
    },
    Announced {
        invalid: ("198.51.100.128/25", "2001:db8:100:2::/64"),
        not_found: ("203.0.113.128/25", "2001:db8:200:2::/64"),
        blackhole: ("198.51.100.200/32", "2001:db8:100::78/128"),
    },
];

/// A daemon configuration as an operator writes it, with `rpki_lines` in its
/// `[daemon.rpki]` table and one peer, which may send BLACKHOLE requests for
/// the ROAs' prefixes.
fn operator_file(rpki_lines: &str) -> String {
    format!(
        "[daemon]\nlocal_as = {OP_LOCAL_AS}\nbgp_id = \"192.0.2.1\"\n\
         \n[daemon.rpki]\nhost = \"192.0.2.10\"\n{rpki_lines}\n{}",
        operator_peer(OP_STARTUP)
    )
}

fn operator_peer((address, remote_as): (IpAddr, u32)) -> String {
    format!(
        "\n[[peers]]\naddress = \"{address}\"\nremote_as = {remote_as}\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n\
         blackhole_authorized_prefixes = [\"198.51.100.0/24\", \"2001:db8:100::/48\"]\n"
    )
}

/// The file read as startup reads it (`preflight`), or the error startup
/// would print.
fn read_operator_file(text: &str) -> Result<config::Config, String> {
    toml::from_str(text).map_err(|e| config::describe_toml_error(&e, Some(text)))
}

/// ROAs for AS 64511 at each Invalid prefix, `maxLength` = its length.
fn operator_roas() -> ironbgp_rpki::RtrHandle {
    ironbgp_rpki::for_testing(
        [(Ipv4Addr::new(198, 51, 100, 0), 24, 24, OP_ROA_AS)],
        [("2001:db8:100::".parse().unwrap(), 48, 48, OP_ROA_AS)],
    )
}

fn op_update_v4(ip: IpAddr, asn: u32, prefix: &str, tags: &[Community]) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn)])),
        PathAttribute::NextHop(must_v4(ip)),
    ];
    if !tags.is_empty() {
        attributes.push(PathAttribute::Communities(tags.to_vec()));
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![nlri(prefix)],
    }
}

fn op_update_v6(asn: u32, prefix: &str, tags: &[Community]) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(asn)])),
        PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6("2001:db8:ffff::1".parse().unwrap()),
            prefixes: vec![Prefix::V6(nlri_v6(prefix))],
        }),
    ];
    if !tags.is_empty() {
        attributes.push(PathAttribute::Communities(tags.to_vec()));
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![],
    }
}

/// What one peer's announcements came to.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    /// The Invalid prefixes are in the (IPv4, IPv6) Loc-RIB.
    invalid_installed: (bool, bool),
    /// The NotFound prefixes are in the (IPv4, IPv6) Loc-RIB.
    not_found_installed: (bool, bool),
    /// The BLACKHOLE host routes were given null routes (IPv4, IPv6).
    blackholed: (bool, bool),
}

/// Establishes `(ip, asn)` and announces `what`, the BLACKHOLE host routes
/// tagged.
fn announce_all(
    state: &mut DaemonState,
    (ip, asn): (IpAddr, u32),
    what: Announced,
    fib: &RecordingFib,
) -> Outcome {
    state.on_established(
        ip,
        must_v4(ip),
        PeerType::External,
        asn,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ],
        None,
    );
    for prefix in [what.invalid.0, what.not_found.0] {
        state.on_route_update(ip, op_update_v4(ip, asn, prefix, &[]));
    }
    for prefix in [what.invalid.1, what.not_found.1] {
        state.on_route_update(ip, op_update_v6(asn, prefix, &[]));
    }
    let (host_v4, host_v6) = what.blackhole;
    let bh = [Community::BLACKHOLE];
    state.on_route_update(ip, op_update_v4(ip, asn, host_v4, &bh));
    state.on_route_update(ip, op_update_v6(asn, host_v6, &bh));

    let v4 = |p: &str| state.rib.loc_rib.best(&nlri(p)).is_some();
    let v6 = |p: &str| state.rib.loc_rib_v6.best(&nlri_v6(p)).is_some();
    Outcome {
        invalid_installed: (v4(what.invalid.0), v6(what.invalid.1)),
        not_found_installed: (v4(what.not_found.0), v6(what.not_found.1)),
        blackholed: (
            fib.blackhole_v4
                .lock()
                .unwrap()
                .contains(&(nlri(host_v4), true)),
            fib.blackhole_v6
                .lock()
                .unwrap()
                .contains(&(nlri_v6(host_v6), true)),
        ),
    }
}

/// A `[daemon.rpki]` table that does not say what to do with Invalid routes
/// is refused when the file is read, and the error names the setting, both
/// values and the clause, at the table's line.
#[test]
fn a_cache_without_reject_invalid_is_refused_with_what_to_set_and_why() {
    let text = operator_file("");
    let shown = read_operator_file(&text).err().expect(
        "RFC 8481 §5: a [daemon.rpki] table without reject_invalid must be refused, \
         not given a policy the operator did not choose",
    );
    for needed in [
        "[daemon.rpki] needs `reject_invalid`",
        "true to reject routes whose RPKI validation state is Invalid",
        "false to validate and report without filtering",
        "RFC 8481 §5",
        "Absent specific operator configuration, policy MUST NOT be applied",
    ] {
        assert!(shown.contains(needed), "missing {needed:?} in: {shown}");
    }
    let table_line = text.lines().position(|l| l == "[daemon.rpki]").unwrap() + 1;
    assert!(
        shown.ends_with(&format!("(line {table_line})")),
        "the error should point at the [daemon.rpki] table: {shown}"
    );

    // A value of the wrong type is still refused, not read as missing.
    assert!(read_operator_file(&operator_file("reject_invalid = \"yes\"")).is_err());
}

/// The written value decides, at startup and for a peer added at run time,
/// in both families: `false` filters nothing, `true` rejects exactly the
/// Invalid routes. Under either value NotFound routes are accepted and an
/// authorized BLACKHOLE request is honored though its route is Invalid.
///
/// Startup is `build_daemon` with the parsed file and `attach_rpki`, the
/// functions `run_until` calls; the runtime peer arrives through `add_peer`,
/// the `AddPeer` path.
#[tokio::test]
async fn the_written_reject_invalid_decides_at_startup_and_for_added_peers() {
    for reject_invalid in [false, true] {
        let cfg = read_operator_file(&operator_file(&format!(
            "reject_invalid = {reject_invalid}"
        )))
        .expect("an explicit setting is accepted");
        let rpki_cfg = cfg.daemon.rpki.clone().expect("[daemon.rpki]");
        assert_eq!(rpki_cfg.reject_invalid, reject_invalid);

        let (spawn_fn, _sessions) = super::run_with::make_mock_spawn();
        let (state, ..) = build_daemon(&cfg, spawn_fn).await;
        let fib = with_recording_fib(&mut *state.write().await);
        let health = crate::supervision::health::Health::new();
        let mut supervisor = crate::supervision::Supervisor::new(health.clone());
        let client = tokio::spawn(std::future::pending::<()>());
        crate::daemon::bootstrap::attach_rpki(
            operator_roas(),
            client,
            &rpki_cfg,
            crate::supervision::health::Need::Optional,
            &state,
            &health,
            &mut supervisor,
        )
        .await;

        let mut guard = state.write().await;
        let runtime: config::PeerConfig = toml::from_str::<config::Config>(&format!(
            "[daemon]\nlocal_as = {OP_LOCAL_AS}\nbgp_id = \"192.0.2.1\"\n{}",
            operator_peer(OP_RUNTIME)
        ))
        .unwrap()
        .peers
        .remove(0);
        let (tx, _runtime_rx) = mpsc::channel(64);
        assert!(guard.add_peer(&runtime, tx), "AddPeer refused");

        let expected = Outcome {
            invalid_installed: (!reject_invalid, !reject_invalid),
            not_found_installed: (true, true),
            blackholed: (true, true),
        };
        for ((name, peer), what) in [("startup", OP_STARTUP), ("AddPeer", OP_RUNTIME)]
            .into_iter()
            .zip(OP_ANNOUNCED)
        {
            assert_eq!(
                announce_all(&mut guard, peer, what, &fib),
                expected,
                "{name} peer, reject_invalid = {reject_invalid}"
            );
        }
    }
}

// ── RTR answer size (ADR-077) ────────────────────────────────────────────

fn gauge_value(snap: &MetricsSnapshot, name: &str) -> Option<f64> {
    match snap.get(&(name.to_string(), vec![])) {
        Some(DebugValue::Gauge(v)) => Some(v.into_inner()),
        _ => None,
    }
}

/// The answer-size gauges carry the RTR client's status: a cache built from
/// three ROAs counts as one answer of 3, under the default bound of
/// 2 000 000 (ADR-077).
#[test]
fn rpki_answer_size_gauges_follow_the_client_status() {
    let (mut state, _) = make_state(65001, &[]);
    state.rpki = Some(ironbgp_rpki::for_testing(
        [
            (Ipv4Addr::new(192, 0, 2, 0), 24, 24, 64496),
            (Ipv4Addr::new(198, 51, 100, 0), 24, 24, 64496),
            (Ipv4Addr::new(203, 0, 113, 0), 24, 24, 64496),
        ],
        std::iter::empty(),
    ));
    let snap = capture(|| state.publish_rpki_answer_records());
    assert_eq!(
        gauge_value(&snap, "ironbgpd_rpki_answer_records"),
        Some(3.0)
    );
    assert_eq!(
        gauge_value(&snap, "ironbgpd_rpki_answer_records_limit"),
        Some(2_000_000.0)
    );
}

/// Without `[daemon.rpki]` there is no series: a 0 would read as a cache
/// with room to spare.
#[test]
fn rpki_answer_size_gauges_are_absent_without_rpki() {
    let (state, _) = make_state(65001, &[]);
    let snap = capture(|| state.publish_rpki_answer_records());
    assert_eq!(gauge_value(&snap, "ironbgpd_rpki_answer_records"), None);
    assert_eq!(
        gauge_value(&snap, "ironbgpd_rpki_answer_records_limit"),
        None
    );
}
