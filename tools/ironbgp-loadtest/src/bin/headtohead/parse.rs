//! Reading each daemon's answers: the table size, and which sentinels a
//! lookup found. Pure text functions, so each is tested against the
//! daemon's real output format.

use std::collections::BTreeSet;

use crate::configs::{Kind, loader_addr, sentinel};

/// The number after the first `key` in `text`.
pub fn number_after(text: &str, key: &str) -> Option<u64> {
    let rest = &text[text.find(key)? + key.len()..];
    rest.trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The table size in a daemon's answer to [`table_size_command`]: best
/// routes (one per destination) for BIRD, FRR, `GoBGP` and `RustyBGP`;
/// destinations holding any route for `OpenBGPD` and Holo, which report no
/// cheaper count of best routes.
pub fn table_size(kind: Kind, out: &str) -> Result<u64, String> {
    let n = match kind {
        Kind::Ironbgpd => unreachable!("ironbgpd is read over gRPC"),
        Kind::Exabgp => return Err("ExaBGP has no table to read".into()),
        // "N of M routes for K networks in table master4": N, the best
        // routes the command's filter selects. K would also count a route
        // BIRD learns from the kernel.
        Kind::Bird => out
            .lines()
            .find(|l| l.contains("master4"))
            .and_then(|l| l.split_whitespace().next()?.parse().ok()),
        Kind::Frr => number_after(out, "\"ribCount\":"),
        Kind::Gobgp | Kind::Rustybgp => number_after(out, "Destination:"),
        // "RDE memory statistics", then per address family
        // "   1097778 IPv4 unicast network entries using 50.3M of memory";
        // no such line while the table is empty.
        Kind::Openbgpd => {
            if out.contains("RDE memory statistics") {
                Some(
                    out.lines()
                        .find(|l| l.contains("IPv4 unicast network entries"))
                        .and_then(|l| number_after(l, ""))
                        .unwrap_or(0),
                )
            } else {
                None
            }
        }
        // `show state ... format json`: {"...": {"total-prefixes": N}}, or
        // no leaf while the instance has no table yet.
        Kind::Holo => {
            if out.trim_start().starts_with('{') {
                Some(number_after(out, "\"total-prefixes\":").unwrap_or(0))
            } else {
                None
            }
        }
    };
    n.ok_or_else(|| format!("no table size in {out:?}"))
}

/// The command, run in the daemon's container, whose answer
/// [`table_size`] reads.
pub fn table_size_command(kind: Kind) -> Vec<String> {
    let v = |s: &[&str]| s.iter().map(ToString::to_string).collect();
    match kind {
        Kind::Ironbgpd | Kind::Exabgp => Vec::new(),
        // Best routes learned over BGP (inbound) or configured (an
        // outbound sender), not the host's routes, such as its default
        // route, which the inbound configuration learns from the kernel to
        // resolve next hops. That route appears about a second after start,
        // so counting it would change the count during a run.
        Kind::Bird => v(&[
            "birdc",
            "show",
            "route",
            "primary",
            "where",
            "source",
            "~",
            "[",
            "RTS_BGP,",
            "RTS_STATIC",
            "]",
            "count",
        ]),
        Kind::Frr => v(&["vtysh", "-c", "show bgp ipv4 unicast summary json"]),
        Kind::Gobgp | Kind::Rustybgp => v(&["gobgp", "global", "rib", "summary"]),
        Kind::Openbgpd => v(&["bgpctl", "show", "rib", "memory"]),
        // The `global` container: holod rejects a path to a leaf ("Invalid
        // YANG data path"). It holds only counters, and the IPv4 one comes
        // first.
        Kind::Holo => holo_cli(&format!("show state xpath {HOLO_BGP}/global format json")),
    }
}

/// A command that answers once the daemon's control interface does, before
/// it is configured: for every daemon but Holo, [`table_size_command`]. Holo
/// has no BGP instance to ask about until `holo-cli --file` has committed
/// one, so its running configuration is read instead.
pub fn ready_command(kind: Kind) -> Vec<String> {
    if kind == Kind::Holo {
        holo_cli("show running format json")
    } else {
        table_size_command(kind)
    }
}

/// Whether the answer to [`ready_command`] shows the daemon answering. Holo's
/// CLI reports a failed request on standard output with exit status 0,
/// starting with `%`.
pub fn ready(kind: Kind, out: &str) -> bool {
    if kind == Kind::Holo {
        out.trim_start().starts_with('{')
    } else {
        table_size(kind, out).is_ok()
    }
}

/// Holo's BGP instance in the state tree.
const HOLO_BGP: &str = "/ietf-routing:routing/control-plane-protocols/control-plane-protocol[type='ietf-bgp:bgp'][name='main']/ietf-bgp:bgp";

/// `holo-cli` running one command.
pub fn holo_cli(command: &str) -> Vec<String> {
    vec![
        "holo-cli".into(),
        "--no-pager".into(),
        "-c".into(),
        command.into(),
    ]
}

/// A shell script that looks up each of the first `peers` sentinels
/// exactly, so the poll does not walk the table (a `where` filter or
/// `longer-prefixes` would load the daemon on every poll).
///
/// Holo's Loc-RIB is keyed by prefix, origin (the peer's address) and path
/// ID (`ietf-bgp-rib`); a lookup by fewer keys finds nothing. Its lookup by
/// key does walk its Loc-RIB (`lookup_list_entry` in
/// `holo-northbound/src/state.rs` searches the list in order), so the harness
/// runs it only once Holo's table has stopped growing; see `converge`.
pub fn sentinel_script(kind: Kind, peers: usize) -> String {
    let lines: String = (0..peers)
        .map(|i| {
            let p = format!("{}/32", sentinel(i));
            match kind {
                Kind::Bird => format!("birdc show route {p};"),
                Kind::Frr => format!("vtysh -c 'show bgp ipv4 unicast {p}';"),
                Kind::Gobgp | Kind::Rustybgp => format!("gobgp global rib {p};"),
                Kind::Openbgpd => format!("bgpctl show rib {p};"),
                Kind::Holo => format!(
                    "holo-cli --no-pager -c \"show state xpath {HOLO_BGP}/rib/afi-safis/afi-safi[name='iana-bgp-types:ipv4-unicast']/ipv4-unicast/loc-rib/routes/route[prefix='{p}'][origin='{}'][path-id='0'] format json\";",
                    loader_addr(i)
                ),
                Kind::Ironbgpd | Kind::Exabgp => unreachable!("no sentinel lookups for {kind:?}"),
            }
        })
        .collect();
    format!("{lines} true")
}

/// How many of the first `peers` sentinels `out` shows. A daemon prints the
/// prefix only when it has the route: BIRD, FRR, `GoBGP` and `OpenBGPD` print
/// a header or "Network not in table" otherwise, Holo an empty object.
pub fn sentinels_in(out: &str, peers: usize) -> usize {
    let words: BTreeSet<&str> = out
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | ',' | '{' | '}' | '[' | ']'))
        .collect();
    (0..peers)
        .filter(|&i| words.contains(format!("{}/32", sentinel(i)).as_str()))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_after_reads_the_first_number_past_the_key() {
        assert_eq!(
            number_after("Destination: 1097778, Path: 2", "Destination:"),
            Some(1_097_778)
        );
        assert_eq!(number_after("no key here", "Destination:"), None);
        assert_eq!(number_after("Destination: none", "Destination:"), None);
    }

    /// BIRD's count is the BGP routes alone: the host's default route,
    /// learned from the kernel about a second after start, is in the
    /// table's totals but not in the count. BIRD 3.4.1's answer, read during
    /// a 20,000-route inbound run (20,000 routes and one sentinel), after the
    /// default route had appeared.
    #[test]
    fn bird_count_leaves_out_the_kernel_default_route() {
        let after = "BIRD 3.4.1 ready.\n20001 of 20002 routes for 20002 networks in table master4\n\
                     0 of 0 routes for 0 networks in table master6\n\
                     Total: 20001 of 20002 routes for 20002 networks in 2 tables\n";
        let before =
            "BIRD 3.4.1 ready.\n20001 of 20001 routes for 20001 networks in table master4\n";
        assert_eq!(table_size(Kind::Bird, after), Ok(20_001));
        assert_eq!(table_size(Kind::Bird, before), Ok(20_001));
        let cmd = table_size_command(Kind::Bird).join(" ");
        assert!(
            cmd.contains("primary where source ~ [ RTS_BGP, RTS_STATIC ] count"),
            "{cmd}"
        );
    }

    /// Each daemon's real output format (BIRD 3.4.1, FRR 10.7.1, `GoBGP`
    /// 4.12.0, `OpenBGPD` 9.3, Holo 0.9.0), and an error message, which must
    /// not read as a size.
    #[test]
    fn table_size_reads_each_daemons_format() {
        let bird = "BIRD 3.4.1 ready.\n1097778 of 1097779 routes for 1097779 networks in table master4\n\
                    0 of 0 routes for 0 networks in table master6\nTotal: 1097778 of 1097779 routes for 1097779 networks in 2 tables\n";
        assert_eq!(table_size(Kind::Bird, bird), Ok(1_097_778));
        let frr = r#"{"ipv4Unicast":{"routerId":"10.255.255.2","as":65002,"ribCount":1097778,"ribMemory":1}}"#;
        assert_eq!(table_size(Kind::Frr, frr), Ok(1_097_778));
        let gobgp = "Table ipv4-unicast\nDestination: 1097778, Path: 1097778\n";
        assert_eq!(table_size(Kind::Gobgp, gobgp), Ok(1_097_778));
        assert_eq!(table_size(Kind::Rustybgp, gobgp), Ok(1_097_778));
        let obgpd = "RDE memory statistics\n   1097778 IPv4 unicast network entries using 50.3M of memory\n\
                     \x20  2195556 rib entries using 134M of memory\n";
        assert_eq!(table_size(Kind::Openbgpd, obgpd), Ok(1_097_778));
        let obgpd_empty = "RDE memory statistics\n         0 rib entries using 0B of memory\n";
        assert_eq!(table_size(Kind::Openbgpd, obgpd_empty), Ok(0));
        // `show state xpath .../ietf-bgp:bgp/global format json`, from
        // holod 0.9.0: the IPv4 count comes before the total.
        let holo = r#"{"ietf-routing:routing": {"control-plane-protocols": {"control-plane-protocol": [{"type": "ietf-bgp:bgp", "name": "main", "ietf-bgp:bgp": {"global": {"afi-safis": {"afi-safi": [{"name": "iana-bgp-types:ipv4-unicast", "statistics": {"total-prefixes": 1097778}}]}, "statistics": {"total-prefixes": 1097779}}}}]}}}"#;
        assert_eq!(table_size(Kind::Holo, holo), Ok(1_097_778));
        let failed = "% failed to fetch state data: status: InvalidArgument, message: \"Invalid YANG data path\"";
        assert!(table_size(Kind::Holo, failed).is_err());
        assert_eq!(table_size(Kind::Holo, "{\n}\n"), Ok(0));

        for kind in [
            Kind::Bird,
            Kind::Frr,
            Kind::Gobgp,
            Kind::Openbgpd,
            Kind::Holo,
        ] {
            let e = table_size(kind, "connect: No such file or directory").unwrap_err();
            assert!(e.contains("no table size"), "{kind:?}: {e}");
        }
    }

    /// A lookup counts a sentinel only when the answer names that exact
    /// prefix: "not in table" answers, an empty object and another peer's
    /// sentinel do not count.
    #[test]
    fn sentinels_in_counts_only_exact_prefixes() {
        let bird =
            "Table master4:\n198.18.0.1/32        unicast [l0 12:00:00.000] * (100) [AS65101i]\n";
        assert_eq!(sentinels_in(bird, 2), 1);
        let obgpd = "flags: * = Valid, > = Selected\n\n   *>    198.18.1.1/32       192.0.2.1    100     0 65102 i\n";
        assert_eq!(sentinels_in(obgpd, 2), 1);
        assert_eq!(
            sentinels_in(obgpd, 1),
            0,
            "peer 1's sentinel is not peer 0's"
        );
        let holo =
            r#"{"ietf-bgp:loc-rib":{"routes":{"route":[{"prefix":"198.18.0.1/32","path-id":0}]}}}"#;
        assert_eq!(sentinels_in(holo, 1), 1);
        assert_eq!(sentinels_in("{\n}\n{\n}\n", 2), 0);
        assert_eq!(sentinels_in("% Network not in table\n", 1), 0);
        // 198.18.1.1/32 must not be found inside 198.18.11.1/32.
        assert_eq!(sentinels_in("198.18.11.1/32 x", 2), 0);
    }

    /// Holo is ready when its CLI returns data, not the `%` line it prints
    /// (exit status 0) when a request fails; the others when their table
    /// size reads.
    #[test]
    fn ready_reads_holos_cli_failures_as_not_ready() {
        assert!(ready(Kind::Holo, "{\n}\n"));
        assert!(!ready(
            Kind::Holo,
            "% failed to fetch running configuration"
        ));
        assert!(!ready(Kind::Holo, ""));
        assert!(ready(
            Kind::Gobgp,
            "Table ipv4-unicast\nDestination: 0, Path: 0\n"
        ));
        assert!(!ready(Kind::Gobgp, "rpc error: connection refused"));
        assert_eq!(ready_command(Kind::Holo)[3], "show running format json");
        assert_eq!(ready_command(Kind::Bird), table_size_command(Kind::Bird));
    }

    #[test]
    fn sentinel_scripts_look_up_each_prefix_exactly() {
        let s = sentinel_script(Kind::Openbgpd, 2);
        assert_eq!(
            s,
            "bgpctl show rib 198.18.0.1/32;bgpctl show rib 198.18.1.1/32; true"
        );
        let s = sentinel_script(Kind::Rustybgp, 1);
        assert_eq!(s, "gobgp global rib 198.18.0.1/32; true");
        let s = sentinel_script(Kind::Holo, 1);
        assert!(
            s.contains("loc-rib/routes/route[prefix='198.18.0.1/32'][origin='127.0.0.2'][path-id='0'] format json"),
            "{s}"
        );
        for kind in [Kind::Bird, Kind::Frr, Kind::Gobgp, Kind::Openbgpd] {
            let s = sentinel_script(kind, 3);
            assert!(
                !s.contains("longer") && !s.contains("where"),
                "{kind:?}: {s}"
            );
        }
    }
}
