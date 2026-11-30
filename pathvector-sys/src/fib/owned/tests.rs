//! The ownership rules over a model of the three kernel operations. That Linux
//! behaves as the model does is checked in `tests/kernel_fib_netns.rs`.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use proptest::prelude::*;

use super::*;

const TABLE: u32 = 254;
const METRIC: u32 = 20;

/// A route in the model: who added it, and where it forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// `true` for a route added by someone else (static, IGP, another speaker).
    stranger: bool,
    forwarding: Forwarding,
}

type Slots = BTreeMap<(IpAddr, u8), Vec<Entry>>;

/// Slot lists as Linux keeps them for one table and metric.
#[derive(Default)]
struct Kernel {
    slots: Mutex<Slots>,
    /// Whether the prefix ever lacked a route between two states of the
    /// writer's, which a replacement must not cause.
    emptied: Mutex<bool>,
    /// A next hop the kernel will not take.
    refuse: Mutex<Option<Forwarding>>,
}

impl Kernel {
    fn slot(&self, dst: IpAddr) -> Vec<Entry> {
        self.slots
            .lock()
            .unwrap()
            .get(&(dst, 24))
            .cloned()
            .unwrap_or_default()
    }

    fn put(&self, dst: IpAddr, forwarding: Forwarding) {
        self.slots
            .lock()
            .unwrap()
            .entry((dst, 24))
            .or_default()
            .push(Entry {
                stranger: true,
                forwarding,
            });
    }

    fn clear(&self, dst: IpAddr) {
        self.slots.lock().unwrap().remove(&(dst, 24));
    }
}

impl RouteOps for Kernel {
    async fn add(&self, route: &OwnedRoute) -> io::Result<()> {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .entry((route.destination, route.prefix_len))
            .or_default();
        if !slot.is_empty() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        slot.push(Entry {
            stranger: false,
            forwarding: route.forwarding,
        });
        Ok(())
    }

    async fn append(&self, route: &OwnedRoute) -> io::Result<()> {
        if *self.refuse.lock().unwrap() == Some(route.forwarding) {
            return Err(io::ErrorKind::Other.into());
        }
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .entry((route.destination, route.prefix_len))
            .or_default();
        if slot.iter().any(|e| e.forwarding.same_hop(route.forwarding)) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        slot.push(Entry {
            stranger: false,
            forwarding: route.forwarding,
        });
        Ok(())
    }

    async fn delete(&self, route: &OwnedRoute) -> io::Result<bool> {
        let mut slots = self.slots.lock().unwrap();
        let Some(slot) = slots.get_mut(&(route.destination, route.prefix_len)) else {
            return Ok(false);
        };
        // A delete naming every attribute: only a route added as `RTPROT_BGP`
        // forwarding the same way can match, and the writer's are all that do
        // in this model.
        let Some(at) = slot
            .iter()
            .position(|e| !e.stranger && e.forwarding.same_hop(route.forwarding))
        else {
            return Ok(false);
        };
        slot.remove(at);
        if slot.is_empty() {
            slots.remove(&(route.destination, route.prefix_len));
            *self.emptied.lock().unwrap() = true;
        }
        Ok(true)
    }
}

/// What a ledger has been told it holds.
#[derive(Default)]
struct Record(Mutex<HashSet<OwnedRoute>>);

impl RouteLedger for Record {
    fn adding(&self, route: &OwnedRoute) {
        self.0.lock().unwrap().insert(*route);
    }
    fn removed(&self, route: &OwnedRoute) {
        self.0.lock().unwrap().remove(route);
    }
}

fn dst(n: u8) -> IpAddr {
    format!("198.51.{n}.0").parse().unwrap()
}

fn via(n: u8) -> Forwarding {
    Forwarding::Via(ImmediateNextHop::direct(
        format!("10.0.0.{n}").parse().unwrap(),
    ))
}

fn writer() -> (Ownership, Arc<Record>) {
    let mut writer = Ownership::new(TABLE, METRIC);
    let record = Arc::new(Record::default());
    writer.set_ledger(Arc::clone(&record) as Arc<dyn RouteLedger>);
    (writer, record)
}

fn ours(forwarding: Forwarding) -> Vec<Entry> {
    vec![Entry {
        stranger: false,
        forwarding,
    }]
}

fn theirs(forwarding: Forwarding) -> Vec<Entry> {
    vec![Entry {
        stranger: true,
        forwarding,
    }]
}

async fn set(writer: &Ownership, kernel: &Kernel, to: Forwarding) -> Option<io::ErrorKind> {
    writer
        .set(kernel, dst(1), 24, to)
        .await
        .err()
        .map(|e| e.kind())
}

#[tokio::test]
async fn a_strangers_route_is_never_taken_over() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    kernel.put(dst(1), via(9));
    for to in [via(1), via(2), Forwarding::Blackhole] {
        assert_eq!(
            set(&writer, &kernel, to).await,
            Some(io::ErrorKind::AlreadyExists)
        );
    }
    writer.remove(&kernel, dst(1), 24).await.unwrap();
    assert_eq!(kernel.slot(dst(1)), theirs(via(9)));
    assert!(record.0.lock().unwrap().is_empty());

    // It installs once the other route has gone.
    kernel.clear(dst(1));
    assert_eq!(set(&writer, &kernel, via(1)).await, None);
    assert_eq!(kernel.slot(dst(1)), ours(via(1)));
}

#[tokio::test]
async fn the_writers_route_changes_without_a_gap() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    for to in [via(1), via(2), via(2), Forwarding::Blackhole, via(1)] {
        assert_eq!(set(&writer, &kernel, to).await, None);
        assert_eq!(kernel.slot(dst(1)), ours(to));
        assert_eq!(record.0.lock().unwrap().len(), 1);
    }
    assert!(!*kernel.emptied.lock().unwrap(), "never without a route");
}

/// Another writer replaced ours: theirs stays, and no copy of ours beside it.
#[tokio::test]
async fn a_route_replaced_by_a_stranger_stays_theirs() {
    for to in [via(1), via(2), Forwarding::Blackhole] {
        let kernel = Kernel::default();
        let (writer, record) = writer();
        assert_eq!(set(&writer, &kernel, via(1)).await, None);
        kernel.clear(dst(1));
        kernel.put(dst(1), via(9));

        assert_eq!(
            set(&writer, &kernel, to).await,
            Some(io::ErrorKind::AlreadyExists),
            "{to:?}"
        );
        writer.remove(&kernel, dst(1), 24).await.unwrap();
        assert_eq!(kernel.slot(dst(1)), theirs(via(9)), "{to:?}");
        assert!(record.0.lock().unwrap().is_empty(), "{to:?}");
    }
}

/// A refused change leaves no route of the writer's behind to forward to a
/// next hop that is no longer wanted.
#[tokio::test]
async fn a_refused_change_removes_the_superseded_route() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    assert_eq!(set(&writer, &kernel, via(1)).await, None);
    *kernel.refuse.lock().unwrap() = Some(via(2));
    assert_eq!(
        set(&writer, &kernel, via(2)).await,
        Some(io::ErrorKind::Other)
    );
    assert_eq!(kernel.slot(dst(1)), []);
    assert!(record.0.lock().unwrap().is_empty());
}

/// The kernel dropped the route (a link went down): writing it again restores
/// it.
#[tokio::test]
async fn a_route_the_kernel_dropped_is_restored() {
    for to in [via(1), via(2)] {
        let kernel = Kernel::default();
        let (writer, _) = writer();
        assert_eq!(set(&writer, &kernel, via(1)).await, None);
        kernel.clear(dst(1));
        assert_eq!(set(&writer, &kernel, to).await, None);
        assert_eq!(kernel.slot(dst(1)), ours(to));
    }
}

#[derive(Debug, Clone)]
enum Step {
    Set(u8, u8),
    Blackhole(u8),
    Remove(u8),
    /// Someone else takes the destination, replacing whatever is there.
    Take(u8),
    /// Someone else gives it up.
    Give(u8),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0u8..3, 1u8..3).prop_map(|(d, g)| Step::Set(d, g)),
        (0u8..3).prop_map(Step::Blackhole),
        (0u8..3).prop_map(Step::Remove),
        (0u8..3).prop_map(Step::Take),
        (0u8..3).prop_map(Step::Give),
    ]
}

proptest! {
    /// However other writers' changes fall between the writer's calls, their
    /// routes are untouched, and the writer leaves at most its own route,
    /// recorded in the ledger.
    #[test]
    fn prop_only_the_writers_own_routes_change(
        steps in proptest::collection::vec(step(), 1..60),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            let kernel = Kernel::default();
            let (writer, record) = writer();
            let mut strangers = BTreeSet::new();
            for step in steps {
                match step {
                    Step::Set(d, g) => {
                        let result = writer.set(&kernel, dst(d), 24, via(g)).await;
                        prop_assert_eq!(result.is_err(), strangers.contains(&d));
                    }
                    Step::Blackhole(d) => {
                        let result =
                            writer.set(&kernel, dst(d), 24, Forwarding::Blackhole).await;
                        prop_assert_eq!(result.is_err(), strangers.contains(&d));
                    }
                    Step::Remove(d) => writer.remove(&kernel, dst(d), 24).await.unwrap(),
                    Step::Take(d) => {
                        kernel.clear(dst(d));
                        kernel.put(dst(d), via(9));
                        strangers.insert(d);
                    }
                    Step::Give(d) => {
                        if strangers.remove(&d) {
                            kernel.clear(dst(d));
                        }
                    }
                }
                for d in 0..3 {
                    let slot = kernel.slot(dst(d));
                    if strangers.contains(&d) {
                        prop_assert_eq!(&slot, &theirs(via(9)));
                    } else {
                        prop_assert!(slot.len() <= 1 && slot.iter().all(|e| !e.stranger));
                        // Whatever of ours is in the kernel is on record.
                        for entry in slot {
                            let recorded = record.0.lock().unwrap().iter().any(|r| {
                                r.destination == dst(d) && r.forwarding == entry.forwarding
                            });
                            prop_assert!(recorded);
                        }
                    }
                }
            }
            Ok(())
        })?;
    }
}
