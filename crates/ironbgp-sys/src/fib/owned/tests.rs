//! The ownership rules over a model of the three kernel operations. That Linux
//! behaves as the model does is checked in `tests/kernel_fib_netns.rs`.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    future::Future,
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
    task::{Context, Waker},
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
    /// Which deletes fail: those numbered `.0 .. .0 + .1`, counting from 0.
    failing_deletes: Mutex<(usize, usize)>,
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
        {
            let (skip, fail) = &mut *self.failing_deletes.lock().unwrap();
            if *skip > 0 {
                *skip -= 1;
            } else if *fail > 0 {
                *fail -= 1;
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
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

/// A ledger over a set: what is on record as possibly held.
#[derive(Default)]
struct Record {
    held: Mutex<HashSet<OwnedRoute>>,
    /// While set, nothing can be recorded.
    broken: Mutex<bool>,
}

impl RouteLedger for Record {
    fn record(&self, adding: &[OwnedRoute], _removing: &[OwnedRoute]) -> io::Result<()> {
        if *self.broken.lock().unwrap() {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.held.lock().unwrap().extend(adding);
        Ok(())
    }
    fn removed(&self, route: &OwnedRoute) {
        // A broken ledger keeps naming it: more than is held, never less.
        if !*self.broken.lock().unwrap() {
            self.held.lock().unwrap().remove(route);
        }
    }
    fn failure(&self) -> Option<String> {
        self.broken.lock().unwrap().then(|| "full".to_owned())
    }
    fn recover(&self, held: &[OwnedRoute]) -> io::Result<()> {
        self.record(held, &[])
    }
}

impl Record {
    fn is_empty(&self) -> bool {
        self.held.lock().unwrap().is_empty()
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
    assert!(record.is_empty());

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
        assert_eq!(record.held.lock().unwrap().len(), 1);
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
        assert!(record.is_empty(), "{to:?}");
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
    assert!(record.is_empty());
}

/// Every route of the writer's that the kernel holds is one the writer still
/// knows, and is on record.
fn check_all_ours_are_known(writer: &Ownership, kernel: &Kernel, record: &Record) {
    let known = writer.held_routes();
    // Every destination here is IPv4.
    let count = writer.held_count();
    assert_eq!((count.v4, count.v6), (known.len(), 0));
    for (&(destination, prefix_len), slot) in kernel.slots.lock().unwrap().iter() {
        for entry in slot.iter().filter(|e| !e.stranger) {
            let same = |r: &OwnedRoute| {
                (r.destination, r.prefix_len) == (destination, prefix_len)
                    && r.forwarding.same_hop(entry.forwarding)
            };
            assert!(
                known.iter().any(same),
                "{destination}: {entry:?} is nobody's"
            );
            assert!(
                record.held.lock().unwrap().iter().any(same),
                "{destination}: {entry:?} is not on record"
            );
        }
    }
}

/// Each way the writer comes to delete a route.
#[derive(Debug, Clone, Copy)]
enum Deletes {
    /// A change of its route.
    Change,
    /// A change after the kernel dropped the old route.
    ChangeOfADroppedRoute,
    /// A change after another source replaced the old route.
    ChangeOfAReplacedRoute,
    /// A change to a route another source holds identically.
    ChangeToATakenRoute,
    /// A rewrite after another source replaced the route.
    RewriteOfAReplacedRoute,
    /// A change the kernel refuses.
    RefusedChange,
    Withdrawal,
    /// The removal of an earlier writer's route.
    LeftBehind,
}

/// However many deletes fail, and whichever, no route of the writer's is
/// forgotten: once deletes work again, `cleanup` leaves none that a caller was
/// told is gone or replaced, and a withdrawal leaves none at all.
#[tokio::test]
async fn a_failed_delete_leaves_the_route_owned_and_retried() {
    use Deletes::*;
    let scenarios = [
        Change,
        ChangeOfADroppedRoute,
        ChangeOfAReplacedRoute,
        ChangeToATakenRoute,
        RewriteOfAReplacedRoute,
        RefusedChange,
        Withdrawal,
        LeftBehind,
    ];
    for scenario in scenarios {
        for (nth, persistent) in (0..4).flat_map(|n| [(n, false), (n, true)]) {
            for finish_by_cleanup in [true, false] {
                failed_delete(scenario, nth, persistent, finish_by_cleanup).await;
            }
        }
    }
}

async fn failed_delete(scenario: Deletes, nth: usize, persistent: bool, by_cleanup: bool) {
    let case = format!("{scenario:?}, delete {nth}, persistent {persistent}, {by_cleanup}");
    let kernel = Kernel::default();
    let (mut writer, record) = writer();
    assert_eq!(set(&writer, &kernel, via(1)).await, None);
    let first = writer.held_routes()[0];
    let stranger = match scenario {
        Deletes::ChangeOfADroppedRoute => {
            kernel.clear(dst(1));
            None
        }
        Deletes::ChangeOfAReplacedRoute | Deletes::RewriteOfAReplacedRoute => {
            kernel.clear(dst(1));
            Some(via(9))
        }
        Deletes::ChangeToATakenRoute => Some(via(2)),
        Deletes::RefusedChange => {
            *kernel.refuse.lock().unwrap() = Some(via(2));
            None
        }
        Deletes::LeftBehind => {
            writer = Ownership::new(TABLE, METRIC);
            writer.set_ledger(Arc::clone(&record) as Arc<dyn RouteLedger>);
            None
        }
        Deletes::Change | Deletes::Withdrawal => None,
    };
    if let Some(forwarding) = stranger {
        kernel.put(dst(1), forwarding);
    }
    let strangers: Vec<Entry> = stranger.map(theirs).unwrap_or_default();

    *kernel.failing_deletes.lock().unwrap() = (nth, if persistent { usize::MAX } else { 1 });
    let ok = match scenario {
        Deletes::Withdrawal => writer.remove(&kernel, dst(1), 24).await.is_ok(),
        Deletes::LeftBehind => writer.remove_left_behind(&kernel, &first).await.is_ok(),
        Deletes::RewriteOfAReplacedRoute => set(&writer, &kernel, via(1)).await.is_none(),
        _ => set(&writer, &kernel, via(2)).await.is_none(),
    };
    check_all_ours_are_known(&writer, &kernel, &record);

    *kernel.failing_deletes.lock().unwrap() = (0, 0);
    if by_cleanup {
        writer.cleanup(&kernel).await.unwrap();
        assert!(!writer.unfinished(), "{case}");
        // Only a change that succeeded has a route left: the new one.
        let mut expected = strangers.clone();
        if ok && !matches!(scenario, Deletes::Withdrawal | Deletes::LeftBehind) {
            expected.extend(ours(via(2)));
        }
        assert_eq!(kernel.slot(dst(1)), expected, "{case}");
        check_all_ours_are_known(&writer, &kernel, &record);
    }
    writer.remove(&kernel, dst(1), 24).await.unwrap();
    assert_eq!(kernel.slot(dst(1)), strangers, "{case}");
    assert!(!writer.unfinished(), "{case}");
    assert!(
        record.is_empty(),
        "{case}: {:?}",
        record.held.lock().unwrap()
    );
}

/// A route that has still to go is removed before anything else is written for
/// its destination, and nothing is written while it cannot be.
#[tokio::test]
async fn nothing_is_written_beside_a_route_that_has_to_go() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    assert_eq!(set(&writer, &kernel, via(1)).await, None);
    *kernel.failing_deletes.lock().unwrap() = (0, usize::MAX);
    assert_eq!(
        set(&writer, &kernel, via(2)).await,
        Some(io::ErrorKind::TimedOut)
    );
    let both = kernel.slot(dst(1));
    assert_eq!(both.len(), 2);
    assert!(writer.unfinished());
    assert_eq!(
        set(&writer, &kernel, via(3)).await,
        Some(io::ErrorKind::TimedOut)
    );
    assert_eq!(kernel.slot(dst(1)), both);
    assert_eq!(writer.cleanup(&kernel).await.unwrap(), []);

    // A ledger that stops and recovers is told of what is owed.
    *record.broken.lock().unwrap() = true;
    assert!(is_unrecorded(&writer.cleanup(&kernel).await.unwrap_err()));
    record.held.lock().unwrap().clear();
    *record.broken.lock().unwrap() = false;
    writer.recover().unwrap();
    check_all_ours_are_known(&writer, &kernel, &record);

    *kernel.failing_deletes.lock().unwrap() = (0, 0);
    assert_eq!(set(&writer, &kernel, via(3)).await, None);
    assert_eq!(kernel.slot(dst(1)), ours(via(3)));
}

/// Nothing is written that cannot be recorded: what was there stays, and the
/// writer still holds it.
#[tokio::test]
async fn nothing_is_written_while_the_ledger_cannot_record() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    assert_eq!(set(&writer, &kernel, via(1)).await, None);
    *record.broken.lock().unwrap() = true;

    // A change, a re-write of the same route, a withdrawal and a new route.
    for to in [via(2), via(1), Forwarding::Blackhole] {
        let error = writer.set(&kernel, dst(1), 24, to).await.unwrap_err();
        assert!(is_unrecorded(&error), "{error}");
    }
    assert!(is_unrecorded(
        &writer.remove(&kernel, dst(1), 24).await.unwrap_err()
    ));
    assert!(is_unrecorded(
        &writer.set(&kernel, dst(2), 24, via(1)).await.unwrap_err()
    ));
    let left = writer.held_routes()[0];
    assert!(is_unrecorded(
        &writer.remove_left_behind(&kernel, &left).await.unwrap_err()
    ));
    assert_eq!(kernel.slot(dst(1)), ours(via(1)));
    assert_eq!(kernel.slot(dst(2)), []);

    *record.broken.lock().unwrap() = false;
    writer.recover().unwrap();
    assert_eq!(set(&writer, &kernel, via(2)).await, None);
    assert_eq!(kernel.slot(dst(1)), ours(via(2)));
    writer.remove(&kernel, dst(1), 24).await.unwrap();
    assert_eq!(kernel.slot(dst(1)), []);
}

/// A batch is on record before any of it is written.
#[tokio::test]
async fn a_batch_is_recorded_before_it_is_written() {
    let kernel = Kernel::default();
    let (writer, record) = writer();
    let change = |d, to| Change {
        destination: dst(d),
        prefix_len: 24,
        to,
    };
    writer
        .prepare(&[
            change(1, Some(via(1))),
            change(2, Some(Forwarding::Blackhole)),
        ])
        .unwrap();
    assert_eq!(record.held.lock().unwrap().len(), 2);
    assert_eq!(kernel.slot(dst(1)), []);

    *record.broken.lock().unwrap() = true;
    let error = writer.prepare(&[change(3, Some(via(1)))]).unwrap_err();
    assert!(is_unrecorded(&error), "{error}");
}

/// A kernel that stops answering after `left` operations, as a process dying
/// at that point would see it.
struct Dying<'a> {
    kernel: &'a Kernel,
    left: Mutex<usize>,
}

impl Dying<'_> {
    async fn alive(&self) {
        let dead = {
            let mut left = self.left.lock().unwrap();
            let dead = *left == 0;
            *left = left.saturating_sub(1);
            dead
        };
        if dead {
            std::future::pending::<()>().await;
        }
    }
}

impl RouteOps for Dying<'_> {
    async fn add(&self, route: &OwnedRoute) -> io::Result<()> {
        self.alive().await;
        self.kernel.add(route).await
    }
    async fn append(&self, route: &OwnedRoute) -> io::Result<()> {
        self.alive().await;
        self.kernel.append(route).await
    }
    async fn delete(&self, route: &OwnedRoute) -> io::Result<bool> {
        self.alive().await;
        self.kernel.delete(route).await
    }
}

/// Wherever a process dies between recording a change and the kernel
/// operations that make it, the next one removes everything of its own from the
/// record and nothing else.
#[tokio::test]
async fn a_crash_between_any_two_operations_leaves_nothing_unrecorded() {
    let steps = [
        Some(via(1)),
        Some(via(2)),
        Some(Forwarding::Blackhole),
        Some(via(1)),
        None,
        Some(via(2)),
    ];
    let mut operations = 0;
    loop {
        let kernel = Kernel::default();
        let (writer, record) = writer();
        kernel.put(dst(9), via(9));
        let dying = Dying {
            kernel: &kernel,
            left: Mutex::new(operations),
        };
        let run = async {
            for step in steps {
                match step {
                    Some(to) => drop(writer.set(&dying, dst(1), 24, to).await),
                    None => writer.remove(&dying, dst(1), 24).await.unwrap(),
                }
            }
        };
        // Pending for ever once the kernel stops: dropping it is the crash.
        let mut run = std::pin::pin!(run);
        let finished = run
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready();

        // The next process.
        let left: Vec<OwnedRoute> = record.held.lock().unwrap().iter().copied().collect();
        let next = Ownership::new(TABLE, METRIC);
        for route in &left {
            next.remove_left_behind(&kernel, route).await.unwrap();
        }
        assert_eq!(kernel.slot(dst(1)), [], "died after {operations}");
        assert_eq!(kernel.slot(dst(9)), theirs(via(9)));
        if finished {
            break;
        }
        operations += 1;
    }
    assert!(operations >= 8, "every operation was a crash point");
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
    /// The ledger stops, or can again.
    Ledger(bool),
    /// Some of the coming deletes fail.
    FailDeletes(usize, usize),
    Cleanup,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0u8..3, 1u8..3).prop_map(|(d, g)| Step::Set(d, g)),
        (0u8..3).prop_map(Step::Blackhole),
        (0u8..3).prop_map(Step::Remove),
        (0u8..3).prop_map(Step::Take),
        (0u8..3).prop_map(Step::Give),
        any::<bool>().prop_map(Step::Ledger),
        (0usize..3, 0usize..4).prop_map(|(skip, fail)| Step::FailDeletes(skip, fail)),
        Just(Step::Cleanup),
    ]
}

/// The count is of the routes in the kernel, each family's own: a route is
/// counted once however often it is written, and one that could not be deleted
/// is counted until it is.
#[tokio::test]
async fn the_routes_held_are_counted_by_family() {
    let count = |writer: &Ownership| {
        let count = writer.held_count();
        (count.v4, count.v6)
    };
    let v6: IpAddr = "2001:db8::".parse().unwrap();
    let kernel = Kernel::default();
    let (writer, _) = writer();
    for to in [via(1), via(1), via(2), Forwarding::Blackhole] {
        writer.set(&kernel, dst(1), 24, to).await.unwrap();
        assert_eq!(count(&writer), (1, 0), "{to:?}");
    }
    writer
        .set(&kernel, v6, 48, Forwarding::Blackhole)
        .await
        .unwrap();
    assert_eq!(count(&writer), (1, 1));

    // Another source's, and nothing: not held, so not counted.
    kernel.put(dst(2), via(9));
    writer.set(&kernel, dst(2), 24, via(1)).await.unwrap_err();
    writer.remove(&kernel, dst(2), 24).await.unwrap();
    writer.remove(&kernel, dst(3), 24).await.unwrap();
    assert_eq!(count(&writer), (1, 1));

    // A replacement and a withdrawal that cannot delete the old route.
    *kernel.failing_deletes.lock().unwrap() = (0, usize::MAX);
    writer.set(&kernel, dst(1), 24, via(3)).await.unwrap_err();
    assert_eq!(kernel.slot(dst(1)).len(), 2);
    writer.remove(&kernel, v6, 48).await.unwrap_err();
    assert_eq!(count(&writer), (2, 1));
    *kernel.failing_deletes.lock().unwrap() = (0, 0);
    writer.cleanup(&kernel).await.unwrap();
    assert_eq!(count(&writer), (0, 0));
}

proptest! {
    /// However other writers' changes fall between the writer's calls, their
    /// routes are untouched, every route of the writer's in the kernel is one
    /// it knows and has recorded, and with nothing left to remove it has at
    /// most one for each destination.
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
                // Whether a delete may fail during this step.
                let failing =
                    kernel.failing_deletes.lock().unwrap().1 > 0 || writer.unfinished();
                match step {
                    Step::Set(d, g) => {
                        let before = kernel.slot(dst(d));
                        let result = writer.set(&kernel, dst(d), 24, via(g)).await;
                        let broken = record.failure().is_some();
                        if !failing {
                            prop_assert_eq!(result.is_err(), broken || strangers.contains(&d));
                        }
                        if broken {
                            prop_assert_eq!(kernel.slot(dst(d)), before);
                        }
                    }
                    Step::Blackhole(d) => {
                        let result =
                            writer.set(&kernel, dst(d), 24, Forwarding::Blackhole).await;
                        let broken = record.failure().is_some();
                        if !failing {
                            prop_assert_eq!(result.is_err(), broken || strangers.contains(&d));
                        }
                    }
                    Step::Remove(d) => {
                        let before = kernel.slot(dst(d));
                        if writer.remove(&kernel, dst(d), 24).await.is_err() && !failing {
                            prop_assert!(record.failure().is_some());
                            prop_assert_eq!(kernel.slot(dst(d)), before);
                        }
                    }
                    Step::Ledger(broken) => *record.broken.lock().unwrap() = broken,
                    Step::FailDeletes(skip, fail) => {
                        *kernel.failing_deletes.lock().unwrap() = (skip, fail);
                    }
                    Step::Cleanup => drop(writer.cleanup(&kernel).await),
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
                check_all_ours_are_known(&writer, &kernel, &record);
                for d in 0..3 {
                    let slot = kernel.slot(dst(d));
                    let others: Vec<Entry> = slot.iter().copied().filter(|e| e.stranger).collect();
                    if strangers.contains(&d) {
                        prop_assert_eq!(&others, &theirs(via(9)));
                    } else {
                        prop_assert!(others.is_empty());
                    }
                    if !writer.unfinished() {
                        let mine = slot.len() - others.len();
                        prop_assert!(mine <= usize::from(!strangers.contains(&d)));
                    }
                }
            }
            // Once everything works again, nothing of the writer's survives
            // its withdrawals.
            *kernel.failing_deletes.lock().unwrap() = (0, 0);
            *record.broken.lock().unwrap() = false;
            writer.recover().unwrap();
            for d in 0..3 {
                writer.remove(&kernel, dst(d), 24).await.unwrap();
                prop_assert!(kernel.slot(dst(d)).iter().all(|e| e.stranger));
            }
            Ok(())
        })?;
    }
}
