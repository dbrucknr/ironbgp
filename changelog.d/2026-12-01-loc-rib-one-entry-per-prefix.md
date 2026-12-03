## 2026-12-01 (pathvector-rib: Loc-RIB keeps one table entry per prefix)

The Loc-RIB kept two hash tables: every candidate route keyed by
`(prefix, peer)` (112 bytes a slot), and a peer index from prefix to the
peers with a candidate (88 bytes a slot). With k full-table peers the first
held about k × 1.1M entries; when it doubled under the event loop's write
lock it rehashed over a gigabyte at eight peers, the cause of the lock holds
of up to 1 s that remained after the event-batch bound (PR-1). Best-path
selection also paid a hash lookup per candidate.

The two are now one table, prefix → that prefix's candidates as an exactly
sized list. Its size follows the prefix count, not prefixes × peers, at
32 bytes a slot, and a prefix's candidates are contiguous. Behaviour is
unchanged; the Loc-RIB tests and the property tests (including
`prop_loc_rib_best_matches_select_best`) pass as before.

`loadtest --scenarios converge` (i9-13900K):

| Loaders | Converge | Peak RSS | Longest write-lock hold |
|---|---|---|---|
| 1 | 2.08 → 1.76 s | 1.24 → 0.92 GB | ≤ 100 ms |
| 2 | 4.70 → 4.16 s | 2.1 → 1.8 GB | ≤ 250 → ≤ 100 ms |
| 4 | 10.9 → 8.10 s | 3.9 → 3.3 GB | ≤ 500 → ≤ 100 ms |
| 8 | 29.7 → 21.8 s | 7.6 → 6.5 GB | ≤ 1 s → ≤ 100 ms |
