# Benchmarks and harnesses

Measure on a release build, with nothing else running on the machine, and
record the context (commit, CPU, governor, kernel, image tags, exact command)
with every number; see
[Context every run must record](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/results/README.md#context-every-run-must-record).
Where results are kept is on the [Performance and comparisons](../performance/index.md) page.

Several harnesses take an MRT RIB dump. Fetch one with:

```sh
curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz
```

`latest-bview.gz` changes every 8 hours; for a figure you will compare later,
download a dated file instead ([Reproducing](../performance/inbound.md#reproducing)
names the one the inbound figures used).

## Micro-benchmarks (criterion)

| Command | What it does |
|---|---|
| `cargo bench -p ironbgp-rib` | Every RIB benchmark: `select_best`, `loc_rib_insert`, `loc_rib_insert_steady`, `outbound_pipeline`, `peer_win_count`, `prefix_keyed_ops` |
| `cargo bench -p ironbgp-rib --bench select_best` | One of them |
| `cargo bench -p ironbgp-session --bench codec` | The message codec |
| `cargo bench -p ironbgp-rib --bench select_best --no-run` | Compile only |

Criterion keeps the previous run under `target/criterion/` and reports the
change against it, so run the baseline first on the same machine.

## Does a change alter behaviour? (`equivalence`)

For refactors and performance work that should change nothing observable.

| Command | What it does |
|---|---|
| `just equivalence ./latest-bview.gz` | Builds `main` in a temporary worktree and this tree, replays the same multi-peer workload into both, and requires identical Loc-RIB and peer counters after every phase |
| `just equivalence ./latest-bview.gz HEAD~1 --limit 300 --observer` | Against another ref, also comparing what a peer is sent |

Details: [tools/ironbgp-loadtest/README.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md#equivalence-does-a-change-alter-behaviour).

## Origination capacity (`capacity`)

ironbgpd (and GoBGP) originate N prefixes through their APIs and advertise
them over eBGP to one or two BIRD receivers; every verdict is read from the
receivers' own tables. Linux and Docker only; it needs the images that
`just headtohead-images` builds. Results go to `target/capacity/results.md`.

| Command | What it does |
|---|---|
| `just headtohead-images` | Builds `h2h-bird:3.4.1`, `h2h-gobgp:4.12.0`, `h2h-openbgpd:9.3`, `h2h-rustybgp:0.2.0`, `h2h-holo:0.9.0` and `h2h-exabgp:5.0.15` and pulls FRR. Once, before `capacity` or either `headtohead` |
| `just capacity --scales 3000000 --receivers 1 --extended-messages` | 3M routes, one receiver offering RFC 8654 Extended Messages |
| `just capacity --scales 1000000,3000000 --runs 2` | Both daemons, two scales, two runs each (default phases: advertise, reset, burst, replay) |
| `just capacity --receivers 1 --extended-messages --daemons ironbgpd` | ironbgpd only |
| `just capacity --family ipv6 --daemons ironbgpd` | IPv6 routes in `MP_REACH_NLRI` over the same IPv4 sessions (ironbgpd only) |
| `just capacity --daemons ironbgpd --phases advertise,change-during-dump` | Block/unblock latency while a receiver takes a fresh table dump |
| `./target/release/capacity --help` | Every option (after one `just capacity` or `cargo build --release -p ironbgp-stress`) |

Phases, verdict rules and negative controls:
[tools/ironbgp-stress/README.md, capacity](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/README.md#capacity-origination-capacity-with-receiving-peers).

## Ceiling and bursts (`limits`)

Where ironbgpd gives out as the table grows, and whether bursts of changes
leave the right routes behind, against a lightweight receiver built into the
harness. Linux only, no Docker. Results go to `target/limits/results.md`.

| Command | What it does |
|---|---|
| `just limits climb` | 2.9M, 4M, 6M, 8M and 10M IPv4 routes, stopping at the first size that fails other than by late urgent blocks |
| `just limits climb --beyond 2000000` | The same, then on in steps of 2M until something gives |
| `just limits climb --family ipv6` | The IPv6 climb |
| `just limits exhaust --memory-cap-mib 2048` | No route limit, and 2 GiB for the daemon alone (a systemd user scope): what happens when it runs out |
| `just limits bursts` | Bursts of 1k to 1M changes on 2.9M routes, with the receiver reading normally, slowly, or not at all |
| `just limits bursts --readers pause-past-send-hold` | The receiver stops reading for longer than the Send Hold Time (RFC 9687): about 11 minutes |
| `just limits controls` | Breaks each thing the checks look for, and confirms that the right check fails |

The checks, and what they can't show:
[tools/ironbgp-stress/README.md, limits](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/README.md#limits-the-ceiling-and-bursts).

## Against other open-source daemons (`headtohead`)

| Command | What it does |
|---|---|
| `just headtohead ./latest-bview.gz` | Builds the images, then the same full-table workload against ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, RustyBGP and Holo (defaults: 1, 4 and 8 peers, 3 runs) |
| `just headtohead ./latest-bview.gz --peers 1 --runs 1` | A quick single run |
| `just headtohead ./latest-bview.gz --peers 1 --runs 1 --routes-per-peer 20000 --cooldown-secs 0` | A check that every daemon runs, with a small table; not a measurement |
| `just headtohead ./latest-bview.gz --daemons frr --frr-input-queue-limit 1000000` | FRR alone with a larger input queue |
| `just headtohead-outbound --routes 1000000` | The other direction: ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP each send N originated routes to one BIRD receiver; time to End-of-RIB and to the last route, memory, CPU |
| `just headtohead-outbound --routes 20000 --runs 1 --cooldown-secs 0` | A check that every sender runs; not a measurement |

Method and results: [tools/ironbgp-loadtest/HEADTOHEAD.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/HEADTOHEAD.md).

## Inbound full table (`mrt`, `loadtest`)

| Command | What it does |
|---|---|
| `just mrt ./latest-bview.gz` | Starts ironbgpd on port 1179, replays the dump as one peer, prints time to End-of-RIB processed, accepted vs expected-rejected counts and daemon memory |
| `just mrt ./latest-bview.gz 5` | Five runs on fresh daemons, then median, minimum and maximum |
| `just loadtest ./latest-bview.gz --limit 20000 --scenarios converge,teardown` | Several full-table loaders plus a control peer with a short hold timer: lock holds, keepalive spacing, gRPC latency |
| `just loadtest ./latest-bview.gz --loaders 8 --scenarios converge --probe-interval-ms 0` | Eight loaders, no gRPC probe |

`loadtest` needs source addresses `127.0.0.2` and up. Linux has them; on macOS
see [tools/ironbgp-loadtest/README.md, Running](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md#running).

## Churn and soak (`soak`)

A seeded synthetic multi-peer workload judged by what the peers receive.
Run it unprivileged.

| Command | What it does |
|---|---|
| `just soak` | Smoke preset, about 12 minutes |
| `just soak --mode long --duration-secs 3600` | Bounded long run |
| `./target/release/soak --list-hooks` | Behaviours not yet required to work |
| `./target/release/soak --require 164` | Also require the hooks waiting on an issue |
| `./target/release/soak --reproduce tools/ironbgp-loadtest/fixtures/<fixture>.toml` | Rerun exactly a recorded failing workload |

No CI workflow runs it. The 24-hour origination soak against a router is
`just lab-soak` ([lab/soak](https://github.com/dbrucknr/ironbgp/blob/main/lab/soak/README.md)).

## Older synthetic harness (`stress`)

| Command | What it does |
|---|---|
| `just stress` | Debug builds; originates 10k to 900k routes through the API, then withdrawal and churn, then the same against `gobgpd` (must be installed) |
| `just stress-release` | The same with release builds |

Its README marks its figures as historical; `capacity` supersedes it for
origination.

## Profiling

| Command | What it does |
|---|---|
| `cargo build --profile profiling -p ironbgpd` | Release code with line tables for `samply`/`perf` |
| `cargo build --release -p ironbgpd --features dhat-heap` | Heap profile written to `dhat-heap.json` once the daemon has stopped (SIGINT/SIGTERM) |
