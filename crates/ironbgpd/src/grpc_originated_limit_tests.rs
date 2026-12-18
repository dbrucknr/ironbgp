//! #621, ADR-093: the limit on originated routes, through the RPCs that
//! originate and withdraw.
//!
//! The expectations come from the issue and the gate (PR-13), through a model
//! that knows nothing of how the daemon counts: a map of the originated
//! prefixes, and a limit for each family.
//!
//! - A request that would leave more distinct prefixes of a family originated
//!   than its limit is refused whole with `RESOURCE_EXHAUSTED`; the routes
//!   the daemon lists and the store's file are exactly as before.
//! - A request that adds no prefix to a family is never refused for it.
//! - A withdrawal always succeeds.
//! - While a batch is part way, the prefixes it has still to originate count
//!   as taken: the batch was accepted, so it must fit when it gets there,
//!   whatever was originated or withdrawn meanwhile.
//! - `GetOriginationLimits` (#656, ADR-099) gives each family's limit, the
//!   distinct prefixes originated, and those that the batch under way has
//!   still to add; and a refusal carries the same numbers as a detail, for
//!   exactly the families whose limit would be passed.
//!
//! Each check is a function that returns what went wrong, so that the same
//! check runs against the daemon (nothing may be wrong) and against a mutant
//! of it (something must be).

use std::collections::BTreeSet;
use std::sync::Arc;

use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::TestRunner;
use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request, Status};

use super::batch_tests::{
    Model, as_model, limits, new_store, platter_store, prefix, replayed, route, state,
    until_waiting,
};
use super::*;
use crate::daemon::mutants::{Mutant, activate};
use crate::daemon::originated_limit::before_publish;

/// The MED of the routes of a batch that others are interleaved with; no other
/// request uses it.
const BATCH_MED: u32 = 1_000_000;

/// One request.
#[derive(Debug, Clone)]
enum Op {
    Originate(u8),
    OriginateBatch(Vec<u8>),
    Withdraw(u8),
    WithdrawBatch(Vec<u8>),
}

/// A daemon with a limit, and the model of what it must originate.
struct World {
    state: Arc<RwLock<DaemonState>>,
    /// The state's `daemon_instance_id`, read once: later a batch may hold the
    /// state lock.
    instance: String,
    limit: Arc<OriginatedLimit>,
    max: [Option<usize>; 2],
    store: Option<(std::path::PathBuf, OriginatedStore)>,
    _dir: tempfile::TempDir,
    model: Model,
    /// What a batch under way has still to originate.
    unapplied: BTreeSet<String>,
    /// What a batch that was cut off never originated.
    cut_off: BTreeSet<String>,
    /// Another request originated a prefix of the batch under way: both hold
    /// a place for it, so a request may be refused that would just have
    /// fitted (ADR-093), though never accepted past the limit.
    overlapped: bool,
    /// The MED of the next origination, so that a replacement shows.
    med: u32,
    racing: Option<Racing>,
    wrong: Vec<String>,
}

/// Other callers' requests that register and end, without being accepted, just
/// before a change publishes its count: the one moment at which the state lock
/// doesn't keep them out and it matters. By turns, one registers at a change
/// and ends at the next.
struct Racing {
    registered: std::rc::Rc<std::cell::RefCell<Option<Claim>>>,
    _hook: before_publish::Guard,
}

impl Racing {
    fn start(limit: &Arc<OriginatedLimit>) -> Self {
        let registered = std::rc::Rc::new(std::cell::RefCell::new(None));
        let hook = {
            let (registered, limit) = (std::rc::Rc::clone(&registered), Arc::clone(limit));
            let index = originated_store::index(&[StoreKey::v4("10.9.9.0/24".parse().unwrap())]);
            before_publish::set(move || {
                let mut registered = registered.borrow_mut();
                *registered = match registered.take() {
                    Some(_) => None,
                    None => Some(limit.claim(Arc::clone(&index))),
                };
            })
        };
        Self {
            registered,
            _hook: hook,
        }
    }
}

/// How many prefixes of family `f` (0 for IPv4, 1 for IPv6) are in `set`.
fn count(set: &BTreeSet<String>, f: usize) -> usize {
    set.iter()
        .filter(|p| usize::from(p.contains(':')) == f)
        .count()
}

fn names(entries: &[u8]) -> BTreeSet<String> {
    entries.iter().map(|&i| prefix(i)).collect()
}

impl World {
    async fn new(max: [Option<usize>; 2], with_store: bool) -> Self {
        let state = state();
        let limit = OriginatedLimit::new(max[0], max[1], 90);
        state.write().await.originated_limit = Arc::clone(&limit);
        let instance = state.read().await.instance_id.to_string();
        let dir = tempfile::tempdir().unwrap();
        Self {
            state,
            instance,
            limit,
            max,
            store: with_store.then(|| new_store(&dir)),
            _dir: dir,
            model: Model::new(),
            unapplied: BTreeSet::new(),
            cut_off: BTreeSet::new(),
            overlapped: false,
            med: 0,
            racing: None,
            wrong: Vec::new(),
        }
    }

    /// With [`Racing`] requests from now on, if `racing` and there is a limit.
    fn racing(mut self, racing: bool) -> Self {
        self.racing = (racing && self.limit.is_set()).then(|| Racing::start(&self.limit));
        self
    }

    fn service(&self, holds: batch::Holds) -> OriginationServiceImpl {
        OriginationServiceImpl {
            state: Arc::clone(&self.state),
            instance: self.instance.clone(),
            holds,
            store: self.store.as_ref().map(|(_, store)| store.clone()),
            limit: Arc::clone(&self.limit),
        }
    }

    fn file(&self) -> Option<Vec<u8>> {
        self.store
            .as_ref()
            .map(|(path, _)| std::fs::read(path).unwrap())
    }

    /// Places held by the batch under way, by the model: for each prefix it
    /// has still to originate that is not originated now, if the family has a
    /// limit. Whether that is exact: not once another request has originated
    /// one of them, since both hold a place for it then (ADR-093).
    fn places(&self, f: usize) -> (u64, bool) {
        let left: BTreeSet<String> = self
            .unapplied
            .iter()
            .filter(|p| !self.model.contains_key(*p))
            .cloned()
            .collect();
        let places = if self.max[f].is_some() {
            count(&left, f) as u64
        } else {
            0
        };
        (places, !self.overlapped)
    }

    /// `(limit, originated, in progress)` of family `f` are the model's.
    fn check_limits(&mut self, when: &str, f: usize, got: (Option<u64>, u64, u64)) {
        let originated: BTreeSet<String> = self.model.keys().cloned().collect();
        let (places, exact) = self.places(f);
        let expected = (
            self.max[f].map(|max| max as u64),
            count(&originated, f) as u64,
            places,
        );
        if (got.0, got.1) != (expected.0, expected.1)
            || got.2 < places
            || (exact && got.2 != places)
        {
            self.wrong.push(format!(
                "{when}: the limits of family {f} are {got:?}, expected {expected:?}"
            ));
        }
    }

    /// The detail of a refusal of `request`: the families in `passes`, each
    /// with the numbers of the model.
    fn check_detail(&mut self, what: &str, request: &[u8], passes: &[usize], status: &Status) {
        let detail = match limit_detail(status) {
            Ok(detail) => detail,
            Err(e) => return self.wrong.push(format!("{what}: {e}")),
        };
        if detail.daemon_instance_id != self.instance {
            self.wrong.push(format!("{what}: the detail: {detail:?}"));
        }
        let new: BTreeSet<String> = names(request)
            .into_iter()
            .filter(|p| !self.model.contains_key(p))
            .collect();
        for (f, over) in [detail.ipv4, detail.ipv6].into_iter().enumerate() {
            let Some(over) = over else {
                if passes.contains(&f) {
                    self.wrong
                        .push(format!("{what}: the detail omits family {f}"));
                }
                continue;
            };
            let within = over.originated + over.in_progress + over.would_add <= over.max_routes;
            if within || (!passes.contains(&f) && !self.may_be_refused_early(request)) {
                self.wrong
                    .push(format!("{what}: the detail names family {f}: {over:?}"));
            }
            if over.would_add != count(&new, f) as u64 {
                self.wrong
                    .push(format!("{what}: {over:?} would add {}", count(&new, f)));
            }
            self.check_limits(
                what,
                f,
                (Some(over.max_routes), over.originated, over.in_progress),
            );
        }
    }

    /// The families whose limit originating `request` now would pass, by the
    /// model.
    fn passes(&self, request: &[u8]) -> Vec<usize> {
        let request = names(request);
        let originated: BTreeSet<String> = self.model.keys().cloned().collect();
        let taken: BTreeSet<String> = originated.union(&self.unapplied).cloned().collect();
        let after: BTreeSet<String> = taken.union(&request).cloned().collect();
        let new: BTreeSet<String> = request.difference(&originated).cloned().collect();
        (0..2)
            .filter(|&f| {
                self.max[f].is_some_and(|max| count(&new, f) > 0 && count(&after, f) > max)
            })
            .collect()
    }

    /// Whether `request` may be refused although it would just fit: it would
    /// add a route to a family with a limit, and it or an earlier request
    /// names a prefix the batch under way has still to originate.
    fn may_be_refused_early(&self, request: &[u8]) -> bool {
        let request = names(request);
        (self.overlapped || !request.is_disjoint(&self.unapplied))
            && request.iter().any(|p| {
                !self.model.contains_key(p) && self.max[usize::from(p.contains(':'))].is_some()
            })
    }

    /// Judges the answer to originating `request` against the model, made
    /// when the request was. Returns whether it was accepted.
    fn judge(&mut self, what: &str, request: &[u8], answer: &Result<u32, Status>) -> bool {
        let passes = self.passes(request);
        match answer {
            Ok(_) if passes.is_empty() => true,
            Ok(_) => {
                self.wrong.push(format!("{what}: accepted past the limit"));
                true
            }
            Err(status) => {
                if status.code() != Code::ResourceExhausted {
                    self.wrong.push(format!("{what}: {status:?}"));
                } else if passes.is_empty() && !self.may_be_refused_early(request) {
                    self.wrong.push(format!("{what}: refused within the limit"));
                }
                self.check_detail(what, request, &passes, status);
                for f in passes {
                    let setting = ["max_originated_routes_v4", "max_originated_routes_v6"][f];
                    let originated = self
                        .model
                        .keys()
                        .filter(|p| usize::from(p.contains(':')) == f)
                        .count();
                    for part in [
                        format!("{setting} is {}:", self.max[f].unwrap()),
                        format!(": {originated} ipv{}", [4, 6][f]),
                    ] {
                        if !status.message().contains(&part) {
                            self.wrong
                                .push(format!("{what}: {part:?} not in {:?}", status.message()));
                        }
                    }
                }
                false
            }
        }
    }

    /// Makes one request, whole, and checks the answer, the routes and the
    /// store after it.
    async fn run(&mut self, op: &Op) {
        let service = self.service(batch::Holds::default());
        let what = format!("{op:?}");
        self.med += 1;
        let med = self.med;
        let before = self.file();
        match op {
            Op::Originate(i) => {
                let answer = service
                    .originate_route(Request::new(route(*i, med)))
                    .await
                    .map(|_| 1);
                self.originated(&what, &[*i], &answer, before.as_deref());
            }
            Op::OriginateBatch(entries) => {
                let answer = service
                    .originate_routes(Request::new(batch_of(entries, med)))
                    .await
                    .map(|r| r.into_inner().count);
                self.originated(&what, entries, &answer, before.as_deref());
            }
            Op::Withdraw(i) => {
                let answer = service
                    .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
                        prefix: prefix(*i),
                        expect_daemon_instance_id: None,
                    }))
                    .await
                    .map(|_| ());
                self.withdrawn(&what, &[*i], &answer);
            }
            Op::WithdrawBatch(entries) => {
                let answer = service
                    .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                        prefixes: entries.iter().map(|&i| prefix(i)).collect(),
                        expect_daemon_instance_id: None,
                    }))
                    .await
                    .map(|_| ());
                self.withdrawn(&what, entries, &answer);
            }
        }
        self.look(&what).await;
    }

    /// The answer to an origination made whole with the next MED.
    fn originated(
        &mut self,
        what: &str,
        entries: &[u8],
        answer: &Result<u32, Status>,
        before: Option<&[u8]>,
    ) {
        if self.judge(what, entries, answer) {
            for p in names(entries) {
                self.overlapped |= self.unapplied.contains(&p);
                self.model.insert(p, self.med);
            }
        } else if self.file().as_deref() != before {
            self.wrong
                .push(format!("{what}: refused, and the store changed"));
        }
    }

    fn withdrawn(&mut self, what: &str, entries: &[u8], answer: &Result<(), Status>) {
        if let Err(status) = answer {
            self.wrong
                .push(format!("{what}: a withdrawal was refused: {status:?}"));
        }
        for p in names(entries) {
            self.model.remove(&p);
        }
    }

    /// The daemon's routes are the model's, and within the limits.
    async fn look(&mut self, when: &str) {
        let listed = as_model(&self.state).await;
        if listed != self.model {
            self.wrong
                .push(format!("{when}: {listed:?}, expected {:?}", self.model));
        }
        let service = self.service(batch::Holds::default());
        let limits = service
            .get_origination_limits(Request::new(proto::GetOriginationLimitsRequest {}))
            .await
            .unwrap()
            .into_inner();
        if limits.daemon_instance_id != self.instance {
            self.wrong.push(format!("{when}: {limits:?}"));
        }
        for (f, limit) in [limits.ipv4, limits.ipv6].into_iter().enumerate() {
            let limit = limit.expect("both families");
            self.check_limits(
                when,
                f,
                (limit.max_routes, limit.originated, limit.in_progress),
            );
        }
        let listed: BTreeSet<String> = listed.into_keys().collect();
        for f in 0..2 {
            if let Some(max) = self.max[f]
                && count(&listed, f) > max
            {
                self.wrong.push(format!(
                    "{when}: {} routes of family {f}, over {max}",
                    count(&listed, f)
                ));
            }
        }
    }

    /// With nothing under way: the store replays to the model, no request has
    /// kept a claim, and the count is that of the routes in the RIB.
    async fn finish(mut self) -> Vec<String> {
        if let Some(racing) = self.racing.take() {
            racing.registered.borrow_mut().take();
        }
        if let Some((path, _)) = &self.store {
            let mut replayed = replayed(path);
            let mut model = self.model.clone();
            // A batch is written before it is applied, so the store may have
            // what a batch that was cut off did not get to (ADR-088).
            for p in &self.cut_off {
                if replayed.get(p) == Some(&BATCH_MED) {
                    replayed.remove(p);
                    model.remove(p);
                }
            }
            if replayed != model {
                self.wrong
                    .push(format!("the store: {replayed:?}, not {model:?}"));
            }
        }
        if self.limit.claims_held() != 0 {
            self.wrong.push("a claim outlived its request".to_owned());
        }
        let in_rib = {
            let state = self.state.read().await;
            [
                state.rib.originated_routes.len(),
                state.rib.originated_routes_v6.len(),
            ]
        };
        let usage = self.limit.usage();
        if usage.map(|u| (u.originated, u.in_flight)) != in_rib.map(|n| (n, 0)) {
            self.wrong
                .push(format!("at rest: {usage:?}, with {in_rib:?} in the RIB"));
        }
        self.wrong
    }
}

/// The detail of `status`, read by the form `management.proto` gives it: one
/// `Any` with the message's type URL, in a `google.rpc.Status` that agrees with
/// the status.
fn limit_detail(status: &Status) -> Result<proto::OriginationLimitExceeded, String> {
    use prost::Message as _;
    let wrapped =
        tonic_types::pb::Status::decode(status.details()).map_err(|e| format!("details: {e}"))?;
    if (wrapped.code, wrapped.message.as_str()) != (status.code() as i32, status.message()) {
        return Err(format!("{wrapped:?} is not of {status:?}"));
    }
    match &wrapped.details[..] {
        [any] if any.type_url == "type.googleapis.com/ironbgp.v1.OriginationLimitExceeded" => {
            proto::OriginationLimitExceeded::decode(any.value.as_slice()).map_err(|e| e.to_string())
        }
        other => Err(format!("details: {other:?}")),
    }
}

fn batch_of(entries: &[u8], med: u32) -> OriginateRoutesRequest {
    OriginateRoutesRequest {
        routes: entries.iter().map(|&i| route(i, med)).collect(),
        expect_daemon_instance_id: None,
    }
}

// ── One request at a time ───────────────────────────────────────────────────

/// `ops` one after another. What went wrong.
async fn sequence(
    max: [Option<usize>; 2],
    with_store: bool,
    racing: bool,
    ops: &[Op],
) -> Vec<String> {
    let mut world = World::new(max, with_store).await.racing(racing);
    for op in ops {
        world.run(op).await;
    }
    world.finish().await
}

// ── Requests between the holds of a batch ───────────────────────────────────

#[derive(Debug, Clone)]
struct Interleaved {
    max: [Option<usize>; 2],
    with_store: bool,
    before: Vec<Op>,
    batch: Vec<u8>,
    per_hold: usize,
    /// `between[k]`: the requests made after the batch's `k`th hold.
    between: Vec<Vec<Op>>,
    /// The batch's caller goes away after this hold, if there are that many.
    cancelled_after: Option<usize>,
    /// See [`Racing`].
    racing: bool,
}

/// Makes `case.before`, then the batch with `case.between` made between its
/// holds. What went wrong.
async fn interleaved(case: &Interleaved) -> Vec<String> {
    let mut world = World::new(case.max, case.with_store)
        .await
        .racing(case.racing);
    for op in &case.before {
        world.run(op).await;
    }
    let (between, mut paused) = mpsc::channel::<batch::Between>(1);
    let service = world.service(batch::Holds {
        limits: limits(case.per_hold),
        between: Some(between),
        ..batch::Holds::default()
    });
    let med = BATCH_MED;
    let refused = !world.passes(&case.batch).is_empty();
    let before = world.file();
    let request = Request::new(batch_of(&case.batch, med));
    // Owns the service, so that the pause channel closes when the call ends.
    let (call, cancel) = futures::future::abortable(async move {
        service
            .originate_routes(request)
            .await
            .map(|r| r.into_inner().count)
    });
    let drive = async {
        let mut applied = 0;
        let mut hold = 0;
        while let Some(pause) = paused.recv().await {
            for &i in &case.batch[applied..pause.applied] {
                world.model.insert(prefix(i), med);
            }
            applied = pause.applied;
            world.unapplied = names(&case.batch[applied..]);
            world.look(&format!("after hold {hold}")).await;
            for op in case.between.get(hold).into_iter().flatten() {
                world.run(op).await;
            }
            if case.cancelled_after == Some(hold) {
                cancel.abort();
            }
            hold += 1;
            let _ = pause.resume.send(());
        }
        applied
    };
    let (answer, applied) = tokio::join!(call, drive);
    let Ok(answer) = answer else {
        // Cut off: what was applied stays, and nothing more comes.
        world.cut_off = std::mem::take(&mut world.unapplied);
        world.look("after the batch was cut off").await;
        return world.finish().await;
    };
    match (&answer, refused) {
        (Ok(n), false) => assert_eq!(*n as usize, case.batch.len()),
        (Ok(_), true) => world
            .wrong
            .push("the batch: accepted past the limit".into()),
        (Err(s), true) if s.code() == Code::ResourceExhausted => {
            if world.file() != before {
                world
                    .wrong
                    .push("the batch: refused, and the store changed".into());
            }
        }
        (Err(s), _) => world.wrong.push(format!("the batch: {s:?}")),
    }
    if answer.is_ok() {
        for &i in &case.batch[applied..] {
            world.model.insert(prefix(i), med);
        }
    }
    world.unapplied.clear();
    world.look("at the end").await;
    world.finish().await
}

fn runtime() -> tokio::runtime::Runtime {
    // One thread: a mutant is seen only on the thread that activated it.
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

/// `prefix(i)` for `i` in a range: three in four are IPv4.
fn op(originate: std::ops::Range<u8>, withdraw: std::ops::Range<u8>) -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => originate.clone().prop_map(Op::Originate),
        // Repeats in a batch are likely, and are one route.
        3 => prop::collection::vec(originate, 0..8).prop_map(Op::OriginateBatch),
        2 => withdraw.clone().prop_map(Op::Withdraw),
        1 => prop::collection::vec(withdraw, 0..6).prop_map(Op::WithdrawBatch),
    ]
}

fn max() -> impl Strategy<Value = [Option<usize>; 2]> {
    (
        prop::option::weighted(0.9, 1_usize..10),
        prop::option::weighted(0.8, 1_usize..4),
    )
        .prop_map(|(v4, v6)| [v4, v6])
}

fn cases() -> impl Strategy<Value = Interleaved> {
    (
        max(),
        any::<bool>(),
        prop::collection::vec(op(0..24, 0..24), 0..6),
        prop::collection::vec(0_u8..12, 1..10),
        1_usize..4,
        // Half of the cases keep other originations off the batch's
        // prefixes, where the expected answers are exact.
        prop_oneof![Just(0_u8), Just(12)],
        (prop::option::weighted(0.3, 0_usize..4), any::<bool>()),
    )
        .prop_flat_map(|(max, with_store, before, batch, per_hold, from, ends)| {
            prop::collection::vec(prop::collection::vec(op(from..24, 0..24), 0..4), 0..8).prop_map(
                move |between| Interleaved {
                    max,
                    with_store,
                    before: before.clone(),
                    batch: batch.clone(),
                    per_hold,
                    between,
                    cancelled_after: ends.0,
                    racing: ends.1,
                },
            )
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Any sequence of requests, with and without the originated-route store:
    /// each origination is refused exactly when the model says its family's
    /// limit would be passed, naming the limit and the count; a refused one
    /// leaves the routes and the store's file as they were; every withdrawal
    /// succeeds.
    #[test]
    fn the_count_never_passes_the_limit_and_a_refusal_changes_nothing(
        max in max(),
        with_store in any::<bool>(),
        racing in any::<bool>(),
        ops in prop::collection::vec(op(0..20, 0..20), 1..24),
    ) {
        let wrong = runtime().block_on(sequence(max, with_store, racing, &ops));
        prop_assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The same with requests made between the holds of a batch: what the
    /// batch has still to originate is kept for it.
    #[test]
    fn requests_between_the_holds_of_a_batch_never_pass_the_limit(case in cases()) {
        let wrong = runtime().block_on(interleaved(&case));
        prop_assert!(wrong.is_empty(), "{wrong:#?}");
    }
}

/// Whether one of the first 2000 cases of `strategy` (always the same ones)
/// goes wrong under `mutant` in the way `expected` says. Stops at the first;
/// otherwise gives everything that went wrong.
fn caught<S: Strategy>(
    mutant: Mutant,
    expected: &str,
    strategy: &S,
    run: impl Fn(&tokio::runtime::Runtime, S::Value) -> Vec<String>,
) -> Result<(), Vec<String>> {
    let runtime = runtime();
    let mut runner = TestRunner::deterministic();
    let _mutant = activate(mutant);
    let mut others = Vec::new();
    for _ in 0..2000 {
        let case = strategy.new_tree(&mut runner).unwrap().current();
        let wrong = run(&runtime, case);
        if wrong.iter().any(|w| w.contains(expected)) {
            return Ok(());
        }
        others.extend(wrong);
    }
    Err(others)
}

/// Negative controls: each part of the check removed is caught by the
/// property that covers it, for the reason it should be.
#[test]
fn the_sequence_check_fails_without_each_part_of_the_limit() {
    let strategy = (
        max(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(op(0..20, 0..20), 1..24),
    );
    for (mutant, expected) in [
        (Mutant::OriginatedLimitUnchecked, "accepted past the limit"),
        (
            Mutant::OriginatedLimitCountsReplacements,
            "refused within the limit",
        ),
        (
            Mutant::OriginatedCountLeftToThePublish,
            ": the limits of family",
        ),
    ] {
        caught(
            mutant,
            expected,
            &strategy,
            |runtime, (max, with_store, racing, ops)| {
                runtime.block_on(sequence(max, with_store, racing, &ops))
            },
        )
        .unwrap_or_else(|wrong| panic!("{mutant:?} was not caught: {wrong:#?}"));
    }
}

/// Negative controls for the numbers read. A place not given back to a batch
/// whose route was withdrawn shows in `GetOriginationLimits` between its holds;
/// a count left stale by a withdrawal shows also once everything has ended.
#[test]
fn the_limits_read_go_wrong_when_a_withdrawal_is_forgotten() {
    for (mutant, expected) in [
        (
            Mutant::OriginatedLimitForgetsWithdrawals,
            ": the limits of family",
        ),
        (
            Mutant::OriginatedCountLeftToThePublish,
            ": the limits of family",
        ),
        (Mutant::OriginatedCountLeftToThePublish, "at rest: "),
    ] {
        caught(mutant, expected, &cases(), |runtime, case| {
            runtime.block_on(interleaved(&case))
        })
        .unwrap_or_else(|wrong| panic!("{mutant:?} was not caught: {wrong:#?}"));
    }
}

/// Negative controls for a batch under way: the count passes the limit.
#[test]
fn the_interleaving_check_fails_when_the_batch_under_way_is_forgotten() {
    for mutant in [
        Mutant::OriginatedLimitForgetsInFlight,
        Mutant::OriginatedLimitForgetsWithdrawals,
    ] {
        // A batch that runs to its end is the one that can pass the limit.
        let whole = cases().prop_map(|case| Interleaved {
            cancelled_after: None,
            ..case
        });
        caught(mutant, ", over ", &whole, |runtime, case| {
            runtime.block_on(interleaved(&case))
        })
        .unwrap_or_else(|wrong| panic!("{mutant:?} was not caught: {wrong:#?}"));
    }
}

// ── GetOriginationLimits ────────────────────────────────────────────────────

/// #656: the limit can't be worked out from the routes held when a refusal
/// comes. With 5 of 6 places taken a batch of 2 is refused, and with none taken
/// a batch of 7: the answer names the limit, not the count, both in the refusal
/// and when asked.
#[tokio::test]
async fn a_batch_larger_than_the_room_is_told_the_limit_not_the_count() {
    for (held, batch) in [
        (vec![0, 1, 2, 4, 5], vec![6, 8]),
        (vec![], vec![0, 1, 2, 4, 5, 6, 8]),
    ] {
        let mut world = World::new([Some(6), None], false).await;
        world.run(&Op::OriginateBatch(held.clone())).await;
        let service = world.service(batch::Holds::default());
        let status = service
            .originate_routes(Request::new(batch_of(&batch, 9)))
            .await
            .unwrap_err();
        assert_eq!(
            limit_detail(&status),
            Ok(proto::OriginationLimitExceeded {
                daemon_instance_id: world.instance.clone(),
                ipv4: Some(proto::ExceededOriginationLimit {
                    max_routes: 6,
                    originated: held.len() as u64,
                    in_progress: 0,
                    would_add: batch.len() as u64,
                }),
                ipv6: None,
            })
        );
        world.look("after the refusal").await;
        assert!(world.finish().await.is_empty());
    }
}

/// It is answered at once while something else holds the state lock, as each
/// hold of a batch does: it never waits for it.
#[tokio::test]
async fn the_limits_are_answered_while_the_state_lock_is_held() {
    use futures::FutureExt as _;
    let world = World::new([Some(6), None], false).await;
    let service = world.service(batch::Holds::default());
    let _held = world.state.write().await;
    let limits = service
        .get_origination_limits(Request::new(proto::GetOriginationLimitsRequest {}))
        .now_or_never()
        .expect("answered without waiting")
        .unwrap()
        .into_inner();
    assert_eq!(limits.ipv4.unwrap().max_routes, Some(6));
    // The control: a read that takes the lock does wait.
    let listed = service
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
        .now_or_never();
    assert!(listed.is_none(), "the lock was not held");
}

// ── The issue's cases, one by one ───────────────────────────────────────────

/// "A batch that would cross the limit is refused whole, and the store file
/// is unchanged." The answer names the limit, the count and what the batch
/// would add, and every route originated before stays.
#[tokio::test]
async fn a_batch_past_the_limit_is_refused_whole() {
    let mut world = World::new([Some(4), None], true).await;
    world.run(&Op::OriginateBatch(vec![0, 1, 2])).await;
    let (file, model) = (world.file(), world.model.clone());

    // 4 fits; 5 does not. IPv6 (3, 7) has no limit.
    let status = world
        .service(batch::Holds::default())
        .originate_routes(Request::new(batch_of(&[4, 5, 3, 7, 0], 9)))
        .await
        .unwrap_err();

    assert_eq!(status.code(), Code::ResourceExhausted);
    assert_eq!(
        status.message(),
        "max_originated_routes_v4 is 4: 3 ipv4 routes are originated now and this request would \
         add 2; nothing was originated, and withdrawals are still accepted"
    );
    assert_eq!(as_model(&world.state).await, model);
    assert_eq!(world.file(), file);
    assert!(world.finish().await.is_empty());
}

/// A batch over both limits names both; over one, that one only.
#[tokio::test]
async fn a_batch_of_both_families_is_refused_for_the_ones_it_passes() {
    for (entries, v4, v6) in [
        (vec![0, 1, 2, 3, 7], true, true),
        (vec![0, 1, 2, 3], true, false),
        (vec![0, 1, 3, 7], false, true),
    ] {
        let world = World::new([Some(2), Some(1)], false).await;
        let status = world
            .service(batch::Holds::default())
            .originate_routes(Request::new(batch_of(&entries, 9)))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
        let named = |setting| status.message().contains(setting);
        assert_eq!(
            (
                named("max_originated_routes_v4"),
                named("max_originated_routes_v6")
            ),
            (v4, v6),
            "{entries:?}: {}",
            status.message()
        );
        assert!(as_model(&world.state).await.is_empty(), "{entries:?}");
    }
}

/// A prefix is one route however it is spelled (RFC 4271 §4.3: trailing bits
/// are irrelevant), in a batch and against the table.
#[tokio::test]
async fn two_spellings_of_a_prefix_take_one_place() {
    let world = World::new([Some(1), None], false).await;
    let spelled = |prefix: &str| OriginateRouteRequest {
        prefix: prefix.to_owned(),
        ..route(0, 1)
    };
    let service = world.service(batch::Holds::default());
    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![spelled("10.1.0.0/24"), spelled("10.1.0.9/24")],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    service
        .originate_route(Request::new(spelled("10.1.0.200/24")))
        .await
        .unwrap();
    let status = service
        .originate_route(Request::new(spelled("10.1.1.0/24")))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::ResourceExhausted);
}

/// A single change waits for a flush between its check and its apply
/// (ADR-088). Another made meanwhile is refused the last place: the first
/// has it. Once the first is applied, the place is its route.
async fn single_behind_a_flush() -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let (_, platter, store, _) = platter_store(&dir);
    let world = World::new([Some(1), None], false).await;
    let first = OriginationServiceImpl {
        store: Some(store.clone()),
        ..world.service(batch::Holds::default())
    };
    let second = OriginationServiceImpl {
        store: Some(store.clone()),
        ..world.service(batch::Holds::default())
    };
    platter.hold();
    let waiting = *store.flush.waiters.borrow();
    let originate = |service: OriginationServiceImpl, i| {
        tokio::spawn(async move {
            service
                .originate_route(Request::new(route(i, 1)))
                .await
                .map(drop)
        })
    };
    let first = originate(first, 0);
    until_waiting(&store, waiting, 1, &[&first]).await;
    let mut wrong = Vec::new();
    if !as_model(&world.state).await.is_empty() {
        wrong.push("precondition: the first is not applied yet".to_owned());
    }
    let second = originate(second, 1);
    until_waiting(&store, waiting, 2, &[&second]).await;
    let refused = second.is_finished();
    platter.let_go();
    first.await.unwrap().unwrap();
    match second.await.unwrap() {
        Err(s) if refused && s.code() == Code::ResourceExhausted => {
            if !s.message().contains("requests in progress may add 1 more") {
                wrong.push(s.message().to_owned());
            }
        }
        other => wrong.push(format!("the second was not refused: {other:?}")),
    }
    let originated = as_model(&world.state).await.len();
    if originated > 1 {
        wrong.push(format!("{originated} routes, over 1"));
    }
    wrong
}

#[tokio::test]
async fn a_single_change_waiting_for_its_flush_keeps_its_place() {
    assert_eq!(single_behind_a_flush().await, Vec::<String>::new());
}

/// Negative control for the above.
#[tokio::test]
async fn the_flush_check_fails_when_the_change_waiting_is_forgotten() {
    let _mutant = activate(Mutant::OriginatedLimitForgetsInFlight);
    let wrong = single_behind_a_flush().await;
    assert!(wrong.iter().any(|w| w == "2 routes, over 1"), "{wrong:?}");
}

/// A batch cut off part way (its caller goes away, or the daemon begins to
/// stop) gives up the places it had not filled, and only those.
#[tokio::test]
async fn a_batch_cut_off_gives_up_the_places_it_had_not_filled() {
    for with_store in [false, true] {
        let world = World::new([Some(6), None], with_store).await;
        let (between, mut paused) = mpsc::channel::<batch::Between>(1);
        let batched = world.service(batch::Holds {
            limits: limits(2),
            between: Some(between),
            ..batch::Holds::default()
        });
        let plain = world.service(batch::Holds::default());
        let mut call =
            Box::pin(batched.originate_routes(Request::new(batch_of(&[0, 1, 2, 4, 5, 6], 1))));
        let pause = tokio::select! {
            _ = &mut call => panic!("the batch finished"),
            pause = paused.recv() => pause.unwrap(),
        };
        assert_eq!(pause.applied, 2);
        // All six places are taken while it runs.
        let other = |i| plain.originate_route(Request::new(route(i, 1)));
        assert_eq!(other(8).await.unwrap_err().code(), Code::ResourceExhausted);
        drop(call);
        assert_eq!(world.limit.claims_held(), 0);
        for i in [8, 9, 10, 12] {
            other(i).await.unwrap();
        }
        assert_eq!(other(13).await.unwrap_err().code(), Code::ResourceExhausted);
        assert_eq!(as_model(&world.state).await.len(), 6);
    }
}

/// A refusal is counted by family: the new routes of the family whose limit
/// would be passed. An accepted change counts nothing.
#[tokio::test]
async fn refused_routes_are_counted_by_family() {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _recording = metrics::set_default_local_recorder(&recorder);
    let mut world = World::new([Some(2), Some(1)], false).await;
    // Accepted; then 2 new IPv4 routes past the limit (0 is there already),
    // with an IPv6 one that fits; then one more IPv4.
    for op in [
        Op::OriginateBatch(vec![0, 1]),
        Op::OriginateBatch(vec![0, 2, 4, 3]),
        Op::Originate(5),
    ] {
        world.run(&op).await;
    }
    let counted: Vec<(String, u64)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgpd_originated_routes_refused_total")
        .map(|(key, _, _, value)| {
            let afi = key.key().labels().next().unwrap().value().to_owned();
            let metrics_util::debugging::DebugValue::Counter(n) = value else {
                panic!("a counter");
            };
            (afi, n)
        })
        .collect();
    assert_eq!(counted, [("ipv4".to_owned(), 3)]);
    assert!(world.finish().await.is_empty());
}
