//! Human-readable table and detail formatting for peers and routes.
//!
//! All output goes to stdout via [`outln!`](crate::stdout::outln), which ends the
//! process quietly if the reader closes the pipe (issue #432). Functions are
//! kept pure (no I/O side-effects beyond printing) so they are easy to unit-test.

use crate::stdout::outln;
use ironbgp_client::types::{
    AdvertisedNextHop, AsSegment, AsSegmentType, OriginationLimit, OriginationLimits, PeerEvent,
    PeerState, PolicyDirection, Route, RouteEvent, SessionState, StoredPolicy,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Format an uptime in seconds as `HH:MM:SS`, or `—` when the session is not
/// established (uptime is zero).
pub fn format_uptime(secs: u64) -> String {
    if secs == 0 {
        return "\u{2014}".to_owned(); // em-dash
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Render a BGP `AS_PATH` as a space-separated string of ASNs.  `AS_SET` segments
/// are enclosed in braces: `{65001 65002}`.  Confederation segments are
/// included as-is.
pub fn format_as_path(segments: &[AsSegment]) -> String {
    if segments.is_empty() {
        return "\u{2014}".to_owned();
    }
    segments
        .iter()
        .map(|seg| {
            let asns: Vec<String> = seg
                .asns
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            match seg.kind {
                AsSegmentType::Set | AsSegmentType::ConfedSet => {
                    format!("{{{}}}", asns.join(" "))
                }
                _ => asns.join(" "),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Format an optional `u32` metric value, using `—` for absent.
pub fn format_opt_u32(v: Option<u32>) -> String {
    v.map_or_else(|| "\u{2014}".to_owned(), |n| n.to_string())
}

/// Format the peer type abbreviation for table display.
fn fmt_peer_type(state: &PeerState) -> &'static str {
    match state.peer_type {
        Some(ironbgp_client::types::PeerType::External) => "eBGP",
        Some(ironbgp_client::types::PeerType::Internal) => "iBGP",
        Some(_) | None => "—",
    }
}

/// Format the session state for table display.
fn fmt_session_state(state: &PeerState) -> &'static str {
    match state.session_state {
        SessionState::Established => "Established",
        SessionState::Idle => "Idle",
        _ => "Unknown",
    }
}

// ── Peer output ───────────────────────────────────────────────────────────────

/// Print a compact table of all configured BGP peers.
///
/// ```text
/// ADDRESS      REMOTE-AS  TYPE  STATE        UPTIME    RCV  ACC  ADV
/// 10.0.0.1     65001      eBGP  Established  00:03:45    5    4    3
/// 10.0.0.2     65003      eBGP  Idle         —           0    0    0
/// ```
pub fn print_peer_table(peers: &[PeerState]) {
    if peers.is_empty() {
        outln!("No peers configured.");
        return;
    }
    outln!(
        "{:<16} {:>10}  {:<4}  {:<11}  {:>8}  {:>4} {:>4} {:>4}",
        "ADDRESS",
        "REMOTE-AS",
        "TYPE",
        "STATE",
        "UPTIME",
        "RCV",
        "ACC",
        "ADV"
    );
    for p in peers {
        outln!(
            "{:<16} {:>10}  {:<4}  {:<11}  {:>8}  {:>4} {:>4} {:>4}{}",
            p.address.to_string(),
            p.remote_as,
            fmt_peer_type(p),
            fmt_session_state(p),
            format_uptime(p.uptime_seconds),
            p.prefixes_received,
            p.prefixes_accepted,
            p.prefixes_advertised,
            capabilities_note(p).map_or_else(String::new, |note| format!("  ({note})")),
        );
    }
}

/// What to say of a session our OPEN of which had no capabilities (RFC 5492
/// §3), or `None` for any other: it is Established like any other, and lacks
/// everything beyond base BGP-4.
fn capabilities_note(peer: &PeerState) -> Option<&'static str> {
    peer.opened_without_capabilities
        .then_some("no capabilities: IPv4 unicast only")
}

/// Print a detailed key-value view of a single peer.
pub fn print_peer_detail(peer: &PeerState) {
    outln!("Address:    {}", peer.address);
    outln!("Local AS:   {}", peer.local_as);
    outln!("Remote AS:  {}", peer.remote_as);
    outln!(
        "Type:       {}",
        match peer.peer_type {
            Some(ironbgp_client::types::PeerType::External) => "eBGP (External)",
            Some(ironbgp_client::types::PeerType::Internal) => "iBGP (Internal)",
            Some(_) | None => "—",
        }
    );
    outln!("State:      {}", fmt_session_state(peer));
    if let Some(note) = capabilities_note(peer) {
        outln!("            {note}; the peer refused ours");
    }
    outln!("Uptime:     {}", format_uptime(peer.uptime_seconds));
    outln!("Hold time:  {}s", peer.hold_time);
    outln!("Received:   {} prefix(es)", peer.prefixes_received);
    outln!("Accepted:   {} prefix(es)", peer.prefixes_accepted);
    outln!("Advertised: {} prefix(es)", peer.prefixes_advertised);
    if let Some(role) = &peer.configured_role {
        outln!("Role:       {role} (configured)");
    }
    if let Some(role) = &peer.negotiated_role {
        outln!("            {role} (negotiated)");
    }
    if let Some(limit) = peer.send_rate_limit {
        outln!("Send rate limit: {limit} prefixes/s");
    }
    outln!(
        "Originated next hop: IPv4 {}, IPv6 {}",
        peer.originated_next_hop_v4,
        peer.originated_next_hop_v6
    );
}

// ── Route output ──────────────────────────────────────────────────────────────

/// Print a compact table of routes.
///
/// ```text
/// PREFIX             PEER        NEXT-HOP    AS-PATH         ORIGIN  MED
/// 192.168.1.0/24     10.0.0.1    10.0.0.1    65001           IGP     —
/// 10.0.0.0/8         10.0.0.2    10.0.0.2    65003 65100     EGP     100
/// ```
/// Prints the saved policy changes, with what is in force where it is known.
pub fn print_stored_policies(policies: &[StoredPolicy]) {
    if policies.is_empty() {
        outln!("No saved policy changes.");
        return;
    }
    outln!(
        "{:<24} {:<9} {:<7} {:<7} {:<7}  NOTE",
        "PEER",
        "DIRECTION",
        "SAVED",
        "IPV4",
        "IPV6"
    );
    let action = |accept: bool| if accept { "accept" } else { "reject" };
    let in_force = |value: Option<bool>| value.map_or("\u{2014}", action);
    for p in policies {
        let direction = match p.direction {
            PolicyDirection::Import => "import",
            PolicyDirection::Export => "export",
        };
        outln!(
            "{:<24} {direction:<9} {:<7} {:<7} {:<7}  {}",
            p.peer.to_string(),
            action(p.accept),
            in_force(p.in_force_ipv4),
            in_force(p.in_force_ipv6),
            if p.definition_changed {
                "config changed since; reject wins"
            } else {
                ""
            }
        );
    }
}

pub fn print_route_table(routes: &[Route]) {
    if routes.is_empty() {
        outln!("No routes.");
        return;
    }
    outln!(
        "{:<20} {:<16} {:<16} {:<20} {:<6}  MED",
        "PREFIX",
        "PEER",
        "NEXT-HOP",
        "AS-PATH",
        "ORIGIN"
    );
    for r in routes {
        let next_hop = r
            .next_hop
            .map_or_else(|| "\u{2014}".to_owned(), |ip| ip.to_string());
        outln!(
            "{:<20} {:<16} {:<16} {:<20} {:<6}  {}",
            r.prefix,
            r.peer_address
                .map_or_else(|| "local".to_owned(), |a| a.to_string()),
            next_hop,
            format_as_path(&r.as_path),
            format_origin(r.origin),
            format_opt_u32(r.med),
        );
    }
}

/// What each established peer was sent as `NEXT_HOP`, one line per peer, with a
/// pointer to the cause when it is not what was asked for.
///
/// `requested` is the next hop given to `route originate`. A successful call
/// does not mean every peer was sent it: toward an eBGP peer the daemon sends
/// its own address unless the peer is set to `preserve`.
fn originated_lines(requested: &str, advertised: &[AdvertisedNextHop]) -> Vec<String> {
    let mut lines: Vec<String> = advertised
        .iter()
        .map(|a| {
            // `::` asks for the daemon's own address, so nothing differs.
            let differs = requested
                .parse::<std::net::IpAddr>()
                .is_ok_and(|asked| !asked.is_unspecified() && asked != a.next_hop);
            format!(
                "  peer {} is sent next hop {}{}",
                a.peer_address,
                a.next_hop,
                if differs {
                    " (not the one requested)"
                } else {
                    ""
                }
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("  no established peer has the route yet".to_owned());
    }
    lines
}

/// Print the outcome of `route originate`.
pub fn print_originated(requested: &str, advertised: &[AdvertisedNextHop]) {
    outln!("Originated with next hop {requested}.");
    for line in originated_lines(requested, advertised) {
        outln!("{line}");
    }
}

/// Print `route list-originated`: the table, then what each peer has for the
/// routes that any peer has.
pub fn print_originated_routes(routes: &[Route]) {
    print_route_table(routes);
    for r in routes.iter().filter(|r| !r.advertised_next_hops.is_empty()) {
        outln!("{} advertised as:", r.prefix);
        for a in &r.advertised_next_hops {
            outln!("  peer {} has next hop {}", a.peer_address, a.next_hop);
        }
    }
}

/// Print a detailed key-value view of a single route.
pub fn print_route_detail(route: &Route) {
    let next_hop = route
        .next_hop
        .map_or_else(|| "\u{2014}".to_owned(), |ip| ip.to_string());

    outln!("Prefix:     {}", route.prefix);
    let peer_addr_str = route
        .peer_address
        .map_or_else(|| "local".to_owned(), |a| a.to_string());
    outln!("Peer:       {} ({})", peer_addr_str, {
        match route.peer_type {
            ironbgp_client::types::PeerType::External => "eBGP",
            ironbgp_client::types::PeerType::Internal => "iBGP",
            _ => "—",
        }
    });
    outln!("Next-hop:   {next_hop}");
    outln!("AS-path:    {}", format_as_path(&route.as_path));
    outln!("Origin:     {}", format_origin(route.origin));
    outln!("Local-pref: {}", format_opt_u32(route.local_pref));
    outln!("MED:        {}", format_opt_u32(route.med));

    if !route.communities.is_empty() {
        let communities: Vec<String> = route
            .communities
            .iter()
            .map(|c| {
                let high = c >> 16;
                let low = c & 0xFFFF;
                format!("{high}:{low}")
            })
            .collect();
        outln!("Communities: {}", communities.join(" "));
    }

    if !route.large_communities.is_empty() {
        let lc: Vec<String> = route
            .large_communities
            .iter()
            .map(|lc| format!("{}:{}:{}", lc.global_admin, lc.local_data1, lc.local_data2))
            .collect();
        outln!("Large communities: {}", lc.join(" "));
    }

    if route.atomic_aggregate {
        outln!("Atomic-aggregate: yes");
    }

    if let Some(agg) = &route.aggregator {
        outln!("Aggregator: AS{} {}", agg.asn, agg.address);
    }

    if route.next_hop_required {
        outln!("Next-hop required: exact");
    }
    for a in &route.advertised_next_hops {
        outln!(
            "Advertised: peer {} has next hop {}",
            a.peer_address,
            a.next_hop
        );
    }
}

// ── Watch event output ────────────────────────────────────────────────────────

/// Print a single route event as one line to stdout.
///
/// ```text
/// CURRENT     10.0.0.0/8         via 192.0.2.1
/// END_INITIAL
/// ANNOUNCED   198.51.100.1/32    via local
/// WITHDRAWN   10.2.0.0/24
/// ```
pub fn print_route_event(event: &RouteEvent) {
    outln!("{}", route_event_line(event));
}

fn route_event_line(event: &RouteEvent) -> String {
    let (label, route) = match event {
        RouteEvent::EndInitial => return "END_INITIAL".to_owned(),
        RouteEvent::Withdrawn(prefix) => return format!("{:<12} {prefix}", "WITHDRAWN"),
        RouteEvent::Current(route) => ("CURRENT", route),
        RouteEvent::Announced(route) => ("ANNOUNCED", route),
        other => return format!("UNKNOWN      {other:?}"),
    };
    let via = route
        .peer_address
        .map_or_else(|| "local".to_owned(), |a| a.to_string());
    format!("{label:<12} {:<22} via {via}", route.prefix)
}

/// Print a single peer event as one line to stdout.
///
/// ```text
/// CURRENT     192.0.2.1          AS65001  Established
/// END_INITIAL
/// CHANGED     192.0.2.1          AS65001  Idle
/// REMOVED     192.0.2.1          AS65001  Idle
/// ```
pub fn print_peer_event(event: &PeerEvent) {
    outln!("{}", peer_event_line(event));
}

fn peer_event_line(event: &PeerEvent) -> String {
    let (label, peer) = match event {
        PeerEvent::EndInitial => return "END_INITIAL".to_owned(),
        PeerEvent::Current(peer) => ("CURRENT", peer),
        PeerEvent::Changed(peer) => ("CHANGED", peer),
        PeerEvent::Removed(peer) => ("REMOVED", peer),
        other => return format!("UNKNOWN      {other:?}"),
    };
    let state = match peer.session_state {
        SessionState::Established => "Established",
        SessionState::Idle => "Idle",
        _ => "Unknown",
    };
    format!(
        "{label:<12} {:<22} AS{:<8} {state}",
        peer.address.to_string(),
        peer.remote_as,
    )
}

pub(crate) fn format_origin(origin: ironbgp_client::types::Origin) -> &'static str {
    match origin {
        ironbgp_client::types::Origin::Igp => "IGP",
        ironbgp_client::types::Origin::Egp => "EGP",
        _ => "?",
    }
}

// ── Limits on originated routes ──────────────────────────────────────────────

/// Print each family's limit on originated routes and what counts toward it.
pub fn print_origination_limits(limits: &OriginationLimits) {
    for line in origination_limit_lines(limits) {
        outln!("{line}");
    }
}

fn origination_limit_lines(limits: &OriginationLimits) -> [String; 3] {
    let row = |family: &str, limit: &str, originated: &str, in_progress: &str, room: &str| {
        format!("{family:<7} {limit:>12} {originated:>12} {in_progress:>12} {room:>12}")
    };
    let family = |name, l: &OriginationLimit| {
        let (limit, room) = match l.max_routes {
            Some(max) => (
                max.to_string(),
                max.saturating_sub(l.originated)
                    .saturating_sub(l.in_progress)
                    .to_string(),
            ),
            None => ("none".to_owned(), "\u{2014}".to_owned()),
        };
        row(
            name,
            &limit,
            &l.originated.to_string(),
            &l.in_progress.to_string(),
            &room,
        )
    };
    [
        row("FAMILY", "LIMIT", "ORIGINATED", "IN-PROGRESS", "ROOM"),
        family("ipv4", &limits.ipv4),
        family("ipv6", &limits.ipv6),
    ]
}

// ── RPKI output ───────────────────────────────────────────────────────────────

/// Print RTR session status and ROA cache statistics.
pub fn print_rpki_status(status: &ironbgp_client::types::RpkiStatus) {
    if !status.enabled {
        outln!("RPKI:       disabled ([daemon.rpki] not configured)");
        return;
    }
    outln!("RPKI:       enabled");
    outln!(
        "Connected:  {}",
        if status.connected { "yes" } else { "no" }
    );
    outln!(
        "RTR version: {}",
        if status.rtr_version.is_empty() {
            "\u{2014}"
        } else {
            &status.rtr_version
        }
    );
    outln!(
        "Serial:     {}",
        status
            .serial
            .map_or_else(|| "\u{2014}".to_owned(), |s| s.to_string())
    );
    outln!("ROA count:  {}", status.roa_count);
    outln!(
        "Last sync:  {}",
        status
            .last_update_unix
            .map_or_else(|| "\u{2014}".to_owned(), |t| t.to_string())
    );
    if let Some(err) = &status.last_error {
        outln!("Last error: {err}");
    }
}

/// Print the result of a single ROA validation query.
pub fn print_roa_validity(
    prefix: &str,
    origin_as: u32,
    validity: ironbgp_client::types::RoaValidity,
) {
    let label = match validity {
        ironbgp_client::types::RoaValidity::Valid => "VALID",
        ironbgp_client::types::RoaValidity::Invalid => "INVALID",
        ironbgp_client::types::RoaValidity::NotFound => "NOTFOUND",
        _ => "UNKNOWN",
    };
    outln!("{prefix} origin AS{origin_as}: {label}");
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;
    use ironbgp_client::types::{
        Aggregator, AsSegment, AsSegmentType, LargeCommunity, Origin, PeerEvent, PeerState,
        PeerType, Route, RouteEvent, SessionState,
    };

    // ── Originated next hop ───────────────────────────────────────────────────

    fn advertised(peer: &str, next_hop: &str) -> AdvertisedNextHop {
        AdvertisedNextHop {
            peer_address: peer.parse().unwrap(),
            next_hop: next_hop.parse().unwrap(),
        }
    }

    /// RFC 4271 section 5.1.3: the daemon's own address replaces the one given
    /// toward an eBGP peer, so a successful call must say so, not stay silent.
    #[test]
    fn originated_output_flags_a_peer_sent_another_next_hop() {
        let lines = originated_lines(
            "192.0.2.1",
            &[
                advertised("10.0.0.1", "10.0.0.254"),
                advertised("10.0.0.2", "192.0.2.1"),
            ],
        );
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("10.0.0.254") && lines[0].contains("not the one requested"));
        assert!(lines[1].contains("192.0.2.1") && !lines[1].contains("not the one requested"));
    }

    #[test]
    fn originated_output_does_not_flag_the_daemon_address_asked_for_with_unspecified() {
        let lines = originated_lines("::", &[advertised("2001:db8::1", "2001:db8::ff")]);
        assert!(!lines[0].contains("not the one requested"), "{lines:?}");
    }

    #[test]
    fn originated_output_says_when_no_peer_has_the_route() {
        let lines = originated_lines("192.0.2.1", &[]);
        assert_eq!(lines, vec!["  no established peer has the route yet"]);
    }

    // ── Scalar helpers ────────────────────────────────────────────────────────

    #[test]
    fn uptime_zero_is_dash() {
        assert_eq!(format_uptime(0), "\u{2014}");
    }

    #[test]
    fn uptime_formats_correctly() {
        assert_eq!(format_uptime(3661), "01:01:01");
        assert_eq!(format_uptime(86399), "23:59:59");
    }

    #[test]
    fn as_path_empty_is_dash() {
        assert_eq!(format_as_path(&[]), "\u{2014}");
    }

    #[test]
    fn as_path_sequence() {
        let seg = AsSegment {
            kind: AsSegmentType::Sequence,
            asns: vec![65001, 65002],
        };
        assert_eq!(format_as_path(&[seg]), "65001 65002");
    }

    #[test]
    fn as_path_set_uses_braces() {
        let seg = AsSegment {
            kind: AsSegmentType::Set,
            asns: vec![65001, 65002],
        };
        assert_eq!(format_as_path(&[seg]), "{65001 65002}");
    }

    #[test]
    fn as_path_confed_set_uses_braces() {
        let seg = AsSegment {
            kind: AsSegmentType::ConfedSet,
            asns: vec![65003],
        };
        assert_eq!(format_as_path(&[seg]), "{65003}");
    }

    #[test]
    fn as_path_multiple_segments() {
        let segs = vec![
            AsSegment {
                kind: AsSegmentType::Sequence,
                asns: vec![65001],
            },
            AsSegment {
                kind: AsSegmentType::Set,
                asns: vec![65002, 65003],
            },
        ];
        assert_eq!(format_as_path(&segs), "65001 {65002 65003}");
    }

    #[test]
    fn opt_u32_none_is_dash() {
        assert_eq!(format_opt_u32(None), "\u{2014}");
    }

    #[test]
    fn opt_u32_some_is_value() {
        assert_eq!(format_opt_u32(Some(100)), "100");
    }

    #[test]
    fn format_origin_variants() {
        assert_eq!(format_origin(Origin::Igp), "IGP");
        assert_eq!(format_origin(Origin::Egp), "EGP");
        assert_eq!(format_origin(Origin::Incomplete), "?");
    }

    // ── Peer table helpers ────────────────────────────────────────────────────

    fn make_peer(session_state: SessionState, peer_type: Option<PeerType>) -> PeerState {
        PeerState {
            address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            remote_as: 65001,
            local_as: 65002,
            session_state,
            peer_type,
            hold_time: 90,
            uptime_seconds: 3661,
            prefixes_received: 5,
            prefixes_accepted: 4,
            prefixes_advertised: 3,
            eor_ipv4_received: false,
            eor_ipv6_received: false,
            peer_gr_restart_time: 0,
            configured_role: None,
            negotiated_role: None,
            opened_without_capabilities: false,
            send_rate_limit: None,
            originated_next_hop_v6: ironbgp_client::types::OriginatedNextHop::default(),
            originated_next_hop_v4: ironbgp_client::types::OriginatedNextHop::default(),
        }
    }

    #[test]
    fn print_peer_table_empty() {
        // Must not panic; emits "No peers configured." to stdout.
        print_peer_table(&[]);
    }

    #[test]
    fn print_peer_table_established_external() {
        let peers = vec![make_peer(
            SessionState::Established,
            Some(PeerType::External),
        )];
        print_peer_table(&peers);
    }

    #[test]
    fn print_peer_table_idle_internal() {
        let peers = vec![make_peer(SessionState::Idle, Some(PeerType::Internal))];
        print_peer_table(&peers);
    }

    #[test]
    fn print_peer_table_unknown_type() {
        // peer_type = None → "—" column
        let peers = vec![make_peer(SessionState::Idle, None)];
        print_peer_table(&peers);
    }

    #[test]
    fn print_peer_detail_smoke() {
        let peer = make_peer(SessionState::Established, Some(PeerType::External));
        print_peer_detail(&peer);
    }

    /// Only the session that lacks them says so.
    #[test]
    fn a_session_without_capabilities_is_said_to_carry_ipv4_unicast_only() {
        let mut peer = make_peer(SessionState::Established, Some(PeerType::External));
        assert_eq!(capabilities_note(&peer), None);
        peer.opened_without_capabilities = true;
        assert!(capabilities_note(&peer).is_some_and(|note| note.contains("IPv4 unicast only")),);
        print_peer_table(std::slice::from_ref(&peer));
        print_peer_detail(&peer);
    }

    #[test]
    fn print_peer_detail_internal() {
        let peer = make_peer(SessionState::Idle, Some(PeerType::Internal));
        print_peer_detail(&peer);
    }

    #[test]
    fn print_peer_detail_unknown_type() {
        let peer = make_peer(SessionState::Idle, None);
        print_peer_detail(&peer);
    }

    // ── Route table helpers ───────────────────────────────────────────────────

    fn make_route_minimal() -> Route {
        Route {
            prefix: "192.0.2.0/24".parse().unwrap(),
            peer_address: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))),
            peer_type: PeerType::External,
            next_hop: None,
            as_path: vec![],
            origin: Origin::Igp,
            local_pref: None,
            med: None,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            atomic_aggregate: false,
            aggregator: None,
            next_hop_required: false,
            advertised_next_hops: Vec::new(),
        }
    }

    fn make_route_full() -> Route {
        Route {
            prefix: "10.0.0.0/8".parse().unwrap(),
            peer_address: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))),
            peer_type: PeerType::Internal,
            next_hop: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))),
            as_path: vec![AsSegment {
                kind: AsSegmentType::Sequence,
                asns: vec![65001, 65002],
            }],
            origin: Origin::Egp,
            local_pref: Some(100),
            med: Some(50),
            communities: vec![(65001 << 16) | 0x64],
            large_communities: vec![LargeCommunity {
                global_admin: 65001,
                local_data1: 1,
                local_data2: 2,
            }],
            extended_communities: vec![[0x00, 0x02, 0xFD, 0xE9, 0x00, 0x00, 0x00, 0x64]],
            atomic_aggregate: true,
            aggregator: Some(Aggregator {
                asn: 65001,
                address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            }),
            next_hop_required: false,
            advertised_next_hops: Vec::new(),
        }
    }

    #[test]
    fn print_route_table_empty() {
        print_route_table(&[]);
    }

    #[test]
    fn print_route_table_minimal() {
        print_route_table(&[make_route_minimal()]);
    }

    #[test]
    fn print_route_table_full_attrs() {
        print_route_table(&[make_route_full()]);
    }

    #[test]
    fn print_route_detail_minimal() {
        // No next-hop, no path attrs, no optional fields.
        print_route_detail(&make_route_minimal());
    }

    #[test]
    fn print_route_detail_full() {
        // Exercises communities, large_communities, atomic_aggregate, aggregator.
        print_route_detail(&make_route_full());
    }

    #[test]
    fn print_route_detail_incomplete_origin() {
        let mut r = make_route_minimal();
        r.origin = Origin::Incomplete;
        print_route_detail(&r);
    }

    #[test]
    fn print_route_detail_internal_peer_type() {
        let mut r = make_route_minimal();
        r.peer_type = PeerType::Internal;
        print_route_detail(&r);
    }

    // ── Watch event output ────────────────────────────────────────────────────

    // Expected lines follow the examples in each printer's doc comment.

    #[test]
    fn route_event_lines_name_the_event_and_its_prefix() {
        let route = make_route_minimal();
        let local = Route {
            peer_address: None,
            ..route.clone()
        };
        for (event, words) in [
            (RouteEvent::EndInitial, vec!["END_INITIAL"]),
            (
                RouteEvent::Current(route.clone()),
                vec!["CURRENT", "192.0.2.0/24", "via", "10.0.0.1"],
            ),
            (
                RouteEvent::Announced(local),
                vec!["ANNOUNCED", "192.0.2.0/24", "via", "local"],
            ),
            (
                RouteEvent::Withdrawn(route.prefix.clone()),
                vec!["WITHDRAWN", "192.0.2.0/24"],
            ),
        ] {
            let line = route_event_line(&event);
            assert_eq!(line.split_whitespace().collect::<Vec<_>>(), words);
            print_route_event(&event);
        }
        // The prefix column is padded.
        assert!(
            route_event_line(&RouteEvent::Current(route)).contains("192.0.2.0/24           via")
        );
    }

    /// A removal used to print as `CHANGED`.
    #[test]
    fn peer_event_lines_name_the_event() {
        let up = make_peer(SessionState::Established, Some(PeerType::External));
        let down = make_peer(SessionState::Idle, None);
        for (event, label, state) in [
            (PeerEvent::Current(up.clone()), "CURRENT", "Established"),
            (PeerEvent::Changed(down.clone()), "CHANGED", "Idle"),
            (PeerEvent::Removed(down), "REMOVED", "Idle"),
        ] {
            let line = peer_event_line(&event);
            let words: Vec<_> = line.split_whitespace().collect();
            assert_eq!((words[0], words[3]), (label, state), "{line}");
            print_peer_event(&event);
        }
        assert_eq!(peer_event_line(&PeerEvent::EndInitial), "END_INITIAL");
    }

    /// "none" for no limit, and no room given then; the room is what the API
    /// defines, and never below 0.
    #[test]
    fn origination_limits_show_no_limit_and_the_room() {
        let limit = |max_routes, originated, in_progress| OriginationLimit {
            max_routes,
            originated,
            in_progress,
        };
        let lines = |ipv4, ipv6| {
            origination_limit_lines(&OriginationLimits {
                daemon_instance_id: ironbgp_client::types::DaemonInstanceId("one".to_owned()),
                ipv4,
                ipv6,
            })
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        assert_eq!(
            lines(limit(Some(100), 60, 15), limit(None, 7, 0)),
            [
                "FAMILY LIMIT ORIGINATED IN-PROGRESS ROOM",
                "ipv4 100 60 15 25",
                "ipv6 none 7 0 \u{2014}",
            ]
        );
        assert_eq!(
            lines(limit(Some(2), 1, 2), limit(Some(1), 1, 0))[1..],
            ["ipv4 2 1 2 0", "ipv6 1 1 0 0"]
        );
    }

    #[test]
    fn print_rpki_status_disabled() {
        print_rpki_status(&ironbgp_client::types::RpkiStatus {
            enabled: false,
            connected: false,
            rtr_version: String::new(),
            serial: None,
            roa_count: 0,
            last_update_unix: None,
            last_error: None,
        });
    }

    #[test]
    fn print_rpki_status_enabled_connected_with_error() {
        print_rpki_status(&ironbgp_client::types::RpkiStatus {
            enabled: true,
            connected: true,
            rtr_version: "1".to_string(),
            serial: Some(42),
            roa_count: 1000,
            last_update_unix: Some(1_700_000_000),
            last_error: Some("connection reset".to_string()),
        });
    }

    #[test]
    fn print_roa_validity_all_variants() {
        print_roa_validity(
            "192.0.2.0/24",
            65001,
            ironbgp_client::types::RoaValidity::Valid,
        );
        print_roa_validity(
            "192.0.2.0/24",
            65001,
            ironbgp_client::types::RoaValidity::Invalid,
        );
        print_roa_validity(
            "192.0.2.0/24",
            65001,
            ironbgp_client::types::RoaValidity::NotFound,
        );
    }
}
