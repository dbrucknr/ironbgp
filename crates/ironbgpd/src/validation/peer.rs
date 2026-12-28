//! Rules for one peer, and for the peers together.
//!
//! [`validate_peer`] is what `AddPeer` runs and [`check`] is what the startup
//! configuration runs for each `[[peers]]` entry (and each peer restored from
//! the sidecar): they are the same function.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use super::{Report, Subject, asn, graceful_restart};
use crate::config::{DaemonConfig, PeerConfig};

/// What the daemon around a peer decides about whether the peer makes sense.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PeerContext {
    /// This speaker's AS number (a Member-AS Number inside a confederation).
    pub(crate) local_as: u32,
    /// RFC 5065 AS Confederation Identifier, if the speaker is in one.
    pub(crate) confederation_id: Option<u32>,
    /// The RFC 4724 Restart Time this speaker advertises, in seconds (`0`:
    /// peers keep none of our routes after a loss).
    pub(crate) graceful_restart_time: u16,
}

impl PeerContext {
    pub(crate) fn of(daemon: &DaemonConfig) -> Self {
        Self {
            local_as: daemon.local_as,
            confederation_id: daemon.confederation_id,
            graceful_restart_time: daemon.graceful_restart_time,
        }
    }
}

/// Everything wrong with `peer` as an addition to a daemon described by
/// `context`. Does not look at other peers: whether an address is already in
/// use is for the caller, which knows what is configured.
pub(crate) fn validate_peer(peer: &PeerConfig, context: &PeerContext) -> Report {
    let mut report = Report::default();
    check(peer, context, &mut report);
    report
}

fn field(peer: &PeerConfig, field: &'static str) -> Subject {
    Subject::Peer {
        address: peer.address,
        field,
    }
}

pub(super) fn check(peer: &PeerConfig, context: &PeerContext, report: &mut Report) {
    check_address(peer, report);
    if peer.port == 0 {
        report.error(
            field(peer, "port"),
            "0 cannot be dialled; use 1 to 65535 (BGP is port 179, RFC 4271 §8)",
        );
    }
    check_remote_as(peer, report);
    check_timers(peer, report);
    check_idle_hold(peer, context, report);
    check_connect_retry(peer, context, report);
    check_ttl(peer, context, report);
    check_peer_type(peer, context, report);
    check_limits(peer, report);
    // `shutdown_message` needs no rule here: it is a `ShutdownMessage`, so a
    // value RFC 9003 §3 or §6 rules out does not parse (issue #341).
}

/// An address that no peer can have: nothing could answer from it. And one that
/// cannot be dialled, which is a warning because the peer can still connect
/// (issue #760).
fn check_address(peer: &PeerConfig, report: &mut Report) {
    let why = match peer.address {
        IpAddr::V4(a) if a == Ipv4Addr::UNSPECIFIED => Some("0.0.0.0 is not a host address"),
        IpAddr::V6(a) if a == Ipv6Addr::UNSPECIFIED => Some("[::] is not a host address"),
        IpAddr::V4(a) if a.is_multicast() => Some("a multicast address cannot be a BGP peer"),
        IpAddr::V6(a) if a.is_multicast() => Some("a multicast address cannot be a BGP peer"),
        IpAddr::V4(a) if a == Ipv4Addr::BROADCAST => {
            Some("the broadcast address cannot be a BGP peer")
        }
        _ => None,
    };
    if let Some(why) = why {
        report.error(field(peer, "address"), why);
    }
    // RFC 4007 §6: one link-local address "may be in use in more than one
    // zone", so a node needs "an internal means to identify to which zone a
    // non-global address belongs". An accepted connection carries its
    // interface; for a dial nothing gives one. RFC 4291 §2.4: fe80::/10. IPv4
    // link-local (RFC 3927) is dialled like any other address.
    if let IpAddr::V6(a) = peer.address
        && a.is_unicast_link_local()
    {
        report.warning(
            field(peer, "address"),
            "is an IPv6 link-local address (fe80::/10), which cannot be dialled: it is valid on \
             one link, and there is no setting to name the interface. The session comes up only \
             if the peer connects to us; otherwise use an address of the peer that is not \
             link-local",
        );
    }
}

/// Only the local AS is warned about when it is a Last ASN (RFC 7300 §5): a
/// peer that uses one is not the operator's mistake, and "SHOULD NOT" be
/// treated as an error.
fn check_remote_as(peer: &PeerConfig, report: &mut Report) {
    if let Err(why) = asn::check_speaker(peer.remote_as) {
        report.error(field(peer, "remote_as"), why.to_string());
    }
}

fn check_timers(peer: &PeerConfig, report: &mut Report) {
    if let Some(hold) = peer.hold_time
        && let Err(why) = super::daemon::check_hold_time(hold)
    {
        report.error(field(peer, "hold_time"), why);
    }
    if peer.connect_retry_time == Some(0) {
        report.error(
            field(peer, "connect_retry_time"),
            "0 would redial in a loop, so the session raises it to 1 second; set at least 1 \
             (RFC 4271 §8.2.2: the value SHOULD be large enough to allow TCP initialization)",
        );
    }
    if peer.send_rate_limit == Some(0) {
        report.error(
            field(peer, "send_rate_limit"),
            "0 would never send the table; leave the key out for no limit, or set at least 1 \
             prefix a second",
        );
    }
    if let Some(interval) = peer.advertisement_interval
        && interval > crate::daemon::MAX_ADVERTISEMENT_INTERVAL_SECS
    {
        report.error(
            field(peer, "advertisement_interval"),
            format!(
                "{interval} seconds is over the {} allowed: it holds a changed route back that \
                 long (RFC 4271 §9.2.1.1); the value is in seconds",
                crate::daemon::MAX_ADVERTISEMENT_INTERVAL_SECS
            ),
        );
    }
}

/// The automatic-restart wait (RFC 4271 §8.1.1 `IdleHoldTime`).
fn check_idle_hold(peer: &PeerConfig, context: &PeerContext, report: &mut Report) {
    for (name, value) in [
        ("idle_hold_time", peer.idle_hold_time),
        ("max_idle_hold_time", peer.max_idle_hold_time),
    ] {
        if value == Some(0) {
            report.error(
                field(peer, name),
                "0 would restart in a loop, so the session raises it to 1 second; set at least 1",
            );
        }
    }
    let policy = peer.idle_hold_policy();
    if let (Some(initial), Some(max)) = (peer.idle_hold_time, peer.max_idle_hold_time)
        && max < initial
    {
        report.error(
            field(peer, "max_idle_hold_time"),
            format!("{max} is below idle_hold_time ({initial}); damping only lengthens the wait"),
        );
    }
    // RFC 4724 §4.2: "If the session does not get re-established within the
    // "Restart Time" that the peer advertised previously, the Receiving
    // Speaker MUST delete all the stale routes from the peer that it is
    // retaining." The first restart after a loss must come before that.
    let restart_time = u64::from(graceful_restart::advertised_restart_time(
        context.graceful_restart_time,
    ));
    if restart_time > 0 && policy.initial.as_secs() >= restart_time {
        report.error(
            field(peer, "idle_hold_time"),
            format!(
                "{}s is not under graceful_restart_time ({restart_time}s): the peer would \
                 delete the routes it keeps for us before the session could start again \
                 (RFC 4724 §4.2)",
                policy.initial.as_secs()
            ),
        );
    }
}

/// RFC 4724 §4.2 again, for a dial that fails: the second dial must come while
/// the peer still keeps our routes, or one lost connection attempt costs them.
fn check_connect_retry(peer: &PeerConfig, context: &PeerContext, report: &mut Report) {
    let restart = graceful_restart::advertised_restart_time(context.graceful_restart_time);
    if let Some(second) = graceful_restart::retry_after_restart_time(peer, restart) {
        report.warning(
            field(peer, "connect_retry_time"),
            format!(
                "is {}{}: if the first dial after a lost session fails, the next can come \
                 {second} s after the loss, when the peer has already dropped our routes \
                 ({restart} s, graceful_restart_time). Set it well below that \
                 for this peer, such as 5, or raise graceful_restart_time; see {}",
                peer.connect_retry().as_secs(),
                if peer.connect_retry_time.is_none() {
                    " (the default)"
                } else {
                    ""
                },
                graceful_restart::PAGE
            ),
        );
    }
}

/// `ebgp_multihop` and `ttl_security_hops` (ADR-065).
///
/// - RFC 5082 §3: a GTSM session's packets "MUST be set to 255", so a
///   configured multihop TTL would be overridden: the two are alternatives,
///   and setting both is refused rather than one silently winning.
/// - GTSM's receive check is TTL ≥ 256 − hops. 0 hops cannot be met and 255
///   hops checks nothing, so only 1 to 254 are accepted.
/// - A TTL of 0 would never leave the host.
/// - `ebgp_multihop` is for eBGP: iBGP keeps the OS default TTL.
/// - GTSM that the host cannot enforce is refused: RFC 5082 §3 lets a
///   receiver drop Dangerous packets, and a session configured to do so that
///   silently does not would give protection that does not exist.
fn check_ttl(peer: &PeerConfig, context: &PeerContext, report: &mut Report) {
    if peer.ebgp_multihop.is_some() && peer.ttl_security_hops.is_some() {
        report.error(
            field(peer, "ttl_security_hops"),
            "cannot be combined with ebgp_multihop: GTSM sends every packet at TTL 255 \
             (RFC 5082 §3), so the multihop TTL would never be used; for a GTSM peer more \
             than one hop away, set ttl_security_hops to the number of hops",
        );
    }
    if let Some(ttl) = peer.ebgp_multihop
        && !(1..=255).contains(&ttl)
    {
        report.error(
            field(peer, "ebgp_multihop"),
            format!(
                "{ttl} is out of range: use 1 to 255, the number of router hops to the peer \
                 (an IP TTL is one octet, and a packet with TTL 0 never leaves the host)"
            ),
        );
    }
    if peer.ebgp_multihop.is_some() && peer.remote_as == context.local_as {
        report.error(
            field(peer, "ebgp_multihop"),
            "is for eBGP sessions, but remote_as equals this speaker's local_as, so this is \
             an iBGP session, which keeps the operating system's default TTL",
        );
    }
    if let Some(hops) = peer.ttl_security_hops {
        if u8::try_from(hops)
            .ok()
            .and_then(ironbgp_session::transport::ttl::GtsmHops::new)
            .is_none()
        {
            report.error(
                field(peer, "ttl_security_hops"),
                format!(
                    "{hops} is out of range: use 1 to 254 (1 for a directly connected peer, \
                     RFC 5082 §3); the session accepts only TTL 256 − hops and above"
                ),
            );
        }
        if !ironbgp_session::transport::ttl::MIN_TTL_SUPPORTED {
            report.error(
                field(peer, "ttl_security_hops"),
                "GTSM needs a minimum received TTL (IP_MINTTL / IPV6_MINHOPCOUNT), which this \
                 build only supports on Linux; the session could not check what it receives",
            );
        }
    }
}

/// Settings that only mean something for one kind of session, set on the
/// other kind. The daemon used to log a warning and ignore them; a setting
/// that does nothing is usually a typo in `remote_as`.
fn check_peer_type(peer: &PeerConfig, context: &PeerContext, report: &mut Report) {
    let internal = peer.remote_as == context.local_as;

    // RFC 9234 §4: a BGP Role "characterizes the relationship between the
    // eBGP speakers forming a session"; the allowed Roles are for eBGP.
    if peer.role.is_some() && internal {
        report.error(
            field(peer, "role"),
            "a BGP Role is for eBGP sessions (RFC 9234 §4), but remote_as equals this \
             speaker's local_as, so this is an iBGP session",
        );
    }

    // RFC 4456 §4: a route reflector advertises IBGP-learned routes to "certain
    // IBGP peers", its clients.
    if peer.is_rr_client && !internal {
        report.error(
            field(peer, "is_rr_client"),
            "route reflection is for iBGP (RFC 4456 §4), but remote_as differs from this \
             speaker's local_as, so this is an eBGP session and the flag would do nothing",
        );
    }

    if peer.confederation_member {
        // RFC 5065 §4: the Member-AS Number is used with members of the
        // confederation, the Confederation Identifier with everyone else; a
        // member peer is by definition in a different Member-AS.
        if context.confederation_id.is_none() {
            report.error(
                field(peer, "confederation_member"),
                "no [daemon] confederation_id is set, so there is no confederation for this \
                 peer to be a member of (RFC 5065 §4)",
            );
        }
        if internal {
            report.error(
                field(peer, "confederation_member"),
                "remote_as equals this speaker's Member-AS Number (local_as): a peer in the \
                 same Member-AS is an ordinary iBGP peer, not another member (RFC 5065 §4)",
            );
        }
    } else if context.confederation_id == Some(peer.remote_as) {
        // RFC 5065 §4: an AS_PATH containing the speaker's own Confederation
        // Identifier "SHALL" be treated as one containing its own AS number.
        report.error(
            field(peer, "remote_as"),
            "equals this speaker's confederation_id, the AS number it presents to \
             everyone outside its confederation (RFC 5065 §4), so a peer that is not a \
             member cannot have it; set confederation_member = true if it is one",
        );
    }
}

fn check_limits(peer: &PeerConfig, report: &mut Report) {
    for (name, limit) in [
        ("max_prefixes_v4", peer.max_prefixes_v4),
        ("max_prefixes_v6", peer.max_prefixes_v6),
    ] {
        if limit == Some(0) {
            report.warning(
                field(peer, name),
                "0 tears the session down at the first prefix of that family (RFC 4486 §4); \
                 omit the key for no limit",
            );
        }
    }
    if peer.max_prefixes_restart.is_some_and(|s| s > 0)
        && peer.max_prefixes_v4.is_none()
        && peer.max_prefixes_v6.is_none()
    {
        report.warning(
            field(peer, "max_prefixes_restart"),
            "no max_prefixes_v4 or max_prefixes_v6 is set, so there is no limit to restart after",
        );
    }
}

/// A peer address may appear once: two entries for it would start two
/// sessions to one endpoint while per-peer state, keyed by address, is shared.
pub(super) fn check_unique(peers: &[PeerConfig], report: &mut Report) {
    let mut first_seen: HashMap<IpAddr, usize> = HashMap::new();
    for (index, peer) in peers.iter().enumerate() {
        match first_seen.get(&peer.address) {
            None => {
                first_seen.insert(peer.address, index);
            }
            Some(&first) => report.error(
                field(peer, "address"),
                format!(
                    "defined more than once: [[peers]] entries {} and {} (counting from 1) \
                     both name it",
                    first + 1,
                    index + 1
                ),
            ),
        }
    }
}
