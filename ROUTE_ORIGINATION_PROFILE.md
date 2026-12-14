# Route-origination deployment profile

Template version 1. This is the template for the "controlled route origination /
DDoS blackhole speaker" profile named in
[`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md#deployment-profiles): a controller
computes a set of blocking routes, drives `ironbgpd` over gRPC, and downstream routers
enforce them. The work that needs it is the readiness epic [#275].

Pass/fail limits for that work cannot be set until the deployment is described. This file
lists what has to be described, the **lab default** each test uses until a real value exists,
and what this repository already knows.

- **It is a template, not a deployment.** An operator copies it **outside** this repository,
  fills in the value column, and keeps the result private. Real names, addresses, ASNs, router
  models and numbers do not belong here. Everything below is organization-agnostic and uses
  documentation ranges ([RFC 5737], [RFC 3849], [RFC 5398]).
- **Every parameter has a value, the evidence for it, or `unknown`.** `unknown` is never
  replaced by a guess. The last column says what the operator has to answer.
- **A lab default is where a test starts. It is not a requirement and not a recommendation.**
  A test that needs an `unknown` value reports what it measured instead of a verdict.
- **Evidence is tagged.** *test* names a test that exists, *observed* links the issue or pull
  request that recorded a run, *source* means read from the code and not run, *RFC* quotes the
  clause. Anything not tagged is a definition.
- **This file decides nothing.** The maintainer's decisions on [#280], [#282] and [#281] are
  ADR-018 to ADR-020 in [`DECISIONS.md`](DECISIONS.md), recorded by [PR #329]; [what they settle and what
  exists](#decisions-that-bear-on-the-profile) is stated below, and no decision is described
  as implemented unless it is. Operator values stay `unknown`.

Contents: [lab addressing](#lab-addressing) · [traffic and enforcement](#traffic-and-enforcement) ·
[session](#session) · [topology and scale](#topology-and-scale) ·
[lifecycle](#block-lifecycle) · [failure policy](#failure-policy) · [latency](#latency-targets) ·
[exposure and software](#management-exposure-and-router-software) ·
[provisional deadlines](#provisional-deadlines-in-the-workflow-issues) ·
[who consumes what](#which-issue-consumes-which-parameter)

## Lab addressing

Lab defaults only. Deployment values go in the operator's private copy.

| Role | Lab value |
|---|---|
| Speaker and router AS numbers | 64496 and 64497 ([RFC 5398] documentation range) |
| Speaker–router link | `198.51.100.0/24`, `2001:db8:100::/64` |
| Target and control host routes | `203.0.113.10/32` and `203.0.113.11/32`; `2001:db8:200::10/128` and `::11/128` |
| Discard next hop | `192.0.2.1`, `2001:db8:ffff::1` ([RFC 5635] §3.2 gives `192.0.2.0/24` as a typical source of discard addresses) |
| Block community | `64496:666` (a lab value, not the well-known `65535:666`) |

## Traffic and enforcement

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `families` | IPv4 unicast. IPv6 unicast only for the cases in [#279] that need it | Both families can be originated. *source*, while `[daemon] local_ipv6` is unset: no IPv6 route is announced to an eBGP peer (`propagate_prefix_v6`, [`crates/ironbgpd/src/outbound.rs`](crates/ironbgpd/src/outbound.rs)), except an originated one with an explicit next hop toward a peer set to preserve (below), and an originated IPv6 route whose next hop is `""` or `::` (this speaker) is sent to no peer at all. One originated with an explicit, valid next hop that resolves is still sent to iBGP and confederation peers when `next_hop_self` does not apply and the next hop is not that peer's own address (`prepare_outbound_v6` keeps it, [`crates/ironbgp-rib/src/outbound.rs`](crates/ironbgp-rib/src/outbound.rs); [README](crates/ironbgpd/README.md#services)). Toward an eBGP peer the next hop is rewritten to `local_ipv6` unless that peer has `originated_next_hop_v6 = "preserve"`, which sends the given next hop and needs no `local_ipv6`; a route originated with `""` or `::` gets `local_ipv6` whatever the setting (*source*, `originated_next_hop_v6` in [`config.rs`](crates/ironbgpd/src/config.rs); [PR #352]; see `recognition`). Originated IPv6 routes are not installed in the kernel. TCP MD5 is IPv4 only ([#188]) | Which families carry blocks? |
| `prefix_lengths` | Host routes (`/32`, `/128`) plus one covering `/24` for the overlap cases of [#279] | *RFC*: [RFC 7999] §3.3 notes that prefixes longer than `/24` (IPv4) or `/48` (IPv6) are usually not accepted on the Internet; it matters only if a block crosses an AS boundary. No supported maximum for the originated set is established | Distribution of lengths, and the shortest and longest block |
| `direction` | Destination-based ([RFC 5635] §3): traffic *to* the blocked address is discarded | Source-based filtering announces the source address the same way and relies on uRPF on the router ([RFC 5635] §4), but it is a separate trigger, not the destination block reused. *RFC* §4.1: "The destination-based RTBH filtering community should not be used for source-based RTBH filtering, and the routes tagged with the selected community should be carefully filtered", so a source block needs its own community and router policy. Whether the router's uRPF mode (strict or loose) rejects sources whose route points at the discard next hop has to be checked on the actual router; §4 warns that both modes can drop legitimate traffic. Such announcements "must NOT be propagated outside the local AS and should carry the NO_EXPORT community", and operators "SHOULD NOT accept" them from peers, only from local systems. See `well_known_communities` for what that does here | Destination, source with uRPF (strict or loose), or both? |
| `recognition` | By community: the router matches `64496:666` and sets the next hop to its discard address ([#277]). This keeps the first milestone independent of [#280]. *Decided*, [ADR-018]: prefer an agreed [RFC 7999] community, with the receiving router applying the discard policy; next-hop operation stays supported | How the router recognises a block: **next hop**, **community**, or **both**. *source*, [PR #352] ([#280]): by default (`originated_next_hop_v4/_v6 = "rewrite"`) a next hop given to `OriginateRoute` is replaced toward eBGP peers with the local session address (IPv4) or `local_ipv6` (IPv6); iBGP and confederation peers receive it unless `next_hop_self` applies. A peer set to `"preserve"` (per peer, per family, in the config file or `AddPeer`) is sent the given next hop whatever its type, except that no peer is sent its own address. `next_hop_requirement = EXACT` on `OriginateRoute(s)` refuses the call with `FAILED_PRECONDITION`, before anything is committed, when an established peer that export policy admits would get a different next hop, and withholds the route from such a peer later; `OriginateRoute(s)` and `ListOriginatedRoutes` return the advertised next hops read from each peer's Adj-RIB-Out, as a diagnostic, not a delivery receipt ([README](crates/ironbgpd/README.md#services); *test* `crates/ironbgpd/tests/originated_next_hop.rs`, `daemon/originated_next_hop_setting_tests.rs`). So next-hop signalling can reach an eBGP receiver intact **only where that peer is set to preserve**. `"preserve"` toward eBGP is a configured deviation: the shared-subnet condition below is not checked ([#351]). *RFC*: [RFC 4271] §5.1.3 allows a third-party next hop for a locally originated route only where the peer shares a subnet with it; the "MAY be configured to propagate" clause for multihop concerns routes learned from a peer ([ADR-018]). *Decided, implemented* ([ADR-018] status): rewriting stays the default, and the preserve setting and the exact requirement exist ([PR #352]); the per-peer eligible / queued / sent / suppressed status of ADR-018 item 6 is `GetExportStatus` ([#359], ADR-066). Runs against established receiving routers, FRR 10.7.1 and BIRD 3.4.1, IPv4 and IPv6, are recorded in [`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md#interoperability-evidence-on-record) (*test* `tools/ironbgp-e2e/tests/originated_next_hop_receivers.rs`); forwarding and discard at the receiver were not checked | Next hop, community or both? If next hop: toward which peer types? |
| `well_known_communities` | None | *RFC*: [RFC 1997] `NO_EXPORT` "MUST NOT be advertised outside a BGP confederation boundary", and [RFC 8642] notes that policy may change them. *source* (`is_export_suppressed`, [`crates/ironbgp-rib/src/outbound.rs`](crates/ironbgp-rib/src/outbound.rs)); *test* `test_propagate_prefix_no_export_suppresses_ebgp_but_allows_ibgp`: a route carrying `NO_EXPORT` is **not sent to an eBGP peer at all**, `NO_ADVERTISE` to none, iBGP peers still receive it. No test originates such a route over gRPC. *RFC* ([RFC 7999] §3.3): a receiver honours `65535:666` only if the prefix is covered by one the sender may advertise and it agreed on that session. The tagging is allowed here (*test* `originated_route_with_blackhole_community_propagates`, to GoBGP) | Does the profile use `NO_EXPORT`, `NO_ADVERTISE` or `BLACKHOLE`? Toward which peer type? A `NO_EXPORT` block cannot reach an eBGP receiver |

## Session

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `session_type` | eBGP, documentation AS numbers | *source*: an eBGP session's default export policy is reject ([RFC 8212]), so a session that carries blocks needs `export_default = "accept"` or an export policy. Next-hop treatment differs by type (see `recognition`) | iBGP or eBGP to each receiver? |
| `hop_count` | One hop, directly connected | *Decided*, [ADR-065] ([#338]): per peer, `ebgp_multihop = n` sends at TTL `n`; `ttl_security_hops = h` is [RFC 5082] GTSM (TTL 255, the kernel drops what arrives below `256 − h`; Linux only). **An eBGP session sends at TTL 1 unless configured**, so a receiver more than one hop away needs `ebgp_multihop`; iBGP keeps the OS default. *test*: readback of the dialled and accepted sockets and GTSM drops on the wire over loopback (`ironbgp-session` `transport::ttl_tests`); a two-hop session and GTSM against Arista cEOS 4.32.0F with negative controls (`lab/ceos-multihop`, recorded in the #338 pull request). The handshake of a connection the router opens is not GTSM-checked (ADR-065) | Hops between speaker and receiver; does the router require multihop or GTSM? The pilot deployment's answer: eBGP multihop, TTL 2 |
| `tcp_md5` | Off | Linux, IPv4 only ([#188]). `tcp_md5_enforcement = "required"` (default) refuses to connect when it cannot be enforced, including for an IPv6 peer ([README](crates/ironbgpd/README.md#tcp-md5-authentication-rfc-2385)). The sidecar stores a dynamic peer's password in clear text | Authentication on these sessions? IPv6 sessions? |
| `timers` | Daemon defaults: hold 90 s, keepalive a third of the negotiated hold, ConnectRetry 120 s. A second, tuned run uses shorter values chosen by the lab, with **no operator basis** | *test* `test_keepalive_interval_is_third_of_hold_time`. `hold_time` and `connect_retry_time` are per peer ([`config.rs`](crates/ironbgpd/src/config.rs)). After an Established session ends the peer stays Idle for `idle_hold_time`, 1 s by default and damped up to `max_idle_hold_time` (60 s) for a peer that keeps failing, and is refused meanwhile; the ConnectRetry timer only paces dials that fail ([#108]; the 120 s wait was *observed* there with `ironbgp-loadtest`, the fix is *test* `lost_session_redials_after_the_idle_hold_with_default_timers`). MinRouteAdvertisementInterval is per peer, `advertisement_interval` (config or `AddPeer`; default 30 s toward eBGP, none toward iBGP), **recommended `0` for this profile** ([ADR-091]; *test* `daemon/mrai_timing_tests.rs`) | Hold, keepalive and ConnectRetry the routers use or accept |
| `graceful_restart` | Run with it off and on ([#283]); `graceful_restart_time` 0 (default) or 120 | See [the restart evidence](#restart-evidence). Range 0–4095 s, 120–300 recommended in the README. *RFC*: the Restart Time **this speaker** advertised bounds re-establishment, not total retention: "If the session does not get re-established within the "Restart Time" that the peer advertised previously, the Receiving Speaker MUST delete all the stale routes" ([RFC 4724] §4.2). Once the session is back, the stale routes go at once if the Forwarding State bit is clear; otherwise they are replaced by updates, and "Once the End-of-RIB marker for an address family is received from the peer, it MUST immediately remove any routes from the peer that are still marked as stale" (§4.2). So they can stay stale past the Restart Time: with Restart Time 30 s, reconnect at 20 s and End-of-RIB at 60 s, they are retained for 60 s if the stale timer allows it. What bounds retention overall is the receiver's stale timer, which [RFC 8538] §4.1 makes mandatory ("A suggested default value for the stale timer is 180 seconds"; an implementation "MAY provide the option to disable the timer (i.e., to provide an infinite retention time) but MUST NOT do so by default"). This matters for the longest-obsolete-block budget. The router's own advertised Restart Time is the deadline for the *router's* session to be re-established before `ironbgpd` deletes the router's stale routes; it does not bound how long the router keeps this speaker's routes | Does each router retain routes across a speaker restart? Its stale-route limit (stale timer) for this session? Does it advertise the [RFC 8538] "N" bit? |
| `replay_hold` | Run with it off (default) and on, `replay_timeout` well below `graceful_restart_time` | *Decided*, [ADR-019]: enabled for controller-managed deployments. *Implemented* ([#303], merged, optional, off by default): sessions are held until the controller calls `CompleteReplay` or the timeout passes; End-of-RIB waits for `CompleteReplay` either way ([ADR-062]). It preserves no forwarding state; it lengthens the time the host lacks its learned kernel routes; a peer removed while holding gets no NOTIFICATION ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#holding-sessions-until-the-controller-has-replayed)) | Three values, recorded separately, all **unknown**: the Restart Time this speaker advertised before it stopped (`graceful_restart_time`); each router's own retention limit (stale timer); and the budget for downtime, replay hold and session establishment. *RFC* [RFC 4724] §4.2: "If the session does not get re-established within the "Restart Time" that the peer advertised previously, the Receiving Speaker MUST delete all the stale routes" — the peer here is this speaker, so the routers' advertised Restart Time does not set this deadline ([RFC 8538] does not change this). It is a deadline for re-establishment, not a cap on retention (see `graceful_restart`). Holding consumes that time, so a longer `replay_timeout` only loses routes sooner |

## Topology and scale

None of these has an operator value. The lab starts every capacity stage ([#286]) from the
operator's number, so the first run of that issue is blocked until they exist.

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `receivers` | 1 router for [#277]; 3 for [#285] | Each peer has its own queue of 16 outgoing UPDATEs (256 until #411); since [PR #379] (merged 2026-12-03) one that fills waits for room instead of resetting the session, and the dump is paced ([#281]; *source*, [README](crates/ironbgpd/README.md#outbound-queue-overflow-and-recovery)). No peer count limit has been measured for this workload | Number of receiving routers per speaker |
| `speakers` | 1; 2 for [#285] and [#288] | No coordination between speakers exists. A block stays while any speaker advertises it ([#285], [#288]) | Number of redundant speakers, and how a withdrawal reaches all |
| `routes` | 1 target and 1 control host route ([#277]) | `ListOriginatedRoutes` was read in pages with 30,000 routes carrying 40 communities each, and 2,500 carrying 600; "No supported maximum has been established" ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes)). Full-table outbound is **not qualified** (PR-1, [#324]); on loopback to one BIRD receiver, 3M IPv4 or IPv6 routes reached End-of-RIB 7.5–7.8 s after origination began, with block p99 under 300 ms during the send and under 1 ms in steady state (*observed*, [2026-12-04 results](tools/ironbgp-stress/results/2026-12-04-capacity-ipv4-ipv6.md)) | Blocks held in steady state, and at peak |
| `update_rate` | none | none measured. A replacement toward an eBGP peer waits for the 30 s interval and then the next 15 s release tick (up to about 45 s); announcements of a new or re-originated prefix and every withdrawal do not (see [latency](#latency-targets)) | Originations and withdrawals per second, sustained |
| `burst_size` | none | One `OriginateRoutes` call is one propagation pass (*source*). With identical attributes 5,000 routes queued 7 UPDATEs (*observed*, temporary unit tests, [#281]) | Largest batch the controller sends in one call |
| `attribute_sets_per_batch` | 1: every block carries the same next hop and communities | UPDATEs are packed by distinct attribute set, and each session's queue holds 16 (#411). Since [PR #379] a full queue waits for room instead of resetting the peer. Before it, with a 256-deep queue, *observed* ([#281]): 256 distinct sets filled it exactly; 300 reset the peer (unit tests). Live: 1000 distinct routes were not delivered to peers that were reading, and a full table of about 170,000 sets reached 19 UPDATEs before the reset (*observed*, [#281] comments, [#324]). A capacity run measured the live threshold at about 208,000 single-attribute routes with 4,096-octet messages, and about 3.38M with Extended Messages (*observed*, [#281] comments); [#281] is open | How many distinct attribute sets can one batch carry? Can blocks share one? |

## Block lifecycle

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `expiry` | The controller withdraws a block when it expires; the speaker has no timer | *source*: `OriginateRouteRequest` has no lifetime, lease or TTL field ([`management.proto`](proto/ironbgp/v1/management.proto)). A block stays until withdrawn or the process ends. A controller that stops keeps its blocks | Who ends a block, and with what precision of timing? What if the controller is down at the expiry time? |
| `reconciliation` | A reference controller ([#283]) runs the loop in [`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes) | The loop reads `ListOriginatedRoutes` (both families) with the daemon's `daemon_instance_id`, compares every attribute, then reads again; it assumes it is the only writer. *test* `tests/reconcile.rs` (replacement, withdrawal, a lost response, a restart mid-pass). The inventory is not evidence that a peer holds the routes | What does the controller read back (the speaker only, or the router too), and how often? A pass interval is **unknown**. The speaker returns each route's advertised next hops (`Route.advertised_next_hops`, [PR #352]), an observation of the Adj-RIB-Out, not proof of delivery; the per-peer export status of ADR-018 item 6 is `GetExportStatus` ([#359]), whose `SENT` is a handoff to the local session; whether a router installed or discards a block is checked at that router either way |

## Decisions that bear on the profile

Recorded in [`DECISIONS.md`](DECISIONS.md) by [PR #329].
*Decided* is a recorded choice; *implemented* means code and tests exist.

| Issue | Decided | Implemented |
|---|---|---|
| [#280] ([ADR-018]) | Toward eBGP the next hop stays rewritten by default. Preservation becomes an explicit per-peer, per-family setting; the API will tell "normal export policy" from "this exact next hop is required" and reject the latter when it cannot be honoured; the advertised next hop will be exposed. Blackhole signalling prefers an agreed [RFC 7999] community; next-hop operation stays available | **Partly** ([PR #352], merged 2026-12-03): items 1–5 and the advertised next hops of item 6, as in `recognition`. The per-peer export status of item 6 is `GetExportStatus` ([#359], ADR-066). Runs against receiving FRR and BIRD routers are recorded in [`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md#interoperability-evidence-on-record); whether that closes [#280] is the maintainer's decision |
| [#282] ([ADR-019]) | The controller owns originated routes; they are not restored after a restart. Later, opt-in and off by default, [ADR-027] (a planned restart) and [ADR-073] (a crash, on the evidence of a durable originated-route store) set the Forwarding State bit in the first OPEN. The replay hold is used for controller-managed deployments. **No uninterrupted blocking across a restart is claimed**: the contract is a withdrawal and re-announcement gap, measured at a receiving router | The hold: yes ([#303]). The measurement: **no** ([#283] not run) |
| [#281], [#107] ([ADR-020]) | Wait for [#324]; paced, resumable outbound delivery follows. Neither gate counts as closed by the other | **Yes** for paced delivery. [#324] has merged (2026-12-02), so the sequencing gate is met. [#281] is closed (2026-12-11): the first refactor, [PR #375], and paced per-session delivery without the overflow reset, [PR #379], merged on 2026-12-03; the paced table walk ([ADR-022]), bounded batch holds ([ADR-064]) and single changes ahead of owed ones ([ADR-082]) have merged. Full-table outbound is still not qualified (PR-1) |

What the operator still has to say is unchanged: how long may an obsolete block remain, how long
may a required block be missing at each required router, and the replay timeout relative to the
Restart Time this speaker advertises (the re-establishment deadline) and each router's stale
timer (the bound on retention overall; see `graceful_restart` and `replay_hold`).
A requirement that blocks *survive* a speaker restart needs more than ADR-019: redundant speakers
given the same state (shown in [#285]), or real forwarding-state preservation, a separate design.

## Failure policy

A **block** is a route the controller wants enforced. A **required receiver** is a router that
must enforce a given block, normally because traffic to the target can enter through it.
Enforcement is judged per (required receiver, prefix): the router holds the route *and* applies
the expected forwarding action (discard). Terms used in the form below:

- **keep**: routers continue to enforce the blocks they hold while the failure lasts;
- **remove**: routers stop enforcing them (traffic flows) while the failure lasts;
- **obsolete block**: a (receiver, prefix) the controller no longer wants, or one past its
  expiry, still enforced at that receiver;
- **missing block**: a (receiver, prefix) the controller wants that the receiver does not
  enforce. One router losing a block is a missing block even if the other routers keep it:
  traffic entering through that router is unblocked;
- **recovery window**: from the failed component being healthy again to every required
  receiver's enforced set equalling the controller's desired set.

Outage windows are measured per required receiver and then aggregated (the longest, and the
total across receivers). Redundant speakers feeding **one** router ([#285], [#288]) protect
that router's enforcement; they do not stand in for a second router on a different traffic
path, which has to be observed separately (as [#285] does for each router).

The repository cannot supply these answers. For each failure the operator states two
numbers: **how long may an obsolete block remain, and how long may a required block be
missing at any required receiver?** Until then [#283] measures and records them without a
pass/fail verdict on the outage.

### What is known, per failure

| Failure | Known from this repository |
|---|---|
| Controller down or partitioned from the speaker | *source*: nothing expires, so blocks stay (today's behaviour is **keep**, with no bound on how long an obsolete one remains). A restarted controller converges by the reconcile loop (*test* `tests/reconcile.rs`) |
| Speaker process restart (SIGTERM, SIGKILL) | Originated routes are **not restored** (*test* `originated_routes_are_lost_and_the_instance_id_changes`, [`restart.rs`](crates/ironbgpd/tests/restart.rs)), so a block is missing until the controller replays, unless the receiver retained it under Graceful Restart and the new OPEN sets the Forwarding State bit (opt-in: [ADR-027], [ADR-073]). Since [#233] (PR #349), SIGTERM and SIGINT stop the speaker in a coordinated way: peers get a Cease and the kernel routes are withdrawn or retained as configured; an exit after losing a required task is still abrupt. See [the restart evidence](#restart-evidence) for what the router does meanwhile |
| Speaker host loss | Not tested. *RFC* [RFC 4724] §4.2: a receiver may not detect the termination and must treat the later connection as the old one's end. A peer that never saw the session close learns of it from the new connection or its Hold Timer; retention after a Hold Timer expiry needs the [RFC 8538] "N" bit, which `ironbgpd` sets when `graceful_restart_time > 0` (*source*, [`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#what-it-costs)) |
| Speaker internal fault | An outbound queue overflow resets that peer's session, and a table that overflows by itself has no bound on recovery, in builds before [PR #379] (merged 2026-12-03), which removes the reset ([#281]). A dead session task is detected, not recovered ([#223]) |
| Router restart or crash | The router loses its own table. The speaker's session sits Idle for `idle_hold_time` (1 s default) and then dials and sends its table ([#108]); not measured end to end |
| Link failure | Not measured; the outcome depends on how the failure is detected and what was negotiated, so each run records the detection mechanism and time, whether the "N" bit was exchanged, and the router's retention configuration. **Silent loss** (packets dropped, no interface or TCP event): the session survives only if a KEEPALIVE or UPDATE arrives before the Hold Timer expires. The timer may already be partly run when the loss starts, so an outage shorter than the Hold Time does not guarantee survival. On expiry a NOTIFICATION is sent and the connection closed ([RFC 4271] §6.5). Plain [RFC 4724] support does not then retain routes (RFC 4724 "requires that normal BGP procedures defined in [RFC4271] be followed when a NOTIFICATION message is sent or received", [RFC 8538] §1); retention needs the "N" bit exchanged, after which "When a BGP speaker resets its session due to a HOLDTIME expiry, it ... MUST follow the rules for the Receiving Speaker" ([RFC 8538] §4). **Explicit transport failure** (interface down, TCP reset): the session can end at once, however short the outage. A router that received this speaker's Graceful Restart Capability for the family "MUST retain the routes" as stale on detecting the TCP termination ([RFC 4724] §4.2), and "MAY delete" them earlier if, e.g. through BFD, it decides the speaker's forwarding state is not viable. In both cases the session must come back within the Restart Time **this speaker** advertised or the router deletes the stale routes ([RFC 4724] §4.2); that bounds re-establishment only. The process did not restart, so its reconnect OPEN sets the Forwarding State bit (*source* `LocalRestartBits::RE_ESTABLISHING`, [`gr_local.rs`](crates/ironbgpd/src/daemon/gr_local.rs)) and the router keeps the stale routes until they are replaced, End-of-RIB arrives, or its stale timer fires ([RFC 8538] §4.1), rather than flushing them. That can be later than the Restart Time, so a block withdrawn during the outage can stay enforced until End-of-RIB or the stale timer, and the longest obsolete block after a link failure is bounded by those, not by the Restart Time. The router's behaviour is its own |
| Management channel failure (controller cannot reach or authenticate to the speaker) | Blocks stay but cannot be changed, and a call cut off may or may not have been applied: reconcile, do not assume. Certificates and client lists are read at startup, so rotating or revoking one needs a speaker **restart**, which loses the originated routes (PR-2 accepted limits in [`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md)). There is no warning before a certificate expires |

### Restart evidence

At a receiver that follows [RFC 4724], whose §4.2 says that if the Forwarding State bit is
not set in the re-established session's capability, the receiver "MUST immediately remove all the
stale routes" for that family. [RFC 8538] §4 repeats this and does not change it. The first OPEN
after a start has that bit clear by default ([ADR-027] and [ADR-073] are opt-in), so Graceful Restart holds a block during the outage and then
removes it as the session returns, until the controller replays.

| Receiver | Seen when the session returned | How |
|---|---|---|
| BIRD 2.0.12 | Retained routes removed at once; the two replayed routes returned 41 ms later | by hand, one run, loopback ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#what-was-observed)) |
| GoBGP 4.5.0 | Retained routes kept until End-of-RIB (it does not read the bit) | *test* `gobgp_keeps_retained_routes_until_end_of_rib` |
| FRR, hardware | **not observed** | |

*Source*: the hold is `replay_timeout`, and the routes survive until the session returns only if
downtime plus hold plus establishment is less than the `graceful_restart_time` the stopped
process advertised (the re-establishment deadline, [RFC 4724] §4.2), and less than the router's
own stale timer ([RFC 8538] §4.1) where that is shorter. They do not outlive the reconnect: the
restarted process's OPEN has the Forwarding State bit clear (by default), so a receiver following §4.2
removes them then (GoBGP, above, keeps them until End-of-RIB instead).

### The form

This is `failure_policy`; its last column is `recovery_window`. Each cell is `unknown` until an operator fills it in: `keep` or `remove`, then the three windows in seconds.

| Failure | Policy | Longest obsolete block | Longest missing block | Recovery window |
|---|---|---|---|---|
| Controller down | unknown | unknown | unknown | unknown |
| Speaker restart (planned) | unknown | unknown | unknown | unknown |
| Speaker crash or host loss | unknown | unknown | unknown | unknown |
| Router restart | unknown | unknown | unknown | unknown |
| Link failure | unknown | unknown | unknown | unknown |
| Management channel failure | unknown | unknown | unknown | unknown |

## Latency targets

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `block_latency` | 5 s, **provisional** ([#277]) | Measured from the RPC being sent to the receiving router holding the route and target probes stopping. No measurement exists yet. *source*: a replacement of a route already sent to a peer is held until the peer's `advertisement_interval` (MinRouteAdvertisementInterval, [RFC 4271] §9.2.1.1) has passed since the previous announcement of the prefix to it, and is released when the interval ends ([ADR-091]; before #512 it was a fixed 30 s toward eBGP released on a 15 s tick, so up to about 45 s). The default toward eBGP is 30 s, so **this profile sets `advertisement_interval = 0`**, with which nothing is held; *test* `daemon/mrai_timing_tests.rs` (on a paused clock: 0 s with the setting 0, exactly the interval otherwise). A first announcement, a withdrawal, an announcement after a withdrawal, and iBGP peers (by default) are not held. No end-to-end bound has been measured | Target for a new block and, separately, for changing one that is in place. Percentile (p99 in [#286])? |
| `unblock_latency` | 5 s, **provisional** ([#277]) | Same start; ends when target probes arrive again. *source*: withdrawals are not held back. That deliberately deviates from §9.2.1.1, which also applies the interval to withdrawals ([`crates/ironbgpd/RFC.md`](crates/ironbgpd/RFC.md)) | Target for removing a block |

## Lab-only test parameters

Not operator inputs. They fix how a test measures, and are listed so that a deadline can refer to them.

| Parameter | Lab default | Basis |
|---|---|---|
| `probe_rate` | 50 packets/s | provisional ([#277]); sets the finest latency that can be resolved, 20 ms |
| `headroom` | 2x each load figure | provisional ([#286]) |
| `rss_growth` | under 5% after the first hour of a 24-hour run | provisional ([#286]); a leak threshold, not a requirement of any deployment |

## Management exposure and router software

| Parameter | Lab default | Known from this repository | Operator must answer |
|---|---|---|---|
| `management_exposure` | Non-loopback with mutual TLS, lab certificates, write access only for the lab controller | Loopback and plaintext by default; a non-loopback address needs mutual TLS or `allow_insecure`; read and write access are separate; reflection is off by default ([#232], closed; [README](crates/ironbgpd/README.md#securing-the-management-api)). The Prometheus endpoint, when `metrics_port` is set, listens on `metrics_address`, loopback by default, without authentication; any other address logs a warning and needs a firewall ([#307], closed; ADR-013; *test* `crates/ironbgpd/tests/metrics_bind.rs`). The health endpoints likewise bind `health_address`, loopback by default | Where does the controller run relative to the speaker? Who may write? Is the metrics endpoint reachable from elsewhere? |
| `router_software` | FRR, image pinned by digest. The e2e images now pin FRR 10.7.1 by digest, build BIRD 3.4.1 from its release tarball and fetch GoBGP 4.12.0 (`FRR_VERSION`, `BIRD_VERSION`, `GOBGP_VERSION` in `tools/ironbgp-e2e/Dockerfile*`; [PR #328]); the BIRD and GoBGP downloads are not checksum-verified ([`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md#interoperability-evidence-on-record)). The shared scenario suite is [#290] | Interoperability tests exist with all three (`tools/ironbgp-e2e/tests`). Nothing is known about any vendor router ([#287]) | Software, version and discard mechanism of the downstream routers |

## Provisional deadlines in the workflow issues

No operator value exists, so **none is confirmed**. Each maps to the parameter below and keeps
a lab default as its starting point. The issues cite these parameters by name, with the
provisional value alongside (edited 2026-12-02); when the two disagree, this table wins.

| Issue | Provisional value | Now refers to | Status |
|---|---|---|---|
| [#277] | block effective and traffic restored within 5 s of the RPC | `block_latency`, `unblock_latency` | provisional |
| [#277] | probe stream at 50 packets/s | lab-only `probe_rate` | provisional; at 50/s a latency cannot be resolved finer than 20 ms |
| [#279], [#284], [#285] | "the #277 deadlines", "the profile target", "single-peer latency target" | `block_latency`, `unblock_latency` | provisional |
| [#283] | router set equals desired set within 30 s of the last component being healthy | `recovery_window` in the [failure form](#the-form) | provisional |
| [#285], [#288] | "the recovery window", "a window no longer than the profile allows" | `recovery_window` for the speaker and router rows | provisional |
| [#286] | at least 2x of each load figure | lab-only `headroom` over `routes`, `update_rate`, `burst_size` | provisional |
| [#286] | p99 enforcement latency 5 s | `block_latency` at p99 | provisional |
| [#286] | RSS growth under 5% after the first hour | lab-only `rss_growth`; a leak threshold chosen by the lab, not an operator requirement | provisional |
| [#275] gate 3 | "headroom over the profile" | `headroom` | provisional |

One finding for those issues: with a 5 s block target, a *replacement* toward an eBGP peer can
be held for up to about 45 s before it is sent (see `block_latency`). The profile has to say
whether changing a block counts.

## Which issue consumes which parameter

Parameter names above are the keys. The failure form is `failure_policy`.

| Issue | Consumes |
|---|---|
| [#276] harness | the lab addressing table; the parameter names as keys of the private overlay |
| [#277] block and unblock | `families`, `prefix_lengths`, `direction`, `recognition`, `well_known_communities`, `session_type`, `hop_count`, `timers`, `block_latency`, `unblock_latency`, `router_software`, `probe_rate` |
| [#279] semantics | `families`, `prefix_lengths`, `direction`, `recognition`, `well_known_communities`, `session_type`, `block_latency`, `unblock_latency` |
| [#280] next hop | `recognition`, `session_type`, `hop_count` (inputs to the decision, now taken: [ADR-018]; its per-peer readback is [#359]) |
| [#281] queue overflow | `routes`, `burst_size`, `attribute_sets_per_batch`, `receivers` |
| [#282] restart behaviour | `failure_policy` (speaker rows), `graceful_restart`, `replay_hold`, `timers` (decision taken: [ADR-019]) |
| [#283] restart and reconciliation | `failure_policy`, `graceful_restart`, `replay_hold`, `timers`, `expiry`, `reconciliation`, `management_exposure` |
| [#284] GoBGP comparison | `recognition`, `session_type`, `timers`, `block_latency`, `unblock_latency`, `router_software` |
| [#285] isolation | `receivers`, `speakers`, `failure_policy` (router, link), `graceful_restart`, `block_latency`, `unblock_latency` |
| [#286] capacity and soak | `routes`, `update_rate`, `burst_size`, `attribute_sets_per_batch`, `receivers`, `expiry`, `reconciliation`, `block_latency`, `headroom`, `rss_growth` |
| [#287] target router | `router_software`, `recognition`, `session_type`, `hop_count`, `tcp_md5`, `graceful_restart` |
| [#288] pilot | `speakers`, `failure_policy`, `block_latency`, `management_exposure`, `router_software` |
| [#289] assertions | `recognition`, `well_known_communities`, `block_latency`, `failure_policy` (the "profile" kind of result) |
| [#290] shared suite | `router_software`, `session_type`, `hop_count`, `timers` |
| [#291] records | the template version, so a record says which profile it was judged against |

[#107]: https://github.com/dbrucknr/ironbgp/issues/107
[#108]: https://github.com/dbrucknr/ironbgp/issues/108
[#188]: https://github.com/dbrucknr/ironbgp/issues/188
[#223]: https://github.com/dbrucknr/ironbgp/issues/223
[#232]: https://github.com/dbrucknr/ironbgp/issues/232
[#233]: https://github.com/dbrucknr/ironbgp/issues/233
[#275]: https://github.com/dbrucknr/ironbgp/issues/275
[#276]: https://github.com/dbrucknr/ironbgp/issues/276
[#277]: https://github.com/dbrucknr/ironbgp/issues/277
[#279]: https://github.com/dbrucknr/ironbgp/issues/279
[#280]: https://github.com/dbrucknr/ironbgp/issues/280
[#281]: https://github.com/dbrucknr/ironbgp/issues/281
[#282]: https://github.com/dbrucknr/ironbgp/issues/282
[#283]: https://github.com/dbrucknr/ironbgp/issues/283
[#284]: https://github.com/dbrucknr/ironbgp/issues/284
[#285]: https://github.com/dbrucknr/ironbgp/issues/285
[#286]: https://github.com/dbrucknr/ironbgp/issues/286
[#287]: https://github.com/dbrucknr/ironbgp/issues/287
[#288]: https://github.com/dbrucknr/ironbgp/issues/288
[#289]: https://github.com/dbrucknr/ironbgp/issues/289
[#290]: https://github.com/dbrucknr/ironbgp/issues/290
[#291]: https://github.com/dbrucknr/ironbgp/issues/291
[#338]: https://github.com/dbrucknr/ironbgp/issues/338
[#303]: https://github.com/dbrucknr/ironbgp/pull/303
[PR #329]: https://github.com/dbrucknr/ironbgp/pull/329
[ADR-018]: DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit
[ADR-019]: DECISIONS.md#adr-019--restart-of-the-speaker-a-replay-hold-and-a-bounded-measured-gap
[ADR-062]: DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions
[ADR-065]: DECISIONS.md#adr-065--a-sessions-ttl-is-per-peer-ebgp-defaults-to-one-hop-gtsm-is-opt-in
[ADR-020]: DECISIONS.md#adr-020--outbound-overflow-and-lock-holds-sequencing-after-pr-324
[ADR-022]: DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds
[ADR-027]: DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart
[ADR-064]: DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic
[ADR-073]: DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store
[ADR-082]: DECISIONS.md#adr-082--a-single-change-goes-ahead-of-the-later-changes-a-session-still-owes
[ADR-091]: DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends
[#307]: https://github.com/dbrucknr/ironbgp/issues/307
[#351]: https://github.com/dbrucknr/ironbgp/issues/351
[PR #328]: https://github.com/dbrucknr/ironbgp/pull/328
[PR #352]: https://github.com/dbrucknr/ironbgp/pull/352
[PR #375]: https://github.com/dbrucknr/ironbgp/pull/375
[PR #379]: https://github.com/dbrucknr/ironbgp/pull/379
[#324]: https://github.com/dbrucknr/ironbgp/pull/324
[#359]: https://github.com/dbrucknr/ironbgp/issues/359
[RFC 1997]: https://www.rfc-editor.org/rfc/rfc1997.html
[RFC 3849]: https://www.rfc-editor.org/rfc/rfc3849.html
[RFC 4271]: https://www.rfc-editor.org/rfc/rfc4271.html
[RFC 4724]: https://www.rfc-editor.org/rfc/rfc4724.html#section-4.2
[RFC 5082]: https://www.rfc-editor.org/rfc/rfc5082.html
[RFC 5398]: https://www.rfc-editor.org/rfc/rfc5398.html
[RFC 5635]: https://www.rfc-editor.org/rfc/rfc5635.html
[RFC 5737]: https://www.rfc-editor.org/rfc/rfc5737.html
[RFC 7999]: https://www.rfc-editor.org/rfc/rfc7999.html#section-3.3
[RFC 8212]: https://www.rfc-editor.org/rfc/rfc8212.html
[RFC 8538]: https://www.rfc-editor.org/rfc/rfc8538.html#section-4
[RFC 8642]: https://www.rfc-editor.org/rfc/rfc8642.html
