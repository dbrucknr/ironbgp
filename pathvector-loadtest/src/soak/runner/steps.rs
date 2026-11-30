//! The workload's steps. Each changes the model, does the corresponding thing
//! to the system, and settles.

#[allow(clippy::wildcard_imports)]
use super::*;

impl Soak {
    // ── Steps ────────────────────────────────────────────────────────────────

    /// Each healthy source withdraws, announces and re-attributes routes.
    pub(super) async fn source_churn(&mut self) -> Res {
        let before = self.expected_now();
        let issued = Instant::now();
        let k = self.churn_count(self.params.source_routes);
        for i in [Role::Source1, Role::Source2] {
            let spec = self.peers[i].spec;
            let pool = i.pool();
            let held = self.holdings.entry(i).or_default();
            let slots = self.params.source_routes * 5 / 4;
            let free: Vec<Prefix> = (0..slots)
                .map(|n| prefix(pool, n))
                .filter(|p| !held.contains_key(p))
                .collect();
            let announced: Vec<Prefix> = (0..slots)
                .map(|n| prefix(pool, n))
                .filter(|p| held.contains_key(p))
                .collect();
            // Disjoint: the first k are withdrawn, the next k re-attributed.
            let mut picked: Vec<Prefix> = self
                .rng
                .sample(announced.len(), 2 * k)
                .into_iter()
                .map(|n| announced[n])
                .collect();
            self.rng.shuffle(&mut picked);
            let (gone, changed) = picked.split_at(k.min(picked.len()));
            let new: Vec<Prefix> = self
                .rng
                .sample(free.len(), gone.len())
                .into_iter()
                .map(|n| free[n])
                .collect();
            for p in gone {
                held.remove(p);
            }
            let mut updates = Vec::new();
            for &p in changed.iter().chain(&new) {
                let attrs = source_attrs(&mut self.rng, spec.asn, next_hop_of(spec));
                held.insert(p, attrs.clone());
                updates.push((p, attrs));
            }
            let mut msgs = wire::withdraw(gone);
            msgs.extend(group_by_attrs(updates));
            if let Some(source) = self.world.sources.get_mut(spec.name) {
                source.routes.clone_from(held);
            }
            self.peers[i].send(msgs, SEND_LIMIT).await?;
        }
        self.settle("source churn", before, issued).await;
        Ok(())
    }

    pub(super) fn mutate_desired(&mut self) {
        let nominal = self.params.controller_routes;
        let k = self.churn_count(nominal);
        let slots = nominal * 5 / 4;
        let (held, free): (Vec<Prefix>, Vec<Prefix>) = (0..slots)
            .map(|n| prefix(Pool::Controller, n))
            .partition(|p| self.controller.desired.contains_key(p));
        let mut picked: Vec<Prefix> = self
            .rng
            .sample(held.len(), 2 * k)
            .into_iter()
            .map(|n| held[n])
            .collect();
        self.rng.shuffle(&mut picked);
        let (gone, changed) = picked.split_at(k.min(picked.len()));
        let new = self.rng.sample(free.len(), gone.len());
        for p in gone {
            self.controller.desired.remove(p);
        }
        for p in changed
            .iter()
            .copied()
            .chain(new.into_iter().map(|n| free[n]))
        {
            let spec = origin_spec(&mut self.rng);
            self.controller.desired.insert(p, spec);
        }
    }

    /// The controller's desired set changes and it reconciles.
    pub(super) async fn controller_churn(&mut self) -> Res {
        let before = self.expected_now();
        let issued = Instant::now();
        self.mutate_desired();
        self.controller.reconcile().await?;
        self.settle("controller reconcile", before, issued).await;
        Ok(())
    }

    /// A source's session drops, with or without a NOTIFICATION, and returns.
    pub(super) async fn source_reset(&mut self) -> Res {
        let i = if self.rng.percent(50) {
            Role::Source1
        } else {
            Role::Source2
        };
        let graceful = self.rng.percent(50);
        let before = self.expected_now();
        let issued = Instant::now();
        if graceful {
            self.expect_end(i, "source reset");
            self.peers[i].close_with_cease().await?;
        }
        self.take_down(i).await;
        let gone = self.settle("source session loss", before, issued).await;
        let before = self.expected_now();
        let issued = self.bring_up(i, "source reset").await?;
        let back = self.settle("source return", before, issued).await;
        self.judge_step(Check::SourceResetRecovery, "source reset", gone && back);
        Ok(())
    }

    /// An observer's session drops, routes change, and it must get a table
    /// that reflects them when it returns.
    pub(super) async fn observer_reset(&mut self) -> Res {
        let i = if self.rng.percent(50) {
            Role::ObserverExternal
        } else {
            Role::ObserverInternal
        };
        self.take_down(i).await;
        self.controller_churn().await?;
        let before = self.expected_now();
        // Up in the model only after `bring_up`, so `before` is empty for it.
        let issued = self.bring_up(i, "observer reset").await?;
        let ok = self.settle("observer return", before, issued).await;
        self.judge_step(Check::ObserverResetRecovery, "observer reset", ok);
        Ok(())
    }

    pub(super) fn judge_step(&mut self, check: Check, step: &str, ok: bool) {
        self.out.book.record(
            check,
            if ok {
                Ok(())
            } else {
                Err(format!("{step} (step {}) did not converge", self.out.steps))
            },
        );
    }

    pub(super) async fn set_vrps(
        &mut self,
        step: &str,
        vrps: BTreeSet<Vrp>,
        invalid: BTreeSet<Prefix>,
    ) -> bool {
        let before = self.expected_now();
        let issued = Instant::now();
        let mut all = vrps;
        all.insert(canary_vrp());
        self.rtr.set(all);
        self.world.invalid = invalid;
        self.world.invalid.insert(canary_vrp().prefix);
        self.settle(step, before, issued).await
    }

    /// ROAs appear that make announced routes Invalid, then Valid for some,
    /// then disappear. No BGP UPDATE is sent by anyone meanwhile.
    pub(super) async fn rpki(&mut self) -> Res {
        let spec = self.peers[Role::Source1].spec;
        let n = self.params.rpki_routes;
        let picked: Vec<Prefix> = self
            .rng
            .sample(n, (n / 2).max(2))
            .into_iter()
            .map(|i| prefix(Pool::Rpki, i))
            .collect();
        let mismatching: BTreeSet<Vrp> = picked
            .iter()
            .map(|&prefix| Vrp {
                prefix,
                max_len: 24,
                asn: OTHER_ORIGIN_AS,
            })
            .collect();
        let invalid: BTreeSet<Prefix> = picked.iter().copied().collect();
        let a = self
            .set_vrps("ROA makes routes Invalid", mismatching.clone(), invalid)
            .await;

        // A matching VRP for half: RFC 6811 Valid despite the other one.
        let (valid, still_invalid) = picked.split_at(picked.len() / 2);
        let origin = |p: &Prefix| {
            self.holdings
                .get(&Role::Source1)
                .and_then(|h| h.get(p))
                .and_then(|a| a.as_path.last().copied())
                .unwrap_or(spec.asn)
        };
        let mut both = mismatching;
        both.extend(valid.iter().map(|p| Vrp {
            prefix: *p,
            max_len: 24,
            asn: origin(p),
        }));
        let b = self
            .set_vrps(
                "matching ROA makes them Valid",
                both,
                still_invalid.iter().copied().collect(),
            )
            .await;
        let c = self
            .set_vrps("ROAs withdrawn", BTreeSet::new(), BTreeSet::new())
            .await;
        self.judge_step(Check::RpkiRevalidation, "RPKI change", a && b && c);
        Ok(())
    }

    /// Announcements that RFC 7606 says to treat as withdrawals. The session
    /// must survive and no one else may notice.
    pub(super) async fn treat_as_withdraw(&mut self) -> Res {
        let spec = self.peers[Role::FaultySource].spec;
        let held = self.holdings.entry(Role::FaultySource).or_default();
        let all: Vec<Prefix> = held.keys().copied().collect();
        let k = (all.len() / 2).max(1);
        let picked: Vec<Prefix> = self
            .rng
            .sample(all.len(), k)
            .into_iter()
            .map(|n| all[n])
            .collect();
        let attrs = source_attrs(&mut self.rng, spec.asn, next_hop_of(spec));
        let defect = if self.rng.percent(50) {
            Defect::UndefinedOrigin
        } else {
            Defect::MissingAsPath
        };
        let before = self.expected_now();
        let issued = Instant::now();
        let mut sent = picked.clone();
        // Never validly announced, so no observer may ever see it.
        sent.push(prefix(Pool::Canary, 1));
        let original: Vec<(Prefix, Announce)> = {
            let held = self.holdings.entry(Role::FaultySource).or_default();
            picked
                .iter()
                .filter_map(|p| held.remove(p).map(|a| (*p, a)))
                .collect()
        };
        if let Some(source) = self.world.sources.get_mut(spec.name) {
            for p in &picked {
                source.routes.remove(p);
            }
        }
        self.peers[Role::FaultySource]
            .send(wire::announce_with(&attrs, &sent, Some(defect)), SEND_LIMIT)
            .await?;
        let withdrawn = self.settle("malformed UPDATE", before, issued).await;
        let survived = self.peers[Role::FaultySource].is_up();
        if !survived {
            let why = self.peers[Role::FaultySource]
                .link()
                .ended
                .unwrap_or_default();
            self.log.log(&format!(
                "faulty source lost its session over {defect:?}: {why}"
            ));
        }
        self.judge_step(
            Check::TreatAsWithdraw,
            "treat-as-withdraw",
            withdrawn && survived,
        );

        let before = self.expected_now();
        let issued = Instant::now();
        let held = self.holdings.entry(Role::FaultySource).or_default();
        held.extend(original.iter().cloned());
        if let Some(source) = self.world.sources.get_mut(spec.name) {
            source.routes.extend(original.iter().cloned());
        }
        if survived {
            self.peers[Role::FaultySource]
                .send(group_by_attrs(original), SEND_LIMIT)
                .await?;
            self.settle("valid re-announcement", before, issued).await;
        }
        Ok(())
    }

    /// A broken message header: the daemon must answer with NOTIFICATION 1/1,
    /// drop that session only, and take the peer back.
    pub(super) async fn header_error(&mut self) -> Res {
        let before = self.expected_now();
        // Its loss is expected from here on.
        self.expect_end(Role::FaultySource, "header error");
        let issued = Instant::now();
        self.peers[Role::FaultySource]
            .send(vec![wire::bad_marker()], SEND_LIMIT)
            .await?;
        let ended = self.ends(Role::FaultySource).await;
        let notification = self.peers[Role::FaultySource].link().notification;
        self.take_down(Role::FaultySource).await;
        let gone = self.settle("header error", before, issued).await;
        let before = self.expected_now();
        let issued = self.bring_up(Role::FaultySource, "header error").await?;
        let back = self.settle("faulty source return", before, issued).await;
        let ok = ended && notification == Some((1, 1)) && gone && back;
        self.out.book.record(
            Check::HeaderErrorRecovery,
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "ended {ended}, NOTIFICATION {notification:?}, withdrawn {gone}, back {back}"
                ))
            },
        );
        Ok(())
    }

    pub(super) async fn daemon_peer_established(
        &self,
        client: &mut PathvectorClient,
        i: Role,
    ) -> Res<bool> {
        let addr = IpAddr::V4(self.peers[i].spec.addr);
        tokio::time::timeout(RPC_LIMIT, client.get_peer(addr))
            .await
            .map_err(|_| "get_peer: no answer".to_string())?
            .map(|p| p.session_state == SessionState::Established)
            .map_err(|e| format!("get_peer: {e}"))
    }

    pub(super) fn remove_burst(&mut self) {
        let burst = prefix(Pool::Burst, 0)..=prefix(Pool::Burst, POOL_CAPACITY - 1);
        self.controller.desired.retain(|p, _| !burst.contains(p));
    }

    /// Replaces the burst with a new one on prefixes not just used: the rate
    /// limit would otherwise hold back the re-advertisements that are meant to
    /// pile up.
    pub(super) async fn burst_round(&mut self, generation: u32) -> Res {
        self.remove_burst();
        for n in 0..self.params.burst_routes {
            let index = u32::try_from(n).expect("at most 200");
            let slot = (generation as usize * self.params.burst_routes + n) % POOL_CAPACITY;
            self.controller.desired.insert(
                prefix(Pool::Burst, slot),
                burst_spec(generation, index, self.params.burst_large_communities),
            );
        }
        self.controller.reconcile().await.map(|_| ())
    }

    /// An UPDATE that changes nothing: source 2 withdraws a prefix it never
    /// announced.
    pub(super) async fn bgp_tick(&self) -> Res {
        let never = prefix(Pool::Probe, POOL_CAPACITY - 1);
        self.peers[Role::Source2]
            .send(wire::withdraw(&[never]), SEND_LIMIT)
            .await
    }

    /// One observer stops reading while large routes keep changing. Everyone
    /// else must be served on time, the daemon must give up on the stopped
    /// one, and it must get a correct table once it comes back.
    pub(super) async fn slow_peer(&mut self) -> Res {
        let mut client = connect_management(self.endpoint())?;
        let resets_before = self.out.book.tally(Check::NoUnexpectedReset).failed;
        let received_before = self.peers[Role::ObserverExternal].link().bytes_rx;
        self.judge_session(Role::SlowPeer, "before it stopped reading");
        self.drop_obligations(Role::SlowPeer);
        self.peers[Role::SlowPeer].set_reading(false);
        self.stalled = true;
        let mut healthy = true;
        let mut cut = false;
        let mut rounds = 0;
        while rounds < self.params.burst_max_rounds && !cut && self.unconverged < GIVE_UP_AFTER {
            let before = self.expected_now();
            let issued = Instant::now();
            self.burst_round(rounds).await?;
            // WORKAROUND for the management-overflow hook: today the daemon
            // acts on an overflow only while processing something else, and a
            // live network always has BGP traffic arriving. It would mask a
            // fix, so it stops once that hook is required.
            if !self.requires(hooks::MANAGEMENT_OVERFLOW) {
                self.bgp_tick().await?;
            }
            healthy &= self
                .settle("burst past a stopped reader", before, issued)
                .await;
            rounds += 1;
            cut = !self
                .daemon_peer_established(&mut client, Role::SlowPeer)
                .await?;
        }
        let sent_per_peer = self.peers[Role::ObserverExternal].link().bytes_rx - received_before;
        let note = format!(
            "slow peer: {} after {rounds} rounds ({}); a healthy external peer received {} KiB \
             meanwhile",
            if cut { "cut off" } else { "NOT cut off" },
            if self.requires(hooks::MANAGEMENT_OVERFLOW) {
                "no workaround"
            } else {
                "with a no-op UPDATE per round"
            },
            sent_per_peer / 1024
        );
        self.log.log(&note);
        self.out.notes.push(note);
        if cut {
            self.up[Role::SlowPeer.index()] = false;
        }
        self.peers[Role::SlowPeer].set_reading(true);
        self.stalled = false;

        // The burst goes before the peer returns.
        let before = self.expected_now();
        let issued = Instant::now();
        self.remove_burst();
        self.controller.reconcile().await?;
        healthy &= self.settle("burst withdrawn", before, issued).await;
        healthy &= self.out.book.tally(Check::NoUnexpectedReset).failed == resets_before;
        self.out.book.record(
            Check::SlowPeerCutOff,
            if cut && healthy {
                Ok(())
            } else {
                Err(format!(
                    "cut off: {cut} after {rounds} rounds; others converged without resets: {healthy}"
                ))
            },
        );

        let recovered = if cut {
            // Its backlog drains and the connection ends.
            self.ends(Role::SlowPeer).await;
            self.take_down(Role::SlowPeer).await;
            let before = self.expected_now();
            let issued = self.bring_up(Role::SlowPeer, "slow peer").await?;
            self.settle("slow peer return", before, issued).await
        } else {
            let before = self.expected_now();
            self.settle("slow peer resumes", before, Instant::now())
                .await
        };
        self.judge_step(Check::SlowPeerRecovery, "slow peer recovery", recovered);
        Ok(())
    }
}
