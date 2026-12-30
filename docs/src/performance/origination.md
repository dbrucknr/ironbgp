# Where the time goes: originating and sending 2.9M routes

Measured 2026-12-24, `main` at `c3c9b260`, on a quiet machine with the CPU at its
`performance` setting. A controller originates 2,900,000 IPv4 routes over gRPC,
10,000 a call; then one eBGP peer (BIRD 3.4.1, over loopback) connects and is
sent all of them. No kernel installation.

**In short.** The routes are in after about 2.6 s and at the peer 2.4 s after it
connects. ironbgpd's own work on one core sets both times, not the peer. Two table
look-ups made while sending are the largest single costs.

| Median of 3 runs | |
|---|---|
| Send, from the session's establishment to every route at the peer | 2.38 s (2.25–2.39) |
| CPU while sending, user and system | 1.98 s |
| Peak memory | 428 MiB |

## By stage

One run, sampled with `perf` in user space only (kernel time is not in it), 4,440
samples at 997 a second. The harness then lists every route back to check them;
that took 1.9 s of CPU and 2.7 s, and is left out here.

| Stage | Share of CPU |
|---|---|
| **Load** | |
| gRPC transport and decoding | 8.1 % |
| Parsing and validation | 8.0 % |
| Loc-RIB insert: next-hop resolution, best path | 28.9 % |
| The rest of `originate_routes` | 8.4 % |
| **Send** | |
| Export decision, route by route | 22.5 % |
| The peer's queue and building UPDATEs | 12.5 % |
| Walking the table and marking what is owed | 10.4 % |
| The session's task: encoding and writing | 0.4 % |
| Everything else | 0.9 % |

## CPU-bound or peer-bound

**CPU-bound, on one core at a time.**

- **Loading:** the daemon used about 88 % of one core throughout. The calls come
  one after another, so the rest is the client preparing the next one.
- **Sending:** the event loop used 2.0 s of CPU over the 2.4 s, about 85 % of one
  core. In most quarter-seconds it was close to fully busy; in two it was at about 55 %,
  which is where the peer or the socket could have held it back.

A slower peer changes this: a router that takes routes in at its own pace, or
installs them in hardware, may well be the limit.

## The largest costs

No change is planned: at these times nothing here is a bottleneck. They are recorded
for when one is. The gains are upper bounds from the profile, not measurements.

1. **Loc-RIB insert, 28.9 %.** Spread over many small parts, the largest 6.9 %. No
   single change stands out.
2. **Finding a route's candidates while sending, 15.7 %.** The walk goes through the
   prefixes in order, then looks each one up in a hash map, in effect at random in
   memory. Fetching the next few entries ahead of time could hide part of the wait.
3. **Finding the peer's entry in its Adj-RIB-Out, 10.5 %.** The same prefix is
   looked up separately to ask whether the peer holds it and whether it is owed.
   One look-up could answer both.

## Reproducing

```bash
RUSTFLAGS="-C force-frame-pointers=yes" \
    cargo build --profile profiling -p ironbgpd -p ironbgp-loadtest
B=target/profiling
$B/headtohead --mode outbound --routes 2900000 --runs 1 \
    --daemons ironbgpd --ironbgpd-bin $B/ironbgpd &
# As soon as the daemon runs:
perf record -F 997 --call-graph fp --user-callchains -e cycles:u \
    -p "$(pgrep -f 'profiling/ironbgpd')" -o origination.perf
perf report -i origination.perf --no-children
```

`--user-callchains` lets `perf` record call stacks without extra privileges
(`perf_event_paranoid = 2`). A sample belongs to the innermost stage in its stack.
Samples under `list_originated_routes` are the harness's check.

The origination of 3M routes, with changes made meanwhile, is measured on the
[performance page](index.md#measured).
