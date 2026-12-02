## 2026-12-01 (pathvectord: bound how long one event batch holds the write lock — PR-1)

The event loop takes the state write lock for one session event, then keeps
draining queued events into the same batch until the channel is empty. With
one busy peer the channel empties often. With two or more sending full tables
it never does: the first multi-peer `loadtest --scenarios converge` runs held
the lock in one batch for the whole load, 5.6 s with two loaders and more than
30 s with eight, and every gRPC read waited behind it. The control peer's
keepalives survived only because session tasks run their own timers (#102).

A batch now stops coalescing once it has held the lock for 10 ms
(`MAX_BATCH_HOLD`), flushes, and releases it. Events left over stay queued in
order, so each peer's UPDATEs are still applied in sequence; nothing about
RFC 4271 §9 processing changes. Measured on the same harness (i9-13900K):

| Loaders | Converge time | Peak RSS | Longest hold |
|---|---|---|---|
| 2 | 5.59 s → 4.99 s | 2.6 → 2.1 GB | 5.6 s → ≤ 250 ms |
| 4 | 15.7 s → 13.6 s | 5.7 → 3.9 GB | > 10 s → ≤ 500 ms |
| 8 | 46.1 s → 41.2 s | 14.5 → 7.7 GB | > 30 s → ≤ 1 s |

Memory fell because outbound decisions no longer pile up for the length of
one giant batch. Holds of up to 1 s remain at eight loaders, from something
inside a single batch; that is still open under PR-1.

Test: `batch_stops_coalescing_at_its_hold_bound` runs one real batch with a
spent bound (nothing coalesced, all three queued UPDATEs left) and a generous
one (all coalesced).
