//! The controller against what goes wrong without a restart: changes it never
//! heard of, and calls whose outcome it cannot know (#237's reconcile
//! workflow). Each fault is first shown to be real at the observers, then the
//! controller's ordinary loop must put things right.

#[allow(clippy::wildcard_imports)]
use super::*;

/// How long the controller waits for a reply the link is losing.
const AMBIGUOUS_LIMIT: Duration = Duration::from_secs(2);

/// Alters one attribute an origination can set, a different one for each
/// `which`.
fn replaced(spec: &OriginSpec, which: usize) -> OriginSpec {
    let mut s = spec.clone();
    match which % 7 {
        0 => s.next_hop = Ipv4Addr::new(192, 0, 2, 200),
        1 => s.origin = (s.origin + 1) % 3,
        2 => s.communities = vec![(DAEMON_AS << 16) + 999],
        3 => s.large_communities = vec![[DAEMON_AS, 999, 999]],
        4 => s.extended_communities = vec![[0, 2, 0xfb, 0xf4, 0, 0, 3, 0xe7]],
        5 => s.med = Some(s.med.unwrap_or(0) + 999),
        _ => s.local_pref = Some(s.local_pref.unwrap_or(0) + 999),
    }
    s
}

impl Soak {
    /// Settles on the daemon having `given` originated, whatever the
    /// controller desires.
    async fn observers_show(&mut self, step: &str, given: Routes, issued: Instant) -> bool {
        let before = self.expected_now();
        self.given = Some(given);
        self.settle(step, before, issued).await
    }

    /// One periodic pass of the controller, then the observers must match the
    /// desired set again.
    async fn reconcile_and_settle(&mut self, step: &str) -> Res<(Reconciled, bool)> {
        let before = self.expected_now();
        let issued = Instant::now();
        let done = self.controller.reconcile().await?;
        self.given = None;
        let ok = self.settle(step, before, issued).await;
        Ok((done, ok))
    }

    /// Changes what the controller wants while the daemon, and so every
    /// observer, still has what it had.
    fn change_desired(&mut self) {
        self.given = Some(self.controller.desired.clone());
        self.mutate_desired();
    }

    /// Routes vanish, appear and change without the controller doing it, as
    /// when it misses the event that should have told it.
    pub(super) async fn controller_missed_events(&mut self) -> Res {
        let held: Vec<Prefix> = self.controller.desired.keys().copied().collect();
        let picked: Vec<Prefix> = self
            .rng
            .sample(held.len(), 14)
            .into_iter()
            .map(|n| held[n])
            .collect();
        let (gone, altered) = picked.split_at(picked.len() / 2);
        let slots = self.params.controller_routes * 5 / 4;
        let extra: Vec<(Prefix, OriginSpec)> = (0..slots)
            .map(|n| prefix(Pool::Controller, n))
            .filter(|p| !self.controller.desired.contains_key(p))
            .take(gone.len())
            .map(|p| (p, origin_spec(&mut self.rng)))
            .collect();
        let drift = Plan {
            withdraw: gone.to_vec(),
            originate: altered
                .iter()
                .enumerate()
                .map(|(i, p)| (*p, replaced(&self.controller.desired[p], i)))
                .chain(extra.iter().cloned())
                .collect(),
        };
        let mut drifted = self.controller.desired.clone();
        for p in &drift.withdraw {
            drifted.remove(p);
        }
        drifted.extend(drift.originate.iter().cloned());

        let issued = Instant::now();
        let mut other = Controller::new(self.endpoint(), RPC_LIMIT, self.params.rpc_batch)?;
        other.apply(&drift).await?;
        let shown = self
            .observers_show("drift behind the controller", drifted, issued)
            .await;

        let (done, fixed) = self.reconcile_and_settle("periodic reconcile").await?;
        let expected = Reconciled {
            originated: gone.len() + altered.len(),
            withdrawn: extra.len(),
            errors: 0,
        };
        self.out.book.record(
            Check::ControllerMissedEvents,
            if shown && fixed && done == expected {
                Ok(())
            } else {
                Err(format!(
                    "drift seen at observers {shown}, corrected {fixed}, did {done:?} for {expected:?}"
                ))
            },
        );
        Ok(())
    }

    /// Calls that end in an error after the controller changed its mind about
    /// what it wants: applied but unacknowledged, never delivered, cut part
    /// way through, and applied late.
    pub(super) async fn controller_ambiguous_rpc(&mut self) -> Res {
        let link = ManagementLink::start(self.endpoint())
            .await
            .map_err(|e| format!("management link: {e}"))?;
        self.controller.connect_to(link.endpoint)?;
        let mut failures = Vec::new();
        failures.extend(self.lost_reply(&link).await?);
        failures.extend(self.lost_request(&link).await?);
        failures.extend(self.cut_batch(&link).await?);
        failures.extend(self.late_application().await?);
        let direct = self.endpoint();
        self.controller.connect_to(direct)?;
        self.out.book.record(
            Check::ControllerAmbiguousRpc,
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join("; "))
            },
        );
        Ok(())
    }

    /// Sends `plan` through a link that is losing one direction, then cuts it
    /// and gives the controller a new connection.
    async fn send_into_fault(
        &mut self,
        link: &ManagementLink,
        fault: Fault,
        plan: &Plan,
    ) -> Res<Result<(), String>> {
        let limit = self.controller.limit;
        link.set(fault);
        self.controller.limit = AMBIGUOUS_LIMIT;
        let outcome = self.controller.apply(plan).await;
        link.cut();
        self.controller.limit = limit;
        self.controller.connect_to(link.endpoint)?;
        Ok(outcome)
    }

    /// Applied, and the reply never arrives. Returns what went wrong.
    async fn lost_reply(&mut self, link: &ManagementLink) -> Res<Option<String>> {
        let mut applied = self.controller.desired.clone();
        self.change_desired();
        let mut plan = self.controller.plan().await?;
        plan.withdraw.clear();
        applied.extend(plan.originate.iter().cloned());
        // One call, so that "applied" means all of it: a lost reply stops the
        // controller before any further call.
        let batch = self.controller.batch;
        self.controller.batch = plan.originate.len().max(1);
        let issued = Instant::now();
        let outcome = self
            .send_into_fault(link, Fault::LoseReplies, &plan)
            .await?;
        self.controller.batch = batch;
        let shown = self
            .observers_show("applied without a reply", applied, issued)
            .await;
        let (done, fixed) = self.reconcile_and_settle("after the lost reply").await?;
        let ok = outcome.is_err() && shown && fixed && done.originated == 0;
        Ok((!ok).then(|| {
            format!("lost reply: call {outcome:?}, applied {shown}, then {fixed}, {done:?}")
        }))
    }

    /// Never delivered: nothing changes until the controller looks again.
    async fn lost_request(&mut self, link: &ManagementLink) -> Res<Option<String>> {
        let old = self.controller.desired.clone();
        self.change_desired();
        let plan = self.controller.plan().await?;
        let issued = Instant::now();
        let outcome = self
            .send_into_fault(link, Fault::LoseRequests, &plan)
            .await?;
        let shown = self.observers_show("never delivered", old, issued).await;
        let (done, fixed) = self.reconcile_and_settle("after the lost request").await?;
        let ok = outcome.is_err() && shown && fixed && done.originated == plan.originate.len();
        Ok((!ok).then(|| {
            format!("lost request: call {outcome:?}, unchanged {shown}, then {fixed}, {done:?}")
        }))
    }

    /// The first half of a change arrives, the rest does not.
    async fn cut_batch(&mut self, link: &ManagementLink) -> Res<Option<String>> {
        self.change_desired();
        let mut first = self.controller.plan().await?;
        let rest = Plan {
            withdraw: Vec::new(),
            originate: first.originate.split_off(first.originate.len() / 2),
        };
        // The observers get the first half here; only the end state is judged.
        let before = self.expected_now();
        let issued = Instant::now();
        self.controller.apply(&first).await?;
        let outcome = self
            .send_into_fault(link, Fault::LoseRequests, &rest)
            .await?;
        let done = self.controller.reconcile().await?;
        self.given = None;
        let fixed = self.settle("after the cut batch", before, issued).await;
        let ok = outcome.is_err() && fixed && done.originated == rest.originate.len();
        Ok((!ok).then(|| {
            format!(
                "cut batch: call {outcome:?}, then {fixed}, {done:?} for {}",
                rest.originate.len()
            )
        }))
    }

    /// An abandoned call lands after the controller has moved on, as a delayed
    /// request would.
    async fn late_application(&mut self) -> Res<Option<String>> {
        let stale = Plan {
            withdraw: Vec::new(),
            originate: self
                .controller
                .desired
                .iter()
                .take(5)
                .map(|(p, s)| (*p, replaced(s, 2)))
                .collect(),
        };
        self.change_desired();
        self.reconcile_and_settle("moved on").await?;
        let mut with_stale = self.controller.desired.clone();
        with_stale.extend(stale.originate.iter().cloned());
        let issued = Instant::now();
        let mut late = Controller::new(self.endpoint(), RPC_LIMIT, self.params.rpc_batch)?;
        late.apply(&stale).await?;
        let shown = self
            .observers_show("a late request lands", with_stale, issued)
            .await;
        let (done, fixed) = self.reconcile_and_settle("after the late request").await?;
        let ok = shown && fixed && done.originated + done.withdrawn > 0;
        Ok((!ok).then(|| format!("late request: seen {shown}, corrected {fixed}, {done:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_replacement_changes_the_route() {
        let spec = origin_spec(&mut Rng::new(1));
        for which in 0..7 {
            assert_ne!(replaced(&spec, which), spec, "attribute {which}");
        }
    }
}
