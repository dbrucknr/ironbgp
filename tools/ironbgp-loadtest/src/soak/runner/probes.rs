//! Hooks: behaviour checked once per run, some waiting on another issue, and
//! probes that isolate behaviour the workload steps around.

#[allow(clippy::wildcard_imports)]
use super::*;

impl Soak {
    // ── Hooks: behaviour that waits on another issue ─────────────────────────

    /// A rejected OPEN, then a correct one from the same peer.
    pub(super) async fn hook_rejected_open(&mut self) -> HookOutcome {
        let dst = self.bgp_addr();
        let window = self.params.hook_recovery();
        let peer = &mut self.peers[Role::RejectedOpen];
        let wrong = peer
            .connect_as(dst, peer.spec.asn + 100, Duration::from_secs(10))
            .await;
        // RFC 4271 §6.2: OPEN Message Error, Bad Peer AS.
        if wrong
            != Err(ConnectError::Notification {
                code: 2,
                subcode: 2,
            })
        {
            return HookOutcome::Fail(format!(
                "an OPEN with the wrong AS got {wrong:?}, not NOTIFICATION 2/2"
            ));
        }
        sleep(Duration::from_secs(1)).await;
        let back = peer.connect_within(dst, window).await;
        peer.close().await;
        recovery_outcome(back, window)
    }

    /// An FSM error in Established, then a fresh connection from the same peer.
    pub(super) async fn hook_fsm_error(&mut self) -> HookOutcome {
        let dst = self.bgp_addr();
        let window = self.params.hook_recovery();
        let spec = self.peers[Role::FsmError].spec;
        if let Err(e) = self.peers[Role::FsmError]
            .connect_within(dst, self.params.hook_recovery())
            .await
        {
            return HookOutcome::Fail(format!("could not establish at all: {e}"));
        }
        // A second OPEN is not allowed in Established.
        if let Err(e) = self.peers[Role::FsmError]
            .send(vec![wire::open(spec.asn, spec.hold, spec.addr)], SEND_LIMIT)
            .await
        {
            return HookOutcome::Fail(e);
        }
        let ended = self.ends(Role::FsmError).await;
        let notification = self.peers[Role::FsmError].link().notification;
        // RFC 6608: Finite State Machine Error is code 5.
        if !ended || notification.map(|n| n.0) != Some(5) {
            return HookOutcome::Fail(format!(
                "a second OPEN got ended {ended}, NOTIFICATION {notification:?}, not code 5"
            ));
        }
        self.peers[Role::FsmError].close().await;
        sleep(Duration::from_secs(1)).await;
        let back = self.peers[Role::FsmError]
            .connect_within(dst, self.params.hook_recovery())
            .await;
        self.peers[Role::FsmError].close().await;
        recovery_outcome(back, window)
    }

    // ── Probes: a full outbound queue (#281; PR #379's contract) ─────────────

    /// Waits up to `limit` for the observers' tables to be exact. `Err` holds
    /// the first one that is not, and whether its session is up.
    pub(super) async fn observers_match(
        &self,
        observers: &[Role],
        limit: Duration,
    ) -> Result<(), (Role, bool, Diff)> {
        let expected = self.expected_now();
        let started = Instant::now();
        loop {
            let off = Role::OBSERVERS
                .into_iter()
                .enumerate()
                .filter(|(_, i)| observers.contains(i))
                .find_map(|(slot, i)| {
                    let diff = self.peers[i].table(|t| t.diff(&expected[slot]));
                    (!diff.is_empty()).then(|| (i, self.peers[i].is_up(), diff))
                });
            match off {
                None => return Ok(()),
                Some(off) if !off.1 || started.elapsed() >= limit => return Err(off),
                Some(_) => sleep(Duration::from_millis(20)).await,
            }
        }
    }

    pub(super) fn describe(&self, (i, up, diff): &(Role, bool, Diff)) -> String {
        format!(
            "{} (session {}): {} missing, {} stale, {} wrong",
            self.name(*i),
            if *up { "up" } else { "ended" },
            diff.missing.len(),
            diff.stale.len(),
            diff.wrong.len()
        )
    }

    /// Gives every observer a fresh session and table after a probe.
    pub(super) async fn renew_observers(&mut self, step: &str) -> Res {
        // Lets the daemon issue any reset it still owes before reconnecting.
        sleep(Duration::from_secs(1)).await;
        // A probe may have cost them their sessions: that is its outcome, not
        // an unexpected reset.
        for i in Role::OBSERVERS {
            self.up[i.index()] = false;
            self.take_down(i).await;
        }
        let before = self.expected_now();
        let mut first = None;
        for i in Role::OBSERVERS {
            let established = self.bring_up(i, "after a probe").await?;
            first.get_or_insert(established);
        }
        self.settle(step, before, first.unwrap_or_else(Instant::now))
            .await;
        Ok(())
    }

    /// What the daemon's metrics say about peer `i`'s outbound work.
    pub(super) async fn outbound(&self, i: Role) -> Res<Outbound> {
        let body = http_get(self.ports.metrics, "/metrics")
            .await
            .map_err(|e| format!("metrics: {e}"))?;
        let peer = self.peers[i].spec.addr.to_string();
        Ok(Outbound::of(&Snapshot::parse(&body), &peer))
    }

    /// Waits up to `limit` for the daemon to report nothing pending for `i`,
    /// and returns what it last reported.
    pub(super) async fn drained(&self, i: Role, limit: Duration) -> Res<f64> {
        let started = Instant::now();
        loop {
            let pending = self.outbound(i).await?.pending;
            if pending == 0.0 || started.elapsed() >= limit {
                return Ok(pending);
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    /// The table `i` should hold now, waited for up to `limit`; the session
    /// must still be up.
    pub(super) async fn caught_up(&self, i: Role, limit: Duration) -> Result<(), String> {
        self.observers_match(&[i], limit)
            .await
            .map_err(|off| self.describe(&off))
    }

    /// Stops the slow peer reading, judging it up to now first.
    pub(super) fn stop_reading(&mut self, step: &str) -> Instant {
        self.judge_session(Role::SlowPeer, step);
        self.drop_obligations(Role::SlowPeer);
        self.peers[Role::SlowPeer].set_reading(false);
        self.stalled = true;
        Instant::now()
    }

    pub(super) fn resume_reading(&mut self) {
        self.peers[Role::SlowPeer].set_reading(true);
        self.stalled = false;
    }

    /// Lets the slow peer, which stopped reading at `stopped`, read again and
    /// catch up with the current table, and records what became of it.
    async fn resume_and_catch_up(
        &mut self,
        client: &mut IronbgpClient,
        start: Outbound,
        stopped: Instant,
    ) -> Res<ShortStall> {
        let stalled = self.outbound(Role::SlowPeer).await?;
        let kept_while_stalled = self.peers[Role::SlowPeer].is_up()
            && self.daemon_uptime(client, Role::SlowPeer).await?.is_some();
        let stall = stopped.elapsed();
        self.resume_reading();
        let caught_up = self
            .caught_up(Role::SlowPeer, self.params.converge_deadline())
            .await;
        let pending_after = self
            .drained(Role::SlowPeer, self.params.probe_window())
            .await?;
        // Nothing arrives afterwards that undoes it.
        let caught_up = match caught_up {
            Ok(()) => self.caught_up(Role::SlowPeer, Duration::ZERO).await,
            e => e,
        };
        let uptime = self.daemon_uptime(client, Role::SlowPeer).await?;
        let link = self.peers[Role::SlowPeer].link();
        Ok(ShortStall {
            kept_while_stalled,
            // Its session began before the stall did.
            kept_after: link.up && uptime.is_some_and(|u| Duration::from_secs(u) >= stall),
            notification: link.notification,
            start,
            stalled,
            caught_up,
            pending_after,
        })
    }

    /// A reader stops while only the management API changes routes, for much
    /// less than its `SendHoldTime`, then reads again. No BGP message arrives
    /// that could prompt the daemon: what it owes has to go out because room
    /// returned. The PR #379 contract: the session stays up, nothing owed is
    /// lost, and the peer reaches the exact current table, withdrawals
    /// included, on the same session.
    pub(super) async fn hook_management_overflow(&mut self) -> Res<HookOutcome> {
        let mut client = connect_management(self.endpoint())?;
        // Nothing held back under the daemon's rate limit from earlier steps,
        // so that only the stall decides when routes arrive.
        sleep(MRAI + MRAI / 2 + Duration::from_secs(1)).await;
        let start = self.outbound(Role::SlowPeer).await?;
        let stopped = self.stop_reading("before it stopped reading");
        for round in 0..self.params.probe_rounds {
            self.burst_round(round).await?;
            if let Err(off) = self
                .observers_match(
                    &[Role::ObserverExternal, Role::ObserverInternal],
                    self.params.converge_deadline(),
                )
                .await
            {
                self.resume_reading();
                return Ok(HookOutcome::Fail(format!(
                    "a reading observer fell behind: {}",
                    self.describe(&off)
                )));
            }
        }
        // The last round stays, and the earlier ones were withdrawn: the table
        // it must end with is not the one it had when it stopped, so matching
        // it shows that what was owed arrived.
        let stall = stopped.elapsed();
        let s = self
            .resume_and_catch_up(&mut client, start, stopped)
            .await?;
        let outcome = match short_stall_verdict(&s) {
            Ok(how) => HookOutcome::Xpass(format!(
                "{} rounds of management changes only, stalled {stall:?}: {how}",
                self.params.probe_rounds
            )),
            Err(why) => HookOutcome::Fail(why),
        };
        self.remove_burst();
        self.controller.reconcile().await?;
        self.renew_observers("after the management overflow probe")
            .await?;
        Ok(outcome)
    }

    /// A peer stops reading for good while the management API keeps changing
    /// routes. RFC 9687: it stays Established until its `SendHoldTime` runs
    /// out, then the daemon closes it (with NOTIFICATION 8/0 if it can), logs
    /// the error and reports the reason; it is never reset for its full queue.
    /// The other observers keep receiving every change meanwhile, and the
    /// stopped peer, once it reconnects, receives the current table.
    /// What the stalled peer, reading again, sees of its connection's end:
    /// whatever it can still read, then end-of-file or a reset on its socket,
    /// before the harness closes anything. A NOTIFICATION read on a socket
    /// left open is not it. The wait ends at a deadline fixed from the
    /// recorded end (`ended_at`, or the NOTIFICATION if read first), not from
    /// when the harness got round to looking. Times are from `stopped`.
    async fn observe_close(&self, stopped: Instant, ended_at: Option<Instant>, s: &mut LongStall) {
        let peer = &self.peers[Role::SlowPeer];
        let since = |at: Instant| at.saturating_duration_since(stopped);
        s.closed = match ended_at {
            Some(ended_at) => {
                let first = peer
                    .link()
                    .notification_at
                    .map_or(ended_at, |n| n.min(ended_at));
                peer.closed_by(first + CLOSE_AFTER_END).await.map(since)
            }
            None => peer.transport_closed().map(since),
        };
        let link = peer.link();
        s.notification = link.notification;
        s.notified = link.notification_at.map(since);
    }

    pub(super) async fn hook_send_hold(&mut self) -> Res<HookOutcome> {
        /// A change for the others this often while waiting.
        const ROUND_EVERY: Duration = Duration::from_secs(10);
        let mut client = connect_management(self.endpoint())?;
        let hold = send_hold_time();
        let logged_before = self.daemon_log().matches(SEND_HOLD_LOGGED).count();
        let start = self.outbound(Role::SlowPeer).await?;
        let stopped = self.stop_reading("before it stopped reading for good");
        let mut s = LongStall {
            backed_up: None,
            ended: None,
            notified: None,
            closed: None,
            watched: Duration::ZERO,
            notification: None,
            send_hold_expired: 0.0,
            logged: false,
            others: Ok(()),
            recovered: Ok(()),
        };
        // Generations after the management probe's, so that no burst prefix
        // was advertised to the others within the rate limit's interval.
        let mut generation = self.params.probe_rounds;
        let mut next_round = Instant::now();
        // When the daemon was first seen not reporting it Established.
        let mut ended_at = None;
        loop {
            let now = stopped.elapsed();
            if s.backed_up.is_none() && self.outbound(Role::SlowPeer).await?.backed_up_since(&start)
            {
                s.backed_up = Some(now);
            }
            // Stamped once, when the poll returned: the deadline for the
            // close and the verdict are both judged from this one reading.
            let (uptime, at, since) = observe(
                Instant::now,
                stopped,
                self.daemon_uptime(&mut client, Role::SlowPeer),
            )
            .await;
            if uptime?.is_none() {
                s.ended = Some(since);
                ended_at = Some(at);
                break;
            }
            if now >= watch_until(s.backed_up) {
                break;
            }
            if Instant::now() >= next_round && s.others.is_ok() {
                self.burst_round(generation).await?;
                generation += 1;
                next_round = Instant::now() + ROUND_EVERY;
                if let Err(off) = self
                    .observers_match(
                        &[Role::ObserverExternal, Role::ObserverInternal],
                        self.params.converge_deadline(),
                    )
                    .await
                {
                    s.others = Err(self.describe(&off));
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
        s.watched = stopped.elapsed();
        self.resume_reading();
        self.observe_close(stopped, ended_at, &mut s).await;
        s.send_hold_expired =
            self.outbound(Role::SlowPeer).await?.send_hold_expired - start.send_hold_expired;
        s.logged = self.daemon_log().matches(SEND_HOLD_LOGGED).count() > logged_before;
        for i in [Role::ObserverExternal, Role::ObserverInternal] {
            if s.others.is_ok() && !self.peers[i].is_up() {
                s.others = Err(format!("{} lost its session", self.name(i)));
            }
        }
        // Its end is this hook's outcome, not an unexpected reset.
        self.up[Role::SlowPeer.index()] = false;
        self.take_down(Role::SlowPeer).await;
        self.remove_burst();
        self.controller.reconcile().await?;
        s.recovered = match self
            .bring_up(Role::SlowPeer, "after its SendHoldTime")
            .await
        {
            Ok(_) => {
                self.caught_up(Role::SlowPeer, self.params.converge_deadline())
                    .await
            }
            Err(e) => Err(e),
        };
        let outcome = match long_stall_verdict(&s) {
            Ok(how) => HookOutcome::Xpass(how),
            Err(why) => HookOutcome::Fail(why),
        };
        self.log.log(&format!(
            "send hold: {s:?}; SendHoldTime {hold:?}; {} rounds for the others",
            generation - self.params.probe_rounds
        ));
        self.renew_observers("after the SendHoldTime probe").await?;
        Ok(outcome)
    }

    pub(super) fn add_distinct_routes(&mut self, range: std::ops::Range<usize>) {
        for n in range {
            let index = u32::try_from(n).expect("small");
            self.controller
                .desired
                .insert(prefix(Pool::Probe, n), burst_spec(0, index, 0));
        }
    }

    pub(super) fn remove_distinct_routes(&mut self) {
        let probe = prefix(Pool::Probe, 0)..=prefix(Pool::Probe, POOL_CAPACITY - 1);
        self.controller.desired.retain(|p, _| !probe.contains(p));
    }

    /// Whether the reading observers hold the current table within `limit`.
    async fn readers_match(&self, limit: Duration) -> Result<(), String> {
        self.observers_match(&[Role::ObserverExternal, Role::ObserverInternal], limit)
            .await
            .map_err(|off| format!("{}{}", self.describe(&off), self.notification_read(off.0)))
    }

    /// Fills the queue of the slow peer, which has stopped reading, with
    /// changes the others receive, until there is [`no_room`] in it. Returns
    /// whether there is none left, `false` if `burst_max_rounds` were not
    /// enough, and how a reader fell behind if one did.
    async fn fill_queue(
        &mut self,
        start: &Outbound,
        stopped: Instant,
    ) -> Res<(bool, Result<(), String>)> {
        /// Long enough for a session that can still write to have done so.
        const APART: Duration = Duration::from_secs(1);
        for round in 0..self.params.burst_max_rounds {
            if stopped.elapsed() >= send_hold_time() / 2 || !self.peers[Role::SlowPeer].is_up() {
                break;
            }
            self.burst_round(round).await?;
            let reading = self.readers_match(self.params.converge_deadline()).await;
            if reading.is_err() {
                return Ok((false, reading));
            }
            let first = self.outbound(Role::SlowPeer).await?;
            if first.backed_up_since(start) {
                sleep(APART).await;
                let second = self.outbound(Role::SlowPeer).await?;
                if no_room(start, &first, &second) {
                    return Ok((true, Ok(())));
                }
            }
        }
        Ok((false, Ok(())))
    }

    /// One batch whose routes each need their own UPDATE, more than the 256 a
    /// session's queue holds. Since PR #379 the batch waits for room: every
    /// observer receives all of it on the session it already had.
    ///
    /// Whether it fills the queue of a peer that reads depends on how fast that
    /// peer reads, so one observer stops reading first and its queue is filled
    /// (#609): the batch finds no room there, whatever the load. The others
    /// receive it meanwhile, and that one once it reads again.
    pub(super) async fn hook_distinct_batch(&mut self) -> Res<HookOutcome> {
        let mut client = connect_management(self.endpoint())?;
        let batch = self.controller.batch;
        let count = self.params.distinct_batch;
        // The daemon reports a session's age in whole seconds, and the verdict
        // needs it to be older than the stall by that account.
        sleep(Duration::from_secs(1)).await;
        let start = self.outbound(Role::SlowPeer).await?;
        let stopped = self.stop_reading("before it stopped reading for the batch");
        let (no_room, filled) = self.fill_queue(&start, stopped).await?;
        self.controller.batch = count;
        self.add_distinct_routes(0..count);
        self.controller.reconcile().await?;
        self.controller.batch = batch;
        let reading = match filled {
            Ok(()) => self.readers_match(self.params.probe_window()).await,
            fell_behind => fell_behind,
        };
        let stopped = self
            .resume_and_catch_up(&mut client, start, stopped)
            .await?;
        let outcome = distinct_batch_verdict(&DistinctBatch {
            count,
            no_room,
            reading,
            stopped,
        });
        self.remove_distinct_routes();
        self.remove_burst();
        self.controller.reconcile().await?;
        self.renew_observers("after the distinct batch probe")
            .await?;
        Ok(outcome)
    }

    /// `, NOTIFICATION c/s read` if the harness read one on `i`'s session.
    fn notification_read(&self, i: Role) -> String {
        self.peers[i]
            .link()
            .notification
            .map_or_else(String::new, |(c, s)| format!(", NOTIFICATION {c}/{s} read"))
    }

    /// The same number of distinct routes already in the table when a peer
    /// connects. They are added in small batches, so only the dump is large.
    /// Since PR #379 the dump waits for room: each new session receives the
    /// whole table and stays up.
    pub(super) async fn hook_distinct_dump(&mut self) -> Res<HookOutcome> {
        let count = self.params.distinct_batch;
        for start in (0..count).step_by(100) {
            self.add_distinct_routes(start..start + 100);
            self.controller.reconcile().await?;
            if let Err(off) = self
                .observers_match(&Role::OBSERVERS, self.params.converge_deadline())
                .await
            {
                return Ok(HookOutcome::Fail(format!(
                    "batches of 100 did not arrive: {}",
                    self.describe(&off)
                )));
            }
        }
        let mut failed = Vec::new();
        let attempts = self.params.dump_attempts;
        let before = self.outbound(Role::ObserverExternal).await?;
        for _ in 0..attempts {
            // Losing this session is what the probe counts.
            self.up[Role::ObserverExternal.index()] = false;
            self.take_down(Role::ObserverExternal).await;
            self.bring_up(Role::ObserverExternal, "distinct dump")
                .await?;
            if let Err(off) = self
                .observers_match(&[Role::ObserverExternal], self.params.probe_window())
                .await
            {
                failed.push(format!(
                    "{}{}",
                    self.describe(&off),
                    self.notification_read(off.0)
                ));
            }
        }
        let after = self.outbound(Role::ObserverExternal).await?;
        let full = after.queue_full - before.queue_full;
        let exports = after.initial_exports - before.initial_exports;
        let outcome = match failed.first() {
            None if full > 0.0 => HookOutcome::Xpass(format!(
                "{attempts} connections each received {count} distinct routes; the queue was \
                 full {full} times and {exports} initial exports completed"
            )),
            None => HookOutcome::NotMet(format!(
                "{attempts} connections each received {count} distinct routes, but the queue was \
                 never full, so the dump did not exceed it"
            )),
            Some(first) => HookOutcome::Fail(format!(
                "{} of {attempts} table dumps with {count} distinct routes to a connecting peer \
                 failed, the first as: {first}",
                failed.len()
            )),
        };
        self.remove_distinct_routes();
        self.controller.reconcile().await?;
        self.renew_observers("after the distinct dump probe")
            .await?;
        Ok(outcome)
    }

    /// What cannot be asserted until another issue provides it: detected where
    /// possible, otherwise listed as skipped.
    pub(super) async fn hook_unavailable(&mut self) -> Res {
        let ready = http_get(self.ports.health, "/readyz").await;
        self.out.book.hook(
            hooks::READINESS,
            match ready {
                Ok(body) => HookOutcome::Xpass(format!(
                    "/readyz answers (existence only; nothing in it is asserted): {body}"
                )),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    HookOutcome::Skipped(
                        "nothing listens on [daemon] health_port; no /livez or /readyz \
                         assertion was made"
                            .to_string(),
                    )
                }
                // Something is there: a 503 counts as an endpoint too.
                Err(e) => HookOutcome::Xpass(format!(
                    "health_port answers /readyz (existence only) with: {e}"
                )),
            },
        );
        let metrics = http_get(self.ports.metrics, "/metrics")
            .await
            .map_err(|e| e.to_string())?;
        let task_series = metrics
            .lines()
            .find(|l| !l.starts_with('#') && l.contains("task"));
        self.out.book.hook(
            hooks::TASK_METRICS,
            match task_series {
                Some(l) => HookOutcome::Xpass(format!(
                    "a task metric exists (existence only; its value is not asserted): {l}"
                )),
                None => HookOutcome::Skipped(
                    "the daemon exports no task metric; task loss is only inferred from sessions \
                     recovering, threads and descriptors"
                        .to_string(),
                ),
            },
        );
        for (name, why) in [
            (
                hooks::INSTANCE_ID,
                "not asserted: the harness does not read the daemon instance ID, and itself tells \
                 the controller to replay",
            ),
            (
                hooks::SECURE_MANAGEMENT,
                "not exercised: the harness connects over loopback plaintext only; \
                 connect_management() has no TLS mode",
            ),
            (
                hooks::RIB_FIB,
                "needs Linux with CAP_NET_ADMIN and reconciliation; no kernel table was compared",
            ),
        ] {
            self.out
                .book
                .hook(name, HookOutcome::Skipped(why.to_string()));
        }
        Ok(())
    }

    pub(super) async fn hooks(&mut self) -> Res {
        self.log.log("hooks: rejected OPEN (#164)");
        let outcome = self.hook_rejected_open().await;
        self.out.book.hook(hooks::REJECTED_OPEN, outcome);
        self.stop_if_failed()?;
        self.log.log("hooks: FSM error (#164)");
        let outcome = self.hook_fsm_error().await;
        self.out.book.hook(hooks::FSM_ERROR, outcome);
        self.stop_if_failed()?;
        // Neither may have disturbed anyone else.
        let before = self.expected_now();
        self.settle("rejected peers", before, Instant::now()).await;

        self.hook_unavailable().await?;
        let outcome = self.local_pref_outcome();
        self.out.book.hook(hooks::LOCAL_PREF, outcome);
        self.stop_if_failed()?;

        self.log
            .log("hooks: overflow from management changes alone");
        let outcome = self.hook_management_overflow().await?;
        self.out.book.hook(hooks::MANAGEMENT_OVERFLOW, outcome);
        self.stop_if_failed()?;
        self.log.log("hooks: distinct-attribute batch");
        let outcome = self.hook_distinct_batch().await?;
        self.out.book.hook(hooks::BATCH_OVERFLOW, outcome);
        self.stop_if_failed()?;
        self.log.log("hooks: distinct-attribute table dump");
        let outcome = self.hook_distinct_dump().await?;
        self.out.book.hook(hooks::DUMP_OVERFLOW, outcome);
        self.stop_if_failed()?;
        self.log.log(&format!(
            "hooks: a peer that stops reading for good (SendHoldTime {:?})",
            send_hold_time()
        ));
        let outcome = self.hook_send_hold().await?;
        self.out.book.hook(hooks::SEND_HOLD, outcome);
        self.stop_if_failed()?;
        Ok(())
    }

    /// `LOCAL_PREF` on what the internal observer holds without one assigned.
    fn local_pref_outcome(&self) -> HookOutcome {
        let after = self.expected_now();
        let (mut missing, mut present) = (0, 0);
        for (slot, i) in Role::OBSERVERS.into_iter().enumerate() {
            if i.observer_kind() == Some(ObserverKind::Internal) && self.up[i.index()] {
                let (m, p) = self.peers[i].table(|t| t.local_pref_gap(&after[slot]));
                missing += m;
                present += p;
            }
        }
        if missing > 0 {
            HookOutcome::Xfail(format!(
                "{missing} routes reached the internal peer without LOCAL_PREF \
                 (RFC 4271 §5.1.5), {present} with it"
            ))
        } else if present > 0 {
            HookOutcome::Xpass(format!("all {present} routes carried LOCAL_PREF"))
        } else {
            HookOutcome::Skipped("no route without an assigned LOCAL_PREF".to_string())
        }
    }

    // ── One recorded failure on its own (`--reproduce`) ──────────────────────

    /// Brings the system up and runs only what reproduces `hook`.
    pub(super) async fn reproduce(&mut self, hook: &'static str) -> Res {
        if hook == hooks::FIB_TABLE {
            // Nothing is expected to arrive, so convergence is the question
            // rather than a precondition.
            self.prepare().await?;
            let outcome = self.hook_fib_table().await?;
            self.out.book.hook(hook, outcome);
            return Ok(());
        }
        self.setup().await?;
        let outcome = match hook {
            hooks::REJECTED_OPEN => self.hook_rejected_open().await,
            hooks::FSM_ERROR => self.hook_fsm_error().await,
            hooks::LOCAL_PREF => self.local_pref_outcome(),
            hooks::MANAGEMENT_OVERFLOW => self.hook_management_overflow().await?,
            hooks::BATCH_OVERFLOW => self.hook_distinct_batch().await?,
            hooks::DUMP_OVERFLOW => self.hook_distinct_dump().await?,
            hooks::SEND_HOLD => self.hook_send_hold().await?,
            // Records its own hook.
            hooks::RESTRICTION => return self.daemon_restart().await,
            other => return Err(format!("{other} has nothing to reproduce yet")),
        };
        self.out.book.hook(hook, outcome);
        Ok(())
    }

    /// With routes installed into a table that holds no route to any next hop,
    /// and next hops resolved against `next_hop_table` (#300), do the
    /// originations and learned routes reach the observers and the inventory?
    /// The controller sends once: it cannot reconcile if the inventory stays
    /// empty.
    async fn hook_fib_table(&mut self) -> Res<HookOutcome> {
        if !cfg!(target_os = "linux") {
            return Ok(HookOutcome::Skipped(
                "next hops are looked up in a kernel table only on Linux".to_string(),
            ));
        }
        let plan = Plan {
            withdraw: Vec::new(),
            originate: self.controller.desired.clone().into_iter().collect(),
        };
        self.given = None;
        self.controller.apply(&plan).await?;
        let wanted = self.expected_now()[0].len();
        let result = self
            .observers_match(&Role::OBSERVERS, self.params.probe_window())
            .await;
        let listed = self.controller.inventory().await?.len();
        let Err(off) = result else {
            return Ok(fib_table_advertised(wanted, listed, plan.originate.len()));
        };
        let nothing = off.1
            && Role::OBSERVERS
                .into_iter()
                .all(|i| self.peers[i].table(|t| t.is_empty()));
        let detail = format!(
            "after {:?} the first observer that differs is {}; of {} originations the daemon \
             acknowledged, ListOriginatedRoutes lists {listed}",
            self.params.probe_window(),
            self.describe(&off),
            plan.originate.len()
        );
        Ok(if nothing {
            HookOutcome::Xfail(format!("no observer received any route: {detail}"))
        } else {
            HookOutcome::Fail(detail)
        })
    }
}

/// What it says that every observer received its routes.
fn fib_table_advertised(wanted: usize, listed: usize, originated: usize) -> HookOutcome {
    if listed == originated {
        HookOutcome::Xpass(format!(
            "every observer received its {wanted} routes, and ListOriginatedRoutes lists all \
             {originated} originations"
        ))
    } else {
        HookOutcome::Fail(format!(
            "every observer received its {wanted} routes, but ListOriginatedRoutes lists \
             {listed} of {originated} originations"
        ))
    }
}

fn recovery_outcome(back: Result<Duration, ConnectError>, window: Duration) -> HookOutcome {
    match back {
        Ok(took) => HookOutcome::Xpass(format!("session re-established after {took:?}")),
        Err(e @ (ConnectError::Silent | ConnectError::Closed)) => {
            HookOutcome::Xfail(format!("no session within {window:?} of retrying: {e}"))
        }
        Err(e) => HookOutcome::Fail(format!("retry was answered with {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller reconciles against the inventory, so routes that reach the
    /// observers but are not listed are still the failure.
    #[test]
    fn advertised_but_unlisted_originations_are_not_a_pass() {
        assert_eq!(fib_table_advertised(800, 300, 300).label(), "XPASS");
        assert_eq!(fib_table_advertised(800, 0, 300).label(), "FAIL");
    }

    #[test]
    fn a_hook_retry_is_expected_to_fail_only_by_getting_no_session() {
        let label = |r| recovery_outcome(r, Duration::from_secs(15)).label();
        assert_eq!(label(Ok(Duration::from_secs(1))), "XPASS");
        assert_eq!(label(Err(ConnectError::Silent)), "XFAIL");
        assert_eq!(label(Err(ConnectError::Closed)), "XFAIL");
        assert_eq!(
            label(Err(ConnectError::Notification {
                code: 6,
                subcode: 0
            })),
            "FAIL"
        );
        assert_eq!(label(Err(ConnectError::Io("refused".into()))), "FAIL");
    }
}
