//! Waits for observers to hold what they should, and judges the outcome.
//!
//! RFC 4271 §9.2.1.1 lets a speaker hold back another advertisement of a
//! destination until `MinRouteAdvertisementIntervalTimer` has passed since the
//! last one, and `pathvectord` does so toward external peers (fixed 30 s, with
//! a flush every 15 s; teardown withdrawals bypass it, #180). So a prefix an
//! external observer was sent less than that long ago is not waited for.
//! It becomes a [`Deferred`] obligation with its own deadline, and fails then
//! if it has not arrived. Withdrawals, first advertisements and everything
//! toward internal peers are held to the ordinary bounds.
//!
//! The daemon may also release a held-back *older* value just before a change
//! reaches it. That restarts the interval, so a replacement then counts from
//! the release.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use tokio::time::sleep;

use super::{
    checks::{Check, CheckBook, Samples},
    speaker::Peer,
    table::{ChangeKind, Diff, Expected, ExpectedTable, Replaced, changes},
    wire::Prefix,
};

/// RFC 4271 §10: the suggested interval for external peers, and the daemon's.
pub const MRAI: Duration = Duration::from_secs(30);

/// How long after the harness starts waiting the daemon may still be acting on
/// what preceded the change: a source's UPDATE is sent but not yet processed.
const APPLY_GRACE: Duration = Duration::from_millis(500);

/// One observer and what its table was and should now be.
pub struct Watch<'a> {
    /// Identifies the observer across steps.
    pub id: usize,
    pub peer: &'a Peer,
    pub before: &'a ExpectedTable,
    pub after: &'a ExpectedTable,
    /// Whether the daemon may rate-limit advertisements to it.
    pub rate_limited: bool,
}

/// Latency samples over a run.
#[derive(Debug, Default)]
pub struct Timings {
    pub announce: Samples,
    pub withdraw: Samples,
    /// Advertisements the daemon was allowed to hold back.
    pub readvertise: Samples,
    /// Verdicts whose deadline counted from a released old value: waits the
    /// harness allowed that it otherwise would not have.
    pub from_release: u64,
    /// `(step, time from the first reconnect attempt to an established session)`.
    pub reconnect: Vec<(&'static str, Duration)>,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long every observer has to match.
    pub deadline: Duration,
    /// A change that takes longer than this is late even though it arrived.
    pub late: Duration,
    /// [`MRAI`], shortened by tests.
    pub mrai: Duration,
}

impl Limits {
    /// When a held-back advertisement is overdue: the interval from the last
    /// one, half again for the daemon's flush tick, plus the usual allowance.
    fn due(&self, last_sent: Instant) -> Instant {
        last_sent + self.allowance()
    }

    fn allowance(&self) -> Duration {
        self.mrai + self.mrai / 2 + self.late
    }
}

#[derive(Debug, Clone)]
struct Obligation {
    issued: Instant,
    due: Instant,
    want: Expected,
    /// For a replacement: if the old value is released after all, `due` moves
    /// to `allow` after that.
    replaced: Option<Replaced>,
    allow: Duration,
}

/// When one step's changes were made.
#[derive(Clone, Copy)]
struct Step {
    issued: Instant,
    /// By when the daemon has them.
    applied: Instant,
    limits: Limits,
}

impl Step {
    /// What `p` replaces and with what, if this step modifies it.
    fn replaced(self, w: &Watch<'_>, p: Prefix) -> Option<(Replaced, Expected)> {
        let (old, want) = (w.before.get(&p)?, w.after.get(&p)?);
        (old != want).then(|| {
            let replaced = Replaced {
                old: old.clone(),
                from: self.issued,
                until: self.applied,
            };
            (replaced, want.clone())
        })
    }

    /// An obligation counted from the peer's last advertisement of the prefix.
    fn obligation(
        self,
        last_sent: Instant,
        want: Expected,
        replaced: Option<Replaced>,
    ) -> Obligation {
        Obligation {
            issued: self.issued,
            due: self.limits.due(last_sent),
            want,
            replaced,
            allow: self.limits.allowance(),
        }
    }
}

/// Where verdicts and samples go.
struct Record<'a> {
    book: &'a mut CheckBook,
    timings: &'a mut Timings,
}

impl Record<'_> {
    /// Judges an obligation by when the advertisement arrived, never by when
    /// this is called. Returns false while there is nothing to say yet: it has
    /// not arrived and is not yet overdue.
    fn judge(&mut self, peer: &Peer, p: Prefix, owed: &Obligation, now: Instant) -> bool {
        let name = peer.spec.name;
        let after = |t: Instant| t.saturating_duration_since(owed.issued);
        let released = peer.table(|t| t.owed_release(p));
        let due = released.map_or(owed.due, |at| owed.due.max(at + owed.allow));
        let verdict = match peer.table(|t| t.arrived(p)) {
            Some(at) => {
                self.timings.readvertise.push(after(at));
                if at <= due {
                    Ok(())
                } else {
                    Err(format!(
                        "{name}: {p} advertised {:?} after the change, {:?} past due",
                        after(at),
                        at - due
                    ))
                }
            }
            None if now > due => {
                // What did come, for whoever reads the failure.
                let last = peer.table(|t| t.announced_before(p, now));
                Err(format!(
                    "{name}: {p} still not advertised {:?} after the change; due {:?} after it; \
                     last announcement of it {}",
                    after(now),
                    after(due),
                    last.map_or_else(
                        || "never".to_string(),
                        |t| if t >= owed.issued {
                            format!("{:?} after it", after(t))
                        } else {
                            format!("{:?} before it", owed.issued - t)
                        }
                    )
                ))
            }
            None => return false,
        };
        self.timings.from_release += u64::from(released.is_some());
        self.book.record(Check::ReadvertisementLatency, verdict);
        true
    }

    /// Ends an obligation that no longer applies: the route changed again, or
    /// the session is going away. What was already overdue still fails; what
    /// was not yet due is dropped without a verdict.
    fn retire(&mut self, peer: &Peer, p: Prefix, owed: &Obligation, now: Instant) {
        self.judge(peer, p, owed, now);
        peer.table(|t| t.settle_debt(p));
    }
}

/// Advertisements still owed under the rate limit.
#[derive(Debug, Default)]
pub struct Deferred(BTreeMap<(usize, Prefix), Obligation>);

impl Deferred {
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn keys_of(&self, id: usize) -> Vec<Prefix> {
        self.0
            .keys()
            .filter(|&&(i, _)| i == id)
            .map(|&(_, p)| p)
            .collect()
    }

    /// Ends every obligation toward one observer, before its session is closed
    /// or it stops reading: a new session gets a table dump, which no rate
    /// limit applies to.
    pub fn drop_observer(
        &mut self,
        id: usize,
        peer: &Peer,
        book: &mut CheckBook,
        timings: &mut Timings,
    ) {
        let now = Instant::now();
        let mut record = Record { book, timings };
        for p in self.keys_of(id) {
            if let Some(owed) = self.0.remove(&(id, p)) {
                record.retire(peer, p, &owed, now);
            }
        }
    }

    /// Starts an obligation, ending any earlier one for the same prefix.
    fn owe(
        &mut self,
        id: usize,
        peer: &Peer,
        p: Prefix,
        owed: Obligation,
        record: &mut Record<'_>,
    ) {
        if let Some(old) = self.0.remove(&(id, p)) {
            record.retire(peer, p, &old, owed.issued);
        }
        peer.table(|t| t.owe(p, &owed.want, owed.replaced.clone()));
        self.0.insert((id, p), owed);
    }

    /// A change not expected to be held back is after all, if the daemon
    /// releases the old value before it has the new one. Returns whether `p`
    /// is now owed for that reason.
    fn adopt_release(
        &mut self,
        w: &Watch<'_>,
        p: Prefix,
        step: Step,
        record: &mut Record<'_>,
    ) -> bool {
        let Some((replaced, want)) = step.replaced(w, p) else {
            return false;
        };
        let Some(released) = w.peer.table(|t| t.released(p, &replaced)) else {
            return false;
        };
        let owed = step.obligation(released, want, Some(replaced));
        self.owe(w.id, w.peer, p, owed, record);
        true
    }

    /// Notes which of this step's changes the daemon may hold back, and ends
    /// obligations the step has made moot.
    fn adopt(&mut self, w: &Watch<'_>, step: Step, record: &mut Record<'_>) {
        let Step { issued, limits, .. } = step;
        // Whatever replaces a route ends the wait for it, whether or not the
        // replacement may be held back in turn: the old value is never coming.
        for p in self.keys_of(w.id) {
            let superseded = self
                .0
                .get(&(w.id, p))
                .is_some_and(|o| w.after.get(&p) != Some(&o.want));
            if superseded && let Some(owed) = self.0.remove(&(w.id, p)) {
                record.retire(w.peer, p, &owed, issued);
            }
        }
        if !w.rate_limited {
            return;
        }
        for (p, kind) in changes(w.before, w.after) {
            if kind == ChangeKind::Withdraw {
                continue;
            }
            let last = w.peer.table(|t| t.announced_before(p, issued));
            if let (Some(last), Some(want)) = (
                last.filter(|&last| issued < last + limits.mrai),
                w.after.get(&p),
            ) {
                let replaced = step.replaced(w, p).map(|(replaced, _)| replaced);
                let owed = step.obligation(last, want.clone(), replaced);
                self.owe(w.id, w.peer, p, owed, record);
            }
        }
    }

    /// Records the obligations now met or now overdue.
    fn settle(&mut self, watches: &[Watch<'_>], record: &mut Record<'_>) {
        let now = Instant::now();
        self.0.retain(|&(id, p), owed| {
            let Some(w) = watches.iter().find(|w| w.id == id) else {
                return true;
            };
            if !record.judge(w.peer, p, owed, now) {
                return true;
            }
            w.peer.table(|t| t.settle_debt(p));
            false
        });
    }

    /// The table's difference, leaving out what is not owed yet.
    #[must_use]
    pub fn outstanding(&self, w: &Watch<'_>) -> Diff {
        let mut diff = w.peer.table(|t| t.diff(w.after));
        let waiting = |p: &Prefix| self.0.contains_key(&(w.id, *p));
        diff.missing.retain(|p| !waiting(p));
        diff.wrong.retain(|(p, _)| !waiting(p));
        diff
    }
}

/// The slowest of a step's changes of one kind, and any that never came.
#[derive(Default)]
struct Slowest {
    worst: Option<Duration>,
    never: Vec<Prefix>,
}

/// Waits until every watched table matches apart from held-back
/// advertisements, or the deadline passes, or a watched session ends. Then
/// records, per observer, what is missing, stale or wrong, and whether the
/// step's slowest announcement and withdrawal since `issued` were within
/// bounds. Latencies come from when messages arrived. Returns whether all
/// matched.
pub async fn converge(
    watches: &[Watch<'_>],
    step: &str,
    issued: Instant,
    limits: Limits,
    book: &mut CheckBook,
    timings: &mut Timings,
    deferred: &mut Deferred,
) -> bool {
    let mut record = Record {
        book: &mut *book,
        timings: &mut *timings,
    };
    let started = Instant::now();
    let step_made = Step {
        issued,
        applied: started + APPLY_GRACE,
        limits,
    };
    for w in watches {
        deferred.adopt(w, step_made, &mut record);
    }
    // Judged against their own deadline, however soon they arrive.
    let mut held: BTreeSet<(usize, Prefix)> = deferred.0.keys().copied().collect();
    let replaced: Vec<(usize, Prefix)> = watches
        .iter()
        .enumerate()
        .filter(|(_, w)| w.rate_limited)
        .flat_map(|(i, w)| {
            changes(w.before, w.after)
                .into_iter()
                .filter(|&(_, kind)| kind == ChangeKind::Modify)
                .map(move |(p, _)| (i, p))
        })
        .collect();
    let converged = loop {
        for &(i, p) in &replaced {
            let w = &watches[i];
            if !held.contains(&(w.id, p)) && deferred.adopt_release(w, p, step_made, &mut record) {
                held.insert((w.id, p));
            }
        }
        deferred.settle(watches, &mut record);
        if watches.iter().all(|w| deferred.outstanding(w).is_empty()) {
            break true;
        }
        // A session that has ended will not converge by waiting.
        if watches.iter().any(|w| !w.peer.is_up()) || started.elapsed() >= limits.deadline {
            break false;
        }
        sleep(Duration::from_millis(20)).await;
    };

    let mut announced = Slowest::default();
    let mut withdrawn = Slowest::default();
    for w in watches {
        book.judge_table(w.peer.spec.name, step, &deferred.outstanding(w));
        for (p, kind) in changes(w.before, w.after) {
            if held.contains(&(w.id, p)) {
                continue;
            }
            // A lost session empties the table, which is not the daemon
            // delivering a withdrawal.
            let latency = w
                .peer
                .is_up()
                .then(|| w.peer.table(|t| t.latency(p, w.after.get(&p), issued)))
                .flatten();
            let (slowest, samples) = if kind == ChangeKind::Withdraw {
                (&mut withdrawn, &mut timings.withdraw)
            } else {
                (&mut announced, &mut timings.announce)
            };
            match latency {
                Some(latency) => {
                    samples.push(latency);
                    slowest.worst = slowest.worst.max(Some(latency));
                }
                // However briefly we waited, it did not come.
                None => slowest.never.push(p),
            }
        }
    }
    for (check, slowest) in [
        (Check::AnnounceLatency, announced),
        (Check::WithdrawLatency, withdrawn),
    ] {
        if let Some(first) = slowest.never.first() {
            book.fail(
                check,
                format!(
                    "{step}: {} never arrived, e.g. {first}",
                    slowest.never.len()
                ),
            );
        } else if let Some(worst) = slowest.worst {
            book.judge_latency(check, step, worst, limits.late);
        }
    }
    converged
}

/// Waits out every held-back advertisement toward the watched observers,
/// failing those that come late or never.
pub async fn drain(
    watches: &[Watch<'_>],
    book: &mut CheckBook,
    timings: &mut Timings,
    deferred: &mut Deferred,
) {
    let mut record = Record { book, timings };
    while deferred
        .0
        .keys()
        .any(|&(id, _)| watches.iter().any(|w| w.id == id))
    {
        deferred.settle(watches, &mut record);
        sleep(Duration::from_millis(50)).await;
    }
}

/// The judgement end to end: a scripted stand-in for the daemon speaks BGP
/// over real TCP to a real [`Peer`], and each injected fault must be caught.
#[cfg(test)]
pub(super) mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    use super::*;
    use crate::soak::{
        checks::Status,
        speaker::Spec,
        table::{LocalPrefRule, Rule},
        wire::{self, Announce, Prefix},
    };

    fn p(n: u8) -> Prefix {
        Prefix::new(Ipv4Addr::new(10, 0, n, 0), 24)
    }

    fn attrs() -> Announce {
        Announce {
            origin: 0,
            as_path: vec![64500],
            next_hop: Ipv4Addr::LOCALHOST,
            med: None,
            communities: Vec::new(),
            large_communities: Vec::new(),
        }
    }

    fn table(prefixes: &[Prefix]) -> ExpectedTable {
        prefixes
            .iter()
            .map(|p| {
                (
                    *p,
                    Expected {
                        origin: 0,
                        as_path: vec![64500],
                        next_hop: Ipv4Addr::LOCALHOST,
                        med: Rule::Absent,
                        local_pref: LocalPrefRule::Absent,
                        communities: Vec::new(),
                        large_communities: Vec::new(),
                        extended_communities: Vec::new(),
                    },
                )
            })
            .collect()
    }

    /// Completes the handshake, then writes whatever the test sends it.
    async fn stand_in() -> (SocketAddr, mpsc::UnboundedSender<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<Vec<u8>>>();
        tokio::spawn(async move {
            let (mut stream, _): (TcpStream, _) = listener.accept().await.unwrap();
            let mut sink = [0u8; 4096];
            let _ = stream.read(&mut sink).await.unwrap();
            let mut hello = wire::open(64500, 90, Ipv4Addr::LOCALHOST);
            hello.extend(wire::keepalive());
            stream.write_all(&hello).await.unwrap();
            while let Some(msgs) = rx.recv().await {
                for m in msgs {
                    stream.write_all(&m).await.unwrap();
                }
            }
        });
        (addr, tx)
    }

    pub(in crate::soak) async fn observer() -> (Peer, mpsc::UnboundedSender<Vec<Vec<u8>>>) {
        let (addr, tx) = stand_in().await;
        let mut peer = Peer::new(Spec {
            name: "observer",
            addr: Ipv4Addr::LOCALHOST,
            asn: 64510,
            hold: 90,
            recv_buffer: None,
        });
        peer.connect_as(addr, 64510, Duration::from_secs(10))
            .await
            .unwrap();
        (peer, tx)
    }

    /// Generous, so that a loaded CI runner cannot make a prompt delivery look
    /// late. The injected delays are past these bounds by a margin.
    const LIMITS: Limits = Limits {
        deadline: Duration::from_secs(4),
        late: Duration::from_secs(1),
        mrai: Duration::from_secs(2),
    };

    fn watch<'a>(
        peer: &'a Peer,
        before: &'a ExpectedTable,
        after: &'a ExpectedTable,
        rate_limited: bool,
    ) -> Watch<'a> {
        Watch {
            id: 0,
            peer,
            before,
            after,
            rate_limited,
        }
    }

    async fn judge(
        peer: &Peer,
        before: &ExpectedTable,
        after: &ExpectedTable,
        issued: Instant,
    ) -> (bool, CheckBook) {
        let mut book = CheckBook::default();
        let converged = converge(
            &[watch(peer, before, after, false)],
            "step",
            issued,
            LIMITS,
            &mut book,
            &mut Timings::default(),
            &mut Deferred::default(),
        )
        .await;
        (converged, book)
    }

    #[tokio::test]
    async fn delivery_on_time_passes_every_check() {
        let (peer, daemon) = observer().await;
        let after = table(&[p(1), p(2)]);
        let issued = Instant::now();
        daemon
            .send(wire::announce(&attrs(), &[p(1), p(2)]))
            .unwrap();
        let (converged, book) = judge(&peer, &ExpectedTable::new(), &after, issued).await;
        assert!(converged);
        for c in [
            Check::DownstreamMissing,
            Check::DownstreamStale,
            Check::DownstreamAttributes,
            Check::AnnounceLatency,
        ] {
            assert_eq!(book.status(c), Status::Pass, "{c:?}");
        }
    }

    #[tokio::test]
    async fn an_advertisement_the_daemon_never_sends_is_caught_as_missing() {
        let (peer, daemon) = observer().await;
        let issued = Instant::now();
        daemon.send(wire::announce(&attrs(), &[p(1)])).unwrap();
        let (converged, book) =
            judge(&peer, &ExpectedTable::new(), &table(&[p(1), p(2)]), issued).await;
        assert!(!converged);
        assert_eq!(book.status(Check::DownstreamMissing), Status::Fail);
        assert_eq!(book.status(Check::DownstreamStale), Status::Pass);
        assert_eq!(book.status(Check::AnnounceLatency), Status::Fail);
    }

    #[tokio::test]
    async fn a_withdrawal_the_daemon_never_sends_is_caught_as_stale() {
        let (peer, daemon) = observer().await;
        let before = table(&[p(1), p(2)]);
        daemon
            .send(wire::announce(&attrs(), &[p(1), p(2)]))
            .unwrap();
        assert!(
            judge(&peer, &ExpectedTable::new(), &before, Instant::now())
                .await
                .0
        );
        let (converged, book) = judge(&peer, &before, &table(&[p(1)]), Instant::now()).await;
        assert!(!converged);
        assert_eq!(book.status(Check::DownstreamStale), Status::Fail);
        assert_eq!(book.status(Check::DownstreamMissing), Status::Pass);
        assert_eq!(book.status(Check::WithdrawLatency), Status::Fail);
    }

    /// The tables end up right, so only the latency checks can see it.
    #[tokio::test]
    async fn late_advertisements_and_withdrawals_are_caught() {
        let (peer, daemon) = observer().await;
        let late = LIMITS.late + Duration::from_millis(200);
        let one = table(&[p(1)]);

        let issued = Instant::now();
        let sender = daemon.clone();
        tokio::spawn(async move {
            sleep(late).await;
            sender.send(wire::announce(&attrs(), &[p(1)])).unwrap();
        });
        let (converged, book) = judge(&peer, &ExpectedTable::new(), &one, issued).await;
        assert!(converged);
        assert_eq!(book.status(Check::DownstreamMissing), Status::Pass);
        assert_eq!(book.status(Check::AnnounceLatency), Status::Fail);

        let issued = Instant::now();
        tokio::spawn(async move {
            sleep(late).await;
            daemon.send(wire::withdraw(&[p(1)])).unwrap();
        });
        let (converged, book) = judge(&peer, &one, &ExpectedTable::new(), issued).await;
        assert!(converged);
        assert_eq!(book.status(Check::DownstreamStale), Status::Pass);
        assert_eq!(book.status(Check::WithdrawLatency), Status::Fail);
    }

    #[tokio::test]
    async fn a_wrong_attribute_is_caught() {
        let (peer, daemon) = observer().await;
        let mut wrong = attrs();
        wrong.med = Some(5);
        daemon.send(wire::announce(&wrong, &[p(1)])).unwrap();
        let (converged, book) = judge(
            &peer,
            &ExpectedTable::new(),
            &table(&[p(1)]),
            Instant::now(),
        )
        .await;
        assert!(!converged);
        assert_eq!(book.status(Check::DownstreamAttributes), Status::Fail);
    }

    /// A prefix sent less than the interval ago may be held back, but only
    /// until it is due.
    #[tokio::test]
    async fn a_rate_limited_readvertisement_is_deferred_and_then_enforced() {
        let (peer, daemon) = observer().await;
        let one = table(&[p(1)]);
        let none = ExpectedTable::new();
        daemon.send(wire::announce(&attrs(), &[p(1)])).unwrap();
        assert!(judge(&peer, &none, &one, Instant::now()).await.0);
        daemon.send(wire::withdraw(&[p(1)])).unwrap();
        assert!(judge(&peer, &one, &none, Instant::now()).await.0);

        for arrives in [true, false] {
            let mut book = CheckBook::default();
            let mut timings = Timings::default();
            let mut deferred = Deferred::default();
            let watches = [watch(&peer, &none, &one, true)];
            let issued = Instant::now();
            let converged = converge(
                &watches,
                "return",
                issued,
                LIMITS,
                &mut book,
                &mut timings,
                &mut deferred,
            )
            .await;
            assert!(converged, "not waited for yet");
            assert_eq!(deferred.len(), 1);
            assert_eq!(book.status(Check::ReadvertisementLatency), Status::NotRun);

            if arrives {
                daemon.send(wire::announce(&attrs(), &[p(1)])).unwrap();
            }
            drain(&watches, &mut book, &mut timings, &mut deferred).await;
            let want = if arrives { Status::Pass } else { Status::Fail };
            assert_eq!(book.status(Check::ReadvertisementLatency), want);
            if arrives {
                assert_eq!(timings.readvertise.len(), 1);
                daemon.send(wire::withdraw(&[p(1)])).unwrap();
                assert!(judge(&peer, &one, &none, Instant::now()).await.0);
            }
        }
    }

    /// The allowance is only for what the observer was recently sent.
    #[tokio::test]
    async fn a_first_advertisement_to_a_rate_limited_peer_is_not_excused() {
        let (peer, _daemon) = observer().await;
        let one = table(&[p(1)]);
        let none = ExpectedTable::new();
        let mut book = CheckBook::default();
        let mut deferred = Deferred::default();
        let converged = converge(
            &[watch(&peer, &none, &one, true)],
            "first",
            Instant::now(),
            LIMITS,
            &mut book,
            &mut Timings::default(),
            &mut deferred,
        )
        .await;
        assert!(!converged && deferred.is_empty());
        assert_eq!(book.status(Check::DownstreamMissing), Status::Fail);
    }

    /// Nor is a late one: rate limiting does not delay what was never sent.
    #[tokio::test]
    async fn a_late_first_advertisement_to_a_rate_limited_peer_fails() {
        let (peer, daemon) = observer().await;
        let one = table(&[p(1)]);
        let none = ExpectedTable::new();
        let issued = Instant::now();
        // Kept: dropping the last sender closes the stand-in's session.
        let sender = daemon.clone();
        tokio::spawn(async move {
            sleep(LIMITS.late + Duration::from_millis(200)).await;
            sender.send(wire::announce(&attrs(), &[p(1)])).unwrap();
        });
        let mut book = CheckBook::default();
        let converged = converge(
            &[watch(&peer, &none, &one, true)],
            "first",
            issued,
            LIMITS,
            &mut book,
            &mut Timings::default(),
            &mut Deferred::default(),
        )
        .await;
        assert!(converged);
        assert_eq!(book.status(Check::AnnounceLatency), Status::Fail);
        assert_eq!(book.status(Check::ReadvertisementLatency), Status::NotRun);
    }

    fn ago(now: Instant, secs: u64) -> Instant {
        now.checked_sub(Duration::from_secs(secs))
            .expect("the clock is older than the test")
    }

    /// An obligation toward `peer` for `p(1)`, issued and due as given.
    fn owing(peer: &Peer, issued: Instant, due: Instant) -> Deferred {
        let mut deferred = Deferred::default();
        let mut book = CheckBook::default();
        let mut timings = Timings::default();
        deferred.owe(
            0,
            peer,
            p(1),
            obligation(issued, due),
            &mut Record {
                book: &mut book,
                timings: &mut timings,
            },
        );
        deferred
    }

    fn obligation(issued: Instant, due: Instant) -> Obligation {
        Obligation {
            issued,
            due,
            want: table(&[p(1)])[&p(1)].clone(),
            replaced: None,
            allow: LIMITS.allowance(),
        }
    }

    async fn arrive(peer: &Peer, daemon: &mpsc::UnboundedSender<Vec<Vec<u8>>>) {
        daemon.send(wire::announce(&attrs(), &[p(1)])).unwrap();
        while peer.table(|t| t.is_empty()) {
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn look(peer: &Peer, deferred: &mut Deferred) -> (CheckBook, Timings) {
        let (none, one) = (ExpectedTable::new(), table(&[p(1)]));
        let mut book = CheckBook::default();
        let mut timings = Timings::default();
        deferred.settle(
            &[watch(peer, &none, &one, true)],
            &mut Record {
                book: &mut book,
                timings: &mut timings,
            },
        );
        (book, timings)
    }

    /// Reported on the pull request: issued ten seconds ago, due five seconds
    /// ago, the advertisement arriving now. Looking only now must not pass it.
    #[tokio::test]
    async fn an_overdue_arrival_seen_at_the_next_look_fails() {
        let (peer, daemon) = observer().await;
        let now = Instant::now();
        let mut deferred = owing(&peer, ago(now, 10), ago(now, 5));
        arrive(&peer, &daemon).await;
        let (book, timings) = look(&peer, &mut deferred);
        assert_eq!(book.status(Check::ReadvertisementLatency), Status::Fail);
        assert_eq!(timings.readvertise.len(), 1);
        assert!(deferred.is_empty());
    }

    /// The other direction: it came in time and is only noticed afterwards,
    /// even after the route has changed or gone again.
    #[tokio::test]
    async fn an_arrival_in_time_seen_after_the_deadline_passes() {
        let (peer, daemon) = observer().await;
        let now = Instant::now();
        let mut deferred = owing(&peer, now, now + Duration::from_millis(500));
        arrive(&peer, &daemon).await;
        sleep(Duration::from_millis(900)).await;
        daemon.send(wire::withdraw(&[p(1)])).unwrap();
        while !peer.table(|t| t.is_empty()) {
            sleep(Duration::from_millis(5)).await;
        }
        let (book, _) = look(&peer, &mut deferred);
        assert_eq!(book.status(Check::ReadvertisementLatency), Status::Pass);
        assert!(deferred.is_empty());
    }

    /// Ending an obligation early excuses only what was not yet due.
    #[tokio::test]
    async fn dropping_an_observer_still_fails_what_was_overdue() {
        let (peer, _daemon) = observer().await;
        let now = Instant::now();
        for (due, want) in [
            (ago(now, 1), Status::Fail),
            (now + Duration::from_secs(60), Status::NotRun),
        ] {
            let mut deferred = owing(&peer, ago(now, 10), due);
            let mut book = CheckBook::default();
            deferred.drop_observer(0, &peer, &mut book, &mut Timings::default());
            assert_eq!(book.status(Check::ReadvertisementLatency), want);
            assert!(deferred.is_empty());
        }
    }

    /// A newer change replacing an overdue one does not erase it.
    #[tokio::test]
    async fn a_superseded_obligation_that_was_overdue_fails() {
        let (peer, _daemon) = observer().await;
        let now = Instant::now();
        let mut deferred = owing(&peer, ago(now, 10), ago(now, 5));
        let mut book = CheckBook::default();
        let mut timings = Timings::default();
        deferred.owe(
            0,
            &peer,
            p(1),
            obligation(now, now + Duration::from_secs(60)),
            &mut Record {
                book: &mut book,
                timings: &mut timings,
            },
        );
        assert_eq!(book.status(Check::ReadvertisementLatency), Status::Fail);
        assert_eq!(deferred.len(), 1);
    }

    /// The wait ends early when a session is lost; what had not arrived then
    /// must not look fast.
    #[tokio::test]
    async fn a_route_that_never_came_fails_latency_however_short_the_wait() {
        let (mut peer, _daemon) = observer().await;
        peer.close().await;
        let (converged, book) = judge(
            &peer,
            &ExpectedTable::new(),
            &table(&[p(1)]),
            Instant::now(),
        )
        .await;
        assert!(!converged);
        assert_eq!(book.status(Check::AnnounceLatency), Status::Fail);
    }

    /// Found by a smoke run: a prefix owed under the rate limit changes again
    /// once the window has passed. The value first owed will never be sent, so
    /// waiting for it must stop.
    #[tokio::test]
    async fn a_route_replaced_after_the_window_ends_the_wait_for_its_old_value() {
        let (peer, daemon) = observer().await;
        let none = ExpectedTable::new();
        let value = |origin: u8| {
            let mut t = table(&[p(1)]);
            t.get_mut(&p(1)).unwrap().origin = origin;
            t
        };
        let send = |origin: u8| {
            let mut a = attrs();
            a.origin = origin;
            daemon.send(wire::announce(&a, &[p(1)])).unwrap();
        };
        let mut book = CheckBook::default();
        let mut timings = Timings::default();
        let mut deferred = Deferred::default();
        let mut step = async |before: &ExpectedTable, after: &ExpectedTable| {
            converge(
                &[watch(&peer, before, after, true)],
                "step",
                Instant::now(),
                LIMITS,
                &mut book,
                &mut timings,
                &mut deferred,
            )
            .await
        };
        send(0);
        assert!(step(&none, &value(0)).await);
        // Held back: the change to 1 is never sent.
        assert!(step(&value(0), &value(1)).await);
        sleep(LIMITS.mrai + Duration::from_millis(200)).await;
        send(2);
        assert!(step(&value(1), &value(2)).await);
        assert!(deferred.is_empty());
        assert_ne!(book.status(Check::ReadvertisementLatency), Status::Fail);
    }

    /// A peer holding `origin` 0, with what a replacement test needs.
    struct Replacement {
        peer: Peer,
        daemon: mpsc::UnboundedSender<Vec<Vec<u8>>>,
        book: CheckBook,
        timings: Timings,
        deferred: Deferred,
    }

    fn value(origin: u8) -> ExpectedTable {
        let mut t = table(&[p(1)]);
        t.get_mut(&p(1)).unwrap().origin = origin;
        t
    }

    impl Replacement {
        async fn new() -> Self {
            let (peer, daemon) = observer().await;
            let this = Self {
                peer,
                daemon,
                book: CheckBook::default(),
                timings: Timings::default(),
                deferred: Deferred::default(),
            };
            this.send_after(Duration::ZERO, 0);
            while this.peer.table(|t| t.is_empty()) {
                sleep(Duration::from_millis(5)).await;
            }
            this
        }

        fn send_after(&self, delay: Duration, origin: u8) {
            let daemon = self.daemon.clone();
            let mut a = attrs();
            a.origin = origin;
            tokio::spawn(async move {
                sleep(delay).await;
                daemon.send(wire::announce(&a, &[p(1)])).unwrap();
            });
        }

        /// Changes `origin` 1 to 2, then waits out what is held back.
        async fn change(&mut self, issued: Instant) {
            let (before, after) = (value(1), value(2));
            let watches = [watch(&self.peer, &before, &after, true)];
            converge(
                &watches,
                "step",
                issued,
                LIMITS,
                &mut self.book,
                &mut self.timings,
                &mut self.deferred,
            )
            .await;
            drain(
                &watches,
                &mut self.book,
                &mut self.timings,
                &mut self.deferred,
            )
            .await;
        }

        fn failed(&self) -> bool {
            [Check::AnnounceLatency, Check::ReadvertisementLatency]
                .into_iter()
                .any(|c| self.book.status(c) == Status::Fail)
        }
    }

    /// The peer was last sent the prefix long ago, so nothing should hold the
    /// change back; but the value it replaces is released just before the
    /// daemon has it, which restarts the interval.
    #[tokio::test]
    async fn an_older_value_released_before_the_change_restarts_the_interval() {
        let mut r = Replacement::new().await;
        sleep(LIMITS.mrai + Duration::from_millis(200)).await;
        let issued = Instant::now();
        r.send_after(Duration::from_millis(100), 1);
        r.send_after(LIMITS.late + Duration::from_millis(800), 2);
        r.change(issued).await;
        assert!(!r.failed());
        assert_eq!(r.book.status(Check::ReadvertisementLatency), Status::Pass);
        assert_eq!(r.timings.from_release, 1);
    }

    /// The same when the change was already expected to be held back: its
    /// deadline moves to count from the release.
    #[tokio::test]
    async fn a_release_after_the_change_moves_a_held_back_deadline() {
        let mut r = Replacement::new().await;
        sleep(Duration::from_secs(1)).await;
        let issued = Instant::now();
        r.send_after(Duration::ZERO, 1);
        sleep(Duration::from_millis(100)).await;
        // Past the deadline counted from the first advertisement (about 3 s
        // from now), within the one counted from the release.
        r.send_after(Duration::from_millis(3500), 2);
        r.change(issued).await;
        assert!(!r.failed());
        assert_eq!(r.book.status(Check::ReadvertisementLatency), Status::Pass);
    }

    /// Only the value being replaced excuses a wait.
    #[tokio::test]
    async fn some_other_value_does_not_restart_the_interval() {
        let mut r = Replacement::new().await;
        sleep(LIMITS.mrai + Duration::from_millis(200)).await;
        let issued = Instant::now();
        r.send_after(Duration::from_millis(100), 0);
        r.send_after(LIMITS.late + Duration::from_millis(800), 2);
        r.change(issued).await;
        assert_eq!(r.book.status(Check::AnnounceLatency), Status::Fail);
    }

    /// Nor does a release the daemon made long after it had the change.
    #[tokio::test]
    async fn a_release_long_after_the_change_does_not_restart_the_interval() {
        let mut r = Replacement::new().await;
        sleep(LIMITS.mrai + Duration::from_millis(200)).await;
        let issued = Instant::now();
        r.send_after(APPLY_GRACE + Duration::from_millis(300), 1);
        r.send_after(LIMITS.late + Duration::from_millis(800), 2);
        r.change(issued).await;
        assert_eq!(r.book.status(Check::AnnounceLatency), Status::Fail);
    }

    #[tokio::test]
    async fn a_released_old_value_never_followed_by_the_new_one_fails() {
        let mut r = Replacement::new().await;
        sleep(LIMITS.mrai + Duration::from_millis(200)).await;
        let issued = Instant::now();
        r.send_after(Duration::from_millis(100), 1);
        r.change(issued).await;
        assert_eq!(r.book.status(Check::ReadvertisementLatency), Status::Fail);
    }

    #[tokio::test]
    async fn a_session_lost_instead_of_a_withdrawal_is_not_a_withdrawal() {
        let (mut peer, daemon) = observer().await;
        let one = table(&[p(1)]);
        arrive(&peer, &daemon).await;
        let issued = Instant::now();
        peer.close().await;
        let (_, book) = judge(&peer, &one, &ExpectedTable::new(), issued).await;
        assert_eq!(book.status(Check::WithdrawLatency), Status::Fail);
    }

    /// A 20-octet KEEPALIVE (RFC 4271 §4.4, §6.1) read off the wire is a
    /// malformed message, and not a sign of life.
    #[tokio::test]
    async fn a_keepalive_with_a_body_is_reported_and_breaks_no_silence() {
        let (peer, daemon) = observer().await;
        let mut long = wire::keepalive();
        long[17] = 20;
        long.push(0);
        sleep(Duration::from_millis(300)).await;
        daemon.send(vec![long]).unwrap();
        sleep(Duration::from_millis(300)).await;
        let errors = peer.decode_errors();
        assert!(errors.iter().any(|e| e.contains("KEEPALIVE")), "{errors:?}");
        assert!(peer.take_silence() >= Duration::from_millis(550));
    }

    /// What a peer keeps of a handshake answered with `reply`.
    async fn refused_handshake(reply: Vec<u8>) -> Vec<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut sink = [0u8; 4096];
            let _ = stream.read(&mut sink).await.unwrap();
            stream.write_all(&reply).await.unwrap();
            let _ = stream.read(&mut sink).await;
        });
        let mut peer = Peer::new(Spec {
            name: "observer",
            addr: Ipv4Addr::LOCALHOST,
            asn: 64510,
            hold: 90,
            recv_buffer: None,
        });
        let attempt = peer.connect_as(addr, 64510, Duration::from_secs(10)).await;
        assert!(attempt.is_err());
        peer.decode_errors()
    }

    /// A malformed message during the handshake fails that attempt, and the
    /// next attempt may succeed: it must be remembered.
    #[tokio::test]
    async fn a_malformed_message_in_the_handshake_is_remembered() {
        let errors = refused_handshake(wire::bad_marker()).await;
        assert!(errors.iter().any(|e| e.contains("marker")), "{errors:?}");
    }

    /// RFC 4271 §6.1: an unrecognized message type is an error, also before
    /// the session is up.
    #[tokio::test]
    async fn an_unknown_message_type_in_the_handshake_is_remembered() {
        let mut unknown = wire::keepalive();
        unknown[18] = 9;
        let errors = refused_handshake(unknown).await;
        assert!(errors.iter().any(|e| e.contains("Other(9)")), "{errors:?}");
    }

    /// Silence is the daemon's whether or not the session outlives the look.
    #[tokio::test]
    async fn silence_is_remembered_after_the_session_is_closed() {
        let (mut peer, _daemon) = observer().await;
        sleep(Duration::from_millis(300)).await;
        peer.close().await;
        assert!(peer.take_silence() >= Duration::from_millis(300));
        assert_eq!(peer.take_silence(), Duration::ZERO);
    }
}
