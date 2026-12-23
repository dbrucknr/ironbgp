//! Each daemon's configuration for the reference mode, and its networks.
//!
//! Every daemon gets the same setup: AS 65002, router ID 10.255.255.2, four
//! passive, directly connected eBGP sessions over IPv4 (three senders, one
//! receiver) that carry IPv4 and IPv6 unicast, import and export everything,
//! no kernel route installation, no graceful restart. Where a daemon's
//! default departs from the RFC and it has a setting, the setting is used;
//! HEADTOHEAD.md lists each one.

use std::{
    fmt::Write as _,
    net::{Ipv4Addr, Ipv6Addr},
};

use super::cases::{Policy, RECEIVER_AS, SENDERS, Scenario};
use crate::configs::{DAEMON_AS, File, Kind, PORT, file, frr_files};

/// One link: a Docker network with the harness (the network's gateway, an
/// address of this host) at one end and the daemon at the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    third: u8,
}

/// The links of a daemon: one per sender, in order of address, then the
/// receiver's.
pub const LINKS: usize = SENDERS + 1;
pub const RECEIVER: usize = SENDERS;

/// Daemon number `daemon`'s links, from 198.18.0.0/15 (RFC 2544
/// benchmarking) and a unique local IPv6 prefix.
pub fn links(daemon: usize) -> [Link; LINKS] {
    std::array::from_fn(|i| Link {
        third: u8::try_from(100 + daemon * LINKS + i).expect("few daemons"),
    })
}

impl Link {
    fn v4(self, host: u8) -> Ipv4Addr {
        Ipv4Addr::new(198, 18, self.third, host)
    }
    fn v6(self, host: u16) -> Ipv6Addr {
        Ipv6Addr::new(0xfd7a, 0x6832, 0x6872, self.third.into(), 0, 0, 0, host)
    }
    pub fn subnets(self) -> [String; 2] {
        [format!("{}/24", self.v4(0)), format!("{}/64", self.v6(0))]
    }
    pub fn harness_v4(self) -> Ipv4Addr {
        self.v4(1)
    }
    pub fn harness_v6(self) -> Ipv6Addr {
        self.v6(1)
    }
    pub fn daemon_v4(self) -> Ipv4Addr {
        self.v4(2)
    }
    pub fn daemon_v6(self) -> Ipv6Addr {
        self.v6(2)
    }
}

/// Why `kind` cannot run a scenario with `policy`, if it cannot.
pub fn not_expressible(kind: Kind, policy: Policy) -> Option<&'static str> {
    (kind == Kind::Ironbgpd && policy != Policy::None).then_some(
        "ironbgpd has no setting for a per-peer policy term: only an accept or reject default",
    )
}

/// The files `kind` runs `s` from.
pub fn files(kind: Kind, s: &Scenario, links: [Link; LINKS]) -> Vec<File> {
    let mut peers: Vec<(Link, u32)> = links
        .into_iter()
        .zip(s.speakers.iter().map(|p| p.asn))
        .collect();
    peers.push((links[RECEIVER], RECEIVER_AS));
    match kind {
        Kind::Ironbgpd => vec![file(
            "ironbgpd.toml",
            Some("/etc/ironbgpd.toml"),
            ironbgpd(&peers),
        )],
        Kind::Bird => vec![file(
            "bird.conf",
            Some("/etc/bird/bird.conf"),
            bird(&peers, s.policy),
        )],
        Kind::Frr => frr_files(frr(&peers, s.policy)),
        Kind::Gobgp => vec![file(
            "gobgpd.conf",
            Some("/etc/gobgp/gobgpd.conf"),
            gobgp(&peers, s.policy),
        )],
        k => unreachable!("{} does not run in the reference mode", k.name()),
    }
}

/// `local_ipv6`: the IPv6 next hop toward the receiver, whose session is
/// over IPv4.
fn ironbgpd(peers: &[(Link, u32)]) -> String {
    let mut c = format!(
        "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.2\"\nbgp_port = {PORT}\n\
         grpc_port = 51200\nfib_install = false\nlocal_ipv6 = \"{}\"\n",
        peers[RECEIVER].0.daemon_v6()
    );
    for (link, asn) in peers {
        let _ = write!(
            c,
            "\n[[peers]]\naddress = \"{}\"\nremote_as = {asn}\nimport_default = \"accept\"\n\
             export_default = \"accept\"\n",
            link.harness_v4()
        );
    }
    c
}

fn bird(peers: &[(Link, u32)], policy: Policy) -> String {
    let export = match policy {
        Policy::None => "accept;",
        Policy::EditCommunities => {
            "bgp_community.delete((65000,666)); bgp_community.add((65002,100)); accept;"
        }
        Policy::ReplaceCommunities => {
            "bgp_community = -empty-; bgp_community.add((65002,100)); accept;"
        }
    };
    let mut c = format!(
        "router id 10.255.255.2;\nlog stderr all;\nprotocol device {{ }}\n\
         filter to_peers {{ {export} }}\n\
         template bgp speaker {{\n  passive on;\n  direct;\n\
         \x20 ipv4 {{ import all; export filter to_peers; }};\n\
         \x20 ipv6 {{ import all; export filter to_peers; }};\n}}\n"
    );
    for (i, (link, asn)) in peers.iter().enumerate() {
        let _ = writeln!(
            c,
            "protocol bgp p{i} from speaker {{ local {} port {PORT} as {DAEMON_AS}; \
             neighbor {} as {asn}; }}",
            link.daemon_v4(),
            link.harness_v4()
        );
    }
    c
}

/// - `bgp bestpath compare-routerid`: without it FRR keeps the oldest of two
///   external routes (RFC 5004) and never compares identifiers.
/// - `no bgp ebgp-requires-policy`: accept and send without a policy.
fn frr(peers: &[(Link, u32)], policy: Policy) -> String {
    let route_map = match policy {
        Policy::None => "route-map TO-PEERS permit 10\nexit\n",
        Policy::EditCommunities => {
            "bgp community-list standard REMOVED seq 5 permit 65000:666\n!\n\
             route-map TO-PEERS permit 10\n set comm-list REMOVED delete\n\
             \x20set community 65002:100 additive\nexit\n"
        }
        Policy::ReplaceCommunities => {
            "route-map TO-PEERS permit 10\n set community 65002:100\nexit\n"
        }
    };
    let mut c = format!(
        "frr defaults traditional\nhostname h2h\nlog stdout informational\nbgp no-rib\n!\n\
         {route_map}!\n\
         router bgp {DAEMON_AS}\n bgp router-id 10.255.255.2\n no bgp ebgp-requires-policy\n\
         \x20bgp bestpath compare-routerid\n"
    );
    for (link, asn) in peers {
        let peer = link.harness_v4();
        let _ = write!(
            c,
            " neighbor {peer} remote-as {asn}\n neighbor {peer} passive\n"
        );
    }
    for family in ["ipv4", "ipv6"] {
        let _ = writeln!(c, " address-family {family} unicast");
        for (link, _) in peers {
            let peer = link.harness_v4();
            let _ = write!(
                c,
                "  neighbor {peer} activate\n  neighbor {peer} route-map TO-PEERS out\n"
            );
        }
        c.push_str(" exit-address-family\n");
    }
    c.push_str("exit\n!\n");
    c
}

/// - `external-compare-router-id`: without it `GoBGP` keeps the older of two
///   external routes, as FRR does.
/// - `treat-as-withdraw`: `GoBGP`'s setting for RFC 7606. With it `false`,
///   4.12.0 gave the same result in every scenario (2026-12-23).
fn gobgp(peers: &[(Link, u32)], policy: Policy) -> String {
    let mut c = format!(
        "[global.config]\n  as = {DAEMON_AS}\n  router-id = \"10.255.255.2\"\n  port = {PORT}\n\
         [global.route-selection-options.config]\n  external-compare-router-id = true\n\
         [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
         \x20 default-export-policy = \"accept-route\"\n"
    );
    let statement = |name: &str, option: &str, community: &str| {
        format!(
            "  [[policy-definitions.statements]]\n    name = \"{name}\"\n\
             \x20   [policy-definitions.statements.actions.bgp-actions.set-community]\n\
             \x20     options = \"{option}\"\n\
             \x20     [policy-definitions.statements.actions.bgp-actions.set-community.\
             set-community-method]\n\
             \x20       communities-list = [\"{community}\"]\n"
        )
    };
    let statements = match policy {
        Policy::None => String::new(),
        Policy::EditCommunities => {
            statement("remove", "remove", "65000:666") + &statement("add", "add", "65002:100")
        }
        Policy::ReplaceCommunities => statement("replace", "replace", "65002:100"),
    };
    if !statements.is_empty() {
        c.push_str("  export-policy-list = [\"to-peers\"]\n");
        let _ = write!(
            c,
            "\n[[policy-definitions]]\n  name = \"to-peers\"\n{statements}"
        );
    }
    for (link, asn) in peers {
        let _ = write!(
            c,
            "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {asn}\n\
             \x20 [neighbors.transport.config]\n    passive-mode = true\n    local-address = \"{}\"\n\
             \x20 [neighbors.error-handling.config]\n    treat-as-withdraw = true\n",
            link.harness_v4(),
            link.daemon_v4()
        );
        for family in ["ipv4-unicast", "ipv6-unicast"] {
            let _ = write!(
                c,
                "  [[neighbors.afi-safis]]\n    [neighbors.afi-safis.config]\n\
                 \x20     afi-safi-name = \"{family}\"\n"
            );
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reference::cases;

    fn text(kind: Kind, s: &Scenario) -> String {
        files(kind, s, links(1))
            .into_iter()
            .map(|f| f.text)
            .collect()
    }

    /// Every speaker is a neighbour of every daemon, with the scenario's AS.
    #[test]
    fn every_daemon_knows_every_speaker() {
        let s = &cases::all()[2];
        assert_eq!(s.speakers[0].asn, s.speakers[1].asn, "the MED scenario");
        for kind in Kind::REFERENCE {
            let c = text(kind, s);
            for (link, asn) in links(1)
                .iter()
                .zip([65101, 65101, 65103, RECEIVER_AS].map(|a: u32| a.to_string()))
            {
                let addr = link.harness_v4().to_string();
                let at = c.find(&addr).unwrap_or_else(|| panic!("{kind:?}: {addr}"));
                assert!(
                    c[at..].lines().take(2).any(|l| l.contains(&asn)),
                    "{kind:?}: {addr} in AS {asn}\n{c}"
                );
            }
        }
    }

    /// The settings that bring a daemon to the RFC's behaviour, each
    /// explained in HEADTOHEAD.md.
    #[test]
    fn rfc_settings_are_present() {
        let s = &cases::all()[0];
        let frr = text(Kind::Frr, s);
        assert!(frr.contains(" bgp bestpath compare-routerid\n"), "{frr}");
        assert!(frr.contains(" no bgp ebgp-requires-policy\n"), "{frr}");
        let gobgp = text(Kind::Gobgp, s);
        assert!(gobgp.contains("external-compare-router-id = true"));
        assert_eq!(gobgp.matches("treat-as-withdraw = true").count(), LINKS);
    }

    #[test]
    fn a_policy_is_in_the_config_or_the_scenario_is_not_run() {
        for s in cases::all().iter().filter(|s| s.policy != Policy::None) {
            for kind in Kind::REFERENCE {
                if not_expressible(kind, s.policy).is_none() {
                    let c = text(kind, s);
                    assert!(
                        c.contains("65002:100") || c.contains("(65002,100)"),
                        "{kind:?}\n{c}"
                    );
                }
            }
            assert!(not_expressible(Kind::Ironbgpd, s.policy).is_some());
        }
    }

    /// No two daemons share a subnet, and `A`'s address is the lowest.
    #[test]
    fn links_are_distinct_and_in_order_of_address() {
        let all: Vec<Link> = (0..Kind::REFERENCE.len()).flat_map(links).collect();
        assert!(
            all.windows(2)
                .all(|w| w[0].harness_v4() < w[1].harness_v4())
        );
    }
}
