# 4. Choosing the best path

> **You'll need to know:** [chapter 3](03-inbound.md) (how a route becomes a
> candidate in the Loc-RIB). Every unfamiliar word links to the
> [glossary](../glossary.md).

**TL;DR**

1. For each prefix, every peer can offer one candidate route; ironbgp picks exactly one, the best path.
2. It walks a fixed tie-break ladder (RFC 4271 §9.1.2.2, plus RFC 4456 and two local additions) and stops at the first rung that separates the candidates.
3. The ladder must give the same answer whatever order the candidates arrive in; two of its trickiest rules exist only to guarantee that.

**What you'll be able to do after this**

- Recite the ladder in ironbgp's order and name the RFC clause behind each rung.
- Work out the winner among a handful of candidates by hand, and check yourself against the unit tests.
- Name the two rungs that are ironbgp's own choices rather than RFC steps, and the known gaps.
- Explain why MED is compared only within one neighbouring AS, and why that forces a grouped algorithm.

## The picture: the tie-break ladder

Picture the candidates for one prefix standing at the top of a ladder. On
each rung, a referee compares them on one property. Everyone who is not tied
for the best value on that rung is sent home. The moment only one candidate
is left, it is the [best path](../glossary.md#best-path), and the rest of the
ladder is never consulted.

```text
  candidates for 198.51.100.0/24 (one per peer that offered one)
        │
  rung 1   next hop usable?           ── unusable ones are excluded
  rung 2   LOCAL_PREF                 ── highest wins (missing = 100)
  rung 4   AS_PATH length             ── shortest wins
  rung 5   ORIGIN                     ── IGP < EGP < INCOMPLETE
  rung 6   MED, same neighbouring AS  ── lowest wins (missing = 0)
  rung 3/7 where it came from         ── local > eBGP > iBGP = confed member
  rung 8   cost to reach the next hop ── lowest wins (if every cost is known)
  rung 9   age, eBGP only             ── oldest wins        (not an RFC step)
  rung 10  BGP Identifier             ── lowest wins (ORIGINATOR_ID if present)
  rung 10a CLUSTER_LIST length        ── shortest wins
  rung 11  peer address               ── lowest wins: always decides
        │
        ▼
   one winner, recorded in the Loc-RIB
```

The odd numbering (no 3 between 2 and 4; "3/7" after 6) is ironbgp's own,
kept stable so that code comments, tests and the
[ironbgp-rib compliance table](../gen/rfc/ironbgp-rib.md) all agree.
What counts is the *order*, and RFC 4271 §9.1.2.2 is explicit: "The criteria
MUST be applied in the order specified."

All of this lives in one file,
[`crates/ironbgp-rib/src/best_path.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/best_path.rs).
Its doc comment on `fn select_best` has the same table with a source for each
rung.

## Who calls it, and when

The Loc-RIB keeps, per prefix, one candidate per peer. Every change
(`LocRib::insert`, `withdraw`, `withdraw_peer`, `recompute_all` in
[`crates/ironbgp-rib/src/loc_rib.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/loc_rib.rs))
re-runs selection for the affected prefixes through `fn select_best_among`,
and returns a `BestPathChange` per prefix: `Announced` (a new or replaced
best), `Withdrawn` (no usable candidate left) or `Unchanged`. Selection is a pure
function of the candidates and a *next-hop oracle*: the object that answers
"can this next hop be reached, and at what cost?"

- In ironbgpd on Linux the oracle is `DaemonOracle` in
  [`crates/ironbgpd/src/fib.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/fib.rs),
  backed by a live copy of the kernel routing table, wired in by
  `fn open_kernel_fib` in
  [`crates/ironbgpd/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/bootstrap.rs).
- Elsewhere, and in `fn select_best` (used by many tests), it is
  `AlwaysReachable`: every next hop resolves and rung 8 is skipped.

## The rungs, one at a time

**Rung 1: is the next hop usable?** A route whose
[NEXT_HOP](../glossary.md#next-hop) cannot be resolved "MUST be excluded"
(RFC 4271 §9.1.2). `fn next_hop_resolves` asks the oracle. The route is *kept*
as a candidate, so it can win again once its next hop becomes reachable, but
it takes no part in this selection. Two details:

- A route with no next hop at all is never checked. Peer-learned routes always
  have one (chapter 3), so this only matters to embedded users of the crate.
- This applies to routes ironbgp originates too. An originated IPv4 route's
  next hop must be reachable in the kernel table the oracle reads, or the route
  is not selected, and so not advertised.

**Rung 2: [LOCAL_PREF](../glossary.md#local_pref)**, the "degree of
preference", highest wins (RFC 4271 §9.1.1). A route without one counts as
100 (`LocalPref::DEFAULT`), a common convention rather than an RFC rule. Since
LOCAL_PREF from an eBGP peer is ignored on arrival (chapter 3), an eBGP route
only gets a value other than 100 if import policy sets one.

**Rung 4: AS_PATH length**, shortest wins (§9.1.2.2 (a)). The
[AS_PATH](../glossary.md#as_path) is the list of ASes the route has passed
through. `AsPath::path_length` in
[`crates/ironbgp-types/src/aspath.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-types/src/aspath.rs)
counts an AS_SET as 1 "no matter how many ASes are in the set" (the RFC's
words) and confederation segments as 0 (RFC 5065 §5.3).

**Rung 5: [ORIGIN](../glossary.md#origin)**, lowest wins (§9.1.2.2 (b)): IGP
(0) beats EGP (1) beats INCOMPLETE (2).

**Rung 6: [MED](../glossary.md#med)**, lowest wins, but *only between routes
from the same neighbouring AS* (§9.1.2.2 (c)). The neighbouring AS is the AS
the route came from: the first AS of the AS_PATH, after any confederation
segments (RFC 5065 §5.3 (2)). A route with no such AS came from inside our own
AS, and its neighbouring AS is the local AS: an empty AS_PATH, one that
begins with an AS_SET ("it is the local AS", §9.1.2.2 (c)), or one with only
confederation segments (RFC 5065 §5.3 (1)). Those routes' MEDs are compared
with each other (`fn neighbor_as` in `best_path.rs`; issue #70 fixed a
version that never compared them). A route with no MED counts as 0, the "lowest possible
MULTI_EXIT_DISC value" (RFC 4271 §9.1.2.2 (c)). MED is a hint from one
neighbouring network about which of its entry points it prefers; comparing
MEDs from two different networks would compare two unrelated scales.

**Rung 3/7: where the route came from.** eBGP beats iBGP (§9.1.2.2 (d)), and a
confederation member counts as iBGP (RFC 5065 §5.3). ironbgp adds one thing
the RFC does not have: a **locally originated** route beats both
(`fn peer_type_rank`: Local 2, External 1, Internal and ConfedMember 0). In
practice an originated route has usually won already at rung 4, because its
AS_PATH is empty.

**Rung 8: interior cost**, lowest wins (§9.1.2.2 (e)): the metric of the
kernel route used to reach the next hop (`DaemonOracle::igp_metric`). If *any*
route still in the running has no known cost, the rung is skipped for all of
them: "If the NEXT_HOP hop for a route is reachable, but no cost can be
determined, then this step should be skipped (equivalently, consider all
routes to have equal costs)." See exercise 4.3 for why "for all of them"
matters.

**Rung 9: age, eBGP only.** Of two eBGP routes still tied, the one received
earlier wins (`received_at`, Unix seconds). **This is not an RFC 4271 step.**
The RFC goes from (e) straight to (f). The nearest standard, RFC 5004 §3, keeps
the *currently selected* route instead, which is not always the oldest. Three
consequences to know: two routes received in the same second tie here; a
re-announcement builds a new route with a new timestamp, so "age" means "time
since the last announcement"; and selection can depend on arrival timing. One
exception is settled: RFC 5004 §3 says its rule "SHOULD NOT be applied when
both paths are from peers with an identical BGP identifier" (parallel sessions
with one router), so when two routes still in the running share a BGP
Identifier the rung is skipped for all of them, as rung 8 is for an unknown
cost. The open question is recorded in
[`TODO.md`](https://github.com/dbrucknr/ironbgp/blob/main/TODO.md) ("Step 9
is not an RFC 4271 step").

**Rung 10: [BGP Identifier](../glossary.md#bgp-identifier)**, lowest wins
(§9.1.2.2 (f)). The BGP Identifier is the 32-bit router ID each speaker sends
in its OPEN. RFC 4456 §9 amends this rung for
[route reflection](../glossary.md#route-reflector): if the route carries an
ORIGINATOR_ID, that is used instead. A route whose identifier is unknown ranks
*after* every known one (`EffectiveRouterId` in
[`crates/ironbgp-rib/src/route.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/route.rs)),
rather than skipping the rung, because skipping would make the ordering
non-transitive.

**Rung 10a: CLUSTER_LIST length**, shortest wins, inserted "between Steps f)
and g)" by RFC 4456 §9. An absent CLUSTER_LIST counts as 0. Rungs 10 and 10a
are compared together as one key, `TieBreakKey`.

**Rung 11: peer address**, lowest wins (§9.1.2.2 (g)). Two different peers
never have the same address, so this rung always decides.

### What the ladder does *not* look at

- **RPKI validity.** Origin validation is an import policy term (chapter 3).
  An Invalid route is either rejected before it becomes a candidate (with
  `reject_invalid`) or competes like any other.
- **Graceful Restart staleness.** A route kept while its peer restarts
  competes on its attributes, unchanged. RFC 9494 §1: "in conventional GR,
  route preference is not affected." The tests
  `conventional_gr_staleness_is_not_a_tie_breaker` and its neighbours in
  `best_path.rs` pin this down. Chapter 7 covers Graceful Restart.
- **AS loops** and other validity checks. Those are the caller's job, done
  before a route becomes a candidate; the
  [caller contract](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/README.md#caller-contract)
  lists them.

## Why MED makes this hard: the grouped algorithm

A comparison function that applies MED only when both routes share a
neighbouring AS is not transitive. With three routes it is possible that A
beats B, B beats C, and C beats A, and then the "winner" depends on which pair
you compared first. RFC 4271 describes the procedure as *elimination over the
whole set*, not as pairwise comparison.

`select_best_among` therefore works in two passes, described in its comments:

```text
  1. group candidates by neighbouring AS
         AS 64497: [A, B]      AS 64498: [C]      (none): [D]
  2. pick the best inside each group   (MED applies: same AS)
         B                      C                  D
  3. pick the best among group winners (MED skipped: different ASes)
         ──▶ one winner
```

Rung 8's "skip for all" rule has the same root: it is decided once for the
whole set (`fn contenders` works out which routes are still in the running at
that point), not pair by pair.

## A worked example

Three candidates for `198.51.100.0/24`. This speaker is AS 64496. Every next
hop is reachable.

| | A | B | C |
|---|---|---|---|
| learned from | eBGP peer 192.0.2.1 | eBGP peer 192.0.2.2 | iBGP peer 203.0.113.5 |
| LOCAL_PREF | (ignored on arrival) | (ignored on arrival) | 100 |
| AS_PATH | 64497 64510 | 64497 64511 | 64498 64509 |
| ORIGIN | IGP | IGP | IGP |
| MED | 50 | 10 | 0 |

Walk the ladder:

1. Rung 1: all usable.
2. Rung 2: A and B have none, so 100; C has 100. All tied.
3. Rung 4: all have length 2. Tied.
4. Rung 5: all IGP. Tied.
5. Rung 6: A and B share neighbouring AS 64497, and B's MED 10 beats A's 50:
   **A goes home**. C's neighbouring AS is 64498, so its MED of 0 is never
   compared with anyone.
6. Rung 3/7: B is eBGP, C is iBGP: **C goes home**.

**B wins.** Note that C had the lowest MED of all three and still lost, and
that A lost to B on a rung C never took part in. Two variations to try in your
head:

- C arrives with LOCAL_PREF 200. C wins at rung 2, before anything else is
  looked at.
- B arrives with no MED. It counts as 0, still lower than A's 50: B still wins.

## Exercises

### Exercise 4.1: MED across two networks

**Read** `fn test_med_ignored_for_different_neighboring_as` in
[`best_path.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/best_path.rs).
Peer 1 sends a route via AS 65001 with MED 500; peer 2 sends one via AS 65002
with MED 1. Everything else is equal and neither route has a known BGP
Identifier.

**Predict** the winner, and the rung that decides.

**Check.**

```console
$ CARGO_BUILD_JOBS=4 cargo test -p ironbgp-rib --lib -- test_med_ignored_for_different_neighboring_as
test best_path::tests::test_med_ignored_for_different_neighboring_as ... ok
```

<details><summary>Answer</summary>

Peer 1, despite its MED of 500. The neighbouring ASes differ, so rung 6 is
skipped. Both routes are eBGP (`RouteBuilder` defaults to `External`), so rung 9
compares their ages: they are normally built within the same second and tie
(if a second boundary falls between them, peer 1's route, built first, is the
older and wins there instead); neither has a BGP Identifier, so
rung 10 ties; neither has a CLUSTER_LIST. Rung 11 decides: peer 1 has the
lower address.

</details>

### Exercise 4.2: the rung that is not in the RFC

**Read** `fn test_select_best_prefers_older_ebgp_route`. The older route comes
from peer 2 (the higher address); the newer one from peer 1.

**Predict** which wins under ironbgp, and which would win under strict
RFC 4271 ordering, (a) through (g) only.

**Check.**

```console
$ CARGO_BUILD_JOBS=4 cargo test -p ironbgp-rib --lib -- test_select_best_prefers_older_ebgp_route
test best_path::tests::test_select_best_prefers_older_ebgp_route ... ok
```

<details><summary>Answer</summary>

ironbgp picks peer 2, the older route, at rung 9. Strict RFC 4271 ordering
has no age step: with no BGP Identifiers known, (g) would pick peer 1, the
lower address. This is a documented, still-open deviation (see `TODO.md`).
When you explain ironbgp's selection to someone who knows the RFC, say so
up front.

</details>

### Exercise 4.3: why "skip for all of them"

**Read** `fn issue_72_acceptance_selects_c_in_every_order_and_grouping` in the
`cost_step_tests` module. Three routes tie on every rung before 8. Their
interior costs and BGP Identifiers are: A cost 10, 1.1.1.3; B cost *unknown*,
1.1.1.2; C cost 20, 1.1.1.1.

**Predict** the winner. Then imagine rung 8 were skipped only for the pairs
that involve B. Compare A with C, C with B and B with A: what goes wrong?

**Check.**

```console
$ CARGO_BUILD_JOBS=4 cargo test -p ironbgp-rib --lib -- issue_72_acceptance
test best_path::cost_step_tests::issue_72_acceptance_selects_c_in_every_order_and_grouping ... ok
```

<details><summary>Answer</summary>

C wins. B's cost is unknown, so rung 8 is skipped for all three and rung 10
picks the lowest identifier, 1.1.1.1. With the pairwise rule: A beats C on
cost (10 < 20); C beats B on identifier (rung 8 skipped for that pair); B
beats A on identifier (skipped again). A beats C beats B beats A: a cycle, so
the result would depend on the order the candidates were compared in. The test
tries every order, and three different groupings by neighbouring AS, and
requires C every time.

</details>

### Exercise 4.4 (lab): one candidate, and who it is

Needs the [containerlab tutorial](../tutorials/containerlab/index.md) lab
deployed, with the `ironbgp` function from its section 3.

**Predict.** After
`ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666`,
how many candidates does `ironbgp route candidates 203.0.113.10/32` list,
and which peer is the best? Then predict what FRR's `show bgp ipv4 unicast
203.0.113.10/32` says about *why* FRR chose its best path.

**Check.**

```console
$ ironbgp route candidates 203.0.113.10/32
$ ironbgp route best 203.0.113.10/32
$ docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
$ ironbgp route withdraw 203.0.113.10/32
```

<details><summary>Answer</summary>

One candidate, shown with the peer `local`: the speaker learns nothing from
the router (exercise 3.4), so its own route is alone on the ladder and wins at
once. The next hop `198.51.100.2` is the speaker's own address on the lab
link, which the kernel table can reach, so rung 1 keeps it. On the FRR side,
the tutorial's step 5 shows `best (First path received)`: FRR has one path
too, and reports the reason in its own words.

</details>

## You've got it if you can…

- List the rungs in ironbgp's order, mark the two that are not RFC 4271 steps (locally originated first; oldest eBGP route), and give the RFC clause for each of the others.
- Pick the winner of the worked example and of exercise 4.3 without looking, and explain why C's MED of 0 did not help it.
- Explain to a reviewer why `select_best_among` groups by neighbouring AS before comparing, and why rung 8 is decided for the whole set.

## Go deeper

- [Choosing the best path](../bgp/best-path.md), the BGP-level view.
- The [ironbgp-rib compliance table](../gen/rfc/ironbgp-rib.md) and the crate [README](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/README.md#best-path-selection).
- [Route reflection](../bgp/route-reflection.md) for ORIGINATOR_ID and CLUSTER_LIST.
- [A route's lifecycle](../how/route-lifecycle.md) for what happens after a best path changes.
