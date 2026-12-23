# BMP: the monitoring station

> **You'll need to know:** [BMP](../glossary.md#bmp),
> [Adj-RIB-In](../glossary.md#adj-rib-in), [Adj-RIB-Out](../glossary.md#adj-rib-out),
> [Loc-RIB](../glossary.md#loc-rib).

**In short.** `ironbgp-bmp` is a library for the *receiving* end of BMP: a
router connects to it and streams what its BGP sessions carry, and the station
rebuilds per-peer views of the router's tables. It never sends anything to a
router, and ironbgpd itself does not send BMP.

The crate's [README](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-bmp/README.md)
is the authoritative description; its clause-by-clause compliance table is
rendered at [RFC compliance: ironbgp-bmp](../gen/rfc/ironbgp-bmp.md).

## What it supports

- **All seven BMP message types** (RFC 7854 §4): Initiation, Peer Up, Route
  Monitoring, Statistics Report, Peer Down, Route Mirroring, Termination.
- **Views per monitored peer:** the pre-policy Adj-RIB-In and, when the router
  sends them, the post-policy Adj-RIB-In, the Adj-RIB-Out (RFC 8671) and the
  Loc-RIB (RFC 9069). Peer Up namespace (RFC 9736).
- **Self-originated routes** in the pre-policy Adj-RIB-Out, those whose next hop
  or other mandatory attribute the router sent zero or empty (RFC 8671 §5.2), are
  kept and marked: their `peer_type` is `Local`.
- **IPv4 and IPv6 unicast** are stored; other families are counted.
- **An allow-list of routers** (`StationConfig::allowed_routers`, RFC 7854 §11).
- **Events** on a channel (`Station::with_events`): peer up and down, routes
  changed, End-of-RIB, statistics, anomalies.
- **Stale views are flagged** (`RibView::out_of_sync`, `Event::ViewOutOfSync`)
  when an UPDATE could not be read in full.

Tested by unit and message tests, a replay of a GoBGP 4.12.0 capture
(`crates/ironbgp-bmp/tests/interop_gobgp.rs`) and the `bmp_stream` fuzz target
([Fuzzing and coverage](../commands/fuzz-coverage.md)).

## What it does not do (yet)

| Gap | Issue |
|---|---|
| Route Monitoring that uses ADD-PATH is refused (`Anomaly::AddPathUnsupported`), not applied; GoBGP's Loc-RIB stream is one such case | [#331](https://github.com/dbrucknr/ironbgp/issues/331) |
| The station only listens; it cannot connect out to a router that waits for the station | [#332](https://github.com/dbrucknr/ironbgp/issues/332) |
| Interop is tested against GoBGP only, not FRR | [#334](https://github.com/dbrucknr/ironbgp/issues/334) |
| ironbgpd cannot send BMP to a station (the router side) | [#335](https://github.com/dbrucknr/ironbgp/issues/335) |

The views are decoded, not byte-exact: UPDATEs go through the session codec,
which applies RFC 7606 error handling before a route is stored. State lasts as
long as the router's BMP session.

## Try it

```bash
cargo run -p ironbgp-bmp --example bmp_station -- 0.0.0.0:11019
```

Then point a router's BMP configuration at that address and port. The example
prints events and view sizes.
