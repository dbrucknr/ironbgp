//! Each daemon's configuration for the inbound workload: the files the
//! harness writes into the run's directory, and where each is mounted.
//!
//! Every daemon gets the same setup, as far as it allows: AS 65002, router ID
//! 10.255.255.2, one passive eBGP multihop session per simulated peer, import
//! everything, export nothing, no kernel route installation, next hops
//! resolvable through a default route. Non-default settings are explained in
//! HEADTOHEAD.md ("Configuration").

use std::{fmt::Write as _, net::Ipv4Addr};

/// The daemon's AS. Private (RFC 6996).
pub const DAEMON_AS: u32 = 65002;
/// The port every daemon but Holo listens on.
pub const PORT: u16 = 1179;
/// Holo v0.9.0 listens on the BGP port only (`BGP_PORT` in
/// `holo-bgp/src/network.rs`, not configurable).
pub const HOLO_PORT: u16 = 179;

/// Simulated peer `i`'s address: 127.0.0.2, 127.0.0.3, …
pub fn loader_addr(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, 2 + u8::try_from(i).expect("at most 250 peers"))
}
/// Simulated peer `i`'s AS: 65101, 65102, … (private, RFC 6996).
pub fn loader_as(i: usize) -> u32 {
    65101 + u32::try_from(i).expect("peer index")
}
/// Peer `i`'s sentinel route, sent last (RFC 2544 benchmarking space).
pub fn sentinel(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(198, 18, u8::try_from(i).expect("peer index"), 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ironbgpd,
    Bird,
    Frr,
    Gobgp,
    Openbgpd,
    Rustybgp,
    Holo,
    /// Outbound only: `ExaBGP` keeps no RIB of what it receives.
    Exabgp,
}

impl Kind {
    pub const ALL: [Self; 8] = [
        Self::Ironbgpd,
        Self::Bird,
        Self::Frr,
        Self::Gobgp,
        Self::Openbgpd,
        Self::Rustybgp,
        Self::Holo,
        Self::Exabgp,
    ];
    /// The daemons the inbound mode runs: every one that keeps a RIB of
    /// what it receives.
    pub const INBOUND: [Self; 7] = [
        Self::Ironbgpd,
        Self::Bird,
        Self::Frr,
        Self::Gobgp,
        Self::Openbgpd,
        Self::Rustybgp,
        Self::Holo,
    ];
    /// The daemons the outbound mode runs. Holo is left out: its by-key
    /// state lookups walk the table (see `parse.rs`), and it was not in the
    /// outbound scope.
    pub const OUTBOUND: [Self; 7] = [
        Self::Ironbgpd,
        Self::Bird,
        Self::Frr,
        Self::Gobgp,
        Self::Openbgpd,
        Self::Exabgp,
        Self::Rustybgp,
    ];
    /// The daemons the reference mode compares.
    pub const REFERENCE: [Self; 4] = [Self::Ironbgpd, Self::Bird, Self::Frr, Self::Gobgp];

    pub fn parse(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|k| k.name() == s)
            .ok_or_else(|| {
                format!(
                    "unknown daemon {s:?}; one of {}",
                    Self::ALL.map(Self::name).join(",")
                )
            })
    }
    /// The name `--daemons` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ironbgpd => "ironbgpd",
            Self::Bird => "bird",
            Self::Frr => "frr",
            Self::Gobgp => "gobgp",
            Self::Openbgpd => "openbgpd",
            Self::Rustybgp => "rustybgp",
            Self::Holo => "holo",
            Self::Exabgp => "exabgp",
        }
    }
    pub fn container(self) -> &'static str {
        match self {
            Self::Ironbgpd => "",
            Self::Bird => "h2h-bird",
            Self::Frr => "h2h-frr",
            Self::Gobgp => "h2h-gobgp",
            Self::Openbgpd => "h2h-openbgpd",
            Self::Rustybgp => "h2h-rustybgp",
            Self::Holo => "h2h-holo",
            Self::Exabgp => "h2h-exabgp",
        }
    }
    /// The BGP process's name (`/proc/<pid>/comm`). `OpenBGPD` runs several
    /// processes of this name (parent, session engine, route decision
    /// engine, RTR); every one is measured.
    pub fn process(self) -> &'static str {
        match self {
            Self::Ironbgpd => "ironbgpd",
            Self::Bird => "bird",
            Self::Frr | Self::Openbgpd => "bgpd",
            Self::Gobgp => "gobgpd",
            Self::Rustybgp => "rustybgpd",
            Self::Holo => "holod",
            // ExaBGP's zipapp runs in the interpreter.
            Self::Exabgp => "python3",
        }
    }
    pub fn port(self) -> u16 {
        if self == Self::Holo { HOLO_PORT } else { PORT }
    }
}

/// What a daemon's configuration depends on.
#[derive(Clone, Debug)]
pub struct Setup {
    /// The address it listens on.
    pub addr: Ipv4Addr,
    pub peers: usize,
    /// FRR only: `bgp input-queue-limit`.
    pub frr_input_queue_limit: Option<u32>,
}

/// One file to write into the run's directory, and where the container sees
/// it (`None`: not mounted, read by the harness itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub name: &'static str,
    pub mount: Option<&'static str>,
    pub text: String,
}

pub fn file(name: &'static str, mount: Option<&'static str>, text: String) -> File {
    File { name, mount, text }
}

/// The files `kind` runs from.
pub fn files(kind: Kind, s: &Setup) -> Vec<File> {
    match kind {
        Kind::Ironbgpd => vec![file("ironbgpd.toml", None, ironbgpd(s))],
        Kind::Bird => vec![file("bird.conf", Some("/etc/bird/bird.conf"), bird(s))],
        Kind::Frr => frr_files(frr(s)),
        // RustyBGP reads GoBGP's configuration format: the same file.
        Kind::Gobgp | Kind::Rustybgp => vec![file(
            "gobgpd.conf",
            Some("/etc/gobgp/gobgpd.conf"),
            gobgp(s),
        )],
        Kind::Openbgpd => vec![file("bgpd.conf", Some("/etc/bgpd.conf"), openbgpd(s))],
        Kind::Holo => vec![
            file("holod.toml", Some("/etc/holod.toml"), HOLOD_TOML.into()),
            file("holo.conf", Some("/etc/holo-h2h.conf"), holo(s)),
        ],
        Kind::Exabgp => unreachable!("ExaBGP runs outbound only (outbound.rs)"),
    }
}

/// The files FRR runs from, `conf` being its `frr.conf`.
pub fn frr_files(conf: String) -> Vec<File> {
    let daemons = "bgpd=yes\nvtysh_enable=yes\nzebra_options=\"  -A 127.0.0.1 -s 90000000\"\n\
                   mgmtd_options=\"  -A 127.0.0.1\"\nbgpd_options=\"   -A 127.0.0.1 -p 1179\"\n";
    vec![
        file("daemons", Some("/etc/frr/daemons"), daemons.into()),
        file("frr.conf", Some("/etc/frr/frr.conf"), conf),
        file(
            "vtysh.conf",
            Some("/etc/frr/vtysh.conf"),
            "service integrated-vtysh-config\n".into(),
        ),
    ]
}

pub fn ironbgpd(s: &Setup) -> String {
    let mut c = format!(
        "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.2\"\nbgp_port = {PORT}\n\
         grpc_port = 51200\nfib_install = false\n"
    );
    for i in 0..s.peers {
        let _ = write!(
            c,
            "\n[[peers]]\naddress = \"{}\"\nremote_as = {}\nimport_default = \"accept\"\nexport_default = \"reject\"\n",
            loader_addr(i),
            loader_as(i)
        );
    }
    c
}

fn bird(s: &Setup) -> String {
    let mut c = String::from(
        "router id 10.255.255.2;\nlog stderr { warning, error, fatal };\n\
         protocol device { }\n\
         # Host routes, so recursive next hops resolve via the default route; nothing exported.\n\
         protocol kernel { ipv4 { import all; export none; }; learn; }\n\
         template bgp loader {\n  local ADDR port 1179 as 65002;\n  multihop;\n  passive on;\n\
         \x20 ipv4 { import all; export none; };\n}\n",
    )
    .replace("ADDR", &s.addr.to_string());
    for i in 0..s.peers {
        let _ = writeln!(
            c,
            "protocol bgp l{i} from loader {{ neighbor {} as {}; }}",
            loader_addr(i),
            loader_as(i)
        );
    }
    c
}

fn frr(s: &Setup) -> String {
    let mut c = String::from(
        "frr defaults traditional\nhostname h2h\nip nht resolve-via-default\nbgp no-rib\nINPUTQ\
         route-map DENY deny 10\n!\n\
         router bgp 65002\n bgp router-id 10.255.255.2\n no bgp ebgp-requires-policy\n\
         \x20neighbor LOADERS peer-group\n neighbor LOADERS remote-as external\n\
         \x20neighbor LOADERS passive\n neighbor LOADERS ebgp-multihop 2\n",
    )
    .replace(
        "INPUTQ",
        &s.frr_input_queue_limit
            .map(|n| format!("bgp input-queue-limit {n}\n"))
            .unwrap_or_default(),
    );
    for i in 0..s.peers {
        let _ = writeln!(c, " neighbor {} peer-group LOADERS", loader_addr(i));
    }
    c.push_str(
        " address-family ipv4 unicast\n  neighbor LOADERS route-map DENY out\n exit-address-family\n!\n",
    );
    c
}

fn gobgp(s: &Setup) -> String {
    let addr = s.addr;
    let mut c = format!(
        "[global.config]\n  as = {DAEMON_AS}\n  router-id = \"10.255.255.2\"\n  port = {PORT}\n\
         \x20 local-address-list = [\"{addr}\"]\n\
         [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
         \x20 default-export-policy = \"reject-route\"\n"
    );
    for i in 0..s.peers {
        let _ = write!(
            c,
            "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {}\n\
             \x20 [neighbors.transport.config]\n    passive-mode = true\n    local-address = \"{}\"\n\
             \x20 [neighbors.ebgp-multihop.config]\n    enabled = true\n    multihop-ttl = 2\n",
            loader_addr(i),
            loader_as(i),
            addr
        );
    }
    c
}

/// `bgpd.conf(5)` of `OpenBGPD` 9.3.
///
/// - `fib-update no`: keep routes out of the kernel, like the others.
/// - `nexthop qualify via default`: next hops resolve through the host's
///   default route (by default only static or IGP routes qualify), as `BIRD's`
///   kernel `learn` and FRR's `ip nht resolve-via-default` do.
/// - `export none`: send nothing, like the others' export filters.
/// - `allow from any`: `OpenBGPD`'s filter default is deny.
fn openbgpd(s: &Setup) -> String {
    let mut c = format!(
        "AS {DAEMON_AS}\nrouter-id 10.255.255.2\nlisten on {} port {PORT}\n\
         fib-update no\nnexthop qualify via default\n\n\
         group \"loaders\" {{\n\tpassive\n\tmultihop 2\n\texport none\n",
        s.addr
    );
    for i in 0..s.peers {
        let _ = writeln!(
            c,
            "\tneighbor {} {{ remote-as {} }}",
            loader_addr(i),
            loader_as(i)
        );
    }
    c.push_str("}\n\nallow from any\n");
    c
}

/// holod's static configuration: gRPC on loopback only (gNMI off), logs on
/// standard output for `docker logs`, at the database path holod's own
/// image uses. No `tls` sections: holod requires every field of one that is
/// present, and both are off by default.
const HOLOD_TOML: &str = "user = \"holo\"\ngroup = \"holo\"\n\
database_path = \"/var/opt/holo/holo.db\"\n\n\
[logging.journald]\nenabled = false\n\
[logging.file]\nenabled = false\n\
[logging.stdout]\nenabled = true\nstyle = \"full\"\ncolors = false\n\n\
[event_recorder]\nenabled = false\n\n\
[plugins.grpc]\nenabled = true\naddress = \"127.0.0.1:50051\"\n\
[plugins.gnmi]\nenabled = false\naddress = \"127.0.0.1:10161\"\n";

/// Holo's running configuration in `holo-cli --file` syntax (YANG paths:
/// `ietf-routing`, `ietf-bgp`).
///
/// - A static default route to a blackhole: Holo resolves next hops only
///   through its own RIB (`nht_evaluate` in `holo-routing/src/rib.rs`), which
///   does not learn the kernel's routes; this plays the part of the host's
///   default route that BIRD, FRR and `OpenBGPD` resolve through.
/// - Passive, eBGP multihop TTL 2, accept on import, reject on export, as
///   for the others.
fn holo(s: &Setup) -> String {
    let mut c = String::from(
        "routing control-plane-protocols control-plane-protocol ietf-routing:static main\n\
         \x20static-routes ipv4 route 0.0.0.0/0\n\
         \x20 next-hop special-next-hop blackhole\n!\n\
         routing control-plane-protocols control-plane-protocol ietf-bgp:bgp main\n",
    );
    let _ = write!(
        c,
        " bgp global as {DAEMON_AS}\n bgp global identifier 10.255.255.2\n\
         \x20bgp global afi-safis afi-safi iana-bgp-types:ipv4-unicast\n"
    );
    for i in 0..s.peers {
        let _ = write!(
            c,
            " bgp neighbors neighbor {}\n  peer-as {}\n  transport passive-mode true\n\
             \x20 transport ebgp-multihop enabled true\n  transport ebgp-multihop multihop-ttl 2\n\
             \x20 afi-safis afi-safi iana-bgp-types:ipv4-unicast\n   enabled true\n\
             \x20  apply-policy default-import-policy accept-route\n\
             \x20  apply-policy default-export-policy reject-route\n",
            loader_addr(i),
            loader_as(i)
        );
    }
    c.push_str("!\n");
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(peers: usize) -> Setup {
        Setup {
            addr: Ipv4Addr::new(192, 0, 2, 10),
            peers,
            frr_input_queue_limit: None,
        }
    }

    fn text(kind: Kind, name: &str, s: &Setup) -> String {
        files(kind, s)
            .into_iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("{kind:?} writes no {name}"))
            .text
    }

    /// Each peer appears once, with its own AS, in every daemon's
    /// configuration: a peer missing from it would never establish, and the
    /// run would time out without saying why.
    #[test]
    fn every_daemon_configures_every_peer_with_its_as() {
        let s = setup(3);
        for kind in Kind::INBOUND {
            let all: String = files(kind, &s).into_iter().map(|f| f.text).collect();
            for i in 0..3 {
                let addr = loader_addr(i).to_string();
                assert_eq!(
                    all.matches(&format!("{addr}\"")).count()
                        + all.matches(&format!("{addr} ")).count()
                        + all.matches(&format!("{addr}\n")).count(),
                    1,
                    "{kind:?}: {addr} once\n{all}"
                );
                // FRR's peers take `remote-as external` from the group.
                if kind != Kind::Frr {
                    assert!(
                        all.contains(&loader_as(i).to_string()),
                        "{kind:?}: AS {}\n{all}",
                        loader_as(i)
                    );
                }
            }
            assert!(
                !all.contains(&loader_addr(3).to_string()),
                "{kind:?}: no fourth peer\n{all}"
            );
        }
    }

    /// The four daemons measured on 2026-12-11 keep exactly the
    /// configuration they were measured with (moved here from `main.rs`).
    #[test]
    fn the_measured_daemons_keep_their_configs() {
        let s = setup(1);
        assert_eq!(
            text(Kind::Bird, "bird.conf", &s),
            "router id 10.255.255.2;\nlog stderr { warning, error, fatal };\nprotocol device { }\n\
             # Host routes, so recursive next hops resolve via the default route; nothing exported.\n\
             protocol kernel { ipv4 { import all; export none; }; learn; }\n\
             template bgp loader {\n  local 192.0.2.10 port 1179 as 65002;\n  multihop;\n  passive on;\n  \
             ipv4 { import all; export none; };\n}\n\
             protocol bgp l0 from loader { neighbor 127.0.0.2 as 65101; }\n"
        );
        let frr = text(Kind::Frr, "frr.conf", &s);
        assert!(frr.starts_with(
            "frr defaults traditional\nhostname h2h\nip nht resolve-via-default\nbgp no-rib\nroute-map DENY deny 10\n"
        ), "{frr}");
        assert!(
            frr.contains(
                " neighbor LOADERS ebgp-multihop 2\n neighbor 127.0.0.2 peer-group LOADERS\n"
            ),
            "{frr}"
        );
        // The first-AS check stays at FRR's default (on): the peers'
        // paths start with their own AS.
        assert!(!frr.contains("enforce-first-as"), "{frr}");
        let tuned = Setup {
            frr_input_queue_limit: Some(1_000_000),
            ..setup(1)
        };
        assert!(
            text(Kind::Frr, "frr.conf", &tuned)
                .contains("bgp no-rib\nbgp input-queue-limit 1000000\nroute-map DENY"),
        );
        let toml = text(Kind::Ironbgpd, "ironbgpd.toml", &s);
        assert!(toml.contains("fib_install = false\n"), "{toml}");
        assert!(toml.contains("export_default = \"reject\""), "{toml}");
    }

    /// `RustyBGP` runs from `GoBGP`'s file, unchanged: the comparison between
    /// the two is like for like.
    #[test]
    fn rustybgp_and_gobgp_share_one_config() {
        let s = setup(2);
        assert_eq!(files(Kind::Rustybgp, &s), files(Kind::Gobgp, &s));
        let c = text(Kind::Gobgp, "gobgpd.conf", &s);
        assert!(c.contains("port = 1179"), "{c}");
        assert!(c.contains("passive-mode = true"), "{c}");
        assert!(
            c.contains("default-export-policy = \"reject-route\""),
            "{c}"
        );
    }

    /// The settings HEADTOHEAD.md explains for `OpenBGPD`, each present: a
    /// missing `allow from any` filters every route (the default is deny), a
    /// `enforce neighbor-as` stays at its default (`yes` for eBGP): the
    /// peers' paths start with their own AS.
    #[test]
    fn openbgpd_config_has_each_documented_setting() {
        let c = text(Kind::Openbgpd, "bgpd.conf", &setup(2));
        for line in [
            "AS 65002\n",
            "listen on 192.0.2.10 port 1179\n",
            "fib-update no\n",
            "nexthop qualify via default\n",
            "\tpassive\n",
            "\tmultihop 2\n",
            "\texport none\n",
            "\tneighbor 127.0.0.2 { remote-as 65101 }\n",
            "\tneighbor 127.0.0.3 { remote-as 65102 }\n",
            "\nallow from any\n",
        ] {
            assert!(c.contains(line), "missing {line:?} in\n{c}");
        }
        assert!(!c.contains("route-collector"), "{c}");
        assert!(!c.contains("no evaluate"), "route selection stays on: {c}");
        assert!(!c.contains("enforce"), "{c}");
    }

    /// Holo: the blackhole default its next hops resolve through, and each
    /// neighbour passive with the same policy as the others. gRPC and gNMI
    /// never listen beyond loopback (host networking).
    #[test]
    fn holo_config_resolves_next_hops_and_stays_on_loopback() {
        let c = text(Kind::Holo, "holo.conf", &setup(1));
        assert!(
            c.contains(
                "static-routes ipv4 route 0.0.0.0/0\n  next-hop special-next-hop blackhole\n"
            ),
            "{c}"
        );
        assert!(c.contains(" bgp global as 65002\n"), "{c}");
        assert!(
            c.contains(" bgp neighbors neighbor 127.0.0.2\n  peer-as 65101\n"),
            "{c}"
        );
        assert!(c.contains("transport passive-mode true"), "{c}");
        assert!(c.contains("default-import-policy accept-route"), "{c}");
        assert!(c.contains("default-export-policy reject-route"), "{c}");
        let toml = text(Kind::Holo, "holod.toml", &setup(1));
        assert!(toml.contains("[plugins.grpc]\nenabled = true\naddress = \"127.0.0.1:50051\""));
        assert!(toml.contains("[plugins.gnmi]\nenabled = false"));
        assert!(!toml.contains("0.0.0.0"), "{toml}");
    }

    #[test]
    fn kinds_parse_by_name_and_reject_others() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.name()), Ok(k));
        }
        let e = Kind::parse("quagga").unwrap_err();
        assert!(
            e.contains("ironbgpd,bird,frr,gobgp,openbgpd,rustybgp,holo,exabgp"),
            "{e}"
        );
    }

    #[test]
    fn only_holo_listens_on_the_bgp_port() {
        for k in Kind::ALL {
            assert_eq!(k.port(), if k == Kind::Holo { 179 } else { 1179 });
        }
    }
}
