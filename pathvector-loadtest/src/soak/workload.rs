//! The synthetic workload and the model of what each peer should then hold.
//!
//! Everything is generated: documentation AS numbers (RFC 5398), documentation
//! next hops (RFC 5737), prefixes under 10.0.0.0/8. Each origin has its own
//! prefix pool, so no peer's expected table depends on best-path tie-breaks.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
};

use super::{
    controller::OriginSpec,
    rng::Rng,
    table::{Expected, ExpectedTable, LocalPrefRule, Rule},
    wire::{Announce, Prefix},
};

pub const DAEMON_AS: u32 = 64500;
/// The address peers reach the daemon on, and so the `NEXT_HOP` it gives
/// external peers (RFC 4271 §5.1.3, default for a one-hop external peer).
pub const DAEMON_ADDR: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// A four-octet documentation AS used as the origin of mismatching ROAs.
pub const OTHER_ORIGIN_AS: u32 = 65551;

/// Where each kind of prefix comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    Controller,
    Source1,
    Source2,
    Faulty,
    /// Announced by source 1; the mock RTR cache changes their validity.
    Rpki,
    /// Originated only while a slow peer is being provoked.
    Burst,
    /// Must never reach any peer.
    Canary,
    /// Used by the expected-failure hooks.
    Probe,
}

/// Most prefixes any pool can hold.
pub const POOL_CAPACITY: usize = 8192;

/// The `i`th /24 of a pool.
///
/// # Panics
///
/// If `i` is outside the pool.
#[must_use]
pub fn prefix(pool: Pool, i: usize) -> Prefix {
    assert!(i < POOL_CAPACITY, "pool index");
    let second_octet: u32 = match pool {
        Pool::Controller => 0,
        Pool::Source1 => 32,
        Pool::Source2 => 64,
        Pool::Faulty => 96,
        Pool::Rpki => 128,
        Pool::Burst => 160,
        Pool::Canary => 192,
        Pool::Probe => 224,
    };
    let base = 0x0A00_0000 | (second_octet << 16);
    let offset = u32::try_from(i).expect("below POOL_CAPACITY") << 8;
    Prefix::new(Ipv4Addr::from(base + offset), 24)
}

/// An attribute set for a route from a peer. Few variants, so the daemon can
/// pack many prefixes into one UPDATE.
#[must_use]
pub fn source_attrs(rng: &mut Rng, asn: u32, next_hop: Ipv4Addr) -> Announce {
    let low = asn & 0xFFFF;
    let mut as_path = vec![asn];
    if rng.percent(30) {
        as_path.push(65536);
    }
    Announce {
        origin: if rng.percent(25) { 2 } else { 0 },
        as_path,
        next_hop,
        med: rng.percent(30).then_some(10),
        communities: match rng.below(3) {
            0 => Vec::new(),
            1 => vec![(low << 16) + 100],
            _ => vec![(low << 16) + 200, (low << 16) + 201],
        },
        large_communities: Vec::new(),
    }
}

/// An attribute set for an originated route.
#[must_use]
pub fn origin_spec(rng: &mut Rng) -> OriginSpec {
    let class = rng.below(7);
    OriginSpec {
        next_hop: Ipv4Addr::new(192, 0, 2, if class.is_multiple_of(2) { 1 } else { 2 }),
        origin: if class == 5 { 2 } else { 0 },
        // A transitive two-octet-AS route target (RFC 4360 §3.1, §4).
        extended_communities: if class == 6 {
            vec![[0, 2, 0xfb, 0xf4, 0, 0, 0, 236]]
        } else {
            Vec::new()
        },
        communities: if class >= 2 {
            vec![(DAEMON_AS << 16) | u32::try_from(class).expect("below 6")]
        } else {
            Vec::new()
        },
        large_communities: if class == 3 {
            vec![[DAEMON_AS, 236, 1]]
        } else {
            Vec::new()
        },
        med: (class == 4).then_some(50),
        local_pref: (class == 1 || class == 4).then_some(200),
    }
}

/// An originated route whose UPDATE is large and unlike any other: the bulk
/// that fills a stopped reader's buffers.
#[must_use]
pub fn burst_spec(generation: u32, index: u32, large_communities: u32) -> OriginSpec {
    OriginSpec {
        next_hop: Ipv4Addr::new(192, 0, 2, 3),
        origin: 0,
        communities: vec![(DAEMON_AS << 16) | (index & 0xFFFF)],
        large_communities: (0..large_communities)
            .map(|i| [DAEMON_AS, generation, (index << 16) | i])
            .collect(),
        extended_communities: Vec::new(),
        med: None,
        local_pref: None,
    }
}

/// The `NEXT_HOP` source number `host` announces (RFC 5737 TEST-NET-2). Not
/// the loopback address it connects from: that is not a valid host address in
/// a `NEXT_HOP` (RFC 4271 §6.3), and the daemon treats such routes as
/// withdrawn.
#[must_use]
pub fn source_next_hop(host: u8) -> Ipv4Addr {
    Ipv4Addr::new(198, 51, 100, host)
}

/// What a source has announced on its current session.
#[derive(Debug, Clone)]
pub struct Source {
    pub routes: BTreeMap<Prefix, Announce>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverKind {
    External,
    /// Same AS as the daemon.
    Internal,
}

/// The routes the whole system should currently carry.
#[derive(Debug, Default)]
pub struct World {
    /// Sources with a session up. A lost session's routes must go.
    pub sources: BTreeMap<&'static str, Source>,
    /// Prefixes whose RFC 6811 state is Invalid.
    pub invalid: BTreeSet<Prefix>,
}

/// What a peer should hold, given the originated routes the daemon has.
#[must_use]
pub fn expected(
    kind: ObserverKind,
    originated: &BTreeMap<Prefix, OriginSpec>,
    world: &World,
) -> ExpectedTable {
    let external = kind == ObserverKind::External;
    let mut out = ExpectedTable::new();
    for (p, spec) in originated {
        let mut communities = spec.communities.clone();
        communities.sort_unstable();
        let mut large = spec.large_communities.clone();
        large.sort_unstable();
        out.insert(
            *p,
            Expected {
                origin: spec.origin,
                // RFC 4271 §5.1.2: our AS to an external peer, an empty path
                // to an internal one.
                as_path: if external {
                    vec![DAEMON_AS]
                } else {
                    Vec::new()
                },
                next_hop: if external { DAEMON_ADDR } else { spec.next_hop },
                // Our own MED toward an external peer is permitted either
                // way (§5.1.4 forbids only propagating a neighbor's).
                med: match spec.med {
                    Some(m) if external => Rule::AbsentOr(m),
                    Some(m) => Rule::Exactly(m),
                    None => Rule::Absent,
                },
                local_pref: if external {
                    LocalPrefRule::Absent
                } else {
                    spec.local_pref
                        .map_or(LocalPrefRule::KnownGap, LocalPrefRule::Exactly)
                },
                communities,
                large_communities: large,
                extended_communities: {
                    let mut ext = spec.extended_communities.clone();
                    ext.sort_unstable();
                    ext
                },
            },
        );
    }
    for source in world.sources.values() {
        for (p, a) in &source.routes {
            // RFC 6811 with reject-Invalid: not selected, so not advertised.
            if world.invalid.contains(p) {
                continue;
            }
            let mut as_path = a.as_path.clone();
            if external {
                as_path.insert(0, DAEMON_AS);
            }
            let mut communities = a.communities.clone();
            communities.sort_unstable();
            out.insert(
                *p,
                Expected {
                    origin: a.origin,
                    as_path,
                    // §5.1.3: unchanged toward an internal peer.
                    next_hop: if external { DAEMON_ADDR } else { a.next_hop },
                    med: match a.med {
                        // §5.1.4: MUST NOT reach another AS; MAY be carried
                        // over internal BGP.
                        Some(m) if !external => Rule::AbsentOr(m),
                        _ => Rule::Absent,
                    },
                    local_pref: if external {
                        LocalPrefRule::Absent
                    } else {
                        LocalPrefRule::KnownGap
                    },
                    communities,
                    large_communities: a.large_communities.clone(),
                    extended_communities: Vec::new(),
                },
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools_do_not_overlap() {
        let pools = [
            Pool::Controller,
            Pool::Source1,
            Pool::Source2,
            Pool::Faulty,
            Pool::Rpki,
            Pool::Burst,
            Pool::Canary,
            Pool::Probe,
        ];
        let mut seen = BTreeSet::new();
        for pool in pools {
            assert!(seen.insert(prefix(pool, 0)));
            assert!(seen.insert(prefix(pool, POOL_CAPACITY - 1)));
        }
    }

    fn world() -> World {
        let a = Announce {
            origin: 0,
            as_path: vec![64501],
            next_hop: source_next_hop(2),
            med: Some(10),
            communities: vec![2, 1],
            large_communities: Vec::new(),
        };
        World {
            sources: BTreeMap::from([(
                "src",
                Source {
                    routes: BTreeMap::from([(prefix(Pool::Source1, 0), a)]),
                },
            )]),
            invalid: BTreeSet::new(),
        }
    }

    /// RFC 4271 §5.1.2–§5.1.5, for a route learned from an external peer.
    #[test]
    fn learned_routes_are_transformed_by_peer_type() {
        let p = prefix(Pool::Source1, 0);
        let e = &expected(ObserverKind::External, &BTreeMap::new(), &world())[&p];
        assert_eq!(e.as_path, [64500, 64501]);
        assert_eq!(e.next_hop, DAEMON_ADDR);
        assert_eq!((e.med, e.local_pref), (Rule::Absent, LocalPrefRule::Absent));
        assert_eq!(e.communities, [1, 2]);

        let i = &expected(ObserverKind::Internal, &BTreeMap::new(), &world())[&p];
        assert_eq!(i.as_path, [64501]);
        assert_eq!(i.next_hop, source_next_hop(2));
        assert_eq!(i.med, Rule::AbsentOr(10));
        assert_eq!(i.local_pref, LocalPrefRule::KnownGap);
    }

    #[test]
    fn originated_routes_carry_our_as_only_to_external_peers() {
        let p = prefix(Pool::Controller, 0);
        let spec = OriginSpec {
            next_hop: Ipv4Addr::new(192, 0, 2, 1),
            origin: 0,
            communities: Vec::new(),
            large_communities: Vec::new(),
            extended_communities: Vec::new(),
            med: Some(50),
            local_pref: Some(200),
        };
        let originated = BTreeMap::from([(p, spec)]);
        let e = &expected(ObserverKind::External, &originated, &World::default())[&p];
        assert_eq!(e.as_path, [64500]);
        assert_eq!(e.local_pref, LocalPrefRule::Absent);
        let i = &expected(ObserverKind::Internal, &originated, &World::default())[&p];
        assert!(i.as_path.is_empty());
        assert_eq!(i.local_pref, LocalPrefRule::Exactly(200));
        assert_eq!(i.med, Rule::Exactly(50));
    }

    #[test]
    fn invalid_and_departed_routes_are_not_expected() {
        let mut w = world();
        w.invalid.insert(prefix(Pool::Source1, 0));
        assert!(expected(ObserverKind::External, &BTreeMap::new(), &w).is_empty());
        w.invalid.clear();
        w.sources.clear();
        assert!(expected(ObserverKind::External, &BTreeMap::new(), &w).is_empty());
    }
}
