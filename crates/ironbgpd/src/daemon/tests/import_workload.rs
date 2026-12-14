//! A scaled-down inbound workload (#522), for counting instructions: four
//! eBGP peers each announce the same table, as headtohead's full-table runs
//! do, in UPDATEs that group prefixes with shared attributes. A measurement,
//! not a check, so ignored; run it in an optimized build under a counter:
//!
//! ```text
//! IRONBGP_IMPORT_PREFIXES=200000 perf stat -e instructions:u \
//!   target/profiling/deps/ironbgpd-* --ignored --exact \
//!   daemon::tests::import_workload::import_workload
//! ```
//!
//! `IRONBGP_IMPORT_APPLY=0` builds the UPDATEs without applying them, so the
//! difference between the two counts is the import's.

use super::*;

const LOCAL_AS: u32 = 64496;
const PEERS: usize = 4;
/// Prefixes per UPDATE, sharing one attribute set.
const PER_UPDATE: usize = 8;

fn peer_ip(i: usize) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1 + u8::try_from(i).unwrap()))
}

fn peer_as(i: usize) -> u32 {
    64497 + u32::try_from(i).unwrap()
}

/// The `n`th /24 from 10.0.0.0, in order, as a table dump lists them
/// (past 10/8 from the 65,537th).
fn prefix(n: usize) -> Nlri<Ipv4Addr> {
    let n = u32::try_from(n).unwrap();
    Nlri::new(Ipv4Addr::from((10 << 24) + (n << 8)), 24).unwrap()
}

/// Peer `i`'s UPDATE for prefixes `first..first + PER_UPDATE`: a path
/// through its own AS whose length varies with the group and the peer, so
/// that the best path is spread over the peers.
fn update(i: usize, first: usize, n: usize) -> UpdateMessage {
    let group = first / PER_UPDATE;
    let len = 2 + (group + i) % 4;
    let mut asns = vec![Asn::new(peer_as(i))];
    asns.extend((1..len).map(|k| Asn::new(64500 + u32::try_from((group + k) % 11).unwrap())));
    let IpAddr::V4(next_hop) = peer_ip(i) else {
        unreachable!()
    };
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(asns)),
            PathAttribute::NextHop(next_hop),
        ],
        announced: (first..(first + PER_UPDATE).min(n)).map(prefix).collect(),
    }
}

#[test]
#[ignore = "a measurement, not a check"]
fn import_workload() {
    let n: usize = std::env::var("IRONBGP_IMPORT_PREFIXES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000);
    let apply = std::env::var("IRONBGP_IMPORT_APPLY").map_or(true, |v| v != "0");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _enter = rt.enter();
    let peers: Vec<(IpAddr, u32)> = (0..PEERS).map(|i| (peer_ip(i), peer_as(i))).collect();
    let (mut state, _rxs) = make_state(LOCAL_AS, &peers);
    for i in 0..PEERS {
        let IpAddr::V4(id) = peer_ip(i) else {
            unreachable!()
        };
        state.on_established(
            peer_ip(i),
            id,
            PeerType::External,
            peer_as(i),
            90,
            &[Capability::FourByteAsn(peer_as(i))],
            None,
        );
    }
    // Built ahead, so that the baseline run (no apply) counts them too.
    let updates: Vec<(usize, UpdateMessage)> = (0..PEERS)
        .flat_map(|i| {
            (0..n)
                .step_by(PER_UPDATE)
                .map(move |first| (i, update(i, first, n)))
        })
        .collect();
    let count = updates.len();
    if apply {
        for (i, msg) in updates {
            assert!(state.on_route_update(peer_ip(i), msg).is_none());
        }
        assert_eq!(state.rib.loc_rib.best_routes().count(), n);
    } else {
        drop(std::hint::black_box(updates));
    }
    eprintln!("import_workload: {n} prefixes, {PEERS} peers, {count} UPDATEs, applied: {apply}");
}
