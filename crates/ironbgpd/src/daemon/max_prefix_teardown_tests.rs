// daemon/max_prefix_teardown_tests.rs — nothing of a connection that exceeded
// its prefix limit is left behind, including what the exceeding UPDATE itself
// withdrew or replaced.
//
// RFC 4271 §6.7: "If the BGP speaker decides to terminate its BGP connection
// with a neighbor because the number of address prefixes received from the
// neighbor exceeds the locally-configured, upper bound, then the speaker MUST
// send the neighbor a NOTIFICATION message with the Error Code Cease."
// RFC 4486 §4 adds the subcode "Maximum Number of Prefixes Reached".
//
// RFC 4271 §8.2.2, Established state: "In response to an AutomaticStop event
// (Event 8), the local system: - sends a NOTIFICATION with a Cease, [...]
// - deletes all routes associated with this connection, [...] - drops the TCP
// connection, [...] changes its state to Idle." The same section: "One reason
// for an AutomaticStop event is: A BGP receives an UPDATE messages with a
// number of prefixes for a given peer such that the total prefixes received
// exceeds the maximum number of prefixes configured."
//
// So the routes of the connection are deleted with the Cease, those the
// exceeding UPDATE announces included, and they are never put into service.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
};

use ironbgp_rib::BestPathChange;
use ironbgp_session::{
    message::{
        CeaseError, MpReachNlri, MpUnreachNlri, NotificationError, PathAttribute, Prefix,
        UpdateMessage,
    },
    transport::TerminationReason,
};
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Nlri};
use proptest::prelude::*;

use super::DaemonState;
use super::issue_81_82_tests::support::{a, b, c, established_gr, p4, p6, v4_update, v6_update};
use super::last_feasible_tests::{AS_A, AS_B, PEER_B, PEER_C, Receivers, drain, sent_to};
use crate::blackhole::BlackholeScope;
use crate::fib::ApplyFibChange;

/// Per family.
const LIMIT: u32 = 2;

// ── A model of the kernel behind the FIB port ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Install(NextHop),
    Withdraw,
    Blackhole,
    WithdrawBlackhole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Via(NextHop),
    Null,
}

type Table = BTreeMap<String, Entry>;

/// A delete matches the route type, as the netlink writer's does.
fn apply(table: &mut Table, prefix: &str, op: Op) {
    let held = table.get(prefix).copied();
    match op {
        Op::Install(next_hop) => {
            table.insert(prefix.to_owned(), Entry::Via(next_hop));
        }
        Op::Blackhole => {
            table.insert(prefix.to_owned(), Entry::Null);
        }
        Op::Withdraw if matches!(held, Some(Entry::Via(_))) => {
            table.remove(prefix);
        }
        Op::WithdrawBlackhole if held == Some(Entry::Null) => {
            table.remove(prefix);
        }
        Op::Withdraw | Op::WithdrawBlackhole => {}
    }
}

#[derive(Default)]
struct Kernel {
    /// Every call applied at once: a writer that always keeps up.
    eager: Table,
    /// The last call per prefix since [`KernelFib::drain`], which is all
    /// `FibManager` keeps for a writer that has fallen behind.
    pending: BTreeMap<String, Op>,
    lazy: Table,
    /// Prefixes ever given a route or a null route.
    programmed: BTreeSet<String>,
}

#[derive(Default)]
struct KernelFib(Mutex<Kernel>);

impl KernelFib {
    fn call(&self, prefix: String, op: Op) {
        let mut kernel = self.0.lock().unwrap();
        apply(&mut kernel.eager, &prefix, op);
        if matches!(op, Op::Install(_) | Op::Blackhole) {
            kernel.programmed.insert(prefix.clone());
        }
        kernel.pending.insert(prefix, op);
    }

    /// The writer catches up.
    fn drain(&self) {
        let mut kernel = self.0.lock().unwrap();
        for (prefix, op) in std::mem::take(&mut kernel.pending) {
            apply(&mut kernel.lazy, &prefix, op);
        }
    }

    /// The table of a writer that keeps up and of one that only now catches
    /// up, which must not differ.
    fn table(&self) -> Table {
        self.drain();
        let kernel = self.0.lock().unwrap();
        assert_eq!(kernel.eager, kernel.lazy, "coalescing changed the outcome");
        kernel.eager.clone()
    }

    fn programmed(&self, prefix: &str) -> bool {
        self.0.lock().unwrap().programmed.contains(prefix)
    }

    fn forget_programmed(&self) {
        self.0.lock().unwrap().programmed.clear();
    }

    fn best<A: ironbgp_types::IpAddress>(&self, change: BestPathChange<A>)
    where
        Nlri<A>: std::fmt::Display,
    {
        match change {
            BestPathChange::Announced(nlri, route) => {
                if let Some(next_hop) = route.next_hop {
                    self.call(nlri.to_string(), Op::Install(next_hop));
                }
            }
            BestPathChange::Withdrawn(nlri) => self.call(nlri.to_string(), Op::Withdraw),
            BestPathChange::Unchanged => {}
        }
    }
}

impl ApplyFibChange for KernelFib {
    fn apply_v4(&self, change: BestPathChange<Ipv4Addr>) {
        self.best(change);
    }
    fn apply_v6(&self, change: BestPathChange<Ipv6Addr>) {
        self.best(change);
    }
    fn apply_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.call(nlri.to_string(), Op::Blackhole);
    }
    fn withdraw_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.call(nlri.to_string(), Op::WithdrawBlackhole);
    }
    fn apply_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.call(nlri.to_string(), Op::Blackhole);
    }
    fn withdraw_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.call(nlri.to_string(), Op::WithdrawBlackhole);
    }
}

// ── Fixtures ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
enum Family {
    V4,
    V6,
}

const FAMILIES: [Family; 2] = [Family::V4, Family::V6];

impl Family {
    /// A prefix A announces as ordinary unicast.
    fn seed(self) -> &'static str {
        match self {
            Family::V4 => "192.0.2.0/25",
            Family::V6 => "2001:db8:ffff::/64",
        }
    }

    /// A host prefix, for a blackhole request.
    fn host(self) -> &'static str {
        match self {
            Family::V4 => "192.0.2.200/32",
            Family::V6 => "2001:db8:ffff::200/128",
        }
    }

    /// Prefixes only the exceeding UPDATE announces.
    fn fresh(self) -> [&'static str; 3] {
        match self {
            Family::V4 => ["198.51.100.0/24", "203.0.113.0/24", "10.9.0.0/16"],
            Family::V6 => ["2001:db8:1::/48", "2001:db8:2::/48", "2001:db8:9::/48"],
        }
    }

    /// One UPDATE from A: `withdraw` and `announce`, the latter tagged with
    /// `communities`.
    fn update(
        self,
        withdraw: &[&str],
        announce: &[&str],
        communities: &[Community],
    ) -> UpdateMessage {
        match self {
            Family::V4 => {
                let mut msg = match announce.first() {
                    Some(first) => v4_update(first, communities),
                    None => UpdateMessage {
                        withdrawn: vec![],
                        attributes: vec![],
                        announced: vec![],
                    },
                };
                msg.announced = announce.iter().map(|p| p4(p)).collect();
                msg.withdrawn = withdraw.iter().map(|p| p4(p)).collect();
                msg
            }
            Family::V6 => {
                let mut msg = match announce.first() {
                    Some(first) => v6_update(first, communities),
                    None => UpdateMessage {
                        withdrawn: vec![],
                        attributes: vec![],
                        announced: vec![],
                    },
                };
                for attr in &mut msg.attributes {
                    if let PathAttribute::MpReachNlri(MpReachNlri { prefixes, .. }) = attr {
                        *prefixes = announce.iter().map(|p| Prefix::V6(p6(p))).collect();
                    }
                }
                if !withdraw.is_empty() {
                    msg.attributes
                        .push(PathAttribute::MpUnreachNlri(MpUnreachNlri {
                            afi_safi: AfiSafi::IPV6_UNICAST,
                            prefixes: withdraw.iter().map(|p| Prefix::V6(p6(p))).collect(),
                        }));
                }
                msg
            }
        }
    }

    /// Whether any of `msgs` withdraws `prefix`.
    fn withdraws(self, msgs: &[UpdateMessage], prefix: &str) -> bool {
        match self {
            Family::V4 => msgs.iter().any(|m| m.withdrawn.contains(&p4(prefix))),
            Family::V6 => msgs.iter().flat_map(|m| &m.attributes).any(|a| {
                matches!(a, PathAttribute::MpUnreachNlri(u)
                    if u.prefixes.contains(&Prefix::V6(p6(prefix))))
            }),
        }
    }

    fn advertised(self, state: &DaemonState, peer: IpAddr) -> Vec<String> {
        let mut prefixes: Vec<String> = match self {
            Family::V4 => state.adj_ribs_out[&peer]
                .routes()
                .map(|(n, _)| n.to_string())
                .collect(),
            Family::V6 => state.adj_ribs_out_v6[&peer]
                .routes()
                .map(|(n, _)| n.to_string())
                .collect(),
        };
        prefixes.sort();
        prefixes
    }
}

/// B's next hop, apart from A's so that their kernel routes differ.
const B_NEXT_HOP_V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 4);
const B_NEXT_HOP_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 4);

/// The same announcement as B would send it, `prepends` ASes longer.
fn by_b(mut msg: UpdateMessage, prepends: usize) -> UpdateMessage {
    for attr in &mut msg.attributes {
        match attr {
            PathAttribute::AsPath(path) => {
                *path = AsPath::from_sequence(vec![Asn::new(AS_B); prepends + 1]);
            }
            PathAttribute::NextHop(next_hop) => *next_hop = B_NEXT_HOP_V4,
            PathAttribute::MpReachNlri(reach) => reach.next_hop = NextHop::V6(B_NEXT_HOP_V6),
            _ => {}
        }
    }
    msg
}

/// A's announcement with a longer AS_PATH, which loses to B's.
fn worsened(mut msg: UpdateMessage) -> UpdateMessage {
    for attr in &mut msg.attributes {
        if let PathAttribute::AsPath(path) = attr {
            *path = AsPath::from_sequence(vec![Asn::new(AS_A); 4]);
        }
    }
    msg
}

/// A, B and C established; A limited to [`LIMIT`] prefixes per family; A and B
/// with a blackhole agreement.
fn limited() -> (DaemonState, Receivers, Arc<KernelFib>) {
    let (mut state, receivers, _) = established_gr();
    let fib = Arc::new(KernelFib::default());
    state.fib_manager = Some(Arc::clone(&fib) as Arc<dyn ApplyFibChange>);
    state.peer_max_prefixes_v4.insert(a(), LIMIT);
    state.peer_max_prefixes_v6.insert(a(), LIMIT);
    let scope = BlackholeScope::new(["192.0.2.0/24", "2001:db8:ffff::/48"]).unwrap();
    state.set_blackhole_scope(a(), Some(&scope));
    state.set_blackhole_scope(b(), Some(&scope));
    (state, receivers, fib)
}

/// [`limited`], with A at its limit: the seed prefix and a blackhole, both in
/// the kernel, the seed also advertised to B and C.
fn at_limit(family: Family) -> (DaemonState, Receivers, Arc<KernelFib>) {
    let (mut state, mut receivers, fib) = limited();
    for msg in [
        family.update(&[], &[family.seed()], &[]),
        family.update(&[], &[family.host()], &[Community::BLACKHOLE]),
    ] {
        assert!(state.on_route_update(a(), msg).is_none());
    }
    drain(&mut state, &mut receivers);
    let table = fib.table();
    assert!(matches!(table[family.seed()], Entry::Via(_)));
    assert_eq!(table[family.host()], Entry::Null);
    assert_eq!(family.advertised(&state, b()), [family.seed()]);
    fib.forget_programmed();
    (state, receivers, fib)
}

fn exceed(state: &mut DaemonState, msg: UpdateMessage) {
    let cease = state
        .on_route_update(a(), msg)
        .expect("precondition: the limit is exceeded");
    assert_eq!(
        cease.error,
        NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached)
    );
}

/// What follows the Cease: the session's `Terminated`, and enough time for
/// every held-back announcement (RFC 4271 §9.2.1.1).
fn terminate(state: &mut DaemonState, reason: TerminationReason) {
    state.on_terminated(a(), reason, false);
    state.mrai.clear_last_sent();
    state.mrai_v6.clear_last_sent();
    state.flush_mrai_pending();
}

// ── Withdrawals and replacements in the exceeding UPDATE ──────────────────

/// A prefix the exceeding UPDATE withdraws leaves the FIB and is withdrawn
/// from the other peers.
#[test]
fn a_withdrawal_in_the_exceeding_update_reaches_the_fib_and_peers() {
    for family in FAMILIES {
        let (mut state, mut receivers, fib) = at_limit(family);

        exceed(
            &mut state,
            family.update(&[family.seed()], &family.fresh(), &[]),
        );
        terminate(&mut state, TerminationReason::OperatorStop(None));

        for (peer, ip) in [(PEER_B, b()), (PEER_C, c())] {
            let sent = sent_to(&mut state, &mut receivers, peer);
            assert!(
                family.withdraws(&sent, family.seed()),
                "{family:?}: no withdrawal sent to {peer}: {sent:?}"
            );
            assert_eq!(
                family.advertised(&state, ip),
                Vec::<String>::new(),
                "{family:?}"
            );
        }
        assert_eq!(fib.table(), Table::new(), "{family:?}");
    }
}

/// A blackhole the exceeding UPDATE withdraws loses its null route.
#[test]
fn a_blackhole_withdrawn_by_the_exceeding_update_loses_its_null_route() {
    for family in FAMILIES {
        let (mut state, _receivers, fib) = at_limit(family);

        exceed(
            &mut state,
            family.update(&[family.host()], &family.fresh(), &[]),
        );
        terminate(&mut state, TerminationReason::OperatorStop(None));

        assert_eq!(fib.table(), Table::new(), "{family:?}");
    }
}

/// RFC 4271 §9: an announcement replaces the older route. A unicast route that
/// the exceeding UPDATE turns into a blackhole request leaves the FIB too.
#[test]
fn a_route_turned_into_a_blackhole_by_the_exceeding_update_leaves_the_fib() {
    for family in FAMILIES {
        let (mut state, mut receivers, fib) = at_limit(family);
        let [one, two, _] = family.fresh();

        // The seed becomes a blackhole request; the other two, outside the
        // authorized scope, take A over the limit.
        let msg = family.update(&[], &[family.seed(), one, two], &[Community::BLACKHOLE]);
        exceed(&mut state, msg);
        terminate(&mut state, TerminationReason::OperatorStop(None));

        assert!(family.withdraws(&sent_to(&mut state, &mut receivers, PEER_B), family.seed()));
        assert_eq!(fib.table(), Table::new(), "{family:?}");
    }
}

/// And a blackhole it turns into a unicast route loses its null route, without
/// the unicast route being installed.
#[test]
fn a_blackhole_turned_into_a_route_by_the_exceeding_update_is_not_installed() {
    for family in FAMILIES {
        let (mut state, _receivers, fib) = at_limit(family);
        let [one, two, _] = family.fresh();

        exceed(
            &mut state,
            family.update(&[], &[family.host(), one, two], &[]),
        );
        terminate(&mut state, TerminationReason::OperatorStop(None));

        assert!(!fib.programmed(family.host()), "{family:?}");
        assert_eq!(fib.table(), Table::new(), "{family:?}");
        assert_eq!(family.advertised(&state, b()), Vec::<String>::new());
    }
}

/// B's route for a prefix takes over when the exceeding UPDATE withdraws or
/// worsens A's, in the FIB and towards C.
#[test]
fn another_peers_route_takes_over_from_what_the_exceeding_update_removes() {
    for family in FAMILIES {
        for withdraw in [true, false] {
            let context = format!("{family:?}, withdraw {withdraw}");
            let (mut state, mut receivers, fib) = at_limit(family);
            let from_b = by_b(family.update(&[], &[family.seed()], &[]), 1);
            assert!(state.on_route_update(b(), from_b).is_none());
            drain(&mut state, &mut receivers);

            let [one, two, three] = family.fresh();
            let msg = if withdraw {
                family.update(&[family.seed()], &[one, two, three], &[])
            } else {
                worsened(family.update(&[], &[family.seed(), one, two], &[]))
            };
            exceed(&mut state, msg);
            terminate(&mut state, TerminationReason::OperatorStop(None));

            let table = fib.table();
            assert_eq!(
                table.keys().collect::<Vec<_>>(),
                [family.seed()],
                "{context}"
            );
            let next_hop = match family {
                Family::V4 => NextHop::V4(B_NEXT_HOP_V4),
                Family::V6 => NextHop::V6(B_NEXT_HOP_V6),
            };
            assert_eq!(table[family.seed()], Entry::Via(next_hop), "{context}");
            // eBGP rewrites NEXT_HOP, so C's route is told apart by AS_PATH.
            let to_c = match family {
                Family::V4 => state.adj_ribs_out[&c()]
                    .routes()
                    .map(|(_, r)| r.as_path.clone())
                    .collect::<Vec<_>>(),
                Family::V6 => state.adj_ribs_out_v6[&c()]
                    .routes()
                    .map(|(_, r)| r.as_path.clone())
                    .collect(),
            };
            assert_eq!(to_c.len(), 1, "{context}");
            assert!(
                to_c[0].contains(Asn::new(AS_B)) && !to_c[0].contains(Asn::new(AS_A)),
                "{context}: C holds {}",
                to_c[0]
            );
            let best = match family {
                Family::V4 => state.rib.loc_rib.best_peer(&p4(family.seed())),
                Family::V6 => state.rib.loc_rib_v6.best_peer(&p6(family.seed())),
            };
            assert_eq!(best, Some(ironbgp_rib::PeerId::from(b())), "{context}");
        }
    }
}

// ── The announcements of the exceeding UPDATE ─────────────────────────────

/// RFC 4271 §8.2.2: the connection's routes are deleted with the Cease, so
/// what the exceeding UPDATE announces is never installed or advertised, and
/// nothing of the connection waits for `Terminated`.
#[test]
fn the_exceeding_update_is_never_put_into_service() {
    for family in FAMILIES {
        let (mut state, mut receivers, fib) = at_limit(family);

        exceed(&mut state, family.update(&[], &family.fresh(), &[]));

        for prefix in family.fresh() {
            assert!(!fib.programmed(prefix), "{family:?} {prefix}");
        }
        assert_eq!(fib.table(), Table::new(), "{family:?}");
        assert_eq!(state.adj_ribs_in[&a()].len(), 0, "{family:?}");
        assert_eq!(state.adj_ribs_in_v6[&a()].len(), 0, "{family:?}");
        assert_eq!(state.rib.loc_rib.len(), 0, "{family:?}");
        assert_eq!(state.rib.loc_rib_v6.len(), 0, "{family:?}");
        assert_eq!(state.rib.prefixes_received[&a()], 0, "{family:?}");
        for (peer, ip) in [(PEER_B, b()), (PEER_C, c())] {
            let sent = sent_to(&mut state, &mut receivers, peer);
            assert!(
                family.withdraws(&sent, family.seed()),
                "{family:?}: {sent:?}"
            );
            assert!(
                sent.iter().all(|m| m.announced.is_empty()
                    && !m
                        .attributes
                        .iter()
                        .any(|a| matches!(a, PathAttribute::MpReachNlri(_)))),
                "{family:?}: announced to {peer}: {sent:?}"
            );
            assert_eq!(family.advertised(&state, ip), Vec::<String>::new());
        }
    }
}

/// The limit is per family, but "all routes associated with this connection"
/// are not: exceeding one deletes both.
#[test]
fn exceeding_one_family_deletes_the_other_too() {
    let (mut state, _receivers, fib) = at_limit(Family::V4);
    let v6 = Family::V6.update(&[], &[Family::V6.seed()], &[]);
    assert!(state.on_route_update(a(), v6).is_none());

    exceed(&mut state, Family::V4.update(&[], &Family::V4.fresh(), &[]));

    assert_eq!(fib.table(), Table::new());
    assert_eq!(state.adj_ribs_in_v6[&a()].len(), 0);
}

/// The TCP connection may be lost before the session task has sent the Cease,
/// ending in a `Terminated` that Graceful Restart would retain routes for.
/// There is nothing left to retain.
#[test]
fn an_unclean_loss_after_the_cease_retains_nothing() {
    for family in FAMILIES {
        let (mut state, _receivers, fib) = at_limit(family);

        exceed(&mut state, family.update(&[], &family.fresh(), &[]));
        terminate(&mut state, TerminationReason::Unclean);

        assert_eq!(fib.table(), Table::new(), "{family:?}");
        assert_eq!(state.rib.loc_rib.len(), 0, "{family:?}");
        assert_eq!(state.rib.loc_rib_v6.len(), 0, "{family:?}");
        assert_eq!(family.advertised(&state, b()), Vec::<String>::new());
    }
}

// ── Property: the exceeding UPDATE leaves nothing behind ──────────────────

#[derive(Clone, Copy, Debug)]
enum Form {
    Unicast,
    Blackhole,
}

impl Form {
    fn communities(self) -> &'static [Community] {
        match self {
            Form::Unicast => &[],
            Form::Blackhole => &[Community::BLACKHOLE],
        }
    }
}

/// Prefixes inside the blackhole scope, shared by every part of a case.
fn pool(family: Family) -> [&'static str; 3] {
    match family {
        Family::V4 => ["192.0.2.1/32", "192.0.2.2/32", "192.0.2.3/32"],
        Family::V6 => [
            "2001:db8:ffff::1/128",
            "2001:db8:ffff::2/128",
            "2001:db8:ffff::3/128",
        ],
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Keep,
    Withdraw,
    Announce,
}

/// One prefix of the pool: what A and B hold, and what the exceeding UPDATE
/// does to A's.
#[derive(Clone, Copy, Debug)]
struct Slot {
    a_held: Option<Form>,
    /// The form, and how many ASes longer than one B's AS_PATH is.
    b_held: Option<(Form, usize)>,
    change: Change,
}

fn form() -> impl Strategy<Value = Form> {
    prop_oneof![Just(Form::Unicast), Just(Form::Blackhole)]
}

fn slot() -> impl Strategy<Value = Slot> {
    (
        proptest::option::of(form()),
        proptest::option::of((form(), 0..3_usize)),
        prop_oneof![
            Just(Change::Keep),
            Just(Change::Withdraw),
            Just(Change::Announce)
        ],
    )
        .prop_map(|(a_held, b_held, change)| Slot {
            a_held,
            b_held,
            change,
        })
}

/// The tables before the exceeding UPDATE. A may hold the whole pool without
/// exceeding its limit.
fn seeded(family: Family, slots: &[Slot]) -> (DaemonState, Receivers, Arc<KernelFib>) {
    let (mut state, mut receivers, fib) = limited();
    state.peer_max_prefixes_v4.insert(a(), 3);
    state.peer_max_prefixes_v6.insert(a(), 3);
    for (prefix, slot) in pool(family).into_iter().zip(slots) {
        if let Some(form) = slot.a_held {
            let msg = family.update(&[], &[prefix], form.communities());
            assert!(state.on_route_update(a(), msg).is_none());
        }
        if let Some((form, prepends)) = slot.b_held {
            let msg = family.update(&[], &[prefix], form.communities());
            assert!(state.on_route_update(b(), by_b(msg, prepends)).is_none());
        }
    }
    drain(&mut state, &mut receivers);
    fib.drain();
    fib.forget_programmed();
    (state, receivers, fib)
}

/// What is in service: the kernel, the Loc-RIB winners and what B and C hold.
fn in_service(family: Family, state: &DaemonState, fib: &KernelFib) -> Vec<String> {
    let mut loc_rib: Vec<String> = match family {
        Family::V4 => state
            .rib
            .loc_rib
            .best_routes()
            .map(|(n, r)| format!("{n} {:?}", r.next_hop()))
            .collect(),
        Family::V6 => state
            .rib
            .loc_rib_v6
            .best_routes()
            .map(|(n, r)| format!("{n} {:?}", r.next_hop()))
            .collect(),
    };
    loc_rib.sort();
    vec![
        format!("kernel {:?}", fib.table()),
        format!("loc-rib {loc_rib:?}"),
        format!("to B {:?}", family.advertised(state, b())),
        format!("to C {:?}", family.advertised(state, c())),
    ]
}

proptest! {
    /// Whatever the exceeding UPDATE withdraws or replaces, and whatever else
    /// holds those prefixes, the result is what a twin gets by tearing A down
    /// without ever having seen that UPDATE.
    #[test]
    fn prop_the_exceeding_update_leaves_nothing_behind(
        v6 in any::<bool>(),
        slots in proptest::array::uniform3(slot()),
        announced_form in form(),
        worsen in any::<bool>(),
    ) {
        let family = if v6 { Family::V6 } else { Family::V4 };
        // Enough new prefixes to exceed the limit, whatever else changes.
        let fresh = match family {
            Family::V4 => ["10.1.0.0/16", "10.2.0.0/16", "10.3.0.0/16", "10.4.0.0/16"],
            Family::V6 => [
                "2001:db8:1::/48",
                "2001:db8:2::/48",
                "2001:db8:3::/48",
                "2001:db8:4::/48",
            ],
        };
        let mut withdraw = Vec::new();
        let mut announce = fresh.to_vec();
        for (prefix, slot) in pool(family).into_iter().zip(&slots) {
            match slot.change {
                Change::Keep => {}
                Change::Withdraw => withdraw.push(prefix),
                Change::Announce => announce.push(prefix),
            }
        }
        let mut exceeding = family.update(&withdraw, &announce, announced_form.communities());
        if worsen {
            exceeding = worsened(exceeding);
        }

        let (mut twin, _twin_receivers, twin_fib) = seeded(family, &slots);
        terminate(&mut twin, TerminationReason::OperatorStop(None));

        let (mut state, _receivers, fib) = seeded(family, &slots);
        exceed(&mut state, exceeding);
        terminate(&mut state, TerminationReason::OperatorStop(None));

        prop_assert_eq!(
            in_service(family, &state, &fib),
            in_service(family, &twin, &twin_fib)
        );
        for prefix in fresh {
            prop_assert!(!fib.programmed(prefix), "{} was programmed", prefix);
        }
    }
}
