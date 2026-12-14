# A route's lifecycle

> **You'll need to know:** [Start here](../start/index.md), and the terms
> [origination](../glossary.md#origination), [Loc-RIB](../glossary.md#loc-rib),
> [Adj-RIB-Out](../glossary.md#adj-rib-out), [UPDATE](../glossary.md#update) and
> [FIB](../glossary.md#fib).

**In short.** A [controller](../glossary.md#controller) asks ironbgpd to
originate a route. ironbgpd puts it in its table of chosen routes (the
Loc-RIB), decides for each connected peer whether and how to send it (the
Adj-RIB-Out), writes it into a BGP UPDATE on that peer's session, and the
receiving router installs it in its forwarding table. Withdrawing the route
retraces the same steps with a withdrawal.

```text
 controller                 ironbgpd                                   router
 ──────────  ┌──────────────────────────────────────────────────────┐  ──────────
             │ 1 gRPC          2 Loc-RIB         3 Adj-RIB-Out      │
 Originate ─▶│ OriginationSvc ─▶ best path ──┬─▶ peer A: export ─┐  │
 Route       │ (validate,        per prefix  │   policy, NEXT_HOP │  │
             │  write lock)                  └─▶ peer B: …        │  │
             │                                                    ▼  │
             │                    4 session task: queue, encode, write│──▶ 5 router's
             │                      UPDATE on the TCP connection     │     Adj-RIB-In →
             └──────────────────────────────────────────────────────┘     best path → FIB
```

## How it works

The steps below follow one IPv4 route; IPv6 takes the same path through the
`_v6` versions of each function. File names are where to read the code.

### 1. The API call

`OriginationService/OriginateRoute` (or the batch `OriginateRoutes`) arrives
over gRPC (`crates/ironbgpd/src/grpc.rs`, `originate_route`). The request is parsed
and validated, then the handler takes the daemon state's write lock. If the
caller asked for an exact next hop that some established peer would not be
sent, the call fails with `FAILED_PRECONDITION` and nothing is originated
([ADR-018](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit)).
A batch is refused all or nothing: every entry is checked before any is
applied. It is then applied in request order, at most 4,096 entries or 2 ms
per hold of the lock, so a single change made meanwhile waits for one hold,
not the whole batch; other readers can see part of a batch until it is done
([ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic)).

**With `forwarding_state_after_crash = "store"`**, one more step comes first: the
change is appended to the originated-route store and flushed to disk
(`fdatasync`) before the route is applied (`journal.persist` in
`grpc.rs`; `crates/ironbgpd/src/originated_store.rs`). A withdrawal is
written after it is applied. Either way the store never holds less than the
Loc-RIB, so it can serve as evidence, after a crash, of what peers could have
been sent. A failed write does not refuse the change: the store is
invalidated and the next start does not claim preserved forwarding state
([ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store);
[Restart and persistence](restart.md)). Without the setting there is no
store and no disk write.

### 2. Into the Loc-RIB

`DaemonState::originate_routes` (`crates/ironbgpd/src/daemon/origination.rs`)
inserts the route into the Loc-RIB under a reserved peer identity for local
routes ([ADR-003](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-003--local_origin_peer-sentinel-for-originated-routes)),
so it competes in the same [best-path](../glossary.md#best-path) selection as
routes learned from peers. Originated routes skip import policy. Routes with
equal attributes share one stored copy
([ADR-025](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-025--originated-routes-share-one-attribute-set-per-distinct-value)).
`WatchRoutes` subscribers are told what the table now holds for the prefix,
which may be a learned route if that one wins.

### 3. Per peer: the Adj-RIB-Out

For every established peer, the daemon prepares the outbound form of the best
route (towards an [eBGP](../glossary.md#ebgp-and-ibgp) peer, for example, it
prepends the local AS and by default sets the [next hop](../glossary.md#next-hop)
to its own session address), applies that peer's export policy, and compares
the result with what the peer was last sent (`crates/ironbgp-rib/src/adj_rib_out.rs`).
Only a change produces a message: an announcement if the route is accepted and
new or different, a withdrawal if it was sent before and is now rejected or
gone. Export policy for eBGP peers rejects by default (RFC 8212) unless the
peer's configuration accepts. The full sequence is ARCHITECTURE.md's
[Outbound route path](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md#outbound-route-path).

### 4. On the wire

Pending changes wait in the daemon, in the peer's outbound queue
(`crates/ironbgpd/src/daemon/outbound_queue.rs`), and are packed into UPDATE
messages and handed to the peer's session task over a queue of 16 UPDATEs
(`UPDATE_CHANNEL`, `crates/ironbgp-session/src/transport/mod.rs`). The queue
is kept that small on purpose: it is first in, first out, so a change made
during a table dump waits behind everything already in it, and the rest of
the dump waits in the daemon, where later changes take turns with it. A full
queue is back-pressure, not an error: the daemon waits for room and counts
it in `ironbgpd_bgp_outbound_queue_full_total`
([The flow model](flow-model.md)). The session task encodes them
(`ironbgp-session`) and writes them to the TCP connection, interleaved with
KEEPALIVEs and timers. When a peer has just connected, the whole table is sent
as a paced walk in prefix order with bounded lock holds
([ADR-022](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds)),
followed by [End-of-RIB](../glossary.md#end-of-rib); a change made during that
walk is still sent.

### 5. At the router

The router stores the UPDATE in its Adj-RIB-In for ironbgpd, applies its own
import policy, runs its own best-path selection and, if the route wins,
installs it in its FIB. What it then does with the traffic depends on the
route's next hop and the router's configuration, for example a
[discard route](../glossary.md#discard-route). None of this is under
ironbgp's control.

### Withdrawing

`WithdrawOriginatedRoute` removes the route from the Loc-RIB. If no other route
for the prefix remains, step 3 finds that each peer was sent something and now
should be sent nothing, and step 4 sends a withdrawal. If a learned route for
the same prefix remains, peers are sent that one instead.

### What is not kept

Originated routes live in memory: the API answers `persistence: EPHEMERAL`,
and a daemon restart starts with an empty table. A controller replays them
after a restart, and `replay_timeout` can hold sessions until it has
([crates/ironbgpd/PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes)).
The originated-route store above does not change this: a start reads it only
as evidence for the Graceful Restart Forwarding State bit, and never puts its
routes back in the table or sends them to a peer
([Restart and persistence](restart.md)).

## The precise rules

- Next hop toward eBGP peers: RFC 4271 §5.1.3, and ironbgp's default and
  opt-in preservation in ADR-018 and `peer add --originated-next-hop-v4/-v6`.
- AS_PATH on advertisement: RFC 4271 §5.1.2. Decision process: RFC 4271 §9.1.
- Default export rejection for eBGP: RFC 8212.
- End-of-RIB: RFC 4724 §2.
- How ironbgp meets each clause, with tests: the
  [RFC compliance tables](../gen/rfc/index.md), especially
  [ironbgpd](../gen/rfc/ironbgpd.md) and
  [ironbgp-rib](../gen/rfc/ironbgp-rib.md).
