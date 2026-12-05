# Synthetic stress test and allocator

Moved here from the root README. These are the older synthetic `stress` harness's
figures: routes injected through each daemon's API with no BGP session to a receiver.
For origination with receivers, see [Performance and comparisons](index.md).

## Head-to-head vs GoBGP — synthetic stress test

Apple M2 Max, release profile.

`just stress` runs both daemons (debug profile) on the same host with identical workloads.
`just stress-release` runs both daemons (optimized profile) on the same host with identical workloads — use this for numbers worth recording.

Routes are injected through each daemon's gRPC API, not over a BGP session, and
every route carries the same attributes. The results say nothing about wire-level
convergence.

**Time to add routes** (lower is better, `just stress-release`):

Each step adds only the routes needed to reach the next table size, so compare
times against the number of routes added, not the table size.

| Table size afterwards | Routes added | pathvectord | GoBGP | Ratio |
|---|---|---|---|---|
| 10k  | 10k  | 0.03 s | 0.05 s | **1.7× faster** |
| 100k | 90k  | 0.16 s | 0.36 s | **2.3× faster** |
| 250k | 150k | 0.27 s | 0.59 s | **2.2× faster** |
| 500k | 250k | 0.46 s | 0.93 s | **2.0× faster** |
| 750k | 250k | 0.42 s | 0.90 s | **2.1× faster** |
| 900k | 150k | 0.27 s | 0.54 s | **2.0× faster** |

**Peak RSS** (lower is better, `just stress-release`):

RSS (resident set size) is the physical RAM the process actually occupies at a given moment.

| Table size | pathvectord | GoBGP | Ratio |
|---|---|---|---|
| 10k  | 15.6 MB  | 51.1 MB  | **3.3× less** |
| 100k | 48.8 MB  | 122.0 MB | **2.5× less** |
| 250k | 144.5 MB | 252.9 MB | **1.7× less** |
| 500k | 279.1 MB | 468.7 MB | **1.7× less** |
| 750k | 313.5 MB | 691.0 MB | **2.2× less** |
| 900k | 334.2 MB | 823.6 MB | **2.5× less** |

Per-route cost at 900k: 0.37 KB (pathvectord) vs 0.91 KB (GoBGP). Because every
synthetic route has identical attributes, this is a best case for attribute
interning; a real table will cost more per route.

The numbers above are from `just stress-release`. To reproduce:

```bash
just stress          # debug build — fast to compile, slower numbers
just stress-release  # optimized build — numbers worth recording
```

## Allocator

`pathvectord` and all criterion bench binaries use [jemalloc](https://github.com/jemalloc/jemalloc)
as the global allocator via [`tikv-jemallocator`](https://crates.io/crates/tikv-jemallocator).

BGP control-plane work is allocation-heavy: every route update clones AS paths, community
vectors, and NLRI structs. jemalloc's thread-local magazine caches and aggressive
memory-return behavior reduce fragmentation compared to the system allocator (glibc malloc
on Linux, libmalloc on macOS), which matters for a long-running daemon processing millions
of route events.

Measured improvement vs system allocator on M2 Max (criterion, release profile):

| Benchmark | System alloc | jemalloc | Delta |
|---|---|---|---|
| `loc_rib_insert/10k` | 610 ns | 459 ns | −25% |
| `loc_rib_insert/100k` | 615 ns | 465 ns | −24% |
| `loc_rib_insert/500k` | 1.94 µs | 1.56 µs | −20% |
| `outbound_pipeline/minimal/1` | 274 ns | 174 ns | −37% |
| `outbound_pipeline/dense/1` | 441 ns | 258 ns | −41% |
| `outbound_pipeline/minimal/10` | 1.35 µs | 917 ns | −32% |
| `outbound_pipeline/dense/10` | 2.61 µs | 1.31 µs | −50% |
| `outbound_pipeline/minimal/50` | 6.70 µs | 4.62 µs | −31% |
| `outbound_pipeline/dense/50` | 13.12 µs | 6.17 µs | −53% |
| `select_best/2` | 158 ns | 97 ns | −39% |
| `select_best/10` | 505 ns | 359 ns | −29% |
| `select_best/100` | 2.66 µs | 2.42 µs | −9% |

The outbound pipeline benefits most because each peer advertisement clones the full
attribute set — more allocations per iteration means more leverage from a faster allocator.
`select_best/100` is the floor case: at 100 candidates the comparison work dominates
and allocator choice matters less.
