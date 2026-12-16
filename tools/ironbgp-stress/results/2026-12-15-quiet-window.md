# 2026-12-15: quiet-window measurements on `main` at `3f4d347`

This draft re-measures two things on `main` at `3f4d347a`:

- a single change during a 2.9M-route origination load with the originated-route store on, which closes the open item in PRODUCTION_READINESS.md PR-1;
- the one-receiver 3M capacity rows of 2026-12-11.

A bounded churn soak was also attempted (§3).

Loopback, one host, local receivers only. Figures are medians `[min–max]`. A difference under ~10 %, or inside the run-to-run range, is marked **noise**.

## Headline

| Scenario | Metric | Reference | 2026-12-15 | Target | Verdict |
|---|---|---|---|---|---|
| 2.9M /32s, store on | load → every route at the peer | 53.1 s (2026-12-13, before #548); 7.12 s (2026-12-14, `ef8acd4`) | **5.91 s** [5.87–5.91] | — | 9× faster than before #548 |
| 2.9M /32s, store off (same session) | load → every route at the peer | 5.9 s (PR-1) | 4.78 s [4.77–4.79] | — | store costs +1.1 s (+24 %) |
| 2.9M /32s, store on | single change during the load, wire p99 | 28 ms (2026-12-13) | **15.3 ms** (per run 14.4–16.4) | 500 ms | **pass**; the 28 ms reference holds |
| 2.9M /32s, store on | single change during the withdrawal, wire p99 | — | 22.3 ms (per run 16.1–27.4) | 500 ms | **pass** |
| 2.9M /32s, store on | `single_change_waited_past_one_hold_total` | must be 0 | **0** in 3/3 runs | 0 | **pass** |
| 1 receiver, IPv4, 3M | originate → End-of-RIB | 6.68 s [6.67–7.76] | 6.06 s [6.03–6.10] | — | −9 %, noise |
| 1 receiver, IPv6, 3M | originate → End-of-RIB | 7.07 s [6.74–7.22] | 6.30 s [6.29–6.30] | — | −11 %, below the reference range (cross-session) |
| 1 receiver, IPv4, 3M | steady RSS | 853 MiB | 856 MiB [856–856] | — | noise |
| 1 receiver, IPv6, 3M | steady RSS | 1,080 MiB | 1,095 MiB [1,082–1,103] | — | noise |
| 1 receiver, IPv4, 3M | block during a full send, wire p99 | 268 ms [245–284] | 284 ms [260–316] | 500 ms | **pass**; noise |
| 1 receiver, IPv6, 3M | block during a full send, wire p99 | 182 ms [164–235] | 268 ms [265–272] (n = 2, see §2.3) | 500 ms | **pass**. Above 12-11, but within 2026-12-04 (248) and 2026-12-14 (283) |
| 1 receiver, both, 3M | steady-state block, wire p99 | 0.66 / 0.55 ms | 0.55 / 0.53 ms | 100 ms | **pass** |
| 1 receiver, IPv6, 3M, run 3 | block during re-dump 3 | — | **18.6 s** (16 changes) | 500 ms | **fail**; an RFC 4271 §6.8 collision race plus IdleHoldTime damping, not a send-path delay (§2.3) |

## Run context

| | |
|---|---|
| Date | 2026-12-15, 17:56–18:53 local |
| ironbgpd | `3f4d347a0eba136ce99faed5a5cdbd5574485f31`, unmodified, release profile, jemalloc. SHA-256 `ba5fbe5f…` |
| rustc | 1.99.0 (b940084d7 2026-09-28) |
| Capacity harness | `3f4d347a` plus a local, uncommitted diff (`capacity-bird-since-jitter.diff`, SHA-256 `f3e5b351…`). It treats two BIRD "Since" readings within 5 ms as one session, and changes only verdicts, not figures. Landing it on `main` is #608 |
| BIRD / capture | BIRD 3.4.1 (`h2h-bird:3.4.1`, `7b360ba902fa`); tcpdump in `nicolaka/netshoot:v0.17` (`7c6d613e96cb`) on `lo` |
| CPU | i9-13900K, 32 threads; system76-power profile Performance |
| Placement | measured processes and containers on threads 0–15; builds, samplers and analysis on 16–31 |
| Kernel / disk | Linux 7.2.15-76070215-generic; Samsung 980 PRO **NVMe** (ext4). The store sits in the test's tempdir on `/tmp`, on that NVMe. Not the pilot's disk |
| Quiet checks | Before every run: 1-minute load < 0.5; no `ironbgpd`, `cargo`, `rustc` or containers; profile Performance. Each run waited until all held, and the waits are logged in each run's `precheck.log`. Load at start: 0.27–0.46 |
| Lab lock | held for the whole session (17:52–18:53) |
| Builds | 17:53–17:56, before any measurement; none during |

## 1. A single change during a 2.9M-route load, store on

`crates/ironbgpd/tests/urgent_during_batch.rs`, unchanged; release build, one eBGP peer in the test process on loopback. It loads 2.9M /32s in `OriginateRoutes` batches of 100,000 and then withdraws them in batches, starting one change pair every 20 ms, with 100 pairs per steady phase. Store on through the test's own switch `IRONBGP_281_STORE=1`, which sets `forwarding_state_after_crash = true` with `graceful_restart_time = 300`, `replay_timeout = 60` and `shutdown_mode = "retain"`.

Command, per run:

```
IRONBGP_281_STORE=<1|0> IRONBGP_281_OUT=<dir>/changes.tsv taskset -c 0-15 \
  target/release/deps/urgent_during_batch-<hash> --ignored --nocapture --exact \
  urgent_changes_during_a_large_origination_load
```

3 runs per arm, interleaved: on, off; off, on; on, off.

| | store on (n = 3) | store off (n = 3) |
|---|---|---|
| originate → every route at the peer | **5.91 s** [5.87–5.91] | 4.78 s [4.77–4.79] |
| withdraw → every route gone at the peer | 3.23 s [3.22–3.25] | 2.99 s [2.98–3.03] |
| longest 100k call, originate / withdraw | 253 / 153 ms | 220 / 110 ms |
| single change during the load, wire p50 / **p99** / max (block + unblock pooled) | 6.1 / **15.3** / 31.3 ms | 2.1 / 8.9 / 13.8 ms |
| during the withdrawal | 6.3 / **22.3** / 50.5 ms | 1.8 / 2.0 / 2.0 ms |
| steady, full table, p99 | 7.0 ms | 0.3 ms |
| `originated_store_syncs_total` | 1,689–1,700 | — |
| batch holds (originate + withdraw) | 2,989–3,010 | — |
| single changes (each needs its own flush) | 1,456 | — |
| store file | 184.6 MB | — |
| `single_change_waited_past_one_hold_total` | **0** (never incremented; no WARN logged) | — |
| CPU to the end of the load, user / sys | 6.03 / 0.60 s | 4.49 / 0.42 s |
| peak cores (1-s) during the load / withdrawal | 1.76 / 2.07 | 1.05 / 1.70 |
| busiest thread's share of process CPU, load / withdrawal | 19 % / 35 % (one thread at 100 % for 1 s in the withdrawal) | 19–23 % / 22–30 % |
| RSS with the full table (peak in the load) | 1,061–1,073 MiB | 1,014–1,025 MiB |
| peak RSS in the withdrawal | 1,116–1,179 MiB | 933–946 MiB |
| threads / descriptors | 24–25 / 20–24 | 22–23 / 21–22 |

- **Store flushes ÷ holds.** About 1,690 flushes for about 3,000 batch holds and 1,456 single changes. The 2026-12-13 in-process count was 58 for 2,436 holds, with no single changes. Here every single change needs its own flush, so at most about 240 flushes served batches alone.
- **The event-loop thread cannot be named.** Every runtime thread, the blocking pool included, is called `tokio-rt-worker`, so the "busiest thread" is a worker, not necessarily the RIB owner.
- **Cross-session change.** Both arms ran ~1.1 s faster than on 2026-12-14 (store off 5.87 → 4.78 s; store on 7.12 → 5.91 s), as did the store-off reference in PR-1 (5.9 s). The cause is not identified: the host was quieter (no compositor load), and `main` moved `ef8acd4` → `3f4d347`.

## 2. Capacity, one receiver, 3M (the 2026-12-04 / 12-11 R method)

Command, per run, inside the lock, with a tcpdump on `lo`:

```
taskset -c 0-15 ./capacity --daemons ironbgpd --family <ipv4|ipv6> \
  --scales 3000000 --receivers 1 --runs 1 \
  --phases advertise,change-during-dump,reset,burst,replay --change-after 100 \
  --bursts 100000 --burst-reps 2 --burst-scales 3000000 --replay-scales 3000000 \
  --timeout-secs 900 --ironbgpd-bin <binary> --work-dir <dir>
```

3 rounds, IPv4 then IPv6 in each. All 6 runs passed with no harness failures. tcpdump dropped 0 packets; every change was matched on the wire.

| metric | IPv4 (n = 3) | 12-11 IPv4 | IPv6 (n = 3) | 12-11 IPv6 |
|---|---|---|---|---|
| originate s | 3.71 [3.69–3.72] | 3.82 | 3.45 [3.43–3.45] | 3.78 |
| originate CPU s (harness) | 3.00 [2.99–3.02] | — | 2.72 [2.72–2.74] | — |
| Established → End-of-RIB on the wire s | 2.37 [2.32–2.38] | 2.87 | 2.85 [2.85–2.87] | 3.29 |
| originate + Established → End-of-RIB s | 6.06 [6.03–6.10] | 6.68 | 6.30 [6.29–6.30] | 7.07 |
| dump CPU s (harness) | 2.07 [2.06–2.08] | — | 2.40 [2.40–2.43] | — |
| RSS after origination MiB | 811 [802–820] | 817 | 932 [929–979] | 930 |
| steady RSS (after the dump) MiB | 856 [856–856] | 853 | 1,095 [1,082–1,103] | 1,080 |
| peak RSS MiB | 908 [891–908] | 911 | 1,108 [1,087–1,113] | 1,113 |
| mid-dump block, wire p50 ms | 84.2 [74.8–89.8] | 83.2 | 52.1 (n = 2: 49.6, 56.0) | 48.3 |
| mid-dump block, wire **p99** ms | **284** [260–316] | 268 | **268** (n = 2: 265, 272) | 182 |
| mid-dump block + unblock, wire max ms | 440 [407–441] | 446 | 367 (n = 2) | 408 |
| steady block, wire p99 ms | **0.55** [0.54–0.63] | 0.66 | **0.53** [0.51–0.56] | 0.55 |
| steady unblock, wire p99 ms | 0.64 [0.61–1.46] | — | 0.56 [0.50–0.60] | — |
| steady unblock, wire max ms | 15.3 [0.7–84.3] | — | 11.0 [0.6–69.3] | — |
| longest state-lock hold (bucket) | ≤ 3 ms | ≤ 3 ms | ≤ 3 ms | ≤ 3 ms |
| session reset without a NOTIFICATION | 0 | — | 0 | 1 run of 12 |

### 2.1 Targets

- **Steady state:** 100 ms p99. Met in every run (highest per-run p99 1.46 ms).
- **During a full send:** 500 ms p99. Met in every run except IPv6 run 3's third re-dump (§2.3).

### 2.2 The steady-state unblock tail (the "~150 ms" of 2026-12-04 / 12-11)

- **Only unblocks have it.** Of 1,800 steady-state blocks, none took more than 1.3 ms. Of 1,999 steady-state unblocks, 8 took more than 5 ms: 84, 44, 7, 15, 8, 11, 69 and 30 ms, in 4 of 6 runs.
- **No ~150 ms tail this time.** Not seen today.
- **Cause still not identified.** The asymmetry is new information: withdrawals only.
- **No per-thread CPU** was recorded for these runs (see §4), so it cannot be tied to a thread.

### 2.3 IPv6 run 3, re-dump 3: 18.6 s (collision race and idle-hold damping)

The harness disables and re-enables the BIRD receiver for each re-dump. On the third re-enable, ironbgpd's IdleHoldTimer fired just as BIRD dialled, so both connections opened at once. ironbgpd's ID is lower. The per-connection timeline was reconstructed from the capture.

- **What ironbgpd did, correctly.** It received BIRD's OPEN on BIRD's connection while its own connection was in OpenConfirm. Following RFC 4271 §6.8 step 2, it sent Cease/7 on its own connection and kept BIRD's.
- **What BIRD did, also correctly.** BIRD had already processed ironbgpd's KEEPALIVE on ironbgpd's connection, which put that connection in Established. So it closed its own connection with Cease/7, per §6.8: "a connection collision with an existing BGP connection that is in the Established state causes closing of the newly created connection."
- **Result.** Both connections closed. Neither side deviated; the RFC allows this race, and it costs one retry.
- **Why the retry took 8 s.** ironbgpd's IdleHoldTime damping doubles after every session shorter than 60 s. The harness bounces the receiver every ~25 s, so the holds in this run were 1, 2, 4, 8 and 16 s. In Idle, ironbgpd refuses inbound connections (RFC 4271 §8.2.2).
- **Effect.** The 16 changes started in that window reached the wire after ~18.5 s.
- **Not counted in the medians.** The IPv6 mid-dump rows use runs 1–2.
- **Not flagged by the harness**, because its BIRD poll never saw the 18 ms Established (#608).

## 3. Soak (not pilot-shaped, no store)

`soak --mode long --duration-secs 900 --seed 1215` is the existing churn soak.

- **Topology:** 2 sources, 2 observers, a slow peer, a faulty peer, an RTR cache.
- **No store, not the pilot's shape**, and not evidence for #286. Kept here as a drift check only.

**Verdict: FAIL.** All 25 required checks passed. One required #281 hook, `batch-larger-than-update-channel`, failed on its own precondition: every observer received all 1,000 routes, but no daemon queue was ever full, so the batch never exceeded the queue.

Re-run 3 times alone (`soak --reproduce tools/ironbgp-loadtest/fixtures/batch-larger-than-update-channel.toml`), the hook passed each time. The queues were full only 2, 15 and 2 times, so the precondition is marginal and depends on how fast the observers read. The cause is not confirmed (#609). Under the stop rule, **the 1-hour soak was not run.**

Drift figures from the 900-s run, which took 1,461 s and 61 cycles with the end-of-run hooks:

- **Settled RSS per cycle:** median 49 MiB over the first third of cycles, 51 MiB over the last third; peak 79 MiB. Flat.
- **Descriptors / threads:** 27 → 28 / 28 → 22, comparing first- and last-quarter medians. The last quarter includes the restart.
- **CPU:** average 0.023 cores over the first daemon's life (26.3 user + 7.2 sys s in 1,455 s). In the last quarter, mostly the 480 s send-hold stall with little churn, 0.003 cores.
- **Latency:** announce p99 2.06 s and withdraw p99 208 ms; these include MRAI. There is no per-quarter split in the evidence.
- **Daemon log:** 420 WARNs and 1 ERROR. All are workload-induced: malformed messages, resets, treat-as-withdraw, and the expected Send Hold Timer close of the stalled peer.
- **Final table:** every observer's final table equalled the desired set (`downstream-*` checks 4,472 / 4,472).

## 4. Method gaps

- **No per-thread CPU for the capacity runs.** The sampler matched processes named `ironbgpd`, but the capacity binary was a copy named `ironbgpd-3f4d347`. Linux truncates process names to 15 characters (`ironbgpd-3f4d34`), so nothing matched and no pidstat ran. CPU figures there are the harness's own CPU-seconds. Steps 1 and 3 have full pidstat samples.
- **The urgent test's sample counts scale with load time** (2026-12-14 §2(b)): per-run p99s rest on few samples.
- **Not covered:** the pilot disk; a real router; more than one receiver; a pilot-shaped soak.

## Raw data

Per-run logs, quiet-check records, pidstat and /proc samples, captures and the daemon and BIRD logs are kept locally, not committed.
