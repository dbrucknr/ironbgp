# 5. A route's journey out

> **You'll need to know:** the filing trays from the earlier chapters
> ([Adj-RIB-Out](../glossary.md#adj-rib-out), [Loc-RIB](../glossary.md#loc-rib)),
> what an [UPDATE](../glossary.md#update) carries, and
> [eBGP and iBGP](../glossary.md#ebgp-and-ibgp).

**TL;DR**

1. When the master copy (Loc-RIB) changes, each neighbour's outbox (Adj-RIB-Out) is recomputed for that prefix: export policy, then the rules no policy can override.
2. Only a *difference* between what the neighbour should hold and what it was last sent becomes a message: an announcement or a withdrawal.
3. Differences are packed into as few UPDATEs as fit, and a pump feeds them to the session's small, bounded queue as fast as the neighbour reads.

**What you'll be able to do after this**

- Trace one prefix from a Loc-RIB change to bytes on a session, naming the function at each step.
- Say why a route is *not* sent to a peer, from the exact list of reasons the code checks.
- Explain how prefixes are grouped into UPDATEs, and what happens to a route too big for one.
- Explain what keeps a slow peer from making the daemon pile up work without limit.

## The picture: the outbox and the sign painter

Earlier chapters gave you the filing trays. This chapter is about the
**outbox**, one per neighbour, and the clerk who fills it.

Every time the master copy changes for a prefix, the clerk walks along the row
of outboxes. For each neighbour they ask: *given this neighbour's rules, which
road sign should this neighbour have for this prefix, if any?* They compare the
answer with the sign already in that neighbour's outbox. Same sign: nothing to
do. New or different sign: put it in the outbox and note "send this". No sign
any more, but one was sent before: take it out and note "send a takedown".

A sign painter then turns the notes into UPDATE messages, putting every prefix
that shares the exact same sign wording on one board, and a porter carries the
boards to the neighbour's door, one small trolley at a time. If the door is
not being opened, the porter waits; nobody builds a mountain of boards in the
hallway.

```text
 Loc-RIB (master copy) changes for prefix P
        │
        ▼  for each Established peer that negotiated P's family
 ┌──────────────────────────────────────────────────────────────────────┐
 │ clerk: propagate_prefix / propagate_prefix_v6   (outbound.rs)        │
 │   1 who chose P?  learned from this peer ─────────▶ withhold         │
 │   2 route reflection rules (RFC 4456 §6) ──────────▶ withhold        │
 │   3 per-peer transform: prepare_outbound (AS_PATH, NEXT_HOP, …)      │
 │   4 export policy, then well-known communities, then wire rules      │
 │   5 iBGP split horizon                                               │
 │   6 compare with Adj-RIB-Out ─▶ Announce │ Withdraw │ NoChange       │
 └──────────────────────────────────────────────────────────────────────┘
        │  decisions, per peer (MRAI may hold an announcement back)
        ▼
 coalescing buffer ─▶ PeerQueue (what this session still owes)
        │
        ▼  pump: build UPDATEs from the Adj-RIB-Out *now*, pack by attributes
 session UPDATE queue (16 messages) ─▶ session task ─▶ TCP socket ─▶ peer
```

## Step 1: a change starts the walk along the outboxes

Whatever changed the Loc-RIB (a route learned from a peer, an API
[origination](../glossary.md#origination), a withdrawal) ends by calling
`DaemonState::propagate_to_all_peers` (IPv6: `propagate_to_all_peers_v6`) in
[`crates/ironbgpd/src/daemon/route.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/route.rs)
with the list of prefixes that changed. For origination you can see this in
`DaemonState::originate_routes` in
[`crates/ironbgpd/src/daemon/origination.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/origination.rs):
insert into the Loc-RIB, report to `WatchRoutes`, `propagate_to_all_peers`,
then `flush_pending`.

`propagate_to_all_peers` loops over the Established peers that negotiated IPv4
unicast (RFC 4760 §8;
[ADR-055](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-055--ipv4-unicast-is-negotiated-per-session-an-open-with-no-multiprotocol-capability-negotiates-it)).
A peer whose session is down has no outbox being filled at all: its routes are
worked out afresh when its session comes up (step 5).

## Step 2: the clerk's checklist, in order

The clerk is `propagate_prefix` in
[`crates/ironbgpd/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/outbound.rs).
It asks `export_verdict_v4` for a **verdict** (send this route, or withhold it
and why), then `apply_verdict` changes the Adj-RIB-Out and reports what
changed. The checks live in `verdict_for` and `finish_export`, and run in this
order:

| # | Check | Where | Reason code (`WithheldBy`) |
|---|---|---|---|
| 0 | Our own restart is deferring selection (RFC 4724 §4.1): decide nothing yet, change nothing | `export_verdict_v4` | `Deferred` |
| 1 | No selected route for the prefix | `verdict_for` | `NoRoute` |
| 2 | The selected route was learned from this very peer: never send a sign back to whoever gave it to you | `verdict_for` | `SourcePeer` |
| 3 | A route reflector does not pass a route from one non-client to another (RFC 4456 §6) | `excluded_by_reflection` | `Reflection` |
| 4 | Transform for this peer, then export policy, then well-known communities and wire rules | `export_route_v4` → `finish_export` | `Export(…)` |
| 5 | Reflection attributes need the source's BGP Identifier | `add_reflection_attributes` | `OriginatorUnknown` |
| 6 | iBGP split horizon: an iBGP-learned route is not sent to another iBGP peer (RFC 4271 §9.2) | `AdjRibOut::filters` | `IbgpSplitHorizon` |

For IPv6 there is one more: toward an eBGP peer with no IPv6 address of ours
to put in the next hop, the route is withheld (`NoLocalIpv6`, in
`export_verdict_v6`).

The same verdict function feeds both the send path and the per-peer export
readback (`GetExportStatus`, chapter 6), so the reason you read back is the
reason the code used
([ADR-066](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-066--per-peer-export-readback-is-derived-from-the-send-path-and-never-claims-more-than-a-local-handoff)).

### The per-peer transform

Before export policy sees the route, `prepare_outbound`
([`crates/ironbgp-rib/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/outbound.rs))
rewrites a copy of it for the peer type. The Loc-RIB's own copy is never
touched. Toward an **eBGP** peer it:

- removes confederation segments, then **prepends our AS** to the
  [AS_PATH](../glossary.md#as_path) (RFC 4271 §5.1.2; the code cites
  §9.2.1.2). This is how a receiving router can see the route came through us;
- sets the [next hop](../glossary.md#next-hop) to **our own address** on that
  session (RFC 4271 §5.1.3), unless the route was originated here and the
  peer is configured to keep originated next hops
  ([ADR-018](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit));
- drops LOCAL_PREF, which must not be sent to an eBGP peer (RFC 4271 §5.1.5).

Toward an **iBGP** peer the route goes unchanged unless `next_hop_self` is set.
In every case the route's Graceful Restart staleness is reset: "stale" is our
private bookkeeping, not something the peer is told.

[MED](../glossary.md#med) is settled after export policy (`egress_med` in
`crates/ironbgpd/src/outbound.rs`). "The MULTI_EXIT_DISC attribute received
from a neighboring AS MUST NOT be propagated to other neighboring ASes" (RFC
4271 §5.1.4), so an eBGP peer is sent the MED of a route originated here and
of no other. A route from an iBGP peer loses its MED too: that router may have
received it from another AS, and the UPDATE does not say. iBGP and
confederation peers are sent every MED.

### Export policy and the sticky labels

An **[export policy](../glossary.md#export-policy)** is the list of rules that
decides which routes a peer may be sent, and may edit them on the way. It is
evaluated by `Policy::evaluate` in `finish_export`. Its default, when no rule
matches, comes from `resolve_export_default` in
[`crates/ironbgpd/src/daemon/peering.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/peering.rs):
**reject for eBGP peers, accept for iBGP peers**, unless the peer's
`export_default` says otherwise. That is RFC 8212 §3, which amends RFC 4271
§9.1.3: "Routes SHALL NOT be added to an Adj-RIB-Out associated with an EBGP
peer if no explicit Export Policy has been applied." This is the most common
reason a newly configured eBGP peer receives nothing.

A route that policy accepts can still be stopped by its
[communities](../glossary.md#community), the sticky labels from earlier
chapters, if ironbgpd *received* it with them. `is_export_suppressed` (in
`ironbgp-rib/src/outbound.rs`) applies RFC 1997's well-known ones
([NO_EXPORT and NO_ADVERTISE](../glossary.md#no_export-and-no_advertise)):

- `NO_ADVERTISE`: "don't pass this on to anyone"; blocks every peer;
- `NO_EXPORT`: "don't pass this outside our AS"; blocks `External` peers only;
- `NO_EXPORT_SUBCONFED`: blocks `External` and confederation-member peers.

**Subtle, and deliberate:** RFC 1997 defines each one for "All routes
received carrying" it. So the labels are checked on the route as it was
received (the Loc-RIB route), *before* export policy runs, and only for a
learned route (`received_restriction_applies` in `outbound.rs`). A route
ironbgpd originated is sent with them, for the receiving router to obey; a
label an export policy adds is sent too; and an export policy that removes
`NO_EXPORT` from a learned route does not let it out. The tests in
`outbound_well_known_tests.rs` pin this down (#695).

Two more rules that no policy can override, in `finish_export`:

- `egress::check_as_path`
  ([`crates/ironbgpd/src/egress.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/egress.rs))
  refuses an AS_PATH holding AS 0 (RFC 7607 §2) or an AS_SET (RFC 9774 §3).
- `keep_peer_out_of_next_hop`: a route we originated must not be sent to a
  peer with that peer's own address as next hop (RFC 4271 §5.1.3, "SHALL NOT");
  our own address is used instead, or the route is not sent.

### Comparing with the outbox

`apply_verdict` then touches the Adj-RIB-Out
([`crates/ironbgp-rib/src/adj_rib_out.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rib/src/adj_rib_out.rs)):

- **Send** → `AdjRibOut::insert`. If the previous entry advertises the same
  thing (`Route::advertises_same`), the result is `NoChange`; otherwise
  `Announce`.
- **Withheld** → `AdjRibOut::withdraw`. If the peer held something, the result
  is `Withdraw`; if not, `NoChange`. That is RFC 4271 §9.1.3: a route that was
  advertised and is now excluded must be withdrawn.

So the outbox is the record of *what this peer should hold now*, and only a
difference turns into a message. Re-originating an identical route sends
nothing.

### The pause button: MRAI

For eBGP peers only, each announcement then passes the
**[MRAI](../glossary.md#mrai)** gate (Minimum Route Advertisement Interval:
the shortest time between two announcements of the same prefix to the same
peer, RFC 4271 §9.2.1.1). `MraiTracker::gate` in `daemon/route.rs` holds back
a second announcement of the same prefix within 30 seconds (`MRAI` in
[`crates/ironbgpd/src/daemon/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/mod.rs))
and sends the latest one when the interval ends. **Withdrawals are never held
back:** delaying a takedown would keep a sign up that should be gone.

## Step 3: packing signs onto boards (UPDATE packing)

Decisions collect in a per-peer coalescing buffer (`pending_decisions`) and go
out when `DaemonState::flush_pending` runs, which every Loc-RIB write ends
with. RFC 4271 §9.2 asks a speaker to "combine as many feasible routes as
possible" into each UPDATE, and an UPDATE can carry many prefixes only if they
share every [path attribute](../glossary.md#path-attribute). So
`GroupingV4::push` in `outbound.rs`:

1. builds the wire attributes for each announced route (`route_to_attributes`),
2. encodes them, and uses the bytes as a key: every prefix with byte-identical
   attributes joins the same group,
3. puts withdrawals in their own list.

A route with the same path attributes as the route pushed before it skips
steps 1 and 2 and joins that route's group directly
(`Route::same_path_attributes`): consecutive routes often share their
attributes, as in an origination batch, and building and encoding them was
about a dozen allocations a route (#509).

The `UpdatePacker` then emits **withdrawals first**, then one group at a time,
starting a new UPDATE whenever the next prefix would not fit the size limit.
The limit is the peer's: `MessageSizeLimit::advertised_by` in
[`crates/ironbgp-session/src/message/size.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/message/size.rs)
gives 4,096 octets (RFC 4271 §4), or 65,535 if the peer advertised the
Extended Message capability (RFC 8654). It is recorded per session in
`negotiated_max_len` when the session is Established
(`daemon/peer.rs`).

**A route too big for one UPDATE**, even alone (a huge AS_PATH or community
list), cannot be announced. `GroupingV4::push` sets it aside, and
`GroupingV4::finish` counts and logs it (`report_withheld`); it leaves the
Adj-RIB-Out, which owes a *withdrawal* if the peer holds an older version. The
peer then holds no stale copy, and the export readback shows it as eligible but
`NOT_ADVERTISED`.

IPv6 goes through `GroupingV6`, which packs prefixes into the
`MP_REACH_NLRI` and `MP_UNREACH_NLRI` attributes (RFC 4760) instead of the
classic NLRI field, and ends a family's initial update with its own End-of-RIB
(`eor_ipv4`, `eor_ipv6`).

## Step 4: the porter and the small trolley (the pump)

Between the Adj-RIB-Out and the socket sits the part that keeps the daemon
from drowning, explained in full in
[the flow model](../how/flow-model.md). The conveyor belt has limited space at
every stage:

- **What is owed.** A `PeerQueue`
  ([`crates/ironbgpd/src/daemon/outbound_queue.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/outbound_queue.rs))
  lists the *prefixes* whose state at the peer may differ from the outbox,
  each once, however often it changes before it is sent. It stores prefixes,
  not messages.
- **Built at send time.** The pump (`pump_peer` in
  [`crates/ironbgpd/src/daemon/pump.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/pump.rs))
  builds each UPDATE from the Adj-RIB-Out *as it is when the message is
  handed over*. A prefix that changed three times while waiting goes out once,
  with its latest value.
- **The trolley.** Each session has an UPDATE queue of `UPDATE_CHANNEL` = 16
  messages
  ([`crates/ironbgp-session/src/transport/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/mod.rs)).
  The pump uses `try_send`: if the queue is full it stops, keeps everything
  still pending, and asks the event loop to wake it when there is room
  (`RoomRequest`, `LOW_WATER`). A prefix leaves the pending set only once the
  queue has *accepted* the UPDATE that carries it.
- **The kernel.** The session task writes to TCP, and the kernel is asked to
  hold at most 64 KiB of unsent data (`NOTSENT_LOWAT` in
  [`crates/ironbgp-session/src/transport/link.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/link.rs)).

Why so small? So the backlog stays in the daemon, where an urgent change can
**take turns** with a big table dump, instead of in a first-in-first-out
queue it cannot pass. The comment on `UPDATE_CHANNEL` records the reasoning.
The queue counts messages, not octets: with Extended Messages 16 UPDATEs can be
far more than 64 KiB
([#786](https://github.com/dbrucknr/ironbgp/issues/786)).

A full queue never ends a session. A peer that stops reading altogether is
closed by the session's `SendHoldTimer` (RFC 9687), in
[`crates/ironbgp-session/src/fsm/send_hold.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/send_hold.rs).
A *closed* queue means the session is over: its pending work is dropped, and
the next session starts from a fresh table walk.

## Step 5: a new neighbour gets the whole table (the paced walk)

When a session reaches Established, the peer has been sent nothing, so every
prefix in the Loc-RIB must be judged for it. ironbgp does not copy the
table to do this. It starts a **[table walk](../glossary.md#table-walk)**: a
cursor that visits prefixes in address order, a few at a time, under bounded
holds of the state lock
([ADR-022](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds),
code in
[`crates/ironbgpd/src/daemon/walk.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/walk.rs)).
Each visit runs the same `propagate_prefix` as step 2, so there is one rule
book, not two.

The pump only lets the walk run as far ahead as the session can take
(the module comment of `pump.rs`), and **walked prefixes and later changes take
turns**: every `WALK_RUN` UPDATEs of the walk are followed by one UPDATE of
later changes. A block originated during a three-million-route dump does not
wait for the dump to finish. When the last prefix of the initial walk for a
family has been accepted, that family's [End-of-RIB](../glossary.md#end-of-rib)
goes next, unless a controller replay is still open (chapter 6).

The same walk serves an export policy change (`ironbgp policy set-export`)
and a ROUTE-REFRESH request from the peer (RFC 2918).

**Known limits, stated plainly.** The separation of urgent and bulk work is
partial: one channel still carries every session's events
([the flow model: lanes](../how/flow-model.md#lanes-what-is-separated-today-and-what-is-not)).
And everything up to "the session's queue accepted it" is all the daemon can
see; what happens after the socket is chapter 6's subject.

## Exercises

### Exercise 1: read the checklist

Open `verdict_for` and `finish_export` in
[`crates/ironbgpd/src/outbound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/outbound.rs).
**Predict:** an eBGP peer is configured with no `export_default` and no export
policy terms. A route is originated with community `64496:666`. Which
`WithheldBy` reason applies, and what will that peer's outbox hold?

<details><summary>Answer</summary>

`WithheldBy::Export(NotSent::Policy)`. `resolve_export_default` returns
`Reject` for an eBGP peer with no setting (RFC 8212), so `Policy::evaluate`
returns `Decision::Reject`, and `finish_export` maps it to `NotSent::Policy`.
`apply_verdict` calls `AdjRibOut::withdraw`, which finds nothing, so the
result is `NoChange`: the outbox stays empty and no message is sent. The
community has nothing to do with it; `64496:666` is not a well-known one.

</details>

### Exercise 2: run the packing tests

```sh
cargo test -p ironbgpd --bin ironbgpd test_flush_
```

Before running, read `test_flush_same_attrs_batched_into_one_message` and
`test_flush_withdrawals_before_announces` in `outbound.rs`. **Predict:** how
many UPDATEs do three prefixes with identical attributes need? If one batch
holds an announcement and a withdrawal, which goes first?

<details><summary>Answer</summary>

The run ends with `test result: ok. 17 passed`. Three prefixes that share
attributes go in **one** UPDATE: `GroupingV4::push` keys groups by the encoded
attribute bytes. The withdrawal goes **first**: `UpdatePacker` drains its
`withdrawals` list before any attribute group. A route whose attributes differ
in any way (one with a NEXT_HOP, one without, in
`test_flush_different_attrs_two_messages`) needs its own UPDATE.

</details>

### Exercise 3: the label that policy cannot peel off

```sh
cargo test -p ironbgpd --bin ironbgpd well_known_egress_tests
```

**Predict:** the controller originates a block with `NO_EXPORT`. Does the
eBGP router get it? And if a peer sends ironbgpd a route with `NO_EXPORT`,
can an export policy that strips the label send it to the eBGP router?

<details><summary>Answer</summary>

Yes, and no. `finish_export` asks `received_restriction_applies` first,
before `export_policy.evaluate(&mut route)`. An originated route
(`PeerType::Local`) is never held back for its labels: the router gets it,
and keeps it inside its own AS. A learned route with `NO_EXPORT` is held back
from the eBGP router, whatever the policy does to the copy it edits. RFC 1997
puts the duty on whoever *received* the label. Until #695 the check ran on
the edited route, for every route, so an originated `NO_EXPORT` block never
reached the router.

</details>

### Exercise 4 (lab): watch an export policy change take signs down

*Needs the [containerlab tutorial](../tutorials/containerlab/index.md) lab
deployed, with the session Established (sections 3 and 4).* Originate the
blocking route from section 5 of the tutorial:

```sh
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

Then **predict** what FRR shows after you run:

```sh
ironbgp policy set-export 198.51.100.1 reject
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

Clean up afterwards with `ironbgp policy clear 198.51.100.1 export` (the
change is saved and would otherwise survive a restart) and
`ironbgp route withdraw 203.0.113.10/32`.

<details><summary>Answer</summary>

`% Network not in table`. The export default changes, a table walk re-runs
`propagate_prefix` for every prefix, the verdict becomes
`Export(NotSent::Policy)`, `apply_verdict` finds the route in the Adj-RIB-Out
and returns `Withdraw`, and FRR receives a withdrawal. The session stays up:
this is soft reconfiguration, not a reset. After `policy clear` the next walk
announces the route again.

</details>

## You've got it if you can…

- Name, in order, the checks `verdict_for` and `finish_export` apply, and say
  which one RFC 8212 is behind.
- Explain why the pump builds each UPDATE from the Adj-RIB-Out at send time,
  not from a copy made when the prefix changed.
- Say what happens to a route whose attributes do not fit in one UPDATE, and
  why that is a withdrawal rather than silence.

## Go deeper

- [A route's lifecycle](../how/route-lifecycle.md): the same path, told for one originated route.
- [The flow model](../how/flow-model.md): every stage, bound and metric between the Loc-RIB and the socket.
- [Communities and BLACKHOLE](../bgp/communities.md) and [Route reflection](../bgp/route-reflection.md).
- [Sessions and UPDATEs](../bgp/sessions-and-updates.md#what-an-update-carries): what is inside an UPDATE.
- ARCHITECTURE.md, [Outbound route path](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md#outbound-route-path).
