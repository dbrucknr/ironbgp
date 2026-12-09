# 3. A route's journey in

> **You'll need to know:** chapters 1 and 2 of this course, or
> [Sessions and UPDATEs](../bgp/sessions-and-updates.md). Every unfamiliar
> word links to the [glossary](../glossary.md).

**TL;DR**

1. An UPDATE from a peer is decoded and checked twice: once for broken bytes, once for well-formed content that the RFCs forbid.
2. What survives lands in that peer's Adj-RIB-In unchanged by policy; import policy then decides whether it becomes a candidate in the Loc-RIB.
3. A bad UPDATE almost never ends the session: RFC 7606 turns most errors into "treat this as a withdrawal".

**What you'll be able to do after this**

- Follow one UPDATE from the TCP socket to the Loc-RIB, naming the function at each step.
- Say which errors drop an attribute, which withdraw the routes, and which reset the session, and quote the RFC clause for each.
- Explain why an eBGP route arrives with no LOCAL_PREF, and why an eBGP peer with no policy contributes nothing.
- Find where RPKI origin validation and the max-prefix limit act on received routes.

## The picture: the mail room

Chapter 1 described an [UPDATE](../glossary.md#update) as a bundle of road
signs ("to reach 198.51.100.0/24, go via me"), and the
[RIBs](../glossary.md#rib) as filing trays. This chapter follows one envelope
of signs through the mail room.

```text
 peer's TCP stream
        │
        ▼
 ┌──────────────┐   1. Open the envelope: is it even readable?
 │  front desk  │      (decode, RFC 7606 sorting of damaged attributes)
 │  (session)   │      Only a session in Established may hand mail inward.
 └──────┬───────┘
        │ one conveyor belt for all peers (256 slots)
        ▼
 ┌──────────────┐   2. Inspect the contents: well formed, but allowed?
 │  inspection  │      AS loop, AS 0, AS_SET, bad next hop, LOCAL_PREF
 │  (daemon)    │      from outside, families not negotiated
 └──────┬───────┘
        ▼
 ┌──────────────┐   3. File a copy in this neighbour's INBOX tray
 │ Adj-RIB-In   │      (kept even if rejected below, so policy can be re-run)
 └──────┬───────┘
        ▼
 ┌──────────────┐   4. The clerk with the rule book: accept or reject,
 │import policy │      possibly editing the copy (first matching rule wins)
 └──────┬───────┘
        ▼
 ┌──────────────┐   5. Into the MASTER tray among the other neighbours'
 │   Loc-RIB    │      signs for the same place; the tie-break ladder
 └──────┬───────┘      (chapter 4) picks one
        ▼
   best path changed? ──▶ kernel FIB, other peers' outboxes (chapter 5)
```

Two ideas carry the whole chapter:

- **The inbox keeps the envelope, the master tray keeps the decision.** The
  [Adj-RIB-In](../glossary.md#adj-rib-in) holds what the peer said; the
  [Loc-RIB](../glossary.md#loc-rib) holds what this speaker decided to use.
- **A new sign from the same neighbour for the same place always replaces the
  old one**, even when the new one is rejected. RFC 4271 §9: the new route
  "SHALL replace the older route in the Adj-RIB-In, thus implicitly withdrawing
  the older route from service." A surprising number of bugs in BGP
  implementations come from forgetting the second half of that sentence.

## Step 1: the front desk (pathvector-session)

**Framing.** BGP runs over TCP, which delivers a stream of bytes, not
messages. The codec cuts the stream into messages using the 19-byte header
(16-byte marker, 2-byte length, 1-byte type, RFC 4271 §4.1):
[`crates/pathvector-session/src/framing/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/framing/mod.rs),
`BgpCodec`'s `fn decode`. It hands each complete frame to
`BgpMessage::decode_with_limit_and_caps` in
[`crates/pathvector-session/src/message/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/message/mod.rs),
with two facts about the session the bytes alone cannot reveal: whether AS
numbers are 2 or 4 bytes wide (RFC 6793), and whether the sender is an
internal or external peer.

**Sorting damaged attributes.** A [path attribute](../glossary.md#path-attribute)
is one labelled field of an UPDATE (ORIGIN, AS_PATH, NEXT_HOP, communities and
so on). Before 2015, RFC 4271 §6.3 said almost any bad attribute meant sending
a [NOTIFICATION](../glossary.md#notification) and closing the session, which
drops every route the peer sent, not only the broken one. RFC 7606 revised
that. It defines three reactions, and the decoder tags each broken attribute
with one of them (`AttributeErrorPolicy` in
[`crates/pathvector-session/src/message/update.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/message/update.rs)):

| Reaction | What it does (RFC 7606 §2) | Example in pathvector |
|---|---|---|
| [Attribute discard](../glossary.md#attribute-discard) | drop the bad attribute, keep processing the UPDATE | AS 0 in AGGREGATOR (RFC 7607 §2), `as_rules.rs` |
| [Treat-as-withdraw](../glossary.md#treat-as-withdraw) | handle every route the UPDATE announces "as though all contained routes had been withdrawn" | AS 0 or an AS_SET in AS_PATH (RFC 7607, RFC 9774) |
| Session reset | send a NOTIFICATION, close the session | MP_REACH_NLRI appearing twice (RFC 7606 §3(g)) |

If an UPDATE has a damaged attribute, the decoder returns
`BgpMessage::MalformedUpdate` instead of `BgpMessage::Update`. That value is
only data. The decision is made in one place,
`UpdateRecovery::classify` in
[`crates/pathvector-session/src/fsm/recovery.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/recovery.rs),
in this order:

1. any session-reset error wins (RFC 7606 §3(h), "the approach with the
   strongest action MUST be used");
2. a treat-as-withdraw error in an UPDATE that announces no routes but carries
   other attributes is escalated to a session reset, because there is nothing
   to withdraw and "we cannot be confident that the NLRI have been successfully
   parsed" (RFC 7606 §5.2);
3. otherwise treat-as-withdraw, which `make_treat_as_withdraw` performs by
   rewriting the UPDATE into a withdrawal-only one;
4. otherwise attribute discard.

**Only an Established session may pass mail inward.** The finite state machine
([FSM](../glossary.md#finite-state-machine-fsm), chapter 2) applies RFC 4271
§8.2.2's per-state rules *before* any recovery. An UPDATE in `Established`
becomes `FsmOutput::RouteUpdate` (`fn accept_update` in
[`crates/pathvector-session/src/fsm/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/mod.rs)),
which also restarts the hold timer: every UPDATE counts as "still there?" on
the phone line. The session task turns that into
`SessionEvent::RouteUpdate(UpdateMessage)` in
[`crates/pathvector-session/src/transport/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/transport/mod.rs).

## Step 2: onto the shared conveyor belt

Each peer's session runs in its own task. A small forwarding task per peer,
`fn forward_events` in
[`crates/pathvectord/src/daemon/event_loop/forward.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/event_loop/forward.rs),
copies its events onto **one** channel shared by every peer. `fn build_daemon`
in
[`crates/pathvectord/src/daemon/bootstrap.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/bootstrap.rs)
creates it with room for 256 events. When the belt is full, `send` waits,
the session stops reading its socket, and TCP slows the peer down. This is the
back-pressure that [the flow model](../how/flow-model.md) describes and
chapter 8 returns to.

The event loop takes an event, plus whatever is already queued behind it, and
applies them under one write lock: `fn on_session_events` in
[`crates/pathvectord/src/daemon/event_loop/batch.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/event_loop/batch.rs).
It stops taking *more* events once it has held the lock for
`MAX_BATCH_HOLD` (10 ms), so management API reads are not starved. Events stay
in order, so one peer's UPDATEs are always applied in the order it sent them.

## Step 3: inspection (pathvectord)

`DaemonState::on_route_update` in
[`crates/pathvectord/src/daemon/route.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/route.rs)
is the entry point. In order:

1. **Is this session still one we listen to?** `fn update_peer_type` returns
   `None` for a session that is closing, being removed, or not registered; the
   UPDATE is then ignored entirely.
2. **Families the session did not agree to.** An
   [address family](../glossary.md#address-family) is the kind of address a
   route is for, such as IPv4 unicast or IPv6 unicast; the two sides agree on
   them in OPEN (chapter 2). Routes for a family the session did not negotiate
   are discarded and counted (`family_gate::split` in
   [`family_gate.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/family_gate.rs);
   [ADR-057](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-057--routes-of-a-family-the-session-did-not-negotiate-are-discarded-and-counted)).
3. **End-of-RIB.** An empty UPDATE (IPv4) or one with only an empty
   MP_UNREACH_NLRI (IPv6) is the [End-of-RIB](../glossary.md#end-of-rib) marker
   (RFC 4724 §2), handled here and not as routes. Chapter 7 covers it.
4. **Route-reflection loops**, only when this speaker is a
   [route reflector](../glossary.md#route-reflector) and the peer is internal
   (RFC 4456 §8).
5. **The real work**: `fn process_update`, in the same file.

`process_update` reads every attribute once and applies these rules. Each is
there because an RFC says so, and each has a test you can run.

| Check | What happens | Clause | Where |
|---|---|---|---|
| LOCAL_PREF from an external peer | ignored: the route is built without it | RFC 4271 §5.1.5 "MUST be ignored" (RFC 5065 §5.2 exempts confederation members) | match arm `PathAttribute::LocalPref(lp) if matches!(peer_type, Internal \| ConfedMember)` |
| ORIGINATOR_ID / CLUSTER_LIST from a non-internal peer | ignored | RFC 7606 §7.9, §7.10 | arms guarded by `peer_type == PeerType::Internal` |
| ORIGIN or AS_PATH missing; NEXT_HOP missing for classic IPv4 NLRI | treat-as-withdraw, no NOTIFICATION | RFC 7606 §3(d) | "missing well-known mandatory attribute" block |
| ...the same, but the UPDATE announces nothing | session reset | RFC 7606 §5.2 | same block, `else` branch |
| AS 0 in AS_PATH; an AS_SET | treat-as-withdraw | RFC 7607 §2; RFC 9774 §3 | `IngressGate::check_as_path` |
| Our own AS in AS_PATH (a loop) | route kept in the inbox but **ineligible**: no Loc-RIB candidate | RFC 4271 §9.1.2 | `IngressDrop::AsLoop` |
| NEXT_HOP not a valid host address (0.0.0.0, loopback, multicast, broadcast) | treat-as-withdraw | RFC 4271 §6.3 amended by RFC 7606 §3(e) | `IngressGate::check_next_hop` |
| NEXT_HOP is our own address (IPv4: our address on that session; IPv6: the configured `local_ipv6`) | ineligible | RFC 4271 §6.3 | `IngressDrop::NextHopOwnAddress` |
| Unrecognised optional transitive attribute | kept and passed on later | RFC 4271 §5 | `PathAttribute::Unknown` arm |

The checks on AS_PATH and next hop live in
[`crates/pathvectord/src/daemon/ingress.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/ingress.rs)
as pure functions with no RIB access: `IngressGate` returns an `IngressDrop`,
and `IngressDrop::disposition` says what must happen. *Treat-as-withdraw*
removes the peer's route from both trays. *Ineligible* keeps the new route in
the inbox (so a later policy change re-judges it the same way) but leaves the
peer with no candidate in the master tray.

> **Subtle, and worth saying out loud.** The Adj-RIB-In is described as "what
> the peer sent", but it is what the peer sent *after* the receive-side rules
> above. An eBGP route is stored with no LOCAL_PREF, because the attribute was
> ignored on arrival. This matters if you compare pathvector's stored routes
> with a packet capture.

**Max-prefix** runs after the UPDATE is applied, in `apply_update`: if the
peer's Adj-RIB-In for a family now holds more routes than its configured
limit, pathvectord deletes the connection's routes and sends a Cease
NOTIFICATION, "Maximum Number of Prefixes Reached" (RFC 4486 §4), wrapped in a
Hard Reset when both sides negotiated RFC 8538's N bit (`fn max_prefix_cease`
in
[`max_prefix_cease.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/max_prefix_cease.rs)). The count is
the *inbox*, so routes rejected by import policy count towards it.

## Step 4: the inbox and the rule book

For each announcement that passes inspection, `fn import_announcement` in
[`crates/pathvectord/src/daemon/import.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/import.rs)
does three things in a fixed order:

```text
 classify (pure)          ──▶  ImportDecision: Accepted | Rejected
                                                | Blackhole | BlackholeDenied
 adj_rib_in.insert(raw)   ──▶  the inbox always gets the pre-policy route
 decision.apply(...)      ──▶  Accepted: LocRib::insert
                               anything else: LocRib::withdraw for this peer
```

The last line is the RFC 4271 §9 rule from "The picture": a rejected
replacement still removes the peer's older route. The `ImportDecision` type is
marked `#[must_use]` with a message naming the bug it prevents (issue #80: a
dropped `Rejected` left the superseded route selected and advertised).

**Import policy** is the rule book: an ordered list of *terms*, each a
condition and an action, plus a default.
`Policy::evaluate` in
[`crates/pathvector-policy/src/term.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-policy/src/term.rs)
walks the terms in order. The first term whose action returns `Accept` or
`Reject` decides; an action returning `Next` (for example "set LOCAL_PREF to
200, then carry on") keeps its edits and moves to the next term. If nothing
decides, the default applies. Policy runs on a *copy* of the route
(`ImportDecision::evaluate_policy`), so the inbox keeps the original.

**No policy means no routes, for eBGP.** An
[eBGP](../glossary.md#ebgp-and-ibgp) peer (one in a different AS) with no
`import_default` configured gets a default of `Reject`; an iBGP peer gets
`Accept`. That is RFC 8212 §3, implemented by `fn resolve_import_default` in
[`crates/pathvectord/src/daemon/peering.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/peering.rs).
The containerlab tutorial's speaker sets `import_default = "reject"`
explicitly, because it is meant to learn nothing.

**RPKI origin validation** is a policy term, not a separate stage.
[RPKI](../glossary.md#rpki) lets an address holder publish which AS may
originate its prefixes ([ROAs](../glossary.md#roa)). With
`[daemon.rpki] reject_invalid` set, `fn install_rov_import_term` (same file)
appends a term that rejects routes whose origin is RFC 6811 "Invalid"; Valid
and NotFound routes fall through to the default. When the ROA set changes,
`fn reapply_import_policy` in `import.rs` re-runs every peer's inbox through
the same classification. That re-run is *soft reconfiguration*: re-judging
stored routes without asking the peer to send them again.

**BLACKHOLE requests** take a different path inside `ImportPipeline::classify`:
a route carrying the [BLACKHOLE](../glossary.md#blackhole) community is judged
only by the session's BLACKHOLE agreement (RFC 7999 §3.3), never imported as an
ordinary route. [Communities and BLACKHOLE](../bgp/communities.md) has the
details.

## Step 5: the master tray, and what happens next

`LocRib::insert` in
[`crates/pathvector-rib/src/loc_rib.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/src/loc_rib.rs)
stores the route as this peer's candidate for the prefix (replacing its older
one), runs best-path selection for that prefix, and returns a
`BestPathChange`: `Announced`, `Withdrawn` or `Unchanged`. Chapter 4 is about
the selection itself.

Back in `apply_update`, only prefixes whose best path changed move on:

- `program_fib_v4` / `program_fib_v6` in
  [`crates/pathvectord/src/daemon/fib.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/fib.rs)
  hand the change to the kernel [FIB](../glossary.md#fib) writer (when
  `fib_install` is on);
- `propagate_to_all_peers` offers the new best to every other established
  peer's outbox. That is chapter 5.

An UPDATE that changes nothing about any best path sends nothing to anyone.
RFC 4271 §9.2 asks for exactly this, and it keeps a full-table load from
costing one outbound decision per peer per prefix.

## Exercises

### Exercise 3.1: LOCAL_PREF from outside

**Predict.** An eBGP peer sends a route with LOCAL_PREF 4294967295, the
largest possible value. What LOCAL_PREF does the route have in the Loc-RIB?

**Check.**

```console
$ CARGO_BUILD_JOBS=4 cargo test -p pathvectord --bin pathvectord -- test_local_pref_ignored_from_ebgp_peer
running 1 test
test daemon::tests::handle_update_basics::test_local_pref_ignored_from_ebgp_peer ... ok
```

Then read the test in
[`crates/pathvectord/src/daemon/tests/handle_update_basics.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/tests/handle_update_basics.rs).

<details><summary>Answer</summary>

None at all: `route.local_pref == None`. The attribute is ignored when
`process_update` reads it, so it never reaches the Adj-RIB-In or the Loc-RIB
(RFC 4271 §5.1.5). For best-path selection a missing LOCAL_PREF counts as
100 (chapter 4), so the peer gains nothing by sending a huge value. The next
test in the same file, `test_local_pref_honored_from_ibgp_peer`, is the
control: from an iBGP peer the value is kept.

</details>

### Exercise 3.2: same mistake, two different reactions

**Predict.** Two UPDATEs are both missing ORIGIN, a well-known mandatory
attribute. UPDATE A announces `10.0.0.0/8`. UPDATE B carries an AS_PATH and
announces nothing. Which one closes the session?

**Check.**

```console
$ CARGO_BUILD_JOBS=4 cargo test -p pathvectord --bin pathvectord -- missing_origin_treated_as_withdraw_no_notification missing_nlri_update_with_attributes_resets_session
running 2 tests
test daemon::tests::missing_mandatory_attributes::missing_nlri_update_with_attributes_resets_session ... ok
test daemon::tests::missing_mandatory_attributes::missing_origin_treated_as_withdraw_no_notification ... ok
```

<details><summary>Answer</summary>

B closes the session; A does not. A is treat-as-withdraw (RFC 7606 §3(d)):
`10.0.0.0/8` from this peer is withdrawn and the session stays up. B has no
reachable routes to withdraw, so RFC 7606 §5.2 requires a session reset, with
a NOTIFICATION "UPDATE Message Error / Missing Well-known Attribute". Both
branches are in `process_update`, in the block headed "RFC 7606 §3(d)".

</details>

### Exercise 3.3: loop or treat-as-withdraw?

**Read** `IngressDrop::disposition` in
[`crates/pathvectord/src/daemon/ingress.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/ingress.rs).

**Predict.** A peer has an accepted route for `198.51.100.0/24`. It then sends
a replacement for the same prefix whose AS_PATH contains our own AS (64496).
Afterwards, (a) is anything in that peer's Adj-RIB-In for the prefix, and (b)
is anything in the Loc-RIB from that peer? Now answer the same for a
replacement whose AS_PATH contains an AS_SET.

**Check** by running the unit tests beside it:

```console
$ CARGO_BUILD_JOBS=4 cargo test -p pathvectord --bin pathvectord -- daemon::ingress::tests
```

(11 tests at the time of writing, all `ok`.)

<details><summary>Answer</summary>

- AS loop: `Disposition::Ineligible`. (a) Yes: the looped route replaces the
  old one in the inbox (RFC 4271 §9). (b) No: it is not a candidate (RFC 4271
  §9.1.2), so the peer's old candidate is gone too.
- AS_SET: `Disposition::TreatAsWithdraw` (RFC 9774 §3). (a) No and (b) no: the
  route is handled as a withdrawal and leaves both tables.

In both cases the old route is no longer used. They differ only in whether
the new route stays in the inbox, where a re-run of import policy would see
it, and would reject it again through `ImportPipeline::classify_gated`.

</details>

### Exercise 3.4 (lab): why the speaker learns nothing

Needs the [containerlab tutorial](../tutorials/containerlab/index.md) lab
deployed, with `PATHVECTOR_ADDRESS` set as in its step 3.

**Predict.** In `pathvector peer list`, the `RCV` column counts routes in the
peer's Adj-RIB-In (before policy) and `ACC` counts this peer's routes that are
currently the best path in the Loc-RIB (`prefixes_received` and
`prefixes_accepted` in
[`proto/pathvector/v1/management.proto`](https://github.com/dbrucknr/pathvector/blob/main/proto/pathvector/v1/management.proto)). With the lab
as shipped, what are they for the router `198.51.100.1`? Name *two*
independent reasons. Hints: `lab/frr-block/router/frr.conf` (look for
`PV-OUT`) and `lab/common/speaker/pathvectord.toml`.

**Check.**

```console
$ pathvector peer list
```

<details><summary>Answer</summary>

Both are `0` (the tutorial shows `RCV 0  ACC 0`). Reason one: FRR's outbound
route-map `PV-OUT` has a single `deny 100` entry, so the router never sends a
route, and the inbox stays empty. Reason two: even if it did, the speaker's
peer sets `import_default = "reject"`, and it has no terms, so every route
would land in the inbox (`RCV` would rise) but none would become a candidate,
let alone a best path (`ACC` would stay 0). Without that line the result would be the same for this eBGP
peer: the RFC 8212 default is `Reject`. FRR's `PV-IN-V4` route-map is the
router's own import policy, with the same shape as pathvector's: an ordered
list where the first matching entry decides (`permit 10`, then `deny 100` as
the catch-all).

</details>

## You've got it if you can…

- Draw the five steps from socket to Loc-RIB and name one function at each (`BgpCodec::decode`, `UpdateRecovery::classify`, `forward_events`, `process_update`, `import_announcement`, `LocRib::insert`).
- Explain, with RFC 4271 §9, why a *rejected* replacement route must still remove the peer's older route, and point to the type that makes forgetting this a compile warning.
- Given an error (missing ORIGIN, AS_SET, duplicate MP_REACH_NLRI, AS loop), say whether pathvector discards the attribute, treats the routes as withdrawn, marks them ineligible, or resets the session.

## Go deeper

- [Sessions and UPDATEs](../bgp/sessions-and-updates.md), especially "UPDATE errors: RFC 4271 §6.3 as amended by RFC 7606".
- [Receiving routes](../how/inbound.md) and [A route's lifecycle](../how/route-lifecycle.md).
- [The flow model](../how/flow-model.md) for the event channel and batching.
- [RPKI and origin validation](../bgp/rpki.md); [Communities and BLACKHOLE](../bgp/communities.md).
- The [pathvector-rib caller contract](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/README.md#caller-contract): which checks the RIB leaves to the daemon, and where the daemon does each.
