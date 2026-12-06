# pathvector-mrt

MRT `TABLE_DUMP_V2` replayer for benchmarking and validating pathvectord against a
real-world internet routing table.

---

## What is an MRT file?

MRT (Multi-threaded Routing Toolkit) is a binary format for recording BGP routing table
snapshots and update streams. `TABLE_DUMP_V2` is the variant used by route collectors
like [RIPE NCC RIS](https://www.ripe.net/analyse/internet-measurements/routing-information-service-ris/)
and [RouteViews](https://www.routeviews.org/) to publish daily snapshots of what they see
from hundreds of BGP peers.

A full-table snapshot (`bview` file) contains the best route for every IPv4 and IPv6
prefix currently in the internet routing table — roughly **900,000–1,100,000 prefixes**
depending on the date.

---

## What does pathvector-mrt do?

It reads an MRT snapshot, converts each IPv4 unicast entry into a BGP UPDATE message,
sends those messages to a live `pathvectord` over a real BGP TCP session, and finishes
with an End-of-RIB marker. Then it asks `pathvectord`, over gRPC, whether it has
processed that marker.

RFC 4724 §2 recommends sending End-of-RIB after the initial update even without Graceful
Restart. One peer's UPDATEs are applied in order, and `GetPeer` reads under the daemon's
state lock, so once the daemon reports the marker received, every route before it has
been applied. That makes the completion time exact to within the poll interval
(`--poll-ms`, default 10 ms). It needs no quiet window, and it does not stream the table
back: an earlier version counted a full `watch_routes` snapshot on every poll. Each
snapshot took about 2 s at full-table size, and holding it made the daemon deep-copy its
Loc-RIB on the next write.

It also predicts which routes a conforming receiver must keep out of its Loc-RIB (AS_SET,
AS 0, AS loops, malformed attributes, BLACKHOLE without an agreement, and so on — see
`src/expect.rs`, where each rule cites its RFC clause) and checks the daemon's count
against that prediction.

The MRT fixture sets `fib_install = false`: the benchmark measures RIB processing, not
kernel writes.

---

## Quick start

```bash
# Download a RIPE RIS full-table dump (~90 MB gzip)
curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz

# Build, start pathvectord, run the replayer
just mrt ./latest-bview.gz

# Five runs, each against a fresh daemon, then median / min / max
just mrt ./latest-bview.gz 5
```

Or manually:

```bash
# 1. Start pathvectord with the MRT config
pathvectord tools/pathvector-e2e/fixtures/mrt-pathvectord.toml &

# 2. Run the replayer
cargo run -p pathvector-mrt --release -- --mrt ./latest-bview.gz
```

---

## Output

This example shows the report format, from an earlier build. For current figures
and how they were measured, see [Performance and comparisons](https://dbrucknr.github.io/pathvector/performance/index.html) in the handbook.

```
Parsing MRT dump: ./latest-bview.gz
  IPv4 prefixes: 1,131,289
  IPv6 prefixes: 262,859 (skipped: only IPv4 unicast is replayed)
  Parse time:    2.7s
  Expected to be kept out of the Loc-RIB: 296
...
── Results ──────────────────────────────────────────────────────
  Send:        2.20s  (writing 172,911 UPDATEs to the socket)
  Processed:   2.45s  (first UPDATE sent → End-of-RIB processed, ±10ms)
  Throughput:  461,987/s prefixes processed
  Drain lag:   0.25s  (daemon still processing after the last write)
  Attr sets:   172,796 unique (6.5 prefixes per UPDATE)

  Sent:        1,131,289
  Adj-RIB-In:  1,131,081
  Loc-RIB:     1,130,993
  Not in Loc-RIB: 296  (expected 296)
          208  AS_SET in AS_PATH (RFC 9774 §3)
           88  BLACKHOLE community, no agreement (RFC 7999 §3.3)
    → matches the RFC-derived expectation

  Daemon RSS:  15 MiB → 1241 MiB (peak 1241 MiB)
               ~1136 bytes per Adj-RIB-In route
─────────────────────────────────────────────────────────────────
```

### Interpreting the results

- **Send** — time to write every UPDATE and the End-of-RIB marker. TCP backpressure ties
  it to how fast the daemon reads, not to how fast it processes.
- **Processed** — the headline number: from the first UPDATE written until the daemon
  has applied the whole table. **Drain lag** is how far processing trailed the last write.
- **Adj-RIB-In / Loc-RIB** — from the daemon's own counters. Treat-as-withdraw routes
  (AS_SET here) never reach the Adj-RIB-In; ineligible ones (a BLACKHOLE route without an
  agreement) are held in the Adj-RIB-In but not selected.
- **Not in Loc-RIB vs expected** — a `MISMATCH` means the daemon and the RFC-derived
  prediction disagree; the daemon logs each drop with its reason.
- **Daemon RSS** — needs `--daemon-pid` (the `just` recipe passes it) and Linux `/proc`.

---

## CLI flags

```
pathvector-mrt [OPTIONS] --mrt <FILE>

Options:
  --mrt <FILE>              MRT file to replay (.mrt or .mrt.gz)
  --peer <ADDR>             pathvectord BGP address [default: 127.0.0.1:1179]
  --my-as <AS>              Our BGP AS number [default: 65001]
  --router-id <IP>          Our BGP router-ID [default: 10.0.0.1]
  --daemon-as <AS>          The daemon's AS, to predict AS-loop drops [default: 65002]
  --grpc <URL>              pathvectord gRPC address [default: http://127.0.0.1:51200]
  --poll-ms <MS>            End-of-RIB poll interval; the timing resolution [default: 10]
  --startup-secs <SECS>     How long to wait for the daemon to come up [default: 10]
  --timeout-secs <SECS>     Hard timeout before aborting [default: 120]
  --daemon-pid <PID>        Report the daemon's memory (Linux)
```

---

## Running tests

```bash
cargo test -p pathvector-mrt
```

---

## License

MIT
