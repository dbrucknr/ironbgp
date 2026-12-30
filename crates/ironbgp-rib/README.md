# ironbgp-rib

BGP Routing Information Base for the [ironbgp](https://github.com/dbrucknr/ironbgp) ecosystem.

---

## The three routing tables

BGP maintains three distinct routing tables per address family. Understanding
their roles is essential to understanding how BGP routers make decisions.

All three identify a destination by its **prefix**: address bits beyond the
prefix length are irrelevant (RFC 4271 §4.3, RFC 4760 §5), so `10.1.2.3/8` and
`10.0.0.0/8` insert, find and withdraw the same entry. `Nlri` itself keeps
whatever bits it was built with; the RIBs convert it to a crate-private
`CanonicalNlri` (the only constructor masks) before it becomes a key, and every
internal map is declared in terms of that type. Whatever comes back out —
`Route::nlri`, iterator keys, `BestPathChange` — is canonical.

### Adj-RIB-In — the raw inbox

One table per peer. Routes are stored exactly as received from that peer,
before any import policy is applied. The session layer writes here when an
UPDATE arrives. Storing unfiltered routes matters: if you later change your
import policy you can re-process this table without asking the peer to
re-send anything.

### Loc-RIB — the decision table

The central routing table. For each prefix, Loc-RIB holds every candidate
route that passed import policy — one per peer that announced it. **Best-path
selection** runs across these candidates whenever the candidate set changes,
and the winning route is recorded as the current best. The best routes are
what the router uses for forwarding decisions and what it makes available to
export policy for redistribution to other peers.

Candidates whose `NEXT_HOP` the `NextHopOracle` reports unresolvable stay in the
candidate set (so they can be re-selected when they become resolvable) but are
excluded from selection, per RFC 4271 §9.1.2.

Every mutation (`insert`, `withdraw`, `withdraw_peer`, `recompute_all`)
returns a `BestPathChange` per affected prefix. The stream is a complete,
minimal delta of the best-path table: replaying it onto an empty map always
reproduces `best_routes()`. In particular, a prefix that had a best route and
is left with no feasible candidate — whether by an explicit withdrawal or by a
replacement route with an unresolvable `NEXT_HOP` — always yields `Withdrawn`,
and a prefix that never had a best route never does.

`LocRib::best_win_count(peer)` answers "how many prefixes does this peer
currently win?" in O(1). Each prefix's winner is an index into its own
candidate list, and the per-peer counts and the ordered set of prefixes with a
winner live in one private type whose single mutator updates all three, so the
counts cannot drift from the table; a property test checks them against a full recount after every step
of arbitrary insert / withdraw / peer-down / reachability sequences. Management
reads use it instead of scanning the table once per peer.

`best_routes()` yields prefixes in ascending order (network address, then
length), as `best_prefixes_after` does. The Loc-RIB keeps no prefix tree:
`longest_match` probes each prefix length in the hash table, which is enough
for its callers (tests and diagnostics; the daemon forwards through the kernel)
and saves the 2.9–5.5 KB a /128 cost in an uncompressed tree (ADR-050).

### Adj-RIB-Out — the outbound view

One table per peer. Contains the routes that will be (or have been) advertised
to that peer, after export policy has been applied to the Loc-RIB's best
routes. What you advertise to peer A may differ from what you advertise to
peer B — communities may be stripped, next-hops rewritten, local-pref removed.
Adj-RIB-Out represents that per-peer view.

### What the tables store

An Adj-RIB-In entry is the prefix, whether the route is stale, and an
`AttrRecord`: the route's attributes, read-only, shared by the routes that have
the same ones. A Loc-RIB candidate is the same with the peer's index in place of
the prefix. For IPv4 each is 16 bytes, and neither allocates per route. Reading
gives a `RouteRef`; to change a route, take a copy (`RouteRef::to_route`), edit
it and store it again: that never touches another route of the record (ADR-113).

The caller decides who shares, by giving `insert` a `SharedRoute` with a record
from a `RecordSet` (routes handled together, such as an UPDATE's) or a
`RecordTable` (routes that stay until each is withdrawn). A plain `Route` gets a
record of its own.

### Data flow

```text
Peer A --UPDATE--> AdjRibIn[A]
                        |
                   import policy        (applied by the caller, not by the RIB)
                        |
                        v
                      LocRib  --best-path selection--> best route per prefix
                        |
                   export policy        (applied by the caller, not by the RIB)
                        |
                        v
                   AdjRibOut[B] --UPDATE--> Peer B
```

Policy is applied **externally** — the RIB stores and selects; the caller
decides what to accept and what to send. This keeps `ironbgp-rib`
independent of any specific policy configuration.

---

## Best-path selection

When Loc-RIB has multiple candidates for the same prefix (one from each peer
that announced it), it must choose one best route. The algorithm follows
RFC 4271 §9.1. The step numbers are this crate's own, in the order applied;
`best_path::select_best` maps each to its RFC clause.

| Step | Criterion | Winner |
|---|---|---|
| 1 | `NEXT_HOP` resolvable, per the `NextHopOracle` (RFC 4271 §9.1.2) | unresolvable routes are excluded |
| 2 | `LOCAL_PREF` | higher (missing → treated as 100, a convention) |
| 4 | AS path length | shorter (an `AS_SET` counts as 1, confederation segments as 0) |
| 5 | `ORIGIN` | lower (IGP=0 best, then EGP=1, then INCOMPLETE=2) |
| 6 | `MED`, within one neighboring AS | lower (missing → treated as 0) |
| 3/7 | Route source | locally originated > eBGP > iBGP = confederation member |
| 8 | IGP cost to `NEXT_HOP`, per the oracle (RFC 4271 §9.1.2.2 (e)) | lower; skipped for the whole set if any remaining route's cost is unknown |
| 10 | BGP Identifier, or `ORIGINATOR_ID` if the route carries one (RFC 4456 §9) | lower (unknown ranks after every known identifier) |
| 10a | `CLUSTER_LIST` length (RFC 4456 §9; absent counts as 0) | shorter |
| 11 | Peer IP address | lower (final tie-breaker) |

Steps 1 and 8 need next-hop information from outside the RIB. `LocRib`
takes it from the `NextHopOracle` passed to each mutation; `select_best` uses
`AlwaysReachable`, which makes step 1 a no-op and skips step 8. `ironbgpd`
passes an oracle backed by the kernel routing table on Linux.

**Route reflection.** RFC 4456 §9 amends the tie-breakers. If a route carries
`ORIGINATOR_ID`, that identifier "SHOULD be treated as the BGP Identifier of the
BGP speaker that has advertised the route". A route reflector's own identifier
therefore never decides between two reflected routes. A shorter `CLUSTER_LIST`
is then preferred before the peer address. The selector reads both from the
route (`Route::effective_router_id`, `Route::cluster_list_len`), so the caller
only has to store the attributes as received. `ironbgpd` keeps them only
from iBGP peers (RFC 7606 §7.9/§7.10). A route with neither an
`ORIGINATOR_ID` nor a known peer BGP Identifier ranks after every route that
has one. Skipping the step instead would not be transitive across three
routes.

**Graceful Restart.** A route retained while a peer restarts is marked
`Staleness::GrStale`, but staleness is not a decision step: RFC 4724 §4.2
forbids differentiating stale routes "during forwarding", and RFC 9494 §1
states that "in conventional GR, route preference is not affected". A stale
route keeps winning on its `LOCAL_PREF` (and every later step) until the peer
replaces it, its End-of-RIB sweeps it, or the Restart Time expires. Staleness
is never advertised. Long-Lived GR (RFC 9494), which *does* make retained
routes least preferred, is not implemented.

---

## Caller contract

The RIB selects among the routes it is given. It does **not** validate them:
it has no session, configuration or wire context (no local AS, no peer
UPDATE). RFC 4271 gives the receiving speaker several checks that therefore
belong to the caller. An embedded user must do them before calling
`LocRib::insert`; `ironbgpd` does each one.

| Requirement | What this crate does | Where `ironbgpd` does it |
|---|---|---|
| `ORIGIN`, `AS_PATH` and `NEXT_HOP` are well-known mandatory (RFC 4271 §5); an UPDATE missing one is treat-as-withdraw (RFC 7606 §3 (d)) | `Route` always has an `origin` and an `as_path`. `next_hop` is an `Option`, and a missing one is not an error here (next row) | `daemon/route.rs`; tests in `daemon/tests/missing_mandatory_attributes.rs` |
| "If the `NEXT_HOP` attribute of a BGP route depicts an address that is not resolvable ... the BGP route MUST be excluded" (RFC 4271 §9.1.2) | Asks the `NextHopOracle` about each candidate that **has** a `NEXT_HOP`. A route with `next_hop: None` is never checked and is always feasible. While it is still in contention it also makes step 8 (interior cost) skip for the whole set, since it has no cost | Peer-learned routes always carry one: traditional NLRI without `NEXT_HOP` is treat-as-withdraw (row above), and an `MP_REACH_NLRI` next hop is not optional in `daemon/route.rs` |
| "If the `AS_PATH` attribute of a BGP route contains an AS loop, the BGP route should be excluded" (RFC 4271 §9.1.2) | Nothing: the local AS is not known here | `IngressGate::check_as_path` (`daemon/ingress.rs`); tests in `daemon/tests/as_path_checks.rs` |
| `LOCAL_PREF` received from an external peer "MUST be ignored" (RFC 4271 §5.1.5); the degree of preference of an external route comes from local policy (§9.1.1) | Step 2 reads `Route::local_pref` as given; an absent value counts as 100 | `test_local_pref_ignored_from_ebgp_peer` (`daemon/tests/handle_update_basics.rs`) |
| `peer_type` says how the route was learned | Read by steps 3/7 and by `AdjRibOut`'s split horizon. `RouteBuilder` defaults it to `PeerType::External` | Set from the session's classification |
| The MED step's neighboring AS is the local AS for a route with an empty or confederation-only `AS_PATH` (RFC 4271 §9.1.2.2 (c), RFC 5065 §5.3) | Known gap (#70): MED is not compared for such routes | — |

Leaving these checks to the caller is deliberate. Locally originated routes
and partial representations built by embedded users (no `NEXT_HOP`, an empty
`AS_PATH`) are legitimate inputs, and the RIB does not turn them into protocol
errors. The example shows the consequence: a route without a `NEXT_HOP` is
selected even when the oracle reports every next hop unresolvable, and a path
containing the local AS is not filtered.

```rust
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use ironbgp_rib::{PeerId, RouteBuilder, best_path::select_best_with_oracle};
use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_types::{AsPath, Asn, NextHop, Nlri, Origin};

/// An oracle for which no next hop resolves.
struct NothingResolves;
impl NextHopOracle for NothingResolves {
    fn is_reachable(&self, _: &NextHop) -> bool { false }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> { None }
}

let nlri: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
let peer_a = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
let peer_b = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));
let local_as = Asn::new(64500);

let mut candidates = HashMap::new();
// Has a NEXT_HOP, which the oracle rejects: excluded (step 1).
candidates.insert(peer_a, RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
    .next_hop(NextHop::V4(Ipv4Addr::new(198, 51, 100, 1)))
    .build());
// No NEXT_HOP, and an AS_PATH that contains the local AS: neither is checked.
candidates.insert(peer_b, RouteBuilder::new(nlri, Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(64501), local_as]))
    .build());

let (winner, _) = select_best_with_oracle(&candidates, &NothingResolves).unwrap();
assert_eq!(winner, peer_b);
```

---

## Types

| Type | Description |
|---|---|
| [`Route<A>`] | A BGP route to build or edit: prefix, staleness and [`RouteAttrs`]; implements [`BgpRoute`](ironbgp_policy::BgpRoute) |
| [`RouteBuilder<A>`] | Builder for constructing [`Route<A>`] values |
| [`RouteAttrs`] | A route's attributes, without its prefix |
| [`AttrRecord`] | A stored, read-only `RouteAttrs` that routes share |
| [`SharedRoute<A>`] | A route as the tables store it: prefix, staleness and record |
| [`RouteRef<A>`] | A `Copy` view of a stored route |
| [`RecordTable`], [`RecordSet`] | Give routes with equal attributes one record |
| [`Staleness`] | `Fresh` or `GrStale` (RFC 4724 §4.2); documents why staleness does not affect selection |
| [`EffectiveRouterId`] | The identifier best-path step (f) compares: `ORIGINATOR_ID` if carried, else the peer's BGP Identifier (RFC 4456 §9); ordered for preference |
| [`PeerId`] | A BGP peer identified by its IP address |
| [`AdjRibIn<A>`] | Per-peer inbound routing table (pre-policy) |
| [`LocRib<A>`] | Local routing table with best-path selection |
| [`AdjRibOut<A>`] | Per-peer outbound routing table (post-policy) |
| [`UnsentIndex<A>`] | The announcements a peer has not been sent yet, by prefix and time: what a withdrawal has to wait for (ADR-101) |

---

## Benchmarks

Criterion benchmark groups measure the control-plane hot paths. Run them with:

```bash
cargo bench -p ironbgp-rib
```

To run a single group:

```bash
cargo bench -p ironbgp-rib -- select_best
cargo bench -p ironbgp-rib -- loc_rib_insert
cargo bench -p ironbgp-rib -- outbound_pipeline
cargo bench -p ironbgp-rib -- unsent_index
```

HTML reports are written to `target/criterion/` when gnuplot or the plotters backend
is available. To compare two runs (e.g. before and after a change):

```bash
cargo bench -p ironbgp-rib -- --save-baseline before
# make your change
cargo bench -p ironbgp-rib -- --baseline before
```

### Groups

| Group | Sizes | What it measures |
|---|---|---|
| `select_best` | 2 / 10 / 100 candidates | RFC 4271 §9.1 10-step comparison loop across competing routes for one prefix |
| `select_best_reflected_tie` | 2 / 10 / 100 candidates | Candidates tied through step (e), so every comparison reaches the RFC 4456 §9 tie-breakers and (g) |
| `loc_rib_insert` | 10k / 100k / 500k prefixes | `LocRib::insert` + best-path recompute; simulates a RIB of increasing size up to ~½ a full internet table |
| `loc_rib_insert_steady` | 10k / 100k / 500k prefixes | Steady-state `LocRib::insert` on a RIB built once: `hot` (one prefix, winner flips) and `scattered` (stride over the whole table, cache-cold). Use this, not `loc_rib_insert`, to compare insert cost at 500k |
| `peer_win_count` | 100 / 1k / 10k / 100k / 1M prefixes | Per-peer win count: the old `best_routes()` scan vs `best_win_count`, plus the `LocRib::clone` that copy-on-write performs |
| `prefix_keyed_ops` | 100 / 1k / 10k prefixes, IPv4 and IPv6 | One pass of `insert` / `best` / `longest_match` / `withdraw` over every prefix, plus `AdjRibIn` and `AdjRibOut` insert + get + withdraw: the operations that build a storage key |
| `outbound_pipeline` | 1 / 10 / 50 peers | `prepare_outbound` + `AdjRibOut::insert` per peer; simulates the Update-Send Process for one prefix change |

All benchmarks are deterministic (no random input) and sized for M2 Max hardware.

---

## License

MIT
