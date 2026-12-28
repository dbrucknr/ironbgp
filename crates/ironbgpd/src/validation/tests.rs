//! Each test states the clause that makes its input right or wrong. The
//! expectations come from the RFC text, not from what the rules return.

use super::*;
use crate::config::Config;

/// With the limits whose absence is itself a warning (ADR-093).
const BASE: &str = "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
                    max_originated_routes_v4 = 1000\nmax_originated_routes_v6 = 1000\n";

/// A configuration from `[daemon]` extras and `[[peers]]` bodies. Each peer
/// gets `address` and `remote_as` unless it sets them.
fn config(daemon: &str, peers: &[&str]) -> Config {
    let mut text = format!("{BASE}{daemon}\n");
    for body in peers {
        text.push_str("[[peers]]\n");
        if !body.contains("address") {
            text.push_str("address = \"192.0.2.1\"\n");
        }
        if !body.contains("remote_as") {
            text.push_str("remote_as = 65002\n");
        }
        text.push_str(body);
        text.push('\n');
    }
    toml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

fn errors(daemon: &str, peers: &[&str]) -> Vec<String> {
    config(daemon, peers).validate().error_lines()
}

fn warnings(daemon: &str, peers: &[&str]) -> Vec<String> {
    config(daemon, peers).validate().warning_lines()
}

fn mentions(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|l| l.contains(needle))
}

#[track_caller]
fn assert_one_error(daemon: &str, peers: &[&str], needle: &str) {
    let found = errors(daemon, peers);
    assert!(
        found.len() == 1 && found[0].contains(needle),
        "expected exactly one error containing {needle:?}, got {found:?}"
    );
}

#[test]
fn a_plain_configuration_has_nothing_to_report() {
    let report = config("", &["", "address = \"2001:db8::1\"\nremote_as = 65001"]).validate();
    assert_eq!(report.issues().count(), 0, "{report}");
}

/// The point of the module: one run names every problem.
#[test]
fn every_problem_is_reported_together() {
    let mut cfg = config(
        "hold_time = 2\nconfederation_id = 23456",
        &[
            "role = \"customer\"\nremote_as = 65001",
            "address = \"192.0.2.2\"\nremote_as = 23456\nport = 0",
            "address = \"192.0.2.2\"",
        ],
    );
    cfg.daemon.bgp_id = std::net::Ipv4Addr::UNSPECIFIED;
    let report = cfg.validate();
    let found = report.error_lines();
    for needle in [
        "[daemon] hold_time",
        "[daemon] confederation_id",
        "[daemon] bgp_id",
        "192.0.2.1 role",
        "192.0.2.2 remote_as",
        "192.0.2.2 port",
        "192.0.2.2 address: defined more than once",
    ] {
        assert!(
            mentions(&found, needle),
            "{needle:?} missing from {found:?}"
        );
    }
    assert!(!report.is_valid());
}

// ── AS numbers ──────────────────────────────────────────────────────────────

/// RFC 7607 §2 (AS 0) and RFC 6793 §3 (AS_TRANS) are refused for the local
/// AS and for a peer's, by the same rule.
#[test]
fn as_zero_and_as_trans_identify_no_speaker() {
    let mut cfg = config("", &[""]);
    cfg.daemon.local_as = 0;
    cfg.peers[0].remote_as = 0;
    let found = cfg.validate().error_lines();
    assert!(
        mentions(&found, "[daemon] local_as: AS 0 is reserved"),
        "{found:?}"
    );
    assert!(mentions(&found, "remote_as: AS 0 is reserved"), "{found:?}");

    assert_one_error(
        "",
        &["remote_as = 23456"],
        "remote_as: AS 23456 is AS_TRANS",
    );
    let mut cfg = config("", &[]);
    cfg.daemon.local_as = 23456;
    assert!(mentions(
        &cfg.validate().error_lines(),
        "[daemon] local_as: AS 23456"
    ));
}

/// RFC 7300 §5: Last ASNs "SHOULD NOT" be treated "as any type of protocol
/// error", but a warning is allowed when one is the local AS.
#[test]
fn a_last_asn_is_a_warning_for_the_local_as_and_nothing_for_a_peer() {
    for last in [65535_u32, 4_294_967_295] {
        let mut cfg = config("", &[&format!("remote_as = {last}")]);
        assert!(cfg.validate().is_valid(), "peer AS {last}");
        assert_eq!(cfg.validate().warning_count(), 0, "peer AS {last}");
        cfg.daemon.local_as = last;
        let report = cfg.validate();
        assert!(report.is_valid(), "local AS {last}");
        assert!(
            mentions(&report.warning_lines(), "Last ASN"),
            "local AS {last}"
        );
    }
}

/// RFC 6996 private-use and RFC 5398 documentation numbers are ordinary.
#[test]
fn private_and_documentation_as_numbers_are_accepted() {
    for asn in [64496_u32, 64512, 65534, 65536, 4_200_000_000] {
        let report = config("", &[&format!("remote_as = {asn}")]).validate();
        assert_eq!(report.issues().count(), 0, "AS {asn}: {report}");
    }
}

// ── BGP Identifier ───────────────────────────────────────────────────────────

/// RFC 6286 §2.1: "The BGP Identifier is a 4-octet, unsigned, non-zero
/// integer", relaxing RFC 4271 §4.2's "set ... to an IP address that is
/// assigned to that BGP speaker". Non-zero is the only requirement, so a
/// loopback or other non-host value is acceptable.
#[test]
fn only_a_zero_bgp_identifier_is_invalid() {
    let toml = |id: &str| format!("[daemon]\nlocal_as = 65001\nbgp_id = \"{id}\"\n");
    // Zero is a well-formed identifier that breaks a rule: it parses, and the
    // rule refuses it, so that it is reported with every other problem.
    let zero: Config = toml::from_str(&toml("0.0.0.0")).unwrap();
    let errors = zero.validate().error_lines();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(mentions(&errors, "[daemon] bgp_id"), "{errors:?}");
    for id in ["127.0.0.2", "0.0.0.1", "239.1.1.1", "255.255.255.255"] {
        let cfg: Config = toml::from_str(&toml(id)).unwrap();
        assert!(cfg.validate().is_valid(), "{id}");
    }
    // Only a value that is not an IPv4 address at all stops the parse.
    for not_an_id in ["0", "10.0.0", "::1"] {
        assert!(
            toml::from_str::<Config>(&toml(not_an_id)).is_err(),
            "{not_an_id}"
        );
    }
}

// ── timers ───────────────────────────────────────────────────────────────────

/// RFC 4271 §4.2: "The Hold Time MUST be either zero or at least three
/// seconds." Same rule for the daemon default and a peer's own.
#[test]
fn hold_time_is_zero_or_at_least_three_everywhere() {
    for ok in [0, 3, 90] {
        assert!(
            errors(
                &format!("hold_time = {ok}"),
                &[&format!("hold_time = {ok}")]
            )
            .is_empty()
        );
    }
    for bad in [1, 2] {
        assert_one_error(&format!("hold_time = {bad}"), &[], "[daemon] hold_time");
        assert_one_error("", &[&format!("hold_time = {bad}")], "192.0.2.1 hold_time");
    }
}

/// RFC 4271 §8.2.2: the ConnectRetryTimer value "SHOULD be sufficiently
/// large to allow TCP initialization". The session raises 0 to one second, so
/// the configured value would not be the one in force.
#[test]
fn connect_retry_time_of_zero_is_refused() {
    assert_one_error("", &["connect_retry_time = 0"], "connect_retry_time");
    assert!(errors("", &["connect_retry_time = 1"]).is_empty());
}

/// RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer: 0 (off) to 600 s,
/// the range FRR accepts (ADR-091); more is refused.
#[test]
fn advertisement_interval_over_600_seconds_is_refused() {
    for ok in [0, 1, 30, 600] {
        assert!(
            errors("", &[&format!("advertisement_interval = {ok}")]).is_empty(),
            "{ok}"
        );
    }
    assert_one_error(
        "",
        &["advertisement_interval = 601"],
        "advertisement_interval",
    );
    assert_one_error(
        "",
        &["advertisement_interval = 30000"],
        "advertisement_interval",
    );
}

/// RFC 4271 §8.1.1 `IdleHoldTime`: a zero hold would be raised to the
/// session's floor, so it is refused, as is a maximum below the initial wait.
#[test]
fn idle_hold_times_of_zero_or_inverted_are_refused() {
    assert_one_error("", &["idle_hold_time = 0"], "idle_hold_time");
    assert_one_error("", &["max_idle_hold_time = 0"], "max_idle_hold_time");
    assert_one_error(
        "",
        &["idle_hold_time = 30\nmax_idle_hold_time = 10"],
        "max_idle_hold_time",
    );
    assert!(errors("", &["idle_hold_time = 5\nmax_idle_hold_time = 5"]).is_empty());
}

/// RFC 4724 §4.2: "If the session does not get re-established within the
/// "Restart Time" that the peer advertised previously, the Receiving Speaker
/// MUST delete all the stale routes". The first restart must come before it.
#[test]
fn rfc4724_4_2_idle_hold_must_be_under_the_restart_time() {
    const GR: &str = "graceful_restart_time = 120\nrestart_marker = \"/var/lib/ironbgpd/m\"";
    assert_one_error(GR, &["idle_hold_time = 120"], "idle_hold_time");
    assert!(errors(GR, &["idle_hold_time = 119"]).is_empty());
    assert!(errors(GR, &[""]).is_empty(), "the default");
    assert!(
        errors("", &["idle_hold_time = 600"]).is_empty(),
        "no Restart Time, nothing kept to lose"
    );
}

/// RFC 4724 §3: Restart Time is 12 bits. The value is clamped, as it always
/// has been, so this is a warning.
#[test]
fn a_restart_time_that_does_not_fit_twelve_bits_is_a_warning() {
    assert!(warnings("graceful_restart_time = 4095", &[]).is_empty());
    let found = warnings("graceful_restart_time = 4096", &[]);
    assert!(mentions(&found, "12-bit"), "{found:?}");
}

#[test]
fn timers_that_defeat_each_other_are_warnings() {
    // `restarting` is documented as ignored without a Restart Time.
    assert!(mentions(&warnings("restarting = true", &[]), "restarting"));
    assert!(warnings("restarting = true\ngraceful_restart_time = 120", &[]).is_empty());
    // PERSISTENCE.md: the hold must be well under the Restart Time (RFC 4724
    // §4.2 is how long peers keep the routes).
    let found = warnings("graceful_restart_time = 60\nreplay_timeout = 60", &[]);
    assert!(mentions(&found, "replay_timeout"), "{found:?}");
    assert!(warnings("graceful_restart_time = 300\nreplay_timeout = 60", &[]).is_empty());
    assert!(warnings("replay_timeout = 60", &[]).is_empty());
}

/// RFC 4724 §3: the Restart Time field is 12 bits, so a configured 5000 is
/// advertised as 4095, and 4095 seconds is all peers wait. A replay_timeout of
/// 4500 outlasts that, though it is below the configured value.
#[test]
fn the_replay_hold_is_compared_with_the_advertised_restart_time() {
    let found = warnings("graceful_restart_time = 5000\nreplay_timeout = 4500", &[]);
    assert!(mentions(&found, "replay_timeout"), "{found:?}");
    assert!(mentions(&found, "(4095)"), "{found:?}");
    let found = warnings("graceful_restart_time = 5000\nreplay_timeout = 4000", &[]);
    assert!(!mentions(&found, "replay_timeout"), "{found:?}");
}

// ── Graceful Restart settings that lose routes ───────────────────────────────

/// The set-up page's configuration (docs/src/deploy/graceful-restart.md), as
/// `[daemon]` lines and one peer, so that each test can break one setting.
const GR_DAEMON: &str = "fib_install = false\n\
                         graceful_restart_time = 120\n\
                         restart_marker = \"/var/lib/ironbgpd/restart-marker\"\n\
                         shutdown_mode = \"retain\"\n\
                         replay_timeout = 60\n\
                         forwarding_state_after_crash = \"replay\"";
const GR_PEER: &str = "export_default = \"accept\"\nconnect_retry_time = 5";

/// `text` with `old`, which must be there once, replaced.
#[track_caller]
fn with(text: &str, old: &str, new: &str) -> String {
    assert_eq!(text.matches(old).count(), 1, "{old:?} in {text}");
    text.replace(old, new)
}

/// Asserts that the configuration is accepted with exactly one warning, about
/// `subject`, whose text has each of `needles`.
#[track_caller]
fn assert_one_warning(daemon: &str, peers: &[&str], subject: &str, needles: &[&str]) {
    let report = config(daemon, peers).validate();
    assert!(report.is_valid(), "{report}");
    let found = report.warning_lines();
    assert!(
        found.len() == 1
            && found[0].starts_with(&format!("{subject}: "))
            && found[0].ends_with("docs/src/deploy/graceful-restart.md")
            && needles.iter().all(|n| found[0].contains(n)),
        "expected one warning about {subject} with {needles:?}, got {found:#?}"
    );
}

#[track_caller]
fn assert_silent(daemon: &str, peers: &[&str]) {
    let report = config(daemon, peers).validate();
    assert_eq!(report.issues().count(), 0, "{report}");
}

#[test]
fn the_recommended_graceful_restart_configuration_has_nothing_to_report() {
    assert_silent(GR_DAEMON, &[GR_PEER]);
}

/// RFC 8538 §3.1 and RFC 4724 §4: the Hard Reset or the Cease of a `withdraw`
/// stop has the peer drop our routes, whatever the Restart Time.
#[test]
fn a_withdraw_stop_with_graceful_restart_is_a_warning() {
    // Without the Forwarding State setting, which `withdraw` makes an error.
    // A peer that accepts routes keeps the other rules out of the way.
    let daemon = with(GR_DAEMON, "forwarding_state_after_crash = \"replay\"", "");
    let peer = format!("{GR_PEER}\nimport_default = \"accept\"");
    assert_silent(&daemon, &[&peer]);
    for withdraw in ["", "shutdown_mode = \"withdraw\""] {
        let daemon = with(&daemon, "shutdown_mode = \"retain\"", withdraw);
        assert_one_warning(
            &daemon,
            &[&peer],
            "[daemon] shutdown_mode",
            &["every planned stop", "set shutdown_mode = \"retain\""],
        );
        // A host that forwards takes its routes away with it.
        assert_silent(&with(&daemon, "fib_install = false", ""), &[&peer]);
        // Nothing is kept at any stop without a Restart Time.
        assert_silent(&with(&daemon, "graceful_restart_time = 120", ""), &[&peer]);
    }
    // With it, the error says the same: not twice.
    let both = with(GR_DAEMON, "shutdown_mode = \"retain\"", "");
    assert_eq!(errors(&both, &[GR_PEER]).len(), 1);
    assert!(warnings(&both, &[GR_PEER]).is_empty());
}

/// RFC 4724 §4.2: "Once the session is re-established, if the "Forwarding
/// State" bit for a specific address family is not set in the newly received
/// Graceful Restart Capability, [...] the Receiving Speaker MUST immediately
/// remove all the stale routes from the peer".
#[test]
fn no_forwarding_state_setting_on_an_originating_speaker_is_a_warning() {
    let without = with(GR_DAEMON, "forwarding_state_after_crash = \"replay\"", "");
    assert_one_warning(
        &without,
        &[GR_PEER],
        "[daemon] forwarding_state_after_crash",
        &["as soon as the session returns", "set it to \"replay\""],
    );
    // The narrower setting is a choice, not an omission.
    assert_silent(
        &format!("{without}\nforwarding_state_after_restart = true"),
        &[GR_PEER],
    );
    // On any other speaker the settings may not be usable at all.
    for (daemon, peer) in NOT_ORIGINATING_ONLY {
        let daemon = with(&without, "fib_install = false", daemon);
        let peer = format!("connect_retry_time = 5\n{peer}");
        assert_silent(&daemon, &[&peer]);
    }
}

/// `fib_install` line and peer of speakers that do not only originate, each by
/// one difference: routes in the kernel; routes accepted, in one family or by
/// iBGP's default (RFC 8212 covers eBGP only); nothing sent.
const NOT_ORIGINATING_ONLY: &[(&str, &str)] = &[
    ("fib_install = true", "export_default = \"accept\""),
    (
        "fib_install = false",
        "export_default = \"accept\"\nimport_default = \"accept\"",
    ),
    (
        "fib_install = false",
        "export_default = \"accept\"\nimport_default_v6 = \"accept\"",
    ),
    ("fib_install = false", "remote_as = 65001"),
    ("fib_install = false", "import_default = \"reject\""),
];

/// RFC 4724 §4.2 keeps routes only of a peer that listed their family, and
/// with a Restart Time of 0 none is listed.
#[test]
fn no_graceful_restart_on_an_originating_speaker_is_a_warning() {
    const PEER: &str = "export_default = \"accept\"";
    for off in ["", "\ngraceful_restart_time = 0"] {
        assert_one_warning(
            &format!("fib_install = false{off}"),
            &[PEER],
            "[daemon] graceful_restart_time",
            &["drop every route we originate", "set it to 120 to 300"],
        );
    }
    for (daemon, peer) in NOT_ORIGINATING_ONLY {
        assert_silent(daemon, &[peer]);
    }
    assert_silent("fib_install = false", &[]);
    // One peer it learns from is enough.
    let learns = "address = \"192.0.2.9\"\nimport_default = \"accept\"";
    assert_silent("fib_install = false", &[PEER, learns]);
}

/// RFC 4724 §4.2: the peer deletes our routes one Restart Time after the loss.
/// The second dial is at the latest at `idle_hold_time` (1 s by default) plus
/// `connect_retry_time` (120 s by default, RFC 4271 §10, whose jitter only
/// shortens it), so by hand: 1 + 118 = 119 is inside 120, and 1 + 119 = 120 is not.
#[test]
fn a_connect_retry_time_that_outlasts_the_restart_time_is_a_warning() {
    const SUBJECT: &str = "[[peers]] 192.0.2.1 connect_retry_time";
    let retry = |line: &str| with(GR_PEER, "connect_retry_time = 5", line);
    assert_one_warning(
        GR_DAEMON,
        &[&retry("")],
        SUBJECT,
        &["is 120 (the default): ", "121 s after the loss", "(120 s, "],
    );
    assert_one_warning(
        GR_DAEMON,
        &[&retry("connect_retry_time = 119")],
        SUBJECT,
        &["is 119: ", "120 s after the loss"],
    );
    // No replay hold, so that only this rule can speak below the boundary.
    let no_hold = "graceful_restart_time = 120\nrestart_marker = \"/var/lib/ironbgpd/m\"";
    assert_silent(no_hold, &["connect_retry_time = 118"]);
    assert_one_warning(no_hold, &["connect_retry_time = 119"], SUBJECT, &[]);
    // `idle_hold_time` counts: 60 + 59 = 119, 60 + 60 = 120.
    assert_silent(no_hold, &["idle_hold_time = 60\nconnect_retry_time = 59"]);
    let late = "idle_hold_time = 60\nconnect_retry_time = 60";
    assert_one_warning(no_hold, &[late], SUBJECT, &["120 s after the loss"]);
    // 12 bits (RFC 4724 §3): 5000 is sent as 4095, and 1 + 4094 = 4095.
    let long = with(no_hold, "120", "5000");
    let found = warnings(&long, &["connect_retry_time = 4094"]);
    assert!(mentions(&found, "connect_retry_time: is 4094"), "{found:?}");
    let found = warnings(&long, &["connect_retry_time = 4093"]);
    assert!(!mentions(&found, "connect_retry_time"), "{found:?}");
    // Without a Restart Time there is nothing to outlast.
    assert_silent("", &[""]);
    // An idle hold too long by itself is an error, and the only finding.
    let report = config(no_hold, &["idle_hold_time = 120"]).validate();
    assert_eq!(report.issues().count(), 1, "{report}");
}

/// `AddPeer` runs the same rule on the peer alone.
#[test]
fn a_peer_added_at_runtime_gets_the_connect_retry_warning() {
    let config = config(GR_DAEMON, &["export_default = \"accept\""]);
    let report = validate_peer(&config.peers[0], &PeerContext::of(&config.daemon));
    assert!(report.is_valid());
    let found = report.warning_lines();
    assert!(
        found.len() == 1 && mentions(&found, "connect_retry_time"),
        "{found:?}"
    );
}

/// With a Restart Time of 120 s and a hold of 114 s, 6 s are left: a failed
/// dial that costs 5 s still fits. With 115 s, 5 s are left, and it does not.
#[test]
fn a_replay_timeout_that_leaves_no_time_to_reconnect_is_a_warning() {
    const SUBJECT: &str = "[daemon] replay_timeout";
    let hold = |s: u16| {
        with(
            GR_DAEMON,
            "replay_timeout = 60",
            &format!("replay_timeout = {s}"),
        )
    };
    assert_silent(&hold(114), &[GR_PEER]);
    assert_one_warning(
        &hold(115),
        &[GR_PEER],
        SUBJECT,
        &["leaves 5 s of the 120 s", "192.0.2.1 alone costs up to 5 s"],
    );
    assert_one_warning(&hold(119), &[GR_PEER], SUBJECT, &["leaves 1 s"]);
    // The slowest peer decides.
    let slow = "address = \"192.0.2.9\"\nconnect_retry_time = 60";
    assert_one_warning(
        &hold(60),
        &[GR_PEER, slow],
        SUBJECT,
        &["leaves 60 s", "192.0.2.9 alone costs up to 60 s"],
    );
    assert_silent(&hold(59), &[GR_PEER, slow]);

    // At the Restart Time the existing warning speaks, alone. (Without the
    // Forwarding State setting, for which it is an error.)
    let at = "graceful_restart_time = 120\nrestart_marker = \"/var/lib/ironbgpd/m\"\n\
              replay_timeout = 120";
    let found = warnings(at, &[GR_PEER]);
    assert!(
        found.len() == 1 && mentions(&found, "120 is not shorter than"),
        "{found:?}"
    );
    // A peer whose own retry is too long is the cause, and the only warning.
    let found = warnings(&hold(60), &["export_default = \"accept\""]);
    assert!(
        found.len() == 1 && mentions(&found, "connect_retry_time: is 120"),
        "{found:?}"
    );
}

// ── TCP MD5 ──────────────────────────────────────────────────────────────────

/// A key is accepted for a peer of either family, under either enforcement
/// policy. Whether this host's kernel can enforce it is not something the
/// configuration says: the session and the listener find out when they install
/// it (RFC 5925 §8).
#[test]
fn a_key_is_accepted_for_a_peer_of_either_family() {
    for policy in ["required", "best-effort"] {
        let daemon = format!("tcp_md5_enforcement = \"{policy}\"");
        for address in ["192.0.2.1", "2001:db8::1", "fe80::1"] {
            let peer = format!("address = \"{address}\"\nmd5_password = \"s3cret\"");
            let found = errors(&daemon, &[&peer]);
            assert!(found.is_empty(), "{policy}, {address}: {found:?}");
            let found = warnings(&daemon, &[&peer]);
            assert!(!mentions(&found, "MD5"), "{policy}, {address}: {found:?}");
        }
    }
}

// ── TTL: eBGP multihop and GTSM (ADR-065) ───────────────────────────────────

/// The valid range of each key is accepted, alone, on eBGP; GTSM also on
/// iBGP (RFC 5082 §2: "configured on a per-peer (group) basis").
#[test]
fn ttl_settings_in_range_are_accepted() {
    for body in [
        "ebgp_multihop = 1",
        "ebgp_multihop = 2",
        "ebgp_multihop = 255",
        "ttl_security_hops = 1",
        "ttl_security_hops = 254",
        "ttl_security_hops = 1\nremote_as = 65001",
    ] {
        let found = errors("", &[body]);
        if ironbgp_session::transport::ttl::MIN_TTL_SUPPORTED || !body.contains("ttl_security") {
            assert!(found.is_empty(), "{body}: {found:?}");
        }
    }
}

/// RFC 5082 §3: GTSM packets "MUST be set to 255", so a multihop TTL beside
/// it could never be used. Refused, not resolved by precedence.
#[test]
fn multihop_and_gtsm_together_are_refused() {
    let found = errors("", &["ebgp_multihop = 2\nttl_security_hops = 1"]);
    assert!(
        mentions(
            &found,
            "192.0.2.1 ttl_security_hops: cannot be combined with ebgp_multihop"
        ),
        "{found:?}"
    );
}

/// A TTL of 0 never leaves the host; GTSM needs TTL ≥ 256 − hops, which 0
/// hops cannot meet and 255 hops does not check.
#[test]
fn ttl_values_out_of_range_are_refused() {
    assert_one_error(
        "",
        &["ebgp_multihop = 0"],
        "ebgp_multihop: 0 is out of range",
    );
    for hops in [0, 255] {
        let found = errors("", &[&format!("ttl_security_hops = {hops}")]);
        assert!(
            mentions(
                &found,
                &format!("ttl_security_hops: {hops} is out of range")
            ),
            "{hops}: {found:?}"
        );
    }
}

/// `ebgp_multihop` on an iBGP session is a contradiction, most likely a typo
/// in `remote_as`.
#[test]
fn multihop_on_ibgp_is_refused() {
    assert_one_error(
        "",
        &["ebgp_multihop = 2\nremote_as = 65001"],
        "ebgp_multihop: is for eBGP sessions",
    );
}

/// An IP TTL is one octet (RFC 791 §3.1), so 256 cannot be sent. The error
/// names the key and the range, with the other problems.
#[test]
fn a_ttl_above_255_is_refused_by_name() {
    let found = errors(
        "",
        &[
            "ebgp_multihop = 256\nport = 0",
            "address = \"192.0.2.2\"\nttl_security_hops = 300",
        ],
    );
    assert!(
        mentions(
            &found,
            "192.0.2.1 ebgp_multihop: 256 is out of range: use 1 to 255"
        ),
        "{found:?}"
    );
    assert!(mentions(&found, "192.0.2.1 port"), "{found:?}");
    assert!(
        mentions(&found, "192.0.2.2 ttl_security_hops: 300 is out of range"),
        "{found:?}"
    );
}

/// GTSM on a build that cannot set a minimum TTL is refused: the session
/// would not drop what RFC 5082 §3 classes as Dangerous. Only reachable off
/// Linux; on Linux the same input is accepted.
#[test]
fn gtsm_is_refused_where_it_cannot_be_enforced() {
    let found = errors("", &["ttl_security_hops = 1"]);
    if ironbgp_session::transport::ttl::MIN_TTL_SUPPORTED {
        assert!(found.is_empty(), "{found:?}");
    } else {
        assert!(mentions(&found, "only supports on Linux"), "{found:?}");
    }
}

// ── role and peer type ──────────────────────────────────────────────────────

/// RFC 9234 §4: Roles are for eBGP sessions.
#[test]
fn a_role_on_an_ibgp_peer_conflicts() {
    assert_one_error("", &["role = \"peer\"\nremote_as = 65001"], "role");
    assert!(errors("", &["role = \"peer\"\nremote_as = 65002"]).is_empty());
}

/// RFC 4456 §4: reflection is among IBGP peers.
#[test]
fn a_route_reflector_client_must_be_internal() {
    assert_one_error(
        "",
        &["is_rr_client = true\nremote_as = 65002"],
        "is_rr_client",
    );
    assert!(errors("", &["is_rr_client = true\nremote_as = 65001"]).is_empty());
}

/// RFC 5065 §4: the Member-AS Number is used toward members, the
/// Confederation Identifier toward everyone else.
#[test]
fn confederation_settings_must_agree_with_each_other() {
    let member = "confederation_member = true";
    // No confederation to be a member of.
    assert_one_error("", &[member], "no [daemon] confederation_id");
    // Same Member-AS: not another member.
    assert_one_error(
        "confederation_id = 64500",
        &["confederation_member = true\nremote_as = 65001"],
        "same Member-AS",
    );
    // A peer that is not a member cannot carry the identifier we present.
    assert_one_error(
        "confederation_id = 64500",
        &["remote_as = 64500"],
        "equals this speaker's confederation_id",
    );
    // The valid shapes.
    assert!(errors("confederation_id = 64500", &[member]).is_empty());
    assert!(errors("confederation_id = 64500", &["remote_as = 65010"]).is_empty());
    assert!(
        errors(
            "confederation_id = 64500",
            &["remote_as = 64500\nconfederation_member = true"]
        )
        .is_empty()
    );
}

// ── addresses, ports, tables ────────────────────────────────────────────────

#[test]
fn a_peer_address_must_be_a_host_that_could_answer() {
    for address in ["0.0.0.0", "::", "224.0.0.5", "ff02::1", "255.255.255.255"] {
        assert_one_error("", &[&format!("address = \"{address}\"")], "address");
    }
    for address in ["127.0.0.1", "192.0.2.9", "fe80::1", "2001:db8::1"] {
        assert!(
            errors("", &[&format!("address = \"{address}\"")]).is_empty(),
            "{address}"
        );
    }
}

/// Issue #760. RFC 4291 §2.4: link-local unicast is `1111111010`, fe80::/10,
/// so febf:: is in it, and fe7f:: and fec0:: (site-local, which §2.5.7 has
/// treated as global) are not. A connection the peer opens works, so it is no
/// error. IPv4 link-local (169.254.0.0/16, RFC 3927 §2.1) can be dialled.
#[test]
fn a_link_local_ipv6_peer_is_warned_about_and_accepted() {
    for (address, link_local) in [
        ("fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff", false),
        ("fe80::", true),
        ("fe80::1", true),
        ("febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff", true),
        ("fec0::", false),
        ("2001:db8::1", false),
        ("::ffff:169.254.1.2", false),
        ("169.254.0.1", false),
        ("169.254.255.254", false),
    ] {
        let peer = format!("address = \"{address}\"");
        assert!(errors("", &[&peer]).is_empty(), "{address}");
        let found = warnings("", &[&peer]);
        assert_eq!(found.len(), usize::from(link_local), "{address}: {found:?}");
        assert_eq!(
            mentions(&found, "cannot be dialled"),
            link_local,
            "{address}: {found:?}"
        );
    }
}

#[test]
fn a_peer_address_may_appear_only_once() {
    let found = errors("", &["", "remote_as = 65003", "address = \"192.0.2.9\""]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("entries 1 and 2"), "{found:?}");
    // The same host written two ways is the same peer.
    let twice = [
        "address = \"2001:db8::1\"",
        "address = \"2001:0db8:0:0:0:0:0:1\"",
    ];
    assert_eq!(errors("", &twice).len(), 1);
}

#[test]
fn a_peer_port_is_dialled_so_it_cannot_be_zero() {
    assert_one_error("", &["port = 0"], "port");
    assert!(errors("", &["port = 1"]).is_empty());
    assert!(errors("", &["port = 65535"]).is_empty());
}

#[test]
fn two_listeners_cannot_share_a_port_where_their_addresses_overlap() {
    // The BGP listener takes every address.
    assert_one_error("bgp_port = 50051", &[], "also bgp_port's");
    // Metrics and health both default to 127.0.0.1: the same socket.
    assert_one_error(
        "metrics_port = 9180\nhealth_port = 9180",
        &[],
        "also metrics_port's",
    );
    // Different families do not collide.
    let v6 = "health_address = \"::1\"\nhealth_port = 9179\nmetrics_port = 9179";
    assert!(errors(v6, &[]).is_empty());
    // Distinct ports are fine.
    assert!(errors("metrics_port = 9179\nhealth_port = 9180", &[]).is_empty());
}

/// The metrics listener is modelled at `metrics_address`, where startup binds
/// it (`DaemonConfig::metrics_endpoint`), not at a fixed wildcard.
#[test]
fn the_metrics_listener_is_checked_at_its_configured_address() {
    let same_port = "metrics_port = 19179\nhealth_port = 19179\n";
    // Both ask for [::1]:19179, the same socket.
    assert_one_error(
        &format!("{same_port}metrics_address = \"::1\"\nhealth_address = \"::1\""),
        &[],
        "also metrics_port's",
    );
    // [::1] and 127.0.0.1 are distinct loopback endpoints in different families.
    assert!(
        errors(
            &format!("{same_port}metrics_address = \"::1\"\nhealth_address = \"127.0.0.1\""),
            &[]
        )
        .is_empty()
    );
    // A wildcard metrics address covers the loopback health address of its family.
    assert_one_error(
        &format!("{same_port}metrics_address = \"0.0.0.0\""),
        &[],
        "also metrics_port's",
    );
    // A specific non-loopback address is distinct from the loopback health address.
    assert!(errors(&format!("{same_port}metrics_address = \"192.0.2.10\""), &[]).is_empty());
}

/// #363: a listener at `::` takes its port on IPv4 too unless the socket is
/// IPv6-only, so it clashes with one at an IPv4 address.
#[test]
fn an_ipv6_wildcard_listener_clashes_with_ipv4_ones_where_sockets_are_dual_stack() {
    let same_port = "metrics_port = 19179\nhealth_port = 19179\n";
    let found = |addresses: &str, dual_stack| {
        let config = config(&format!("{same_port}{addresses}"), &[]);
        let mut report = Report::default();
        listeners::check_where(&config.daemon, dual_stack, &mut report);
        report.error_lines()
    };
    for (metrics, health) in [
        ("::", "127.0.0.1"),
        ("::", "0.0.0.0"),
        ("127.0.0.1", "::"),
        ("0.0.0.0", "::"),
    ] {
        let addresses = format!("metrics_address = \"{metrics}\"\nhealth_address = \"{health}\"");
        let errors = found(&addresses, true);
        assert_eq!(errors.len(), 1, "{addresses}: {errors:?}");
        assert!(errors[0].contains("also metrics_port's"), "{errors:?}");
        assert!(errors[0].contains("bindv6only"), "{errors:?}");
        assert!(found(&addresses, false).is_empty(), "{addresses}");
    }
    // A clash within one family is not put down to the socket option.
    let v6 = found("metrics_address = \"::\"\nhealth_address = \"::1\"", true);
    assert_eq!(v6.len(), 1, "{v6:?}");
    assert!(!v6[0].contains("bindv6only"), "{v6:?}");
}

#[test]
fn port_zero_is_allowed_but_not_useful() {
    let found = warnings("bgp_port = 0\ngrpc_port = 0", &[]);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(errors("bgp_port = 0\ngrpc_port = 0", &[]).is_empty());
}

#[test]
fn kernel_table_settings_are_checked() {
    // fib_table other than 254/0 needs its next_hop_table (existing rule).
    assert_one_error("fib_table = 100", &[], "next_hop_table");
    assert!(errors("fib_table = 100\nnext_hop_table = 254", &[]).is_empty());
    assert_one_error(
        "fib_required = true\nfib_install = false",
        &[],
        "fib_install = false",
    );
    assert!(mentions(
        &warnings("fib_table = 255\nnext_hop_table = 254", &[]),
        "`local` table"
    ));
    assert!(
        warnings(
            "fib_table = 255\nnext_hop_table = 254\nfib_install = false",
            &[]
        )
        .is_empty()
    );
}

#[test]
fn limits_that_do_nothing_or_everything_are_warnings() {
    assert!(mentions(
        &warnings("", &["max_prefixes_v4 = 0"]),
        "max_prefixes_v4"
    ));
    assert!(mentions(
        &warnings("", &["max_prefixes_restart = 30"]),
        "no limit to restart"
    ));
    assert!(warnings("", &["max_prefixes_v4 = 10\nmax_prefixes_restart = 30"]).is_empty());
    // A `shutdown_message` over RFC 9003 §3's 128 octets is no longer a
    // warning: it does not parse (issue #341, tested in `config.rs`).
}

#[test]
fn an_rpki_server_needs_a_host_and_a_port() {
    assert_one_error(
        "[daemon.rpki]\nhost = \"\"\nreject_invalid = false",
        &[],
        "host",
    );
    assert_one_error(
        "[daemon.rpki]\nhost = \"rtr.example\"\nport = 0\nreject_invalid = false",
        &[],
        "port",
    );
    assert!(
        errors(
            "[daemon.rpki]\nhost = \"rtr.example\"\nreject_invalid = true",
            &[]
        )
        .is_empty()
    );
}

// ── the rules a request to add a peer runs ──────────────────────────────────

/// `AddPeer` and the file run one function, so a peer valid in one is valid
/// in the other.
#[test]
fn a_peer_is_judged_the_same_alone_as_in_a_file() {
    let cfg = config(
        "",
        &[
            "remote_as = 23456",
            "address = \"2001:db8::1\"\nconnect_retry_time = 0",
        ],
    );
    let context = PeerContext::of(&cfg.daemon);
    let alone: Vec<String> = cfg
        .peers
        .iter()
        .flat_map(|p| validate_peer(p, &context).error_lines())
        .collect();
    assert_eq!(alone, cfg.validate().error_lines());
    assert_eq!(alone.len(), 2, "{alone:?}");
}

/// ADR-027: everything `forwarding_state_after_restart` needs, so that each
/// refusal test below removes exactly one condition.
const HONEST_F_BIT: &str = "forwarding_state_after_restart = true\n\
                            graceful_restart_time = 300\nreplay_timeout = 60\n\
                            fib_install = false\nshutdown_mode = \"retain\"\n\
                            restart_marker = \"/var/lib/ironbgpd/restart-marker\"";

#[test]
fn forwarding_state_after_restart_is_accepted_when_every_condition_holds() {
    assert!(errors(HONEST_F_BIT, &[""]).is_empty());
    // Off, none of the conditions is asked for.
    assert!(errors("forwarding_state_after_restart = false", &[""]).is_empty());
}

/// RFC 4724 §3: with Restart Time 0 no family is listed, so there is no F bit.
#[test]
fn forwarding_state_after_restart_is_refused_without_graceful_restart() {
    assert_one_error(
        &HONEST_F_BIT.replace("graceful_restart_time = 300", "graceful_restart_time = 0"),
        &[""],
        "needs graceful_restart_time > 0",
    );
}

/// RFC 4724 §4.2: at End-of-RIB the peer removes what is still stale, so
/// End-of-RIB must follow the replay; only the replay hold orders them.
#[test]
fn forwarding_state_after_restart_is_refused_without_the_replay_hold() {
    assert_one_error(
        &HONEST_F_BIT.replace("replay_timeout = 60", "replay_timeout = 0"),
        &[""],
        "needs replay_timeout > 0",
    );
}

/// RFC 4724 §4.2: "If the session does not get re-established within the
/// "Restart Time" that the peer advertised previously, the Receiving Speaker
/// MUST delete all the stale routes". The hold alone must fit inside it, so a
/// hold as long as the Restart Time is refused, not just warned about.
#[test]
fn forwarding_state_after_restart_is_refused_when_the_hold_outlasts_the_restart_time() {
    let cfg = HONEST_F_BIT.replace("replay_timeout = 60", "replay_timeout = 300");
    assert_one_error(&cfg, &[""], "below the advertised Restart Time (300)");
    // Clamped to the 12-bit field (RFC 4724 §3): 5000 advertises 4095.
    let cfg = HONEST_F_BIT
        .replace(
            "graceful_restart_time = 300",
            "graceful_restart_time = 5000",
        )
        .replace("replay_timeout = 60", "replay_timeout = 4095");
    assert_one_error(&cfg, &[""], "below the advertised Restart Time (4095)");
    let cfg = HONEST_F_BIT.replace("replay_timeout = 60", "replay_timeout = 299");
    assert!(errors(&cfg, &[""]).is_empty());
}

/// RFC 4724 §4.1: F "can be set only if the forwarding state has indeed been
/// preserved"; startup removes the kernel routes a previous run installed.
#[test]
fn forwarding_state_after_restart_is_refused_with_kernel_route_installation() {
    assert_one_error(
        &HONEST_F_BIT.replace("fib_install = false", "fib_install = true"),
        &[""],
        "needs fib_install = false",
    );
    // `fib_install` defaults to true.
    assert_one_error(
        &HONEST_F_BIT.replace("fib_install = false", ""),
        &[""],
        "needs fib_install = false",
    );
}

/// RFC 4724 §4.1: F "to 1 after a planned restart, and to 0 in all other
/// cases"; a planned restart is a `retain` stop.
#[test]
fn forwarding_state_after_restart_is_refused_without_a_retain_shutdown() {
    assert_one_error(
        &HONEST_F_BIT.replace("shutdown_mode = \"retain\"", "shutdown_mode = \"withdraw\""),
        &[""],
        "needs shutdown_mode = \"retain\"",
    );
    // `withdraw` is the default.
    assert_one_error(
        &HONEST_F_BIT.replace("shutdown_mode = \"retain\"", ""),
        &[""],
        "needs shutdown_mode = \"retain\"",
    );
}

/// One run names every missing condition.
#[test]
fn forwarding_state_after_restart_alone_is_refused_for_every_reason() {
    let found = errors("forwarding_state_after_restart = true", &[""]);
    assert_eq!(found.len(), 4, "{found:?}");
    for needle in [
        "graceful_restart_time > 0",
        "replay_timeout > 0",
        "fib_install = false",
        "shutdown_mode = \"retain\"",
    ] {
        assert!(
            mentions(&found, needle),
            "{needle:?} missing from {found:?}"
        );
    }
}

/// ADR-073's amendment: `forwarding_state_after_crash` claims the same thing
/// as `forwarding_state_after_restart` (RFC 4724 §3), after any restart, so it
/// needs every condition that one does, each refused on its own.
#[test]
fn forwarding_state_after_crash_needs_every_condition_the_planned_setting_does() {
    assert!(errors("forwarding_state_after_crash = false", &[""]).is_empty());
    let honest = HONEST_F_BIT.replace(
        "forwarding_state_after_restart = true",
        "forwarding_state_after_crash = \"replay\"",
    );
    assert!(errors(&honest, &[""]).is_empty());
    for (from, to, needle) in [
        (
            "graceful_restart_time = 300",
            "graceful_restart_time = 0",
            "needs graceful_restart_time > 0",
        ),
        (
            "replay_timeout = 60",
            "replay_timeout = 0",
            "needs replay_timeout > 0",
        ),
        (
            "replay_timeout = 60",
            "replay_timeout = 300",
            "below the advertised Restart Time (300)",
        ),
        (
            "fib_install = false",
            "fib_install = true",
            "needs fib_install = false",
        ),
        (
            "shutdown_mode = \"retain\"",
            "shutdown_mode = \"withdraw\"",
            "needs shutdown_mode = \"retain\"",
        ),
    ] {
        let cfg = honest.replace(from, to);
        assert_one_error(&cfg, &[""], needle);
        assert!(
            errors(&cfg, &[""])[0].contains("forwarding_state_after_crash"),
            "{to}: the error names the setting that needs it"
        );
    }
    let found = errors("forwarding_state_after_crash = \"replay\"", &[""]);
    assert_eq!(found.len(), 4, "{found:?}");
}

/// ADR-073's amendment, option 2: F = 1 after a crash by configuration
/// "applies only with `replay_timeout > 0`", because its basis is that
/// End-of-RIB waits for `CompleteReplay` (ADR-062), and with
/// `replay_timeout = 0` nothing waits for the controller (ADR-062 decision
/// 5). The configuration is refused at load, naming the setting and the
/// missing condition.
///
/// Negative control: `Mutant::ReplayTimeoutUnchecked` (the check skipped)
/// makes this fail; see the test below.
#[test]
fn replay_mode_is_refused_without_a_replay_hold() {
    let cfg = HONEST_F_BIT
        .replace(
            "forwarding_state_after_restart = true",
            "forwarding_state_after_crash = \"replay\"",
        )
        .replace("replay_timeout = 60", "replay_timeout = 0");
    let found = errors(&cfg, &[""]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("forwarding_state_after_crash")
            && found[0].contains("replay_timeout > 0"),
        "{found:?}"
    );
    // Unset is 0.
    let unset = cfg.replace("replay_timeout = 0", "");
    assert_eq!(errors(&unset, &[""]), found);
}

#[test]
fn negative_control_an_unchecked_replay_timeout_lets_replay_mode_through() {
    let _mutant =
        crate::daemon::mutants::activate(crate::daemon::mutants::Mutant::ReplayTimeoutUnchecked);
    let outcome = std::panic::catch_unwind(replay_mode_is_refused_without_a_replay_hold);
    assert!(
        outcome.is_err(),
        "the check must catch the skipped validation"
    );
}

/// Both settings on: each names its own missing conditions.
#[test]
fn both_forwarding_state_settings_are_checked_apart() {
    let found = errors(
        "forwarding_state_after_crash = \"replay\"\nforwarding_state_after_restart = true",
        &[""],
    );
    assert_eq!(found.len(), 8, "{found:?}");
}

/// #531, the owner's decision: with `graceful_restart_time > 0` the OPEN can
/// carry the Restart State bit, which must be set after a restart (RFC 4724
/// §4.1) and clear on a first start (§4.2); only the restart marker tells them
/// apart, and it has no default. Refused without it, naming the key and the
/// set-up page.
#[test]
fn graceful_restart_without_a_restart_marker_is_refused() {
    for time in [30, 120, 4095] {
        let found = errors(&format!("graceful_restart_time = {time}"), &[""]);
        assert_eq!(found.len(), 1, "{time}: {found:?}");
        assert!(
            found[0].contains("restart_marker")
                && found[0].contains("is required when graceful_restart_time > 0")
                && found[0].contains("docs/src/deploy/graceful-restart.md"),
            "{found:?}"
        );
    }
    let with = "graceful_restart_time = 120\nrestart_marker = \"/var/lib/ironbgpd/restart-marker\"";
    assert_eq!(errors(with, &[""]), Vec::<String>::new());
}

/// With `graceful_restart_time = 0` (the default) the capability lists no
/// family and never carries R, so no marker is needed.
#[test]
fn without_graceful_restart_no_restart_marker_is_needed() {
    assert_eq!(errors("", &[""]), Vec::<String>::new());
    assert_eq!(
        errors("graceful_restart_time = 0", &[""]),
        Vec::<String>::new()
    );
}

#[test]
fn negative_control_restart_marker_not_required() {
    let _mutant =
        crate::daemon::mutants::activate(crate::daemon::mutants::Mutant::RestartMarkerNotRequired);
    let outcome = std::panic::catch_unwind(graceful_restart_without_a_restart_marker_is_refused);
    assert!(
        outcome.is_err(),
        "the check must catch the dropped requirement"
    );
}

// ── The limit on originated routes (ADR-093) ────────────────────────────────

/// #621: "`ironbgpd check` warns when no limit is set". The warning names what
/// is unset, and there is none once both are set.
#[test]
fn an_unset_limit_on_originated_routes_is_a_warning() {
    const MINIMAL: &str = "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n";
    for (set, named) in [
        (
            "",
            Some("[daemon] max_originated_routes_v4/max_originated_routes_v6: is not set"),
        ),
        (
            "max_originated_routes_v4 = 5\n",
            Some("[daemon] max_originated_routes_v6: is not set"),
        ),
        (
            "max_originated_routes_v6 = 5\n",
            Some("[daemon] max_originated_routes_v4: is not set"),
        ),
        (
            "max_originated_routes_v4 = 5\nmax_originated_routes_v6 = 5\n",
            None,
        ),
    ] {
        let config: Config = toml::from_str(&format!("{MINIMAL}{set}")).unwrap();
        let report = config.validate();
        assert!(report.is_valid(), "{set:?}: {report}");
        let found = report.warning_lines();
        match named {
            Some(named) => assert!(
                found.len() == 1 && found[0].contains(named),
                "{set:?}: {found:?}"
            ),
            None => assert!(found.is_empty(), "{set:?}: {found:?}"),
        }
    }
}

/// 0 would read as "no limit" to some and "originate nothing" to others, so
/// it is refused; the percentage is one.
#[test]
fn the_limits_on_originated_routes_are_at_least_one_and_the_fraction_a_percentage() {
    for field in ["max_originated_routes_v4", "max_originated_routes_v6"] {
        let text = format!("[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n{field} = 0\n");
        let error = toml::from_str::<Config>(&text).err().unwrap().to_string();
        assert!(error.contains("nonzero"), "{error}");
    }
    for bad in [0, 101, 255] {
        assert_one_error(
            &format!("originated_routes_warn_percent = {bad}"),
            &[],
            "originated_routes_warn_percent: ",
        );
    }
    for ok in [1, 100] {
        assert!(errors(&format!("originated_routes_warn_percent = {ok}"), &[]).is_empty());
    }
    assert_eq!(config("", &[]).daemon.originated_routes_warn_percent, 90);
}

// ── BMP stations ─────────────────────────────────────────────────────────────

/// `[[bmp_station]]` tables with these bodies.
fn station_errors(bodies: &[&str]) -> Vec<String> {
    let mut text = BASE.to_owned();
    for body in bodies {
        text.push_str("[[bmp_station]]\n");
        text.push_str(body);
        text.push('\n');
    }
    let cfg: Config = toml::from_str(&text).unwrap();
    cfg.validate().error_lines()
}

#[test]
fn a_bmp_station_needs_an_address_and_a_port_that_can_be_dialled() {
    for good in [
        "address = \"192.0.2.10\"\nport = 1790",
        "address = \"2001:db8::10\"\nport = 1\nsystem_name = \"edge router 1\"",
    ] {
        assert!(station_errors(&[good]).is_empty(), "{good}");
    }
    for (bad, needle) in [
        ("address = \"192.0.2.10\"\nport = 0", "port: is 0"),
        ("address = \"0.0.0.0\"\nport = 1", "address: is not"),
        ("address = \"::\"\nport = 1", "address: is not"),
        ("address = \"224.0.0.1\"\nport = 1", "address: is not"),
        (
            "address = \"::ffff:224.0.0.1\"\nport = 1",
            "address: is not",
        ),
        ("address = \"ff02::1\"\nport = 1", "address: is not"),
        ("address = \"255.255.255.255\"\nport = 1", "address: is not"),
    ] {
        let found = station_errors(&[bad]);
        assert!(
            found.len() == 1 && found[0].contains(needle),
            "{bad}: {found:?}"
        );
    }
}

#[test]
fn a_bmp_station_is_configured_once() {
    let one = "address = \"192.0.2.10\"\nport = 1790";
    let other_port = "address = \"192.0.2.10\"\nport = 1791";
    let mapped = "address = \"::ffff:192.0.2.10\"\nport = 1790";
    assert!(station_errors(&[one, other_port]).is_empty());
    for twice in [[one, one], [one, mapped]] {
        let found = station_errors(&twice);
        assert!(
            found.len() == 1 && found[0].contains("configured twice"),
            "{found:?}"
        );
    }
}

/// RFC 7854 §4.4: sysName is "an ASCII string", as in RFC 1213, which allows
/// it 255 characters.
#[test]
fn a_bmp_system_name_is_printable_ascii_of_at_most_255() {
    let with = |name: &str| {
        station_errors(&[&format!(
            "address = \"192.0.2.10\"\nport = 1790\nsystem_name = \"{name}\""
        )])
    };
    assert!(with(&"a".repeat(255)).is_empty());
    for bad in ["", "caf\u{e9}", "a\\nb", &"a".repeat(256)] {
        let found = with(bad);
        assert!(
            found.len() == 1 && found[0].contains("system_name: must be"),
            "{bad:?}: {found:?}"
        );
    }
}

/// RFC 7854 §4.3: "The sysDescr and sysName Information TLVs MUST be sent", so
/// there is always a name that can be sent.
#[test]
fn a_bmp_station_is_always_told_a_name() {
    let mut station = crate::config::BmpStationConfig {
        address: "192.0.2.10".parse().unwrap(),
        port: 1790,
        system_name: Some("edge router 1".to_owned()),
        views: vec![],
    };
    assert_eq!(station.reported_name(), "edge router 1");
    station.system_name = None;
    let host = nix::unistd::gethostname().unwrap();
    assert_eq!(station.reported_name(), host.to_str().unwrap());
    // As from a host whose name can't be sent.
    station.system_name = Some("caf\u{e9}".to_owned());
    assert_eq!(station.reported_name(), "ironbgpd");
}
