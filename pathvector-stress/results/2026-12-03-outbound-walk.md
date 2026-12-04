# 2026-12-03: #281 part 3 (paced table walk) against #379, at 220k, 1M and 3M routes

An A/B comparison for [#281](https://github.com/dbrucknr/pathvector/issues/281)
part 3. Both builds ran in the same session on the same host, with the same
harness binary.

- **A** is #379's head `73a3094`, the one-pass mark of the whole table under
  the state lock. Its daemon source is identical to `main` at `8dce251`, where
  #379 merged.
- **B** is part 3 at `12ddd3c`, the paced walk with bounded holds.

The rows are also in [`capacity.csv`](capacity.csv), with `date` 2026-12-03
and scenarios `WA` and `WB`.

## Run context

| | |
|---|---|
| Harness | `capacity` from this PR (`12ddd3c`; source unchanged at `8583ed1`, which the harness printed) |
| Builds | release profile; A built from `73a3094`, B from `12ddd3c`. B's binary was copied aside before the matrix, so no rebuild could change it mid-run |
| CPU | 13th Gen Intel Core i9-13900K, 32 threads; governor `performance`, EPP `performance` |
| RAM, kernel, OS, Docker | 125.6 GiB; Linux 7.2.15; Pop!_OS 24.04 LTS; Docker 29.10.1 |
| Receivers | 1 × BIRD 3.4.1 (`h2h-bird:3.4.1`), Extended Messages off, so 4,096-octet messages |
| Other load | The host is shared with other benchmark and test jobs. Every run held a shared benchmark lock (`flock -o`), so no two capacity runs overlapped. A run started only once the 1-minute load average was below 4. Each run's load average was recorded at start and end, along with whether any `cargo-nextest` or `rustc` was running. The load averages are in the tables below; no compiler or test runner was running during any counted run |

**Order.** A and B were interleaved at each scale: A B, B A, A B, three runs each.

**Discarded.** Two 220k runs were discarded and rerun. Another job removed a
receiver container during one of them ("BIRD CLI: Connection reset by peer"),
and the other started within that job's window. An earlier, partial pass was
also discarded: it was made before the fix that marks changes ahead of the
walk's cursor (see [What the comparison found](#what-the-comparison-found)).

## Command (per build, scale and run)

```
flock -o <bench lock> ./target/release/capacity --daemons pathvectord --scales <N> \
  --receivers 1 --runs 1 --phases advertise,change-during-dump,reset,burst,replay \
  --bursts 100000 --burst-reps 2 --burst-scales <N> --replay-scales <N> \
  --pathvectord-bin <A or B binary> --work-dir <dir>
```

The harness defaults also apply:

- `change-during-dump`: 3 dumps per run, a change every 20 ms, at most 16 in
  flight, 10 control changes after each dump.
- Workload: one attribute set, `/32`s with every 32nd a `/24`; change
  prefixes are `/32`s from 100.64.0.0/10.

## Results

Each cell is the median [min–max] (n = runs). The last column says whether
A's and B's ranges overlap; where they do, the comparison is inconclusive.

Lock figures are bucket upper bounds of the daemon's
`pathvectord_state_lock_{hold,wait}_seconds` histograms, over the phase's
window, across every lock kind:

- "advertise max hold": the longest hold during the initial dump;
- "change max hold": the longest hold over the change-during-dump phase's
  three re-dumps, for any kind;
- "change max gRPC wait": the longest wait of any `grpc_*` call.

"Mid" rows are changes made while the dump was under way:

- "mid API": the `OriginateRoute` or `WithdrawOriginatedRoute` call, start to
  response;
- "mid visible": call start to the first BIRD reading that shows the change.
  Its resolution (BIRD's CLI answering slowly while it imports) is in the CSV
  (`chg_vis_resolution_max_ms`): tens of ms at 220k, a few hundred ms at 3M.


#### 220,000 routes

| metric | A: #379 median [min–max] | B: part 3 median [min–max] | ranges overlap? |
|---|---|---|---|
| dump s | 0.4019 [0.2004–0.4023] (n=3) | 0.2014 [0.2013–0.4025] (n=3) | overlap |
| re-dump s (dump1) | 0.2508 [0.242–0.2573] (n=3) | 0.2175 [0.2145–0.2371] (n=3) | no |
| mid-dump changes | 36 [36–36] (n=3) | 60 [59–63] (n=3) | no |
| mid API p50 ms | 122.9 [118.8–124.9] (n=3) | 3.5 [3.4–3.6] (n=3) | no |
| mid API p99 ms | 249.2 [245.4–251] (n=3) | 60.3 [59.9–65.5] (n=3) | no |
| mid API max ms | 249.2 [245.4–251] (n=3) | 60.3 [59.9–65.5] (n=3) | no |
| mid visible p50 ms | 293.3 [281.1–297.1] (n=3) | 25.8 [23.5–31.9] (n=3) | no |
| mid visible p99 ms | 438.4 [422.2–445.1] (n=3) | 97.7 [95.3–104.5] (n=3) | no |
| mid visible max ms | 438.4 [422.2–445.1] (n=3) | 97.7 [95.3–104.5] (n=3) | no |
| advertise max hold s (bucket) | 0.25 [0.25–0.25] (n=3) | 0.003 [0.003–0.003] (n=3) | no |
| change max hold s (bucket) | 0.25 [0.25–0.25] (n=3) | 0.004 [0.003–0.004] (n=3) | no |
| change max pump hold s | 0.01 [0.0001–0.01] (n=3) | 0.003 [0.003–0.004] (n=3) | overlap |
| change max gRPC wait s | 0.25 [0.025–0.25] (n=3) | 0.0075 [0.005–0.0075] (n=3) | no |
| change hold p99 s | 0.25 [0.25–0.25] (n=3) | 0.003 [0.003–0.003] (n=3) | no |
| reset s | 0.4024 [0.4016–0.4028] (n=3) | 0.2012 [0.2008–0.2016] (n=3) | no |
| burst 100k announce s (rep1) | 0.3368 [0.3238–0.3548] (n=3) | 0.3516 [0.3445–0.3518] (n=3) | overlap |
| burst 100k withdraw s (rep1) | 0.1313 [0.1215–0.1469] (n=3) | 0.1407 [0.1249–0.1432] (n=3) | overlap |
| replay s | 0.8692 [0.698–0.878] (n=3) | 0.6816 [0.6583–0.6847] (n=3) | no |
| peak RSS MiB | 226.2 [223.4–227.3] (n=3) | 202.7 [202.5–203] (n=3) | no |
| RSS after dump MiB | 220.7 [220.1–223.5] (n=3) | 202.9 [202.6–203.2] (n=3) | no |
| load start | 1.14 [0.66–1.61] (n=3) | 1.4 [0.6–1.51] (n=3) | overlap |
| load end | 1.02 [0.68–1.21] (n=3) | 1.05 [0.64–1.1] (n=3) | overlap |
| other cargo/rustc running | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |
| exit | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |

#### 1,000,000 routes

| metric | A: #379 median [min–max] | B: part 3 median [min–max] | ranges overlap? |
|---|---|---|---|
| dump s | 1.813 [1.81–2.013] (n=3) | 1.206 [1.206–1.207] (n=3) | no |
| re-dump s (dump1) | 2.185 [2.151–2.234] (n=3) | 1.502 [1.482–1.523] (n=3) | no |
| mid-dump changes | 57 [56–58] (n=3) | 281 [275–292] (n=3) | no |
| mid API p50 ms | 1432 [1429–1528] (n=3) | 4 [3.8–4] (n=3) | no |
| mid API p99 ms | 1799 [1790–1819] (n=3) | 60.4 [50.8–65.2] (n=3) | no |
| mid API max ms | 1799 [1790–1819] (n=3) | 71 [70.4–77.5] (n=3) | no |
| mid visible p50 ms | 2831 [2693–3067] (n=3) | 75 [64.6–92.6] (n=3) | no |
| mid visible p99 ms | 3708 [3632–3785] (n=3) | 1084 [885.3–1098] (n=3) | no |
| mid visible max ms | 3708 [3632–3785] (n=3) | 1209 [969.9–1234] (n=3) | no |
| advertise max hold s (bucket) | 2.5 [2.5–2.5] (n=3) | 0.004 [0.003–0.004] (n=3) | no |
| change max hold s (bucket) | 2.5 [2.5–2.5] (n=3) | 0.01 [0.004–0.025] (n=3) | no |
| change max pump hold s | 0.1 [0.1–0.1] (n=3) | 0.01 [0.004–0.025] (n=3) | no |
| change max gRPC wait s | 1 [1–1] (n=3) | 0.01 [0.01–0.015] (n=3) | no |
| change hold p99 s | 2.5 [2.5–2.5] (n=3) | 0.003 [0.003–0.004] (n=3) | no |
| reset s | 2.011 [2.01–2.012] (n=3) | 1.207 [1.206–1.208] (n=3) | no |
| burst 100k announce s (rep1) | 0.3442 [0.3377–0.3485] (n=3) | 0.325 [0.3172–0.3407] (n=3) | overlap |
| burst 100k withdraw s (rep1) | 0.3052 [0.154–0.3057] (n=3) | 0.1106 [0.11–0.1522] (n=3) | no |
| replay s | 3.621 [3.621–3.779] (n=3) | 3.048 [3.019–3.059] (n=3) | no |
| peak RSS MiB | 1085 [1083–1085] (n=3) | 968.8 [965.8–969] (n=3) | no |
| RSS after dump MiB | 1055 [1043–1057] (n=3) | 969.8 [966–974] (n=3) | no |
| load start | 1.09 [0.92–1.09] (n=3) | 1.34 [0.94–1.97] (n=3) | overlap |
| load end | 1.18 [1.01–1.18] (n=3) | 1.3 [0.98–1.59] (n=3) | overlap |
| other cargo/rustc running | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |
| exit | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |

#### 3,000,000 routes

| metric | A: #379 median [min–max] | B: part 3 median [min–max] | ranges overlap? |
|---|---|---|---|
| dump s | 5.23 [5.23–5.635] (n=3) | 4.025 [4.022–4.026] (n=3) | no |
| re-dump s (dump1) | 12.43 [12.37–12.54] (n=3) | 8.453 [7.038–9.85] (n=3) | no |
| mid-dump changes | 190 [177–191] (n=3) | 281 [276–316] (n=3) | no |
| mid API p50 ms | 0.4 [0.4–0.5] (n=3) | 3.1 [3.1–3.5] (n=3) | no |
| mid API p99 ms | 3957 [3954–4106] (n=3) | 52.3 [46.7–58.8] (n=3) | no |
| mid API max ms | 3978 [3975–4124] (n=3) | 64.9 [60.2–70.6] (n=3) | no |
| mid visible p50 ms | 2938 [2866–2982] (n=3) | 1716 [1681–2045] (n=3) | no |
| mid visible p99 ms | 6744 [6675–7019] (n=3) | 4605 [3157–5300] (n=3) | no |
| mid visible max ms | 6748 [6681–7024] (n=3) | 4900 [3340–5314] (n=3) | no |
| advertise max hold s (bucket) | 5 [5–5] (n=3) | 0.004 [0.004–0.004] (n=3) | no |
| change max hold s (bucket) | 5 [5–5] (n=3) | 0.025 [0.01–0.025] (n=3) | no |
| change max pump hold s | 0.25 [0.25–0.5] (n=3) | 0.01 [0.01–0.025] (n=3) | no |
| change max gRPC wait s | 1 [1–5] (n=3) | 0.015 [0.0075–0.015] (n=3) | no |
| change hold p99 s | 5 [5–5] (n=3) | 0.004 [0.004–0.004] (n=3) | no |
| reset s | 5.431 [5.43–5.633] (n=3) | 4.022 [4.021–4.024] (n=3) | no |
| burst 100k announce s (rep1) | 0.3429 [0.3356–0.5212] (n=3) | 0.3077 [0.3069–0.3373] (n=3) | overlap |
| burst 100k withdraw s (rep1) | 0.3171 [0.3046–0.3349] (n=3) | 0.3256 [0.3144–0.3303] (n=3) | overlap |
| replay s | 10.45 [10.07–10.46] (n=3) | 9.252 [9.201–9.259] (n=3) | no |
| peak RSS MiB | 2753 [2750–2766] (n=3) | 2605 [2605–2605] (n=3) | no |
| RSS after dump MiB | 2744 [2737–2747] (n=3) | 2601 [2601–2604] (n=3) | no |
| load start | 0.57 [0.49–1.64] (n=3) | 0.85 [0.2–1.19] (n=3) | overlap |
| load end | 1.57 [1.54–1.85] (n=3) | 1.35 [1.29–1.69] (n=3) | overlap |
| other cargo/rustc running | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |
| exit | 0 [0–0] (n=3) | 0 [0–0] (n=3) | overlap |


## What the comparison found

**Lock holds.** B's longest hold during a dump is ≤ 3–4 ms at every scale.
A's is ≤ 0.25 s at 220k, ≤ 2.5 s at 1M and ≤ 5 s at 3M: one pass over the
table. A gRPC call made during a dump waited ≤ 7.5–15 ms on B, against up to
1–5 s on A. None of the ranges overlap.

**Changes during a dump.**

- *API latency.* On B the call returned in 3–4 ms (p50) and ≤ 78 ms (max) at
  every scale. On A it was 0.12 s p50 at 220k, 1.4 s at 1M, and up to 4.1 s
  at 3M. At 3M, A's p50 is lower (0.4 ms) because most of its mid-dump calls
  came after the one-pass mark had released the lock, while the dump was
  still draining; its p99 shows the calls caught behind the mark.
- *Visibility at the receiver.* B, p50: 26 ms at 220k, 75 ms at 1M, 1.7 s at
  3M. A, p50: 0.29 s, 2.8 s and 2.9 s.
- *What still bounds B at 3M.* The change goes into the same session queue
  as the walk (256 UPDATEs, about 200k prefixes at 800 per UPDATE), behind
  what TCP and BIRD have already accepted, and BIRD imports in order. The 3:1
  share bounds how many walk UPDATEs go ahead of it; the queue and socket
  depth, and BIRD's import rate, are what remain.
- *The fix this measurement prompted.* An earlier version of part 3 left a
  change ahead of the walk's cursor for the walk to send. At 1M its mid-dump
  visibility was 2.6 s p50, worse than A's 2.0 s in the same pass: a block
  waited for the walk to reach its prefix. Every change is now sent as a later
  change, and the walk skips what changes have already sent. That pass was
  discarded.

**Dump, reset and replay times.** B is faster at 1M and 3M:

| | A | B |
|---|---|---|
| Dump, 3M | 5.2 s | 4.0 s |
| Reset, 3M | 5.4 s | 4.0 s |
| Replay, 3M | 10.5 s | 9.3 s |

The re-dump during changes takes 12.4 s on A and 8.5 s on B. None of the
ranges overlap. At 220k the dump ranges overlap; the harness reads
receivers every 200 ms, so the dump times are multiples of it.

**Bursts.** The 100k announce and withdraw times overlap at every scale
except the 1M withdraw. Bursts are not table walks, so no difference was
expected.

**Memory.** B's RSS after the dump is lower: 18 MiB at 220k, 85 MiB at 1M
and 143 MiB at 3M. This is #379's whole-table dirty set, gone (the memory
profile's model is 61 B per route per peer, 176 MiB at 3M). B adds the
Loc-RIB's sorted prefix index, shared by all sessions, which shows in
`rss_originated_mib`: +47 MiB at 3M.

**No dump-time outliers in 36 runs.** The memory profile had found an
occasional 10× slower 3M reset or dump on #379's code. Neither build showed
one here: A's 3M resets took 5.43–5.63 s, B's 4.02–4.02 s. Three more 3M runs
of A under `perf` did not reproduce it either. In B the walk's pending set is
bounded by a hold's worth (a test asserts it), so a window search cannot scan
the table, whatever the cause was.

## What missed its bound

- At 1M and 3M, B's change-during-dump window had rare holds in the ≤ 10 ms
  and ≤ 25 ms buckets, against `HOLD_TIME` = 2 ms. There were one or two per
  run, out of about 5,750 pump holds (p99 ≤ 4 ms), and one `grpc_originate`
  of ≤ 25 ms. The cause is not identified. The candidates are allocator
  purging or first-touch page faults in the 3M-entry Adj-RIB-Out reserved at
  walk start. The 200k-route unit test's release-build maximum was 2.05 ms.
- Mid-dump visibility at 3M is still 1.7 s p50 (above).

## Limits

- One receiver, one attribute set, loopback.
- Peer teardown is not in either window: the change phase's window starts
  once every session is down. Dropping a 3M-route Adj-RIB-Out under the lock
  is not walked by part 3.
- Lock figures are histogram bucket bounds, not exact maxima.

