# Architecture Decision Records

Decisions that shaped the codebase — what was chosen, what was rejected, and why.
Each entry is written after the fact so the rationale doesn't rot in git commit messages.

---

## ADR-001 — Policy engine dispatch: `Vec<Box<dyn EvaluateTerm>>` vs generics

**Date:** 2026-05  
**Status:** Accepted

### Context

The policy engine (`pathvector-policy`) evaluates a sequence of Terms against a mutable
route. Terms consist of heterogeneous Conditions and Actions. The two dispatch options were:

- **Static (generics / enum dispatch):** `Term<C, A>` where `C` and `A` are concrete types;
  callers either use a closed enum or a monomorphized generic.
- **Dynamic (`dyn` trait objects):** `Vec<Box<dyn EvaluateTerm<R>>>` — allows arbitrary
  condition/action combinations without recompilation.

### Decision

Dynamic dispatch (`dyn EvaluateTerm`) was chosen.

### Rationale

BGP policy is **control-plane**, not data-plane. A policy is evaluated once per received
route (on UPDATE receipt) — not per forwarded packet. The vtable overhead of a single
indirect call is ~1–3 ns. At 1,000 routes/second (an aggressive BGP convergence event)
the entire policy engine overhead is under 1 µs. There is no measurable difference between
static and dynamic dispatch at this call rate.

Dynamic dispatch enables callers to compose conditions and actions at runtime without
knowing the concrete types at compile time, which is essential for a policy engine that
needs to be configurable (from config files, from gRPC) without recompilation.

### Consequences

- No vtable overhead concern in practice.
- Policy terms are heap-allocated (`Box`). At typical policy sizes (1–50 terms) this is
  one allocation per term at policy construction time — not per evaluation.
- A future enum-based closed set of built-in conditions/actions could eliminate the heap
  allocs entirely if benchmarks ever justify it. The `EvaluateTerm` trait boundary makes
  this a drop-in replacement.

---

## ADR-002 — RibSnapshot: `Arc::make_mut` copy-on-write for gRPC/event-loop isolation

**Date:** 2026-06-11  
**Status:** Accepted (with known follow-on, see ADR-002b)

### Context

`DaemonState` is protected by `Arc<RwLock<DaemonState>>`. The BGP event loop holds the
write lock to process incoming UPDATEs; gRPC management handlers hold the read lock while
iterating the RIB for `ListRoutes`, `GetBestRoute`, etc.

At internet scale (~950k IPv4 prefixes) a `ListRoutes` call iterates the full table in
several milliseconds. During that window the write lock cannot be acquired — every incoming
BGP UPDATE from every peer is queued. This creates hold-timer pressure: peers waiting for
their KEEPALIVEs to be processed may drop the session.

### Decision

Split the read-heavy state (`LocRib`, `originated_routes`, peer metadata, derived counts)
into a new `RibSnapshot` struct held behind `Arc<RibSnapshot>` inside `DaemonState`.

- **gRPC handlers:** call `state.read().await.snapshot()` → gets an `Arc` clone
  (O(1) atomic refcount increment), releases the outer `RwLock` immediately, then iterates
  the snapshot without holding any lock.
- **BGP event loop:** mutates via `Arc::make_mut(&mut self.rib)` — when refcount is 1
  (no concurrent gRPC readers) this is a zero-cost in-place mutation; when refcount > 1
  (a gRPC call is in-flight) it performs a deep clone of `RibSnapshot` before mutating.
- **Write-heavy fields** (`adj_ribs_in`, `adj_ribs_out`) stay directly on `DaemonState`
  since they are mutated on every UPDATE and benefit from no read-sharing.
- **Derived counts** (`prefixes_received`, `prefixes_advertised`) are synced into
  `RibSnapshot` via `sync_received` / `sync_advertised` after each mutation so gRPC can
  read them from the snapshot without accessing `adj_ribs_in/out`.

### Why `Arc::make_mut` over a plain `RwLock<RibSnapshot>`

A nested `RwLock<RibSnapshot>` would still block: the event loop would need a write lock
on the inner `RwLock` while gRPC holds a read lock, reproducing the original contention.
`Arc::make_mut` avoids any inner lock — the CoW only triggers when the outer refcount is
actually elevated, which happens only during the brief window of an active gRPC call.

### RFC correctness impact

**None.** All RFC 4271 protocol state machine logic (`on_established`, `on_route_update`,
`on_terminated`, best-path selection, export policy application) is unchanged. The
`RibSnapshot` split is purely a concurrency optimization for the management plane. The BGP
data path remains serial under the event loop write lock — this is correct per RFC 4271
§8.1 (FSM events are processed one at a time).

### Consequences

- Resolves performance items 4 and 5 from TODO.md.
- The CoW copy cost (deep clone of `RibSnapshot`) is O(N routes). This triggers only when
  a `ListRoutes` gRPC call is active simultaneously with a BGP UPDATE. At a 1 req/s
  management-plane rate and BGP update rates of ~10k routes/s during convergence, the
  probability of contention is low.
- `LocRib::Clone` required adding `Clone` to `RouteMap` in the `routemap` crate. Done
  via `#[derive(Clone)]` on `RouteMap<A, V>` and `TbNode<V>` (both are `Vec`-backed,
  derivation is correct).

### Known concern: CoW under long-lived gRPC streams

`Arc::make_mut` is the right primitive here — not `arc-swap`. `arc-swap` requires cloning
the full snapshot on *every* write (clone → mutate → swap pointer), so BGP UPDATE processing
would always be O(N routes). `Arc::make_mut` is O(1) in the common case and only pays the
clone cost when a snapshot Arc is actually held concurrently — strictly better for a
write-heavy event loop with rare management reads.

The remaining concern is a future long-lived streaming gRPC handler (e.g. `WatchRoutes`)
that retains a snapshot `Arc` across `await` points, turning every concurrent UPDATE into
a full RIB clone. The mitigation: streaming handlers must drop the snapshot before their
first yield point. Watch handlers already do this correctly — each event is carried by
the broadcast channel, not by a retained snapshot reference. New streaming RPCs must be
audited for this before merging.

---

## ADR-003 — `LOCAL_ORIGIN_PEER` sentinel for originated routes

**Date:** 2026-06-09  
**Status:** Accepted

### Context

Routes injected via the origination API (`OriginateRoute` gRPC) need a `PeerId` to
participate in `LocRib` best-path selection alongside peer-learned routes. Options:

- **Separate code path:** skip `LocRib` for originated routes; apply a priority rule.
- **Sentinel PeerId:** use a reserved address (`0.0.0.0`) as the peer identity for all
  locally originated routes. They compete in normal RFC 4271 best-path selection.

### Decision

Sentinel `PeerId` (`Ipv4Addr::new(0, 0, 0, 0)`, constant `LOCAL_ORIGIN_PEER`).

### Rationale

Keeping originated routes in the same `LocRib` best-path pipeline:
- Maintains one code path for RIB reads, export policy, UPDATE generation.
- Correctly handles the case where a peer-learned route and an originated route compete
  for the same prefix — RFC 4271 best-path rules apply, which is the correct behavior.
- Import policy is **not** applied to originated routes — they bypass `AdjRibIn` and go
  directly into `LocRib`. This matches GoBGP `TABLE_TYPE_GLOBAL` semantics: the caller
  asserts the route is correct as injected.

### Consequences

- `0.0.0.0` must never be a real peer address. This is enforced by `bgp_id` validation
  (RFC 4271 §6.2 requires a non-zero BGP Identifier) and by the fact that `0.0.0.0` is
  not a valid unicast router address.
- `peer_address = "0.0.0.0"` appears in `ListRoutes` output for originated routes,
  distinguishing them from peer-learned routes.

---

## ADR-004 — Static dispatch throughout the BGP data path

**Date:** 2026-06  
**Status:** Accepted

### Context

All hot-path functions in `pathvectord` (`propagate_prefix`, `handle_update`,
`flush_updates`, `prepare_outbound`) could have been written as trait methods with dynamic
dispatch or as generic functions monomorphized at compile time.

### Decision

Concrete monomorphic functions taking `Ipv4Addr`-specialized types. No generics, no trait
objects in the BGP event loop.

### Rationale

The implementation is dual-stack (IPv4 and IPv6). Generics were introduced when IPv6 support
was added — `LocRib<A>`, `AdjRibIn<A>`, `AdjRibOut<A>` are all generic over `IpAddress`.
The outbound pipeline has parallel `propagate_prefix` / `propagate_prefix_v6` functions in
`pathvectord/src/outbound.rs` rather than a single generic function, because the wire format
differs substantially (MP_REACH_NLRI vs traditional NLRI fields) and the additional
abstraction would obscure the protocol differences without simplifying the code.

The only `dyn` usage in the data-adjacent path is:
- `Pin<Box<dyn Stream<...>>>` in tonic streaming handlers — required by tonic's trait
  definition, unavoidable.
- `Vec<Box<dyn EvaluateTerm<R>>>` in the policy engine — see ADR-001.

### Consequences

- Zero vtable overhead in the BGP event loop.
- The concrete types made the required IPv6 changes obvious when they were added.

---

## ADR-005 — A routing table of its own requires `next_hop_table`

**Date:** 2026-12-01  
**Status:** Accepted

### Context

`fib_table` used to be both the table BGP routes are installed into and the only table
`NEXT_HOP` was resolved against, so an empty table of its own held back routes the host
could forward (issues #300 and #186). `next_hop_table` now names the resolving table.

### Decision

A `fib_table` other than 254 or 0 requires `next_hop_table`; without it the daemon does not
start. With `fib_table` 254 or 0, an unset `next_hop_table` is the same as `fib_table`.

The refusal comes before anything is touched, and applies whether or not routes are
installed (`fib_install = false`, or a host other than Linux).

### Rationale

Neither table is a safe guess: the choice changes which routes are selected and
advertised.

### Consequences

- A configuration with its own `fib_table` needs one line added before an upgrade
  (`pathvectord/README.md`, "Upgrading a configuration with its own `fib_table`").
- Reading RFC 4271's one Routing Table (§3.2) as one of several Linux tables is an
  interpretation.

---

## ADR-006 — With `fib_required = true`, a blocked route fails readiness

**Date:** 2026-12-01  
**Status:** Accepted

### Context

On Linux the daemon never replaces or deletes a kernel route it did not add. A BGP route
whose prefix another source's route holds at `fib_metric` is therefore not installed: it
is *blocked*.

### Decision

A blocked route counts as a route not applied to the kernel
(`kernel_fib_routes_not_applied`). With `fib_required = true`, one blocked prefix makes
`/readyz` fail until the route is installed. Blocked RFC 7999 null routes count too.

### Rationale

`fib_required = true` says that forwarding depends on the kernel routes the daemon
installs.

### Consequences

- A route added by an operator or another daemon can take this one out of readiness. It
  is retried, and installed within 30 seconds of the other route going.
- The blocked route stays selected and advertised (ADR-008).
- `fib_required = true` cannot be combined with `fib_install = false`.

---

## ADR-007 — Self-recursive routes are excluded from selection

**Date:** 2026-12-01  
**Status:** Accepted

### Context

RFC 4271 §9.1.2: a route whose `NEXT_HOP` is not resolvable, "or if it would become
unresolvable if the route was installed in the routing table", MUST be excluded from the
Phase 2 decision function. §9.1.2.1 names a route resolved through itself.

### Decision

A genuinely self-recursive route is not selected, so neither installed nor advertised, and
is logged: for example one that covers its own `NEXT_HOP` more specifically than the route
resolving it.

The exception is installation into a table next hops are not resolved against, which cannot
affect resolution: such a route is selected. Installing into the resolving table means
`fib_table` is `next_hop_table`, or `next_hop_table` is 0 (every table).

### Rationale

The RFC clause above. Reading its one "routing table" as the resolving one of several Linux
tables is an **interpretation**; the RFC does not discuss several.

### Consequences

- A route that is excluded remains in the Adj-RIB-In, or among the originated routes, and
  is considered again when the routing table changes.
- The code also exempts some cases and restricts others. **This record does not accept
  them**; see ADR-009.

---

## ADR-008 — Routes the kernel does not hold are still advertised

**Date:** 2026-12-01  
**Status:** Recorded; **unresolved** (issue #317, gate PR-12)

### Context

Selection decides what is advertised, and the result of the kernel write is not fed back.
A selected route that the kernel does not hold is still advertised: for example when
another source's route holds its prefix, the kernel refuses the write, or the route
journal cannot be written.

### Decision

The behaviour is unchanged and the question is not settled. **Recording it here is not
approval for deployment**, and not a finding that the behaviour is acceptable.

### Rationale

RFC 4271 §9.1.3 forbids advertising a route unless its destination may be forwarded
appropriately by the Routing Table. Where nothing forwards the destination, or what does
discards it, the present behaviour conflicts with that; other cases are matters of
interpretation. `PRODUCTION_READINESS.md`, PR-12, sets them out.
`fib_install = false` is deliberate local policy and is not part of the gate.

### Consequences

- The failure is visible (`pathvectord_bgp_fib_routes_uninstalled`,
  `pathvectord_bgp_fib_routes_blocked`, the log, and `/readyz` with
  `fib_required = true`), but none of these withdraws anything from a peer.
- PR-12's exit criteria remain open.

---

## ADR-009 — Further next-hop resolution behaviour of the code

**Date:** 2026-12-01  
**Status:** **Existing behaviour, pending explicit acceptance.** Nothing here is accepted.

### Context

The code does more than ADR-007 accepts. It is recorded so that each case can be accepted
or changed. None of it was changed in recording it.

### Decision

None yet. The present behaviour:

| Case | Existing behaviour | What is known |
|---|---|---|
| A route covering its `NEXT_HOP` more specifically than the route resolving it, where an attached subnet resolves it | selected | **Interpretation:** the next hop is on that interface, and no route is followed to reach it |
| Same prefix, table and metric as the resolving route | excluded, attached or not | **No current justification found** (below) |
| Same prefix and table, lower metric than the resolving route | excluded unless attached | Without the exclusion the route is installed beside the resolving one, is preferred, and a lookup of `NEXT_HOP` matches it: it would resolve through itself |
| A BGP route, this daemon's or another speaker's | never resolves a next hop, so mutual recursion between BGP routes cannot arise | Narrower than §9.1.2.1, which lets a resolvable route resolve another: **local policy** |
| `fib_install = false` | nothing is excluded as self-recursive | **Interpretation:** no route is installed, so none can change resolution |
| Not Linux | nothing is excluded | No kernel table is read; every next hop counts as resolvable |

### The same prefix, table and metric

The exclusion was introduced on the grounds that the write would replace the resolving
route, and the later withdrawal would leave neither. That no longer holds: since route
ownership (#302) the writer adds with exclusive creation (`NLM_F_EXCL`) and never uses
`NLM_F_REPLACE`.

Checked on 2026-12-01 (Linux 7.0.14) in a private build with the exclusion removed:

- IPv4 and IPv6: the kernel refuses the write, the resolving route is kept, and a later
  withdrawal leaves it.
- IPv4, at a peer: the route is advertised although not installed, counted as blocked,
  and with `fib_required = true` `/readyz` answers 503. That is how every other blocked
  route is treated (ADR-006, ADR-008). Once the resolving route was removed, the route
  stopped being advertised.

So today the exclusion's effect is to keep this one kind of blocked route from peers and
from readiness. No reason found requires treating it differently. Whether to keep it is
open.

### Consequences

- Each row awaits explicit acceptance, or a change of behaviour.
- Resolution has other documented limits that neither this record nor ADR-007 decides:
  policy routing rules are not followed, only one table is looked at (issue #186), and a
  default route resolves (`pathvectord/README.md`, "Kernel routing tables").


---

## ADR-010 — The BMP station marks views it can no longer vouch for

**Date:** 2026-12-02  
**Status:** Accepted

### Context

`pathvector-bmp` rebuilds each monitored peer's RIB from Route Monitoring
(RFC 7854 §5). Some UPDATEs cannot be read in full: one that does not decode,
one that carries another BGP message type, or one with an error that RFC 7606
answers with a session reset (§3(g), a repeated `MP_REACH_NLRI` or
`MP_UNREACH_NLRI`; §3(j), NLRI that cannot be located). Treat-as-withdraw
(RFC 7606 §2) is not one of them: every prefix it carried is known and
withdrawn, as the router did.

After such an UPDATE the view may keep a route the router withdrew, or miss
one it announced. BMP has no Route Refresh: the station cannot ask for the
RIB again, and RFC 7606 has no recovery procedure for a receiver that holds
no BGP session. The first version reported the error as an anomaly and
otherwise carried on, so a consumer had to notice that event to know the
view had become unreliable.

### Decision

- The view is marked: `RibView::out_of_sync` holds the first error, and
  `Event::ViewOutOfSync` is sent once, when the mark is set. Prefixes the
  decoder found in a reset-class UPDATE are still withdrawn.
- A Peer Up, Peer Down or Route Monitoring message whose BMP body does not
  decode cannot be tied to a peer, so the whole router is marked
  (`RouterMonitor::out_of_sync`, `Event::RouterOutOfSync`).
- The mark lasts until the view is replaced: a new Peer Up for the peer, or a
  new BMP session (the router re-sends everything, RFC 7854 §3.3, §5). A
  repeated Loc-RIB Peer Up keeps its routes (RFC 9069 §6.1.1) and so keeps
  the mark.
- The station never closes a session on its own for this. The embedding
  code decides, and can close the session to get a fresh dump.

### Rejected

- **Closing the BMP session on every such error.** It guarantees a fresh
  view, but one bad UPDATE would drop every peer's views from that router,
  and a router that keeps sending it would reconnect in a loop.
- **A configurable close.** Not needed yet: the event gives the embedding
  code everything it needs to close the session itself.
- **Reporting only.** The previous behaviour: a consumer that missed or
  ignored the anomaly would present a stale view as current.

### Consequences

- A view is either known to match the router's reports, or says why it may
  not; consumers should check `out_of_sync` before presenting a view as
  current.
- Verified by the `out_of_sync` tests in `pathvector-bmp/tests/monitor.rs`;
  the rest of the station's RFC-required behaviour and local policies are in
  `pathvector-bmp/RFC.md`, "Required by an RFC, and local policy".

---

## ADR-013 — `/metrics` binds loopback by default; other addresses are allowed with a warning

**Date:** 2026-12  
**Status:** Accepted (issue #307)

### Context

`/metrics` has no authentication or TLS, and its series are labelled by peer address. It
used to listen on `0.0.0.0` whenever `metrics_port` was set, while the management API and
the health endpoints already defaulted to loopback. No BGP RFC says where a metrics endpoint
listens: this is operational policy.

### Decision

- `[daemon] metrics_address` (an IP literal, as `health_address` is) chooses the address;
  it defaults to `127.0.0.1`. `metrics_port` stays the only switch that enables the
  endpoint.
- Any address that is not loopback, wildcards included, is accepted and logged as a
  warning at startup. The daemon cannot tell whether a firewall restricts it.
- If the address cannot be bound, the endpoint is not served and health reports it, as
  before; the daemon does not fall back to another address, the wildcard least of all,
  and BGP sessions are not torn down for the loss of optional observability.

### Rationale

- Prometheus's security model advises keeping instrumented binaries' HTTP endpoints off
  public networks; GoBGP's metrics and profiling listener defaults to `localhost`. Not every
  exporter does (`frr_exporter` listens on `:9342`), so this is a choice, not a convention.
- A management-network address with a firewall is a sound deployment, and TLS or
  authentication can be put in front by a proxy, so non-loopback addresses are not refused.
- An IP literal keeps startup independent of DNS.

### Consequences

- Breaking for deployments scraped from another host or through a published container
  port: they must set `metrics_address` (`pathvectord/README.md`, "Where `/metrics`
  listens"). The e2e harness sets `0.0.0.0` for its Docker bridge.
- `0.0.0.0` covers IPv4 only; whether `::` also accepts IPv4 depends on the platform.

---

## ADR-014 — A route-reflection loop is withdrawn; an AS_PATH loop is stored ineligible

**Date:** 2026-12-02  
**Status:** Accepted (issue #308, PR #346)

### Context

Both kinds of loop must keep the looped route out of selection and take the peer's
older route for the same NLRI out of service: a replacement withdraws it (RFC 4271
§3.1 (b), §9). Neither RFC says how the looped route itself is kept.

- AS_PATH loop (RFC 4271 §9.1.2: "should be excluded from the Phase 2 decision
  function"; issue #138): the route **is stored** in the Adj-RIB-In as an ineligible
  replacement (`import::import_ineligible`).
- Route-reflection loop, our BGP Identifier as ORIGINATOR_ID or our CLUSTER_ID in
  CLUSTER_LIST (RFC 4456 §8: "SHOULD be ignored"; issue #308): the announcements are
  **treated as withdrawn** (`ingress::treat_as_withdraw`), so the older route is removed
  and nothing of the looped route is stored.

### Decision

Keep the two different on purpose.

The reflection case reuses the withdrawal path that RFC 7606 §2 treat-as-withdraw
also uses (`import::withdraw_route`). That is a choice of mechanism, not an RFC 7606
error case: the looped UPDATE is well formed, and RFC 7606 does not revise RFC 4456 §8
(§7.9 / §7.10 cover only an external neighbor and a wrong length).

### Rationale

- Redundant reflectors in one cluster reflect each other's routes back as a matter of
  course. Storing those copies would count them toward the peer's max-prefix limit
  (RFC 4486) and the received-prefix count, and every soft reconfiguration would have to
  re-check them for the loop.
- The loop depends only on the received attributes and this router's BGP Identifier
  and CLUSTER_ID, not on import policy, so a policy change gives soft reconfiguration
  nothing to re-evaluate.
- Under Graceful Restart a looped refresh of a stale route removes it at once, and the
  End-of-RIB sweep that follows finds nothing left (RFC 4724 §4.2;
  `rr_loop_tests::looped_refresh_of_a_stale_route_withdraws_it_and_end_of_rib_changes_nothing`).

### Consequences

- A reflection-looped route is not in the Adj-RIB-In: it does not count toward
  max-prefix or `prefixes_received`, and it does not appear anywhere the retained
  Adj-RIB-In is shown, so it is **absent from rejected-route diagnostics**, unlike an
  AS_PATH-looped route. The only trace is a `debug`-level log line per UPDATE.
- An AS_PATH-looped route stays in the Adj-RIB-In, ineligible, counted toward
  max-prefix, and re-judged on soft reconfiguration.
- Aligning the two, in either direction, would be a separate decision.
- The check runs only on a reflector; applying the ORIGINATOR_ID check on other iBGP
  speakers is issue #356.

---

## ADR-015 — One configuration validator, and a peer in both the file and the sidecar is not an error

**Date:** 2026-12-02  
**Status:** Accepted (2026-12-02, after review on PR #345). Point 2 departs from the
wording of issue #234 and was accepted explicitly: the static file wins, with a warning,
and the saved entry and its stored policy restrictions are preserved. Point 4 (MD5
passwords checked while decoding) was accepted in the same review.

### Context

Static TOML got no comprehensive check before sessions started, and the checks that
existed lived in `main` (fib tables, management) or in the gRPC handler (`remote_as`
0 and 23456). The same input was judged differently by the file and by `AddPeer`.
Issue #234 asks for one validator, run before any side effect, used by startup and by
gRPC, with a dry-run command, and for duplicate peers "across static and persisted
dynamic config" to be rejected.

### Decision

1. **One validator.** `Config::validate()` (pure) and `check_paths` (behind the `Host`
   port) in `pathvectord/src/validation/`, driven by `preflight::prepare`, which both
   `pathvectord <config>` and `pathvectord check <config>` call. `AddPeer` calls the
   per-peer part (`validate_peer`) with the daemon's AS, confederation and MD5 policy.
2. **A peer in the file and the sidecar stays one peer and a warning.**
   `persistence::restore` merges the two before validation, the file's entry wins, and
   `validate()` rejects a duplicate in the merged list, so two sessions to one address
   cannot start. A name in both is reported, not refused.
3. **RFC "SHOULD NOT" is a warning.** RFC 7300 §5 says Last ASNs should not be treated
   as errors, so `local_as = 65535` warns. AS 0 (RFC 7607) and AS_TRANS (RFC 6793) are
   refused. A graceful restart time that does not fit 12 bits stays clamped, with a
   warning, because that behaviour is documented and tested.
4. **An invalid MD5 password stops decoding; it is not collected with the other
   errors.** Errors are collected once the file has decoded. Syntax errors, values of
   the wrong type and values that cannot be constructed, which includes an empty
   `md5_password` or one over 80 bytes, stop at the first one. Diagnostics never print
   the password.

### Rationale

Point 2: `PERSISTENCE.md` has promised since the sidecar was added that "the config file
wins" and that the saved entry takes effect again if the peer is later removed from the
file. Promoting a runtime peer into the file is the natural way to adopt it; refusing to
start because an operator did so would turn a tidy-up into an outage, and the hazard the
issue names (two sessions, shared state) cannot occur once the merge has picked one.
Rejecting would be a one-line change in `preflight::restore_notes` if wanted.

The saved entry stays in the sidecar, untouched, and its stored policy restrictions keep
applying; if the peer is later removed from the file, the saved entry takes effect again
(`preflight::tests::a_saved_peer_promoted_into_the_file_and_removed_again_is_restored`).
This is a local rule about which source owns a peer across restarts, not a duplicate
policy any RFC prescribes.

Point 4: `Md5Password` (`pathvector-credentials`) cannot hold an invalid key and never
shows the secret in `Debug` or in its errors. It is shared by the configuration, the
sidecar, the CLI and gRPC. Checking it in `validate()` instead would mean carrying an
unchecked secret through runtime state and the sidecar format, which costs more than one
extra round of fixing a file. An unusable key must still fail before any session
changes. RFC 5925 §8: "When an endpoint is configured to require TCP MD5 for a
connection, it must be added to all outgoing segments and validated on all incoming
segments", and treating a bad key as no key would break that. If errors are to be
collected across this boundary later, add a separate input type at the parse boundary
that holds the raw string, collect its errors, and convert it to `Md5Password` only
afterwards. Runtime types stay validated.

### Consequences

- Settings the daemon used to log a warning for and ignore are now errors: `role` on an
  iBGP peer, `is_rr_client` on an eBGP peer, `confederation_member` without a
  confederation. A configuration that started before may now be refused; `check` names
  each. The runtime warnings remain for configurations built without the validator.
- The validator reads, never writes. What only the host can say (kernel TCP MD5 support,
  bind privilege, ACLs) is still reported by the daemon when it first needs it.

---

## ADR-016 — A handshake that fails during a Graceful Restart window keeps the retained routes

**Date:** 2026-12-02  
**Status:** Accepted (issue #218, PR #348). An interpretation where the RFCs are silent.

### Context

While a Graceful Restart peer's routes are retained (RFC 4724 §4.2), the session keeps
dialling. A new connection can fail before Established: TCP fails, or the peer sends a
NOTIFICATION, possibly a Hard Reset (RFC 8538 §3), in OpenSent or OpenConfirm. Before
issue #218, a failure in OpenConfirm was reported as `SessionTerminated` and the daemon
flushed the retained routes.

What the RFCs say:

- RFC 4724 §4.2: "If the session does not get re-established within the "Restart Time"
  that the peer advertised previously, the Receiving Speaker MUST delete all the stale
  routes from the peer that it is retaining."
- RFC 8538 §2: new Graceful Restart parameters "apply once the session has transitioned
  into ESTABLISHED state."
- RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP session terminates
  due to the sending or receiving of a BGP NOTIFICATION message."
- RFC 8538 §3.2: "Whenever a BGP speaker receives a Hard Reset, the speaker MUST terminate
  the BGP session following the standard procedures in [RFC4271]."

None of these says whether a NOTIFICATION, Hard Reset included, on a connection that
never reached Established ends routing state retained from an earlier session. The RFCs
do not exempt that case, and they do not make the Restart Time the only way retained
routes end (the RFC 8538 §4.1 stale timer and removing the peer also end them).

### Decision

Every failure before Established, Hard Reset included, keeps the retained routes and the
deadline the original loss set. The session emits no `SessionTerminated` before
Established. The daemon ignores a `Terminated` that arrives while a restart window is open
and no session has been Established since. Removing the peer still flushes, through
`Retired`.

### Rationale

- A failed handshake re-establishes nothing, so under RFC 4724 §4.2 it neither ends nor
  renews the Restart Time. Under RFC 8538 §2 the failed OPEN's parameters never apply.
- The connection carried no UPDATE. The RFC 4271 procedures release the connection's own
  resources, and it has none.
- Retention stays bounded by the Restart Time the peer advertised previously and by the
  stale timer.
- The review of PR #348 cites BIRD as separating the two cases the same way at source
  level: `bgp_conn_enter_close_state` and `bgp_conn_enter_idle_state` call
  `bgp_conn_leave_established_state` only when the previous state was Established. This
  supports the reading but is not an interoperability result.

**Rejected:** flushing on a pre-Established Hard Reset, by reading RFC 8538 §3.1 ("the
session is to be fully terminated") as covering routes retained from an earlier session.
That reading is defensible. Choose it if an operator needs a Hard Reset sent during the
handshake to clear retained state at once.

### Consequences

- A peer that keeps failing its handshakes keeps its stale routes until the Restart Time
  or the stale timer ends them, not sooner.
- `SessionTerminated` means what its documentation says ("after being Established").
  Handshake attempts do not count as session losses in metrics. Diagnostics for failed
  attempts, if needed, must come from somewhere else and must not reintroduce this event.
- Tests: `pathvectord` `daemon::gr_handshake_failure_tests` and `pathvector-session`
  `fsm::tests::no_failure_before_established_reports_a_terminated_session`.

---

## ADR-017 — What a coordinated shutdown tells peers, and when it counts as clean

**Date:** 2026-12-02  
**Status:** Accepted (issue #233, PR #349); follow-ups #340–#344

### Context

On SIGTERM or SIGINT the daemon closes every session with a NOTIFICATION, then withdraws
or keeps its kernel routes (`shutdown_mode`), within `shutdown_deadline`, and exits 0 or 1.
A service manager reads the exit status as whether the stop was clean.

### Decision

- **Default `withdraw`**: Cease / Administrative Shutdown (RFC 4486 §4), inside a Hard
  Reset where the RFC 8538 "N" bit was exchanged (§3.1, §5.2); every kernel route the
  daemon holds, null routes included, is removed. **Opt-in `retain`**: the plain Cease, so
  an N peer keeps our routes as stale (RFC 8538 §4), and the kernel routes stay.
  RFC 8538 §5.1 leaves when to send a Hard Reset to the implementation and suggests it for
  Administrative Shutdown; this is policy, not an RFC mandate for one mode.
- **Work in flight is discarded**, not drained, once producers are quiesced: UPDATEs not
  yet sent and changes not yet applied (with `withdraw`) are dropped.
- **Clean means verified.** The exit is 0 only if every session reported its NOTIFICATION
  written to the connection before it closed (or had no connection to write it to), and
  the kernel step finished: no route left that could not be removed (`withdraw`), no
  prefix left not as the Loc-RIB last chose (`retain`). Anything unknown counts as not
  done.
- "Written" is what a sender can know: handed to the operating system before the close,
  which RFC 4271 §3 assumes TCP then delivers. It is not proof of receipt (#344).

### Rationale

A peer that does not receive the NOTIFICATION sees a lost connection and, if it is a
Graceful Restart helper, keeps our routes for its restart window (RFC 4724 §4.2) toward a
router whose kernel routes may just have been removed. Reporting such a stop as clean hid
exactly the case operators need to see. The 5-second default and the half-and-half split
of the deadline are operational choices, configurable, and not RFC requirements.

### Consequences

- `SessionEvent::Retired` carries a `NotificationDelivery`, and is emitted only after the
  closing connection has written its NOTIFICATION or given up.
- Retain without N cannot preserve the peer's routes (RFC 4724 §4: a NOTIFICATION means the
  normal procedures); a close without NOTIFICATION for that case is #340.
- Real-kernel evidence (IPv4, IPv6, blackholes, retain and restart cleanup, failed writes,
  journal contents) remains a deployment gate in `PRODUCTION_READINESS.md`.
