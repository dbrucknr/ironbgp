//! Behaviour that is not asserted as required: hooks waiting on another issue,
//! and probes that isolate defects the workload steps around.

#[allow(clippy::wildcard_imports)]
use super::*;

impl Soak {
    // ── Hooks: behaviour that waits on another issue ─────────────────────────

    /// A rejected OPEN, then a correct one from the same peer.
    pub(super) async fn hook_rejected_open(&mut self) -> HookOutcome {
        let dst = self.bgp_addr();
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
        let back = peer.connect_within(dst, HOOK_RECOVERY_WINDOW).await;
        peer.close().await;
        recovery_outcome(back)
    }

    /// An FSM error in Established, then a fresh connection from the same peer.
    pub(super) async fn hook_fsm_error(&mut self) -> HookOutcome {
        let dst = self.bgp_addr();
        let spec = self.peers[Role::FsmError].spec;
        if let Err(e) = self.peers[Role::FsmError]
            .connect_within(dst, HOOK_RECOVERY_WINDOW)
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
            .connect_within(dst, HOOK_RECOVERY_WINDOW)
            .await;
        self.peers[Role::FsmError].close().await;
        recovery_outcome(back)
    }

    // ── Probes: outbound-queue overflow (#281 and what it does not cover) ─────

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
        self.bgp_tick().await?;
        sleep(Duration::from_secs(1)).await;
        for i in Role::OBSERVERS {
            self.take_down(i).await;
        }
        for i in Role::OBSERVERS {
            self.bring_up(i, "after a probe").await?;
        }
        let before = self.expected_now();
        self.settle(step, before, Instant::now()).await;
        Ok(())
    }

    /// A reader stops while only the management API changes routes: no BGP
    /// message arrives that the daemon could piggyback a reset on.
    pub(super) async fn hook_management_overflow(&mut self) -> Res<HookOutcome> {
        let mut client = connect_management(self.endpoint())?;
        // The daemon's MRAI tick also issues owed resets, but only while it
        // holds advertisements back. Wait until it can hold none, so that the
        // outcome does not depend on where that tick falls.
        sleep(MRAI + MRAI / 2 + Duration::from_secs(1)).await;
        self.peers[Role::SlowPeer].set_reading(false);
        self.stalled = true;
        for round in 0..PROBE_ROUNDS {
            self.burst_round(round).await?;
            if let Err(off) = self
                .observers_match(
                    &[Role::ObserverExternal, Role::ObserverInternal],
                    self.params.converge_deadline(),
                )
                .await
            {
                return Ok(HookOutcome::Fail(format!(
                    "a reading observer fell behind: {}",
                    self.describe(&off)
                )));
            }
        }
        self.remove_burst();
        self.controller.reconcile().await?;
        self.peers[Role::SlowPeer].set_reading(true);
        self.stalled = false;
        let outcome = match self.observers_match(&[Role::SlowPeer], PROBE_WINDOW).await {
            Ok(()) => {
                HookOutcome::Xpass("the stopped reader ended up with an exact table".to_string())
            }
            Err(off) if !off.1 => HookOutcome::Xpass(
                "the daemon reset the stopped reader with no BGP traffic to prompt it".to_string(),
            ),
            Err(off) => {
                let held = self
                    .daemon_peer_established(&mut client, Role::SlowPeer)
                    .await?;
                let what = self.describe(&off);
                self.bgp_tick().await?;
                let reset = self.ends(Role::SlowPeer).await;
                management_overflow_outcome(&what, held, reset)
            }
        };
        self.renew_observers("after the management overflow probe")
            .await?;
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

    /// One batch whose routes each need their own UPDATE, more than the 256 a
    /// session's channel holds, to peers that are all reading.
    pub(super) async fn hook_distinct_batch(&mut self) -> Res<HookOutcome> {
        let batch = self.controller.batch;
        self.controller.batch = DISTINCT_BATCH;
        self.add_distinct_routes(0..DISTINCT_BATCH);
        self.controller.reconcile().await?;
        self.controller.batch = batch;
        let outcome = match self
            .observers_match(
                &[
                    Role::ObserverExternal,
                    Role::ObserverInternal,
                    Role::SlowPeer,
                ],
                PROBE_WINDOW,
            )
            .await
        {
            Ok(()) => HookOutcome::Xpass(format!(
                "every observer received {DISTINCT_BATCH} distinct routes from one batch"
            )),
            Err(off) => undelivered_outcome(
                &off.2,
                format!(
                    "one batch of {DISTINCT_BATCH} routes with distinct attributes, to reading \
                     peers: {}",
                    self.describe(&off)
                ),
            ),
        };
        self.remove_distinct_routes();
        self.controller.reconcile().await?;
        self.renew_observers("after the distinct batch probe")
            .await?;
        Ok(outcome)
    }

    /// The same number of distinct routes already in the table when a peer
    /// connects. They are added in small batches, so only the dump is large.
    pub(super) async fn hook_distinct_dump(&mut self) -> Res<HookOutcome> {
        for start in (0..DISTINCT_BATCH).step_by(100) {
            self.add_distinct_routes(start..start + 100);
            self.controller.reconcile().await?;
            if let Err(off) = self
                .observers_match(
                    &[
                        Role::ObserverExternal,
                        Role::ObserverInternal,
                        Role::SlowPeer,
                    ],
                    self.params.converge_deadline(),
                )
                .await
            {
                return Ok(HookOutcome::Fail(format!(
                    "batches of 100 did not arrive: {}",
                    self.describe(&off)
                )));
            }
        }
        let mut failed = Vec::new();
        for _ in 0..DUMP_ATTEMPTS {
            self.take_down(Role::ObserverExternal).await;
            self.bring_up(Role::ObserverExternal, "distinct dump")
                .await?;
            if let Err(off) = self
                .observers_match(&[Role::ObserverExternal], PROBE_WINDOW)
                .await
            {
                failed.push(off);
            }
        }
        let outcome = match failed.first() {
            None => HookOutcome::Xpass(format!(
                "{DUMP_ATTEMPTS} connections each received {DISTINCT_BATCH} distinct routes"
            )),
            Some(first) => {
                // The one that least resembles the expected failure decides.
                let odd = failed.iter().find(|f| !only_missing(&f.2)).unwrap_or(first);
                undelivered_outcome(
                    &odd.2,
                    format!(
                        "{} of {DUMP_ATTEMPTS} table dumps with {DISTINCT_BATCH} distinct routes \
                         to a connecting peer failed, one as: {}",
                        failed.len(),
                        self.describe(odd)
                    ),
                )
            }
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
            "readiness-endpoints",
            "#235",
            match ready {
                Ok(body) => HookOutcome::Xpass(format!("/readyz answers: {body}")),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    HookOutcome::Skipped(
                        "nothing listens on [daemon] health_port; no /livez or /readyz \
                         assertion was made"
                            .to_string(),
                    )
                }
                // Something is there: a 503 counts as an endpoint too.
                Err(e) => HookOutcome::Xpass(format!("health_port answers /readyz with: {e}")),
            },
        );
        let metrics = http_get(self.ports.metrics, "/metrics")
            .await
            .map_err(|e| e.to_string())?;
        let task_series = metrics
            .lines()
            .find(|l| !l.starts_with('#') && l.contains("task"));
        self.out.book.hook(
            "task-metrics",
            "#235",
            match task_series {
                Some(l) => HookOutcome::Xpass(format!("a task metric exists: {l}")),
                None => HookOutcome::Skipped(
                    "the daemon exports no task metric; task loss is only inferred from sessions \
                     recovering, threads and descriptors"
                        .to_string(),
                ),
            },
        );
        for (name, issue, why) in [
            (
                "restart-detection-by-instance-id",
                "#237",
                "no instance ID on a read RPC yet; the harness itself told the controller to replay",
            ),
            (
                "secure-management-connection",
                "#232",
                "the daemon serves plaintext only; connect_management() has no TLS mode",
            ),
            (
                "rib-fib-divergence",
                "#240",
                "needs Linux with CAP_NET_ADMIN and reconciliation; no kernel table was compared",
            ),
        ] {
            self.out
                .book
                .hook(name, issue, HookOutcome::Skipped(why.to_string()));
        }
        Ok(())
    }

    pub(super) async fn hooks(&mut self) -> Res {
        self.log.log("hooks: rejected OPEN (#164)");
        let outcome = self.hook_rejected_open().await;
        self.out
            .book
            .hook("recovery-after-rejected-open", "#164", outcome);
        self.log.log("hooks: FSM error (#164)");
        let outcome = self.hook_fsm_error().await;
        self.out
            .book
            .hook("recovery-after-fsm-error", "#164", outcome);
        // Neither may have disturbed anyone else.
        let before = self.expected_now();
        self.settle("rejected peers", before, Instant::now()).await;

        self.hook_unavailable().await?;

        let after = self.expected_now();
        let (mut missing, mut present) = (0, 0);
        for (slot, i) in Role::OBSERVERS.into_iter().enumerate() {
            if i.observer_kind() == Some(ObserverKind::Internal) && self.up[i.index()] {
                let (m, p) = self.peers[i].table(|t| t.local_pref_gap(&after[slot]));
                missing += m;
                present += p;
            }
        }
        self.out.book.hook(
            "local-pref-toward-internal-peers",
            "#231",
            if missing > 0 {
                HookOutcome::Xfail(format!(
                    "{missing} routes reached the internal peer without LOCAL_PREF \
                     (RFC 4271 §5.1.5), {present} with it"
                ))
            } else if present > 0 {
                HookOutcome::Xpass(format!("all {present} routes carried LOCAL_PREF"))
            } else {
                HookOutcome::Skipped("no route without an assigned LOCAL_PREF".to_string())
            },
        );

        self.log
            .log("hooks: overflow from management changes alone");
        let outcome = self.hook_management_overflow().await?;
        self.out.book.hook(
            "overflow-from-management-changes-acted-on",
            "unfiled",
            outcome,
        );
        self.log.log("hooks: distinct-attribute batch");
        let outcome = self.hook_distinct_batch().await?;
        self.out
            .book
            .hook("batch-larger-than-update-channel", "#281", outcome);
        self.log.log("hooks: distinct-attribute table dump");
        let outcome = self.hook_distinct_dump().await?;
        self.out
            .book
            .hook("table-dump-larger-than-update-channel", "#281", outcome);
        Ok(())
    }
}

/// The queue overflow shows up as routes that never arrive.
fn only_missing(diff: &Diff) -> bool {
    !diff.missing.is_empty() && diff.stale.is_empty() && diff.wrong.is_empty()
}

/// For the #281 probes: expected to fail only by not delivering routes.
fn undelivered_outcome(diff: &Diff, detail: String) -> HookOutcome {
    if only_missing(diff) {
        HookOutcome::Xfail(detail)
    } else {
        HookOutcome::Fail(detail)
    }
}

/// Expected to fail only one way: the daemon keeps the session it overflowed,
/// and resets it once a BGP UPDATE arrives from someone else.
fn management_overflow_outcome(what: &str, held: bool, reset_by_update: bool) -> HookOutcome {
    let detail = format!(
        "{PROBE_WINDOW:?} after reading resumed, {what}; daemon reports Established={held}. One \
         unrelated UPDATE then reset it: {reset_by_update}"
    );
    if held && reset_by_update {
        HookOutcome::Xfail(detail)
    } else {
        HookOutcome::Fail(detail)
    }
}

fn recovery_outcome(back: Result<Duration, ConnectError>) -> HookOutcome {
    match back {
        Ok(took) => HookOutcome::Xpass(format!("session re-established after {took:?}")),
        Err(e @ (ConnectError::Silent | ConnectError::Closed)) => HookOutcome::Xfail(format!(
            "no session within {HOOK_RECOVERY_WINDOW:?} of retrying: {e}"
        )),
        Err(e) => HookOutcome::Fail(format!("retry was answered with {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_retry_is_expected_to_fail_only_by_getting_no_session() {
        let label = |r| recovery_outcome(r).label();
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

    #[test]
    fn a_probe_is_expected_to_fail_only_in_the_way_it_was_found_to() {
        use crate::soak::table::tests::p;

        let missing = Diff {
            missing: vec![p(1)],
            ..Diff::default()
        };
        assert_eq!(
            undelivered_outcome(&missing, String::new()).label(),
            "XFAIL"
        );
        for other in [
            Diff {
                stale: vec![p(1)],
                ..missing.clone()
            },
            Diff {
                wrong: vec![(p(1), String::new())],
                ..Diff::default()
            },
        ] {
            assert_eq!(undelivered_outcome(&other, String::new()).label(), "FAIL");
        }
        let label = |held, reset| management_overflow_outcome("x", held, reset).label();
        assert_eq!(label(true, true), "XFAIL");
        assert_eq!(label(true, false), "FAIL", "never reset at all");
        assert_eq!(
            label(false, true),
            "FAIL",
            "gone, yet the reader saw no end"
        );
    }
}
