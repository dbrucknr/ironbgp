# Pilot runbook: route origination beside the incumbent daemon

Part of [#288]. This is the procedure for piloting `ironbgpd` as the route-origination
speaker of the profile in [`ROUTE_ORIGINATION_PROFILE.md`](ROUTE_ORIGINATION_PROFILE.md): a
**blocking controller** pushes block and unblock routes over the management API, and the
**null-routing peer(s)** (receiving routers) discard traffic for them. The pilot replaces an
**incumbent daemon** (GoBGP) and must be removable quickly, without losing blocks.

**It is not a qualification.** Nothing here closes a gate. Gate status lives in
[`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md), which wins wherever the two disagree.
**The rollback in this document has not been rehearsed**: [#288] asks for a rehearsal in the lab,
under load, before the pilot, and that has not been done. Every step says whether anything
backs it.

Contents: [conventions](#conventions) · [1. go/no-go](#1-preconditions-and-gono-go) ·
[2. configuration review](#2-configuration-review) · [3. rollout](#3-rollout) ·
[4. rollback](#4-rollback-to-the-incumbent-daemon) ·
[5. planned restart and upgrade](#5-planned-restart-and-upgrade) ·
[6. open questions](#6-open-questions-for-the-operators-network-team) ·
[7. what this does not prove](#7-what-this-runbook-does-not-prove)

## Conventions

- **Evidence tags**, as in the profile: *test* names a test that exists; *source* means read from
  the code, not run; *RFC* quotes the clause; *ADR* cites [`DECISIONS.md`](DECISIONS.md).
  **unverified** means no source in this repository backs the statement.
- **Step status**: **verified by** *test X* means a test exercises that behaviour of
  `ironbgpd` (not the whole step, and not against the target router);
  **NOT yet rehearsed** means nobody has run the step as written.
- **Terms**: *block*, *missing block*, *obsolete block* and *recovery window* are defined in the
  profile's [failure policy](ROUTE_ORIGINATION_PROFILE.md#failure-policy). *Beside* means
  `ironbgpd` has its own session to each null-routing peer while the incumbent keeps its own;
  *in place* means `ironbgpd` takes over the incumbent's address and neighbour configuration.
- **Examples** use documentation addresses ([RFC 5737], [RFC 3849]) and private-use AS numbers.
  Real values belong in the operator's private copy of the profile, never in this repository.

| Example role | Value |
|---|---|
| `ironbgpd` (AS 64512) | `198.51.100.10` |
| Incumbent daemon (AS 64512) | `198.51.100.11` |
| Null-routing peer (AS 64513) | `198.51.100.1` |
| Blocking controller | `192.0.2.20` |
| Monitoring host | `192.0.2.30` |
| Discard next hop | `192.0.2.1` |
| Block community | `64512:666` |
| Block | `203.0.113.10/32` |

---

## 1. Preconditions and go/no-go

The profile's deployment row in
[`PRODUCTION_READINESS.md`](PRODUCTION_READINESS.md#deployment-profiles) is "pilot-ready" only
with "management-plane isolation, max-prefix limits, monitoring, tested rollback". The last of
these does not exist yet (section 4). The items below are what the pilot depends on; read their
current state in the linked gate or issue, not here.

| Item | Why the pilot depends on it | Where its status lives |
|---|---|---|
| Profile values ([#278], [PR #337]) | Every pass/fail limit below (abort thresholds, the allowed gap) is a profile value. [#288] consumes `speakers`, `failure_policy`, `block_latency`, `management_exposure`, `router_software`. All are `unknown` until the operator fills in a private copy | [`ROUTE_ORIGINATION_PROFILE.md`](ROUTE_ORIGINATION_PROFILE.md) |
| Full-table outbound, PR-1 ([#281]) | Before [PR #379] (merged 2026-12-03), a dump larger than the per-peer outbound queue reset the session; builds that contain it pace the dump and wait for room instead (*source*, [README](crates/ironbgpd/README.md#outbound-queue-overflow-and-recovery)). The profile records the thresholds observed before it (`attribute_sets_per_batch`). PR #379 is part 2 of the fix; part 3 (a paced table walk with bounded lock holds) follows. Neither clears the gate | [PR-1](PRODUCTION_READINESS.md#pr-1-bound-control-plane-stalls-under-production-load), [#281], [PR #379] |
| Next hop toward eBGP ([#280], ADR-018) | Decides whether the router sees the next hop the controller chose or this speaker's address. The per-peer `originated_next_hop_v4/_v6` setting exists, and runs against receiving FRR and BIRD routers are recorded in `PRODUCTION_READINESS.md`; per-peer readback is `GetExportStatus` ([#359], ADR-066; `SENT` is a local handoff, not installation), and the pilot's own router is not covered by those runs | [#280], [#359] |
| Target-router qualification ([#287]) | Nothing in this repository has been run against the vendor router (profile, `router_software`) | [#287] |
| Block and unblock through a router ([#277]) | The first end-to-end proof that a block is enforced | [#277] |
| Restart behaviour ([#282], [#283]) | ADR-019: "No uninterrupted blocking across a restart is claimed"; the gap is to be measured at a router, and has not been | [PR-7](PRODUCTION_READINESS.md#pr-7-define-persistence-and-restart-semantics-for-operator-mutations), [#282], [#283] |
| Two speakers, several routers ([#285]) | The rollback in section 4 relies on a block staying while either speaker advertises it | [#285] |
| Comparison with the incumbent ([#284]) | Shadow comparison (section 3) is a manual version of it | [#284] |
| Capacity and soak ([#286], PR-6) | The 24-hour soak is outstanding | [PR-6](PRODUCTION_READINESS.md#pr-6-produce-sustained-churn-and-soak-evidence), [#286] |
| Management plane, PR-2 ([#232]) | Implemented, with accepted limits (certificates read only at startup, no CRL) | [PR-2](PRODUCTION_READINESS.md#pr-2-secure-the-management-plane) |
| Coordinated shutdown, PR-3 ([#233]) | Section 4 and 5 rely on it. Not covered: [#342], [#343]. Since [#344] a NOTIFICATION is no longer lost to a reset when the peer is still sending; a drain that times out is logged and counted (ADR-058), and on a `withdraw` stop exits `3` (ADR-075). A Graceful Restart router without "N" keeps our routes across a `retain` stop since [#340] (no NOTIFICATION; shown with GoBGP, not the router) | [PR-3](PRODUCTION_READINESS.md#pr-3-implement-coordinated-startup-and-graceful-shutdown) |
| Readiness, PR-5 ([#235]) | A dead session task is detected, not recovered ([#223]) | [PR-5](PRODUCTION_READINESS.md#pr-5-supervise-required-background-tasks-and-expose-meaningful-readiness) |
| Advertise only what is forwarded, PR-12 ([#317]) | Relevant only with `fib_install = true` (section 2) | [PR-12](PRODUCTION_READINESS.md#pr-12-do-not-advertise-what-the-host-does-not-forward) |
| Limit on originated routes, PR-13 ([#621]) | Without it, a block list that outgrows the router's maximum-prefix or the host's memory loses every block at once. Implemented (ADR-093) and off until set: set `max_originated_routes_v4`/`_v6` below the router's maximum-prefix limit and within the host's memory ([section 2](#limit-on-originated-routes)). Not yet shown against the pilot's router | [PR-13](PRODUCTION_READINESS.md#pr-13-refuse-originations-past-a-configured-limit-before-any-limit-removes-every-route), [#621] |
| Upgrade and rollback contracts, PR-8 ([#238]) | Section 5. This runbook does not satisfy PR-8's "operator runbook" criterion: it covers a pilot rollback, not version compatibility | [PR-8](PRODUCTION_READINESS.md#pr-8-define-compatibility-upgrade-and-rollback-contracts), [#238] |

**Go/no-go.** Go only when each box is ticked, and record who ticked it and when:

- [ ] The profile is filled in privately, at least `speakers`, `failure_policy` (speaker and
      router rows), `block_latency`, `unblock_latency`, `management_exposure`, `router_software`
      and `routes`.
- [ ] Each open item in the table above is either closed or accepted in writing by the operator,
      with an owner and an expiry date (the last item of the
      [evidence checklist](PRODUCTION_READINESS.md#production-candidate-evidence-checklist)).
- [ ] The peak block count is below the outbound threshold that applies to the build being
      piloted (built before or after [PR #379]), with headroom the operator chose.
- [ ] The rollback in section 4 has been rehearsed in a lab, under load, with the results kept
      (see [Rehearsal record](#rehearsal-record)). **Not done.**
- [ ] `ironbgpd check <config>` exits `0` on the pilot host with the pilot configuration
      (*test* `crates/ironbgpd/tests/check_command.rs`).
- [ ] The section 6 questions are answered.

---

## 2. Configuration review

Review each setting below explicitly, even where the default is kept. "Default" is the
daemon's; it is a starting point, not a recommendation for this site.

### `fib_install` and `fib_required`

| | |
|---|---|
| Meaning | Whether routes are written into the host's kernel (Linux). `fib_required = true` makes kernel integration a readiness requirement; it cannot be combined with `fib_install = false` (*source*, `config.rs`) |
| Default | `fib_install = true`, `fib_required = false` |
| What matters here | Originated IPv4 routes are passed to the kernel like any selected route (*source*, `program_fib_v4` in [`daemon/fib.rs`](crates/ironbgpd/src/daemon/fib.rs)); originated IPv6 routes are not. With `true`, each IPv4 block is also a route **on the speaker host** toward the block's next hop, the route journal must be writable, `/readyz` fails while it cannot be written, startup removes journaled routes, and `shutdown_mode` applies to them ([README](crates/ironbgpd/README.md#health-and-supervision)). With `false`, nothing is written and no journal is needed. In both cases an originated route's next hop must **resolve** in `next_hop_table`, or it is held but not advertised ([README](crates/ironbgpd/README.md#kernel-routing-tables); *test* `tools/ironbgp-e2e/tests/next_hop_eligibility.rs`) |
| Question for the site | Does the speaker host forward any traffic? If not, is `fib_install = false` wanted? Either way, what resolves the next hop blocks are originated with (a connected route to the discard address, a static route, a default route)? A `blackhole` route on the host makes it unresolvable |

### Export and next-hop policy

| | |
|---|---|
| Meaning | An eBGP session's default export is reject ([RFC 8212]), so the session to a null-routing peer needs `export_default = "accept"`. `originated_next_hop_v4/_v6` decide whether that peer gets the next hop the controller chose (`"preserve"`) or the session's local address (`"rewrite"`). A route with `NO_EXPORT` is not sent to an eBGP peer (*test* `test_propagate_prefix_no_export_suppresses_ebgp_but_allows_ibgp`) |
| Default | eBGP: `export_default = "reject"`, `import_default = "reject"`; `originated_next_hop_v4/_v6 = "rewrite"` |
| What matters here | ADR-018 prefers an agreed community ([RFC 7999]) with the router applying the discard; next-hop signalling stays supported. `"preserve"` toward eBGP is a configured deviation from [RFC 4271] §5.1.3, which allows a third-party next hop only where the peer "shares a common subnet with this address"; the daemon does not check that ([#351]). A **replacement** of a route already sent goes at once: no peer has a MinRouteAdvertisementInterval by default. Leave `advertisement_interval` unset on the session; with a value set, a replacement inside the interval waits for its end ([ADR-091](DECISIONS.md#adr-091--minrouteadvertisementinterval-is-a-per-peer-setting-released-when-the-interval-ends); profile, `block_latency`) |
| Question for the site | Community, next hop, or both? If next hop, is the discard address on the shared subnet? Do the incumbent's announcements carry exactly the same next hop and communities (section 3 compares them)? Does changing a block in place count against `block_latency`? |

Router-side guard rails ([#288] scope), configured on the null-routing peer, not here:
a **maximum-prefix limit** on the `ironbgpd` neighbour, sized from the profile's peak `routes`
plus headroom, and an **import filter** that accepts only the agreed block scope, prefix lengths
and community. Their exact form and behaviour on the target router is **unverified** ([#287]).

### Limit on originated routes

| | |
|---|---|
| Meaning | `max_originated_routes_v4`/`_v6` (`[daemon]`): an origination that would take a family past its limit is refused whole with `RESOURCE_EXHAUSTED`, before anything is applied; withdrawals and changes to existing routes are always accepted (ADR-093; *test* `crates/ironbgpd/tests/originated_limit.rs`) |
| Default | none: no limit, and `ironbgpd check` warns |
| What matters here | The router's maximum-prefix limit and the host's memory each remove **every** block when reached; this one removes none. So it must be the first reached: `expected peak < max_originated_routes < router maximum-prefix`, and the memory at that count, measured, within the host's budget. A refused block is **not in place**: alert on `increase(ironbgpd_originated_routes_refused_total[5m]) > 0`, and on `/readyz` degraded `originated_routes_near_limit` (from `originated_routes_warn_percent`, default 90). That reason must not trigger a restart, which would lose every block. The limit is read at start only; lowering it below the table has the next replay refused in part. The controller can read it with `GetOriginationLimits` and should check its own against it at start; a refusal carries the numbers in `OriginationLimitExceeded` (ADR-099) |
| Question for the site | What is the router's maximum-prefix for this session, does it count other sources, and is its action a teardown or a warning? What does the controller do with `RESOURCE_EXHAUSTED`, during normal work and during a replay? |

### Graceful Restart and stale-route timers

| Setting | Meaning | Default | Question for the site |
|---|---|---|---|
| `graceful_restart_time` (`[daemon]`) | The Restart Time this speaker advertises. At the router it is a **reconnection deadline**, not a cap on retention: "If the session does not get re-established within the "Restart Time" that the peer advertised previously, the Receiving Speaker MUST delete all the stale routes" ([RFC 4724] §4.2). Above 0, `ironbgpd` also sets the [RFC 8538] "N" bit (*source*, [`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#what-it-costs)) | `0`: no family listed, so peers withdraw our routes at once on session loss. The README suggests 120–300 for blackhole use | How long may blocks be held stale at the router while this speaker is away? Does the router accept the value? |
| The router's own stale timer | What bounds the router's retention of **our** routes overall, before and after reconnection: [RFC 8538] §4.1 makes it mandatory, "A suggested default value for the stale timer is 180 seconds". It is configured on the router, not here | the router's | Its value for this session (section 6) |
| `stale_route_time` (`[[peers]]`) | `ironbgpd`'s own RFC 8538 §4.1 stale timer, for routes **it learned from that peer**. It does not affect how long the router keeps our routes ([README](crates/ironbgpd/README.md#the-stale-timer-rfc-8538-41)) | `180`; `AddPeer` peers always get the default | Does the null-routing peer send routes to this speaker at all? If not, it has no effect |
| `restarting` | Forces the Restart State (R) bit on every start, a first start included, which [RFC 4724] §4.2 forbids. Not needed: the daemon sets R on the first OPEN to each peer after any restart, clean or crash, from its restart marker, and clears it on a first start ([RFC 4724] §4.1, #531). Only for a host whose state cannot survive a restart. Does not affect the Forwarding State bit | `false` | Leave `false` |
| `restart_marker` | Where the restart marker is kept. **Required whenever `graceful_restart_time > 0`**: a configuration without it is refused at startup and by `ironbgpd check`, which also warns if the directory is missing or not writable (by the user running the check). The first start creates it (flushed, with its directory) before any session; nothing removes it; every later start finds it and sets R. **It must be on persistent storage** the daemon's user can write: not `/run` or another `tmpfs`, and not a container layer replaced at each restart. If it cannot be read, created or flushed, the start goes on with R clear (a fallback, not a claim of a first start), logs a WARN, and reports `restart_detection_unavailable` (see "Where the restart marker goes" in section 5) (ADR-027's amendment; *test* `crates/ironbgpd/tests/restart_marker.rs`) | none (required with GR) | `/var/lib/ironbgpd/restart-marker`, on persistent storage, writable by the daemon's user |
| `forwarding_state_after_restart` | Sets the Forwarding State bit in the first OPEN after a **planned** restart (SIGTERM with `shutdown_mode = "retain"`), so a router that follows [RFC 4724] §4.2 keeps the retained blocks until End-of-RIB instead of flushing them as the session returns. Refused unless `graceful_restart_time > 0`, `replay_timeout` is above 0 and below the advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`. A crash still clears the bit. The record's directory must be writable by the daemon's user: see `planned_restart_record` and "Where the record goes" in section 5 (ADR-027; *test* `crates/ironbgpd/tests/forwarding_state_after_restart.rs`; BIRD e2e `forwarding_state_bird`) | `false` | Is the router a Graceful Restart helper that reads the bit and flushes when it is clear? Do the advertised next hops forward without the speaker host? See the restart budget in section 5 and the questions in section 6 |
| `forwarding_state_after_crash` | Sets the Forwarding State bit in the first OPEN after **any** restart, a crash included, when the start read the originated-route store (`originated_route_store`, default `<config>.originated`) back intact. Each origination is flushed to the store before it is applied, each withdrawal after; nothing in it is advertised, the controller still replays, and End-of-RIB still waits for `CompleteReplay`. Same conditions as above. Alert on `originated_store_corrupt`, `originated_store_unusable`, `originated_store_failed` (each means a start with F = 0) (ADR-073; *test* `crates/ironbgpd/tests/forwarding_state_after_crash.rs`; lab `xrd-restart` `sigkill-retain`) | `false` | What is the router's stale timer (RFC 8538 §4.1)? Without `CompleteReplay` it alone bounds a block withdrawn while the daemon was down. Does the store's disk have room for about twice the table? `"replay"` (ADR-073's amendment, #569) claims the same by configuration, with no store, when `CompleteReplay` comes before any session (F = 0 if the replay timeout releases the hold); not for the pilot until the XRd restart scenario has run it |

Two consequences for this pilot, both from ADR-019 and the profile's
[restart evidence](ROUTE_ORIGINATION_PROFILE.md#restart-evidence):

- After a **process restart**, the first OPEN has the Forwarding State bit clear, so a router
  following RFC 4724 §4.2 "MUST immediately remove all the stale routes" when the session
  returns (*test* `forwarding_state_clear_removes_stale_routes_at_reestablishment`,
  `tools/ironbgp-e2e/tests/graceful_restart_reconnect.rs`). Graceful Restart bridges the downtime,
  not the replay. The exception is opt-in: `forwarding_state_after_restart`, after a planned
  restart only (ADR-027). Plan as if the router flushes whenever the bit is clear: that is what
  §4.2 requires, and a router seen keeping routes anyway (GoBGP) is not something to rely on.
- The [RFC 8538] "N" bit is **not** a prerequisite for every recovery path. It matters only when
  a NOTIFICATION ends the session, and only if both sides sent it (RFC 8538 §§2–4): with it, a
  `retain` stop's Cease keeps the blocks; without it, `retain` sends no NOTIFICATION and the
  router keeps them under RFC 4724 §4.2 alone (ADR-026). A crash sends none either way.
- After a **lost session within one process**, the bit is set, and the router keeps stale routes
  until updates, End-of-RIB or its stale timer replace them (*test*
  `forwarding_state_set_keeps_stale_routes_until_end_of_rib`). A block withdrawn meanwhile can
  stay enforced until then.

### Replay and startup deferral

| Setting | Meaning | Default | Question for the site |
|---|---|---|---|
| `replay_timeout` | Hold every BGP session at startup until the controller calls `CompleteReplay`, or this many seconds pass (*test* `crates/ironbgpd/tests/replay_gate.rs`). ADR-019 enables it for controller-managed deployments. Blocks survive at the router only if *time down + time held + time to establish* < the `graceful_restart_time` the stopped process advertised, and the router's stale timer ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#holding-sessions-until-the-controller-has-replayed)). A timeout starts the sessions with whatever was replayed; End-of-RIB still waits for `CompleteReplay` (ADR-062), so the router keeps what it retained, stale, until then or its stale timer | `0` (off) | How long does a full replay take at peak `routes`? Can the controller call `CompleteReplay`? |
| `selection_deferral_time` | Defers route selection, FIB programming and outbound advertisement after start until GR peers send End-of-RIB or the timer expires (RFC 4724 §4.1, ADR-089). It starts when held sessions start, so it lengthens the post-restart gap | `0` (off) | Is there a reason to defer on an origination-only speaker? |

`/readyz` answers 200 while sessions are held; do not make readiness wait for the replay, or a
controller that waits for a ready daemon never replays (*source*, `PERSISTENCE.md`).

### Management API, metrics and health exposure

| | |
|---|---|
| Meaning | `[daemon.management] address` (gRPC, port `grpc_port`); a non-loopback address needs `[daemon.management.tls]` (mutual TLS, `write_clients` and `read_clients` by certificate name) or `allow_insecure = true`. `metrics_address` and `health_address` bind the unauthenticated `/metrics`, `/livez`, `/readyz` |
| Default | All three on `127.0.0.1`; plaintext, no authentication, reflection off. `/metrics` and the health endpoints are off unless `metrics_port` / `health_port` are set |
| What matters here | Loopback plaintext trusts every local process. Certificates and client lists are read only at startup, so rotating or revoking one is a **restart**, which loses originated routes (PR-2 accepted limits; section 5). *Test* `tools/ironbgp-e2e/tests/management_security.rs`, `crates/ironbgpd/tests/certificate_rotation.rs`, `crates/ironbgpd/tests/metrics_bind.rs` |
| Question for the site | Does the controller run on the speaker host (loopback) or elsewhere (mutual TLS plus a firewall)? Which identities may write, and which only read? Who scrapes `/metrics` and probes `/readyz`, from where? |

### Hold, keepalive, ConnectRetry and SendHoldTimer

| Setting | Meaning | Default | Question for the site |
|---|---|---|---|
| `hold_time` (`[daemon]`, per-peer override) | Proposed Hold Time; the negotiated value is the lower of the two sides. `0` or at least 3 ([RFC 4271] §4.2) | `90`, the RFC's "suggested default value for the HoldTime" (§10) | The router's hold time; what silent-loss detection time is acceptable (profile, link-failure row)? |
| Keepalive | A third of the negotiated Hold Time; not configurable separately (*test* `test_keepalive_interval_is_third_of_hold_time`; [RFC 4271] §4.4) | 30 s at hold 90 | Does the router require a specific keepalive? |
| `idle_hold_time`, `max_idle_hold_time` (per peer) | After an Established session ends, or a connection fails to establish, the peer stays Idle for `idle_hold_time` and **refuses inbound connections** meanwhile, then dials ([RFC 4271] §8.1.1 `IdleHoldTime`; [#108]). A peer that keeps failing within a minute of each session has the wait doubled, up to `max_idle_hold_time` (`DampPeerOscillations`) | `1`, `60` | How long after a router restart or a session reset may blocks be missing? This wait is part of that window |
| `automatic_retry_limit` (per peer) | [RFC 4486] §4's bound on consecutive automatic restarts after the router refuses the session with a Cease (Administrative Shutdown, Peer De-configured, Connection Rejected, Out of Resources), and on `max_prefixes_restart` restarts. Past it the peer stays down until `StartPeer` ([#225]) | `10`; `0` for no bound | Does the router answer with Administrative Shutdown while it is being maintained? If so, how long, and should the bound be `0`? |
| `connect_retry_time` (per peer) | Paces dials that fail: the next waits this long in Active, still accepting the router's connection | `120`, the RFC's suggested default (§10) | Can the router be unreachable when the session restarts? |
| SendHoldTimer ([RFC 9687]) | Closes a session to a peer that has not taken any message for that long | Not configurable ([#205]): "the greater of: 8 minutes or 2 times the negotiated HoldTime" (§6; *source*, `SendHoldTime::RECOMMENDED` in `daemon/peer.rs`, `daemon/bootstrap.rs`) | Is up to 8 minutes acceptable before a stuck router session is closed? |

In a build before [PR #379] (merged 2026-12-03), a full outbound queue also resets a session, and
recovery then waits for `idle_hold_time` ([README](crates/ironbgpd/README.md#how-long-recovery-takes)).
PR #379 removed that reset, leaving the SendHoldTimer as the only close for a peer that stops
reading; check that the piloted build contains it.

**Timing after a loss.** A lost session dials again after `idle_hold_time` (1 s by default),
whatever `connect_retry_time` is (*test* `lost_session_redials_after_the_idle_hold_with_default_timers`,
`crates/ironbgp-session/tests/reconnect_timing.rs`, run with the 120 s default). A peer that keeps
failing has the wait doubled up to `max_idle_hold_time` (*test* `a_peer_that_keeps_failing_is_damped`,
`repeated_failures_double_the_hold_up_to_the_maximum`). A redial from the router during the wait
is refused at once (*test* `a_redial_during_the_idle_hold_is_refused_promptly`). Design: *ADR*
ADR-023.

**Pilot recommendation 1: `automatic_retry_limit = 0`.** With one null-routing peer per daemon,
the [RFC 4486] §4 bound can stop the only session: after 10 consecutive refusals (for example a
router answering every OPEN with Cease / Administrative Shutdown during maintenance) the session
stays down until `StartPeer` (*test* `rfc4486_4_refused_sessions_stop_at_the_retry_bound_until_started`),
and blocks stop reaching the router. With `0` the session keeps retrying (*test* `no_limit_never_stops`;
`zero_restarts_without_bound` for `max_prefixes_restart`; the mapping of `0` to no bound is
*source*, `PeerConfig::automatic_retry_limit` in `crates/ironbgpd/src/config.rs`). Damping still holds
retries to at most one per `max_idle_hold_time` (60 s) while the router keeps refusing, which
costs the router one TCP connection and one OPEN a minute.

- **This departs from RFC 4486 §4**, as operator policy: *RFC* "An implementation SHOULD impose
  an upper bound on the number of consecutive automatic retries. Once this bound is reached, the
  implementation would stop re-trying any BGP connections until some administrative
  intervention". The pilot trades that SHOULD for not needing an operator to restore blocks
  after router maintenance.
- **Pair it with a session-down alert** (`ironbgpd_bgp_session_up == 0` for longer than a
  maintenance window; see [Alerts](#alerts)): without the bound, nothing else stops a peer that
  refuses for ever from going unnoticed.
- **Alternative:** keep the default `10` and alert on
  `increase(ironbgp_session_automatic_restarts_stopped_total[10m]) > 0`, then call `StartPeer`
  once the router accepts sessions again. The metric is emitted when the bound is reached
  (*source*, `start_idle_hold_timer` in `crates/ironbgp-session/src/transport/mod.rs`); a stopped
  peer is **not** shown as such in `ListPeers` or `WatchPeers` (`TODO.md`), so the alert is the
  only signal besides the error log.

**Pilot recommendation 2: `connect_retry_time` of 5 to 10 s,** instead of the 120 s that
[RFC 4271] §10 suggests. It only paces dials that fail: if the first dial after the idle hold
fails (the router still rebooting, a link not yet up), the next waits `connect_retry_time` in
Active, so with 120 s the blocks can be missing for two more minutes unless the router dials
first.

- *RFC* §8.2.2: "The exact value of the ConnectRetryTimer is a local matter, but it SHOULD be
  sufficiently large to allow TCP initialization." When the timer expires in Connect the dial
  in flight is abandoned and a new one started (*test* `connect_retry_abandons_the_previous_dial`),
  so the value is how long one TCP handshake may take. [RFC 6298] §2.1: "Until a round-trip time
  (RTT) measurement has been made ..., the sender SHOULD set RTO <- 1 second", doubling on each
  retransmission (§5.5). A 5 s timer leaves room for the SYN and two retransmissions (at about 1 s
  and 3 s); 10 s for a third. On the one-hop link to the router a handshake that needs more is
  better retried from scratch.
- The session never uses less than 1 s (*test* `zero_retry_time_does_not_spin_on_a_rejected_open`).
- *RFC* §10: "jitter SHOULD be applied to the timers associated with ... ConnectRetryTimer".
  **Jitter is not implemented** (`TODO.md`); with one peer per daemon there are no peaks to
  spread, but two daemons restarted together dial in step.

### Shutdown

| Setting | Meaning | Default |
|---|---|---|
| `shutdown_mode` | `"withdraw"`: kernel routes removed, and every peer flushes our routes at once (Hard Reset where "N" was exchanged, Cease otherwise). `"retain"`: kernel routes kept; a Graceful Restart peer keeps our routes as stale: with "N" it is sent the plain Cease ([RFC 8538] §4), without "N" the connection is closed with **no NOTIFICATION**, since any NOTIFICATION would make it flush ([RFC 4724] §4: "the normal BGP procedures MUST be followed when the TCP session terminates due to the sending or receiving of a BGP NOTIFICATION message"; §4.2 retains on a TCP termination; [#340]). A peer without Graceful Restart is sent the Cease and flushes. Full matrix in the [README](crates/ironbgpd/README.md#stopping-ironbgpd) | `"withdraw"` |
| `shutdown_deadline` | Seconds, 1–300, for the whole stop. The router gets until 250 ms before it to read the Cease and end its side of the connection (ADR-075): set it above the time the router takes for that at full table, which has not been measured, and set the unit's `TimeoutStopSec` above it | `5` |
| `shutdown_message` | [RFC 9003] reason sent to peers when the daemon stops; `RemovePeer` sends Cease / Peer De-configured with no reason (ADR-024) | none |

*Test* `crates/ironbgpd/tests/shutdown.rs`
(`withdraw_mode_sends_a_hard_reset_to_a_peer_that_exchanged_the_n_bit`,
`retain_mode_sends_no_hard_reset_to_a_peer_that_exchanged_the_n_bit`).

**For the pilot, use `"retain"`** (owner decision, 2026-12-15). For a blocking deployment the
costly error is lifting blocks, and `"withdraw"` lifts every block for the whole of each planned
restart: until the daemon is back, the replay is sent and the router has installed it. With
`"retain"` the router keeps the blocks; with the Forwarding State bit set on return
(`forwarding_state_after_crash`, or `forwarding_state_after_restart` for planned restarts only)
it keeps them until End-of-RIB, then removes any no longer wanted. Without either setting (as in
the example below) the bit is clear, so the router removes them when the session returns and the
first UPDATE brings back the replayed set: a short gap, not one as long as the restart (section 5).
The cost is bounded: if the
daemon never returns, the router drops them when the advertised Restart Time ends, and a block
withdrawn while the daemon was down stays until End-of-RIB. The GR restart scenarios at the XRd
lab ran with `"retain"` ([#283]).

When the intent is to **stop blocking** (decommissioning, or taking the speaker out of service
during an incident), don't rely on `shutdown_mode`: it is read only at startup, so editing the file
does not change how the running daemon stops. Call `RemovePeer` for the router's peer first. It
sends Cease / Peer De-configured, inside a Hard Reset where "N" was exchanged, so the router
flushes our routes at once either way (ADR-024; [RFC 8538] §3.1; [RFC 4724] §4). Check at the
router that the blocks are gone, then stop the daemon. Set `"withdraw"` in the file as well if the
daemon may be started again before the peer is meant to carry blocks.

### Example

```toml
[daemon]
local_as              = 64512
bgp_id                = "198.51.100.10"
hold_time             = 90
graceful_restart_time = 120     # reconnection deadline at the router (RFC 4724 §4.2)
restart_marker        = "/var/lib/ironbgpd/restart-marker"  # required with GR (section 5)
replay_timeout        = 30      # well below graceful_restart_time minus expected downtime
fib_install           = false   # only if the host forwards nothing (section 2)
health_port           = 9180
metrics_port          = 9179
metrics_address       = "198.51.100.10"   # firewall to the monitoring host
shutdown_mode         = "retain"    # keeps blocks through a planned restart; see "Shutdown" above
shutdown_deadline     = 20
shutdown_message      = "ironbgpd pilot: planned stop"

[daemon.management]
address = "198.51.100.10"

[daemon.management.tls]
certificate   = "tls/server.pem"
private_key   = "tls/server.key"
client_ca     = "tls/client-ca.pem"
write_clients = ["dns:controller.example"]
read_clients  = ["dns:monitor.example"]

[[peers]]
address                = "198.51.100.1"     # null-routing peer
remote_as              = 64513
export_default         = "accept"           # RFC 8212: eBGP exports nothing otherwise
ebgp_multihop          = 2                  # router hops to the peer; eBGP sends at TTL 1 without it (ADR-065)
originated_next_hop_v4 = "rewrite"          # or "preserve" for next-hop signalling
idle_hold_time         = 1                  # under graceful_restart_time (RFC 4724 §4.2)
connect_retry_time     = 5                  # pilot: 5-10 s, see "Timing after a loss"
automatic_retry_limit  = 0                  # pilot: departs from RFC 4486 §4; alert on session down
max_prefixes_v4        = 100                # what this peer may send us, if anything
```

Every value is illustrative. Run `ironbgpd check` on it before use.

---

## 3. Rollout

### Beside or in place

| | Beside (recommended for the pilot) | In place |
|---|---|---|
| Router configuration | A second neighbour for `ironbgpd`; the incumbent's stays | The incumbent's neighbour, address and AS reused |
| Two speakers advertise at once | Yes. The router selects among the routes it holds for a prefix ([RFC 4271] §9.1), so **a block stays while either speaker advertises it** (profile, `speakers`; [#285]) | No |
| Rollback | Stop `ironbgpd`; the incumbent's routes remain (section 4A) | Stop `ironbgpd`, start the incumbent, replay: a gap (section 4B) |
| What it requires | The controller writes both speakers, and withdrawals reach both (profile, `speakers`); the router accepts two sessions from the same AS. **unverified** for the target router | Nothing extra |
| Risk | A block one speaker withdraws stays enforced through the other: an **obsolete block** until both withdraw. Next hops or communities that differ between the two make the router's choice matter | The switch itself is a missing-block window |

### Phases

[#288] asks for entry and exit criteria, duration, owner and abort thresholds per phase. The
durations and thresholds are operator values; none exists yet, so each cell names the profile
parameter that sets it.

| Phase | Entry | What runs | Exit | Abort when |
|---|---|---|---|---|
| 0. Lab rehearsal | Section 1 table reviewed | The full rollback (section 4) against a lab router, under load from the profile's `routes` and `update_rate` | Rehearsal record kept; the router's enforced set equalled the desired set throughout, apart from a window no longer than `recovery_window` (speaker rows of `failure_policy`) | Any window exceeds `recovery_window`, or any block is missing unexplained |
| 1. Shadow | Phase 0 passed; go/no-go ticked | `ironbgpd` beside the incumbent; the controller writes both; the router **receives but does not enforce** `ironbgpd`'s routes (an import policy that keeps them without the discard action; its form on the target router is **unverified**) | Inventories match (below) for the operator's chosen duration, through at least one controller restart and one planned `ironbgpd` restart | Any unexplained inventory difference; any alert below |
| 2. Limited | Shadow exit | Enforcement enabled for `ironbgpd`'s routes on one router or for a limited prefix scope, the incumbent still advertising everything | Blocks enforced within `block_latency`, unblocks within `unblock_latency`, for the operator's duration | A missing or obsolete block longer than the `failure_policy` limits; latency over target |
| 3. Wider | Limited exit | All routers, all blocks; the incumbent kept ready (section 4) | Operator decision | As phase 2 |

The owner of each phase is the operator. This repository has no owner to name.

### Checks, each phase

**Sessions.** `ironbgpd_bgp_session_up{peer}` is `1`; `GetPeer`/`ListPeers` show
`Established` with a rising `uptime_seconds`. Compare uptime or
`ironbgpd_bgp_sessions_established_total`, not state alone: a poll can miss a short outage
([README](crates/ironbgpd/README.md#what-to-watch)).

**Inventory, three ways.** Compare prefix, next hop and every community:

1. The controller's desired set against `ListOriginatedRoutes` (both families), by the
   [reconcile loop](crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes) (*test*
   `crates/ironbgpd/tests/reconcile.rs`).
2. The same desired set against the incumbent's RIB.
3. What the router holds from each neighbour. This is the only one that shows delivery: a
   successful call and the inventory are "not evidence that a peer has the routes" (*source*,
   `PERSISTENCE.md`), and `ironbgpd_bgp_adj_rib_out_prefixes` counts what was put in the
   Adj-RIB-Out, not what was sent.

`ironbgpd_bgp_originated_routes{afi}` should equal the desired count per family. `/readyz`
does **not** wait for sessions or the replay ([README](crates/ironbgpd/README.md#health-and-supervision)),
so it is not a delivery check.

**Readiness and health.** `/readyz` 200; `ironbgpd_health_ready == 1`;
`ironbgpd_health_unmet_requirement` and `ironbgpd_health_degraded` say why when not.

**With [PR #379]** (merged 2026-12-03), if the piloted build contains it:
`ironbgpd_bgp_outbound_pending_prefixes{peer,afi}` and
`ironbgpd_bgp_outbound_oldest_pending_seconds{peer,afi}` return to 0 after each change;
`ironbgpd_bgp_initial_export_seconds{peer,afi}` gives Established-to-End-of-RIB per session;
`ironbgpd_bgp_outbound_queue_full_total{peer}` counts waits for room. **In a build before PR #379**, the
only overflow-specific signal is the log line `closing session: outbound UPDATE channel
overflowed`, with `sessions_terminated_total{reason="notification_sent"}`.

### Alerts

The categories are [#288]'s. Thresholds are operator values.

| Category | Signal | Source |
|---|---|---|
| Session state | `ironbgpd_bgp_session_up == 0`; `increase(ironbgpd_bgp_sessions_terminated_total[10m]) > 0` by `reason`; the same on the router for both neighbours | [Metrics reference](crates/ironbgpd/README.md#metrics-reference) |
| Inventory difference | The controller's reconcile pass finds work to do on more than one pass in a row, or the three-way comparison above differs; `ironbgpd_bgp_originated_routes` differs from the desired count | the controller; not an `ironbgpd` metric |
| Replay | `ironbgpd_sessions_held == 1` longer than expected; `increase(ironbgpd_replay_timeouts_total[1h]) > 0`; `ironbgpd_replay_incomplete == 1` with `ironbgpd_sessions_held == 0` (End-of-RIB withheld: `/readyz` degraded `replay_incomplete`) | [`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#holding-sessions-until-the-controller-has-replayed) |
| Limit on originated routes | `increase(ironbgpd_originated_routes_refused_total[5m]) > 0` (blocks not placed); `ironbgpd_bgp_originated_routes / ironbgpd_originated_route_limit >= 0.9` (`/readyz` degraded `originated_routes_near_limit`) | ADR-093 |
| Enforcement latency | Probe-measured time from RPC to traffic dropped (and restored) against `block_latency` / `unblock_latency`. `ironbgpd` has no metric for it. With #379 (merged): `outbound_oldest_pending_seconds` as a leading indicator | profile; [#277] |
| Memory | Host or cgroup RSS of the process. `ironbgpd` exports no process-memory metric (*source*, metric names in `crates/ironbgpd/src/metrics.rs`) | the host |
| Task health | `increase(ironbgpd_task_failures_total[10m]) > 0`; `ironbgpd_health_ready == 0`; the process exit status (a lost required task ends the process) | [Health and supervision](crates/ironbgpd/README.md#health-and-supervision) |
| Event loop | `ironbgpd_state_lock_hold_seconds`, `ironbgpd_event_loop_batch_events`, `ironbgp_session_keepalive_lateness_seconds` | PR-1 |
| Kernel (with `fib_install = true`) | `ironbgpd_bgp_fib_journal_failing == 1`; `ironbgpd_bgp_fib_routes_uninstalled > 0`; `increase(ironbgpd_bgp_fib_write_failures_total[10m]) > 0` | PR-12 |
| Persistence | `increase(ironbgpd_sidecar_write_failures_total[1h]) > 0` (dynamic peers) | [`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md) |

---

## 4. Rollback to the incumbent daemon

**Every sequence below is NOT yet rehearsed.** The individual `ironbgpd` behaviours cited are
tested; the sequence, the incumbent's behaviour, and the router's behaviour are not.

### 4A. Beside: stop `ironbgpd`, the incumbent carries the blocks

Order matters because a block stays while either speaker advertises it. Make the incumbent
complete **first**, then remove `ironbgpd`.

| # | Step | Status |
|---|---|---|
| 1 | Freeze changes in the controller, or make sure it writes the incumbent as well | NOT yet rehearsed |
| 2 | Replay the full desired set to the incumbent and read its RIB back; it must equal the desired set | NOT yet rehearsed |
| 3 | At the router, confirm the incumbent's neighbour holds every block (prefix, next hop, communities), and that those routes are the ones enforced, or would be if `ironbgpd`'s were gone | NOT yet rehearsed; router side **unverified** ([#287]) |
| 4 | Stop the controller writing to `ironbgpd` | NOT yet rehearsed |
| 5 | `systemctl stop` (SIGTERM) with `shutdown_mode = "withdraw"`: sessions closed with Cease / Administrative Shutdown, inside a Hard Reset where "N" was exchanged, so a router following [RFC 8538] §3.1 flushes `ironbgpd`'s routes at once (a router without "N" flushes on the Cease, [RFC 4724] §4); kernel routes removed; exit `0` if clean. **Exit `3`**: the router had not ended its side of the connection by `shutdown_deadline`, so it may not have read the Cease; in an IOS-XR lab run that happened once in three stops at about 2.9M routes, and the router kept our routes as stale until its restart timer ended. Check it at step 6, and expect to wait out that timer | verified by *test* `crates/ironbgpd/tests/shutdown.rs` (against a test peer, not the router) |
| 6 | At the router, `ironbgpd`'s neighbour is down and holds nothing; every block is still enforced through the incumbent | NOT yet rehearsed |
| 7 | Remove `ironbgpd`'s neighbour from the router, or leave it down. Disable the unit so it does not start again | NOT yet rehearsed |

**What happens to blocks.** With step 3 done, each block is held from the incumbent while
`ironbgpd`'s copy is flushed, so none should go missing: by [RFC 4271] §9.1 the router selects
from the routes it still holds. That is the expected outcome, **unverified**: no run has
measured whether the router's forwarding changes transiently as it switches paths. A block that
only `ironbgpd` advertised (a divergence missed in step 2) **goes missing** at step 5.

**Why `withdraw` here.** With `retain` and "N", the router keeps `ironbgpd`'s routes as stale
until `graceful_restart_time` or its stale timer, so a block the controller withdraws from both
speakers in that time stays enforced: an obsolete block (profile, link-failure row; [RFC 8538]
§4.1).

**Verify.** Router: `ironbgpd`'s neighbour down with zero prefixes; the incumbent's neighbour
holds the desired set; a probe to a blocked target is dropped and one to a control target is not
(profile, `probe_rate`). Controller: its next reconcile against the incumbent finds nothing to do.

### 4B. In place: swap the incumbent back in

There is a gap. Its length depends on what the router keeps while the speaker changes.

| # | Step | Status |
|---|---|---|
| 1 | Have the incumbent's configuration and the controller's replay ready | NOT yet rehearsed |
| 2 | Stop `ironbgpd` (SIGTERM). Choose the mode: `withdraw` flushes at once at every router (Hard Reset with "N"; Cease without); `retain` keeps the blocks stale at a router that negotiated Graceful Restart, with "N" (plain Cease) or without it (no NOTIFICATION) | verified by *test* `crates/ironbgpd/tests/shutdown.rs` (test peer); retention at a Graceful Restart peer by e2e `retain_shutdown_*` (GoBGP, not the router) |
| 3 | Start the incumbent on the same address | NOT yet rehearsed |
| 4 | Replay the desired set to the incumbent | NOT yet rehearsed |
| 5 | Verify as in 4A | NOT yet rehearsed |

**What happens to blocks.**

- `withdraw`, or a router without Graceful Restart: every block is **missing** from step 2 until the router
  has the incumbent's replayed routes: the incumbent's start, its session establishment (the
  router's reconnect timing applies), the replay, and UPDATE processing. No bound exists; it is
  measured by the rehearsal.
- `retain` with Graceful Restart negotiated (with or without "N"): the router keeps the blocks as stale until the session returns,
  `graceful_restart_time` expires, or its stale timer fires, whichever is first. When the
  incumbent's session comes up, whether the router flushes depends on the Forwarding State bit
  **the incumbent** sends ([RFC 4724] §4.2). What the incumbent sends after a fresh start, and
  whether the router treats it as the same peer, is **unverified**. If it flushes, the gap runs
  from then until the replayed routes arrive.

Prefer 4A for the pilot.

### Rehearsal record

What a rehearsal keeps, so that phase 0 can pass ([#291] defines evidence records): the
`ironbgpd` commit and config; the incumbent's version and config; the router's software and
relevant configuration; block count and update rate during the run; for each step, its start
and end times; per (router, prefix), the first and last time a block was missing or obsolete,
taken from probe and router timestamps rather than when someone looked; whether "N" was
exchanged on each session; and `ironbgpd`'s exit status and log. Pass when every window is
within `recovery_window`.

---

## 5. Planned restart and upgrade

### Restarting `ironbgpd`

Originated routes are not saved: after a restart they are absent until the controller replays
(*test* `originated_routes_are_lost_and_the_instance_id_changes`, `crates/ironbgpd/tests/restart.rs`;
[#282]; ADR-019, "No uninterrupted blocking across a restart is claimed").

| # | Step | Status |
|---|---|---|
| 1 | Confirm the controller can replay and call `CompleteReplay`; confirm `replay_timeout` fits the budget in section 2 | NOT yet rehearsed |
| 2 | `ironbgpd check` the new config (with the new binary, for an upgrade) | verified by *test* `crates/ironbgpd/tests/check_command.rs` |
| 3 | SIGTERM. `/readyz` turns 503, writes are refused with `UNAVAILABLE`, sessions are closed as the [matrix](crates/ironbgpd/README.md#stopping-ironbgpd) says (with `retain`: a Cease to a router with "N", no NOTIFICATION to a Graceful Restart router without "N"), unsent UPDATEs are **discarded, not drained** (ADR-017) | the NOTIFICATIONs, and their absence, verified by *test* `crates/ironbgpd/tests/shutdown.rs`; retention by e2e `retain_shutdown_*` (GoBGP); readiness and the refusal in-process, `daemon/supervision_tests.rs` |
| 4 | Start. With `replay_timeout`, no session is dialled or accepted until `CompleteReplay` or the timeout | verified by *test* `while_the_controller_is_absent_the_peer_is_not_dialled`, `a_held_peer_that_dials_in_is_refused` |
| 5 | The controller reconciles against the new `daemon_instance_id`, then calls `CompleteReplay`; the first UPDATE carries the replayed set | verified by *test* `completing_the_replay_sends_it_in_the_first_update`; `crates/ironbgpd/tests/reconcile.rs` |
| 6 | At the router: the session returns; check the enforced set against the desired set | NOT yet rehearsed |

**What the router does.** With `retain` and Graceful Restart negotiated (with or without "N"), the
router keeps the blocks while the process is down and held; as the session returns, the Forwarding State bit is clear, so a router following
[RFC 4724] §4.2 removes them and the first UPDATE brings back what was replayed: a gap "as short as
the first update takes, not as long as the replay" ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#what-it-does-for-a-graceful-restart-peer); BIRD observed by hand, GoBGP kept them until End-of-RIB, FRR and hardware not observed).
Without "N" the router keeps them only because `retain` sends it no NOTIFICATION at step 3
([#340]); a router that did not negotiate Graceful Restart flushes at step 3 in either mode. With
`withdraw`, the Hard Reset (or Cease) flushes them at step 3. **The gap at the target router
has not been measured** ([#283]).

**With `forwarding_state_after_restart`** (ADR-027), a planned restart's first OPEN sets the
Forwarding State bit, so a router following RFC 4724 §4.2 keeps the stale blocks through the
session's return, replaces each as the replayed UPDATEs arrive, and removes at End-of-RIB those
not replayed. The gap the router sees is then 0, **within the budget below**; a block withdrawn
while the daemon was down stays until End-of-RIB. A crash still clears the bit and flushes at
reconnection. At 3M routes and one BIRD receiver: see `crates/ironbgpd/PERSISTENCE.md`
("Setting the F bit after a planned restart").

**The restart budget.** The router deletes the retained blocks if the session is not back within
the Restart Time the **stopped** process advertised (or a lower cap the router applies), and its
stale timer ([RFC 8538] §4.1) ends retention whatever happens. So, comfortably:

> downtime + process startup + replay hold (≤ `replay_timeout`) + connect retries and session
> establishment < the router's effective Restart Time, and
> all of that + the initial update through End-of-RIB < the router's stale timer.

**Where the record goes.** The stop writes the planned-restart record and the next start removes
it, so its directory must be writable by the daemon's user. With the configuration in a
root-owned directory and the daemon running as another user, set
`planned_restart_record = "/var/lib/ironbgpd/planned-restart"` (or any directory the daemon
owns). Otherwise the setting cannot work. Before relying on it, check all of these:

- `ironbgpd check` prints no warning for "the planned-restart record";
- the startup log has no `the planned-restart record cannot be written` WARN;
- `/readyz` does not list `planned_restart_record_unwritable`
  (`ironbgpd_health_degraded{reason="planned_restart_record_unwritable"}` is 0).

After a planned restart, the start logs `the previous process stopped for a planned restart`.
A start that finds a record it cannot remove still starts, with the F bit clear. It reports
`planned_restart_record_stuck` as degraded until it exits; the detail names the path, the error
and the taint. Expect the router to flush what it kept and relearn it from the replay, so
blocking can lapse briefly, as in a restart without the setting. Fix the directory's permissions.
If the detail says the record was rewritten or backdated, the next start will not set F from it.
If it says **"NOT tainted"**, delete the file before the next start, or turn
`forwarding_state_after_restart` off until it is gone. Otherwise a start that can remove it
within the Restart Time sets F wrongly. That can blackhole traffic until our updates and
End-of-RIB replace the stale routes, or until the router's stale timer, if it has one enabled
(ADR-027, "Accepted limitation").
`planned_restart_record_not_a_file` means the record path is a symlink or a directory. The daemon
leaves it untouched and clears F at every start until it is replaced with a plain path.
`planned_restart_record_not_durable` means a removal could not be flushed, so that start cleared F.
Check the filesystem.

**Where the restart marker goes.** `restart_marker` is required whenever
`graceful_restart_time > 0`: without it the configuration is refused, at startup and by
`ironbgpd check`. It has no default. The first start writes the marker and later starts read it,
so it needs a directory the daemon's user can write, on storage that survives a restart and a
reboot: set `restart_marker = "/var/lib/ironbgpd/restart-marker"` and create
`/var/lib/ironbgpd` owned by the service user (systemd `StateDirectory=ironbgpd` does this).
`ironbgpd check` warns if the directory is missing or not writable, as seen by the user running
the check, which may not be the service user. The daemon never removes the marker; removing it by
hand makes the next start a first start (R clear). Check after the first start:

- the startup log shows `restart marker read before any session` with `detection=FirstStart`
  (later starts: `Restarted`), and no `restart detection is unavailable` WARN;
- `ironbgpd_gr_restart_detection{state="unavailable"}` is 0, and `/readyz` does not list
  `restart_detection_unavailable`.

With detection unavailable, every start sends R = 0, so a restart breaks [RFC 4724] §4.1's MUST
until it is fixed. R changes the router's restart coordination (whether it waits for our
End-of-RIB before sending us its routes), not our routes or the F bit; for this origination-only
speaker the expected impact is small, but not none.

`ironbgpd check` refuses `forwarding_state_after_restart` with `replay_timeout` not below the
advertised Restart Time; it cannot know the rest. A longer Restart Time or stale timer widens the
window for a restart to succeed, and also lets an obsolete block survive longer.

**The two bounds**, with `R` the time until the session is back, `E` from Established to
End-of-RIB, `U` to a block's UPDATE, `RT` the effective Restart Time and `ST` the stale timer
(ADR-027 has the derivation):

| | Planned, setting on | Setting off, or a crash | `withdraw` |
|---|---|---|---|
| Longest a wanted block is missing | 0 if `R < RT` and `R + E < ST`; else from `min(RT, ST)` to `R + U` | about `U`, from `R` (from `RT` if `R ≥ RT`) | from the stop to `R + U` |
| Longest a block withdrawn while down lingers | `min(R + E, ST)` if `R < RT`, else `min(RT, ST)` | `min(R, RT, ST)` | 0 |

A crash does not make the blocks vanish at once: a Graceful Restart router keeps them until the
session returns or a timer expires (the middle column).

**Where no gap is acceptable**, restart one speaker at a time while another advertises the same
blocks (the incumbent during the pilot, or a second `ironbgpd`; [#285]), as in 4A.

### Upgrades

- There is no compatibility contract for the config, the sidecar, the protobuf API or kernel state
  across versions (PR-8, [#238]). Rolling back to an earlier release drops stored policy (PR-7).
  Read the changelog fragments between the two versions for breaking changes.
- `ironbgp-client` checks `GetFeatures` before sending newer request fields; a controller
  using another client must not assume an older daemon honours them (changelog,
  `2026-12-02-originate-next-hop-280`).
- An upgrade is a restart: everything above applies. Back up the sidecar first
  ([`PERSISTENCE.md`](crates/ironbgpd/PERSISTENCE.md#back-up-and-restore)).
- A certificate rotation or client revocation is also a restart (PR-2).

### Known gaps

- [#282]: originated routes are lost on restart, and routers drop them at reconnect.
- [#342]: kernel route removal and retention on a real kernel are proved only in-process.
- [#343]: an exit after losing a required task sends no NOTIFICATION; so do SIGKILL and a crash,
  after which the router retains our routes as for any lost session.
- [#223]: a dead session task is reported, not recovered.
- ADR-075: how long the router takes to read a Cease and end its side at full table is not
  measured, so the `shutdown_deadline` that avoids exit `3` is not known yet.
- **Accepted for the pilot: recovery gaps** (owner decision, 2026-12-15). Reconnect damping
  ([`idle_hold.rs`](crates/ironbgp-session/src/fsm/idle_hold.rs)) is not bounded to the router's
  retention window. With one peer nothing else carries the blocks, so they lapse whenever the router
  flushes: a partition longer than the hold time (the router does not send "N"), a crash or host
  loss the router detects only by hold expiry, or a flapping link whose retries outlast the
  advertised Restart Time. Each drill records the recovery timeline at the router, with each delay
  labelled by its cause (damping, ConnectRetry, handshake, replay, router installation): loss
  detected → retained or flushed → path back → next dial → Established → desired table installed.
  A bounded "recovery episode" retry policy is built only if a drill shows retry scheduling caused or
  materially lengthened a lapse. The longest acceptable restoration time is set from the drill
  results: _not yet set_.

---

## 6. Open questions for the operator's network team

Only the operator's network team can answer these. Record the answers in the private profile,
not here.

- [ ] Does the null-routing peer negotiate Extended Messages ([RFC 8654])? It changes the outbound
      threshold the profile records (`attribute_sets_per_batch`).
- [ ] Does it advertise and accept the [RFC 8538] "N" bit? What is its stale timer for this
      session? (Sections 2, 4, 5.)
- [ ] Does it accept our Restart Time, and does it read the Forwarding State bit on reconnect?
- [ ] For `forwarding_state_after_restart` (ADR-027): does it act as a Graceful Restart helper
      (receiving speaker) for IPv4 unicast on this session? Does it flush retained routes at
      reconnection when the Forwarding State bit is clear, as RFC 4724 §4.2 requires?
- [ ] Its restart-time cap: does a local maximum override the Restart Time we advertise, and
      what is it? Its stale-path timer for this session? When does each start (session loss,
      detection, reconnection)? `replay_timeout`, and the whole restart budget in section 5,
      must fit below both.
- [ ] Do the next hops of our blocks forward without the speaker host, so that the Forwarding
      State bit is a true claim?
- [ ] Should a crash, and not only a planned restart, also set the bit? (Open for the owner.)
- [ ] How does it recognise a block: community, next hop, or both? Is the discard address on the
      shared subnet ([RFC 4271] §5.1.3)?
- [ ] Will it run a second neighbour from the same AS beside the incumbent (section 3)? Can it hold
      `ironbgpd`'s routes without enforcing them for the shadow phase?
- [ ] Maximum-prefix limit and import filter on the `ironbgpd` neighbour: values and the action
      on exceeding.
- [ ] Hold time, keepalive and reconnect behaviour it uses; does it require multihop, GTSM or TCP
      MD5 (MD5 is IPv4 only here, [#188])?
- [ ] `fib_install`: does the speaker host forward traffic, and what resolves the block next hop
      on it?
- [ ] Management API exposure: controller on the same host (loopback) or remote (mutual TLS,
      firewall)? Which identities write and which read? Who reaches `/metrics` and `/readyz`?
- [ ] Static `[[peers]]` in the TOML file, or `AddPeer` at run time? `AddPeer` carries only
      address, AS, port, import and export defaults, the originated-next-hop modes and an MD5
      password: no hold time, ConnectRetry, prefix limits or stale timer
      ([README](crates/ironbgpd/README.md#dynamic-peer-management)), and its response comes before
      the sidecar is written ([#182]).
- [ ] Can the controller write two speakers at once, and does a withdrawal reach both?
- [ ] The `failure_policy` windows, `block_latency`, `unblock_latency`, `routes` and
      `update_rate` values from the profile.

---

## 7. What this runbook does not prove

From [#288]: it limits the cost of being wrong. It does not replace the evidence of the gates in
section 1, and a quiet pilot does not prove behaviour under faults that did not occur. Pilot
results are retained by the operator, not in this repository.

**Not done here, and still owed by [#288]:** the lab rehearsal of section 4 under load, with its
record; measured windows at a real router; and confirmation of each router-side behaviour marked
**unverified**.

[RFC 3849]: https://www.rfc-editor.org/rfc/rfc3849.html
[RFC 4271]: https://www.rfc-editor.org/rfc/rfc4271.html
[RFC 4486]: https://www.rfc-editor.org/rfc/rfc4486.html
[RFC 4724]: https://www.rfc-editor.org/rfc/rfc4724.html
[RFC 5737]: https://www.rfc-editor.org/rfc/rfc5737.html
[RFC 6298]: https://www.rfc-editor.org/rfc/rfc6298.html
[RFC 7999]: https://www.rfc-editor.org/rfc/rfc7999.html
[RFC 8212]: https://www.rfc-editor.org/rfc/rfc8212.html
[RFC 8538]: https://www.rfc-editor.org/rfc/rfc8538.html
[RFC 8654]: https://www.rfc-editor.org/rfc/rfc8654.html
[RFC 9003]: https://www.rfc-editor.org/rfc/rfc9003.html
[RFC 9687]: https://www.rfc-editor.org/rfc/rfc9687.html#section-6
[#108]: https://github.com/dbrucknr/ironbgp/issues/108
[#182]: https://github.com/dbrucknr/ironbgp/issues/182
[#188]: https://github.com/dbrucknr/ironbgp/issues/188
[#205]: https://github.com/dbrucknr/ironbgp/issues/205
[#223]: https://github.com/dbrucknr/ironbgp/issues/223
[#225]: https://github.com/dbrucknr/ironbgp/issues/225
[#232]: https://github.com/dbrucknr/ironbgp/issues/232
[#233]: https://github.com/dbrucknr/ironbgp/issues/233
[#235]: https://github.com/dbrucknr/ironbgp/issues/235
[#238]: https://github.com/dbrucknr/ironbgp/issues/238
[#277]: https://github.com/dbrucknr/ironbgp/issues/277
[#278]: https://github.com/dbrucknr/ironbgp/issues/278
[#280]: https://github.com/dbrucknr/ironbgp/issues/280
[#281]: https://github.com/dbrucknr/ironbgp/issues/281
[#282]: https://github.com/dbrucknr/ironbgp/issues/282
[#283]: https://github.com/dbrucknr/ironbgp/issues/283
[#284]: https://github.com/dbrucknr/ironbgp/issues/284
[#285]: https://github.com/dbrucknr/ironbgp/issues/285
[#286]: https://github.com/dbrucknr/ironbgp/issues/286
[#287]: https://github.com/dbrucknr/ironbgp/issues/287
[#288]: https://github.com/dbrucknr/ironbgp/issues/288
[#291]: https://github.com/dbrucknr/ironbgp/issues/291
[#317]: https://github.com/dbrucknr/ironbgp/issues/317
[#340]: https://github.com/dbrucknr/ironbgp/issues/340
[#342]: https://github.com/dbrucknr/ironbgp/issues/342
[#343]: https://github.com/dbrucknr/ironbgp/issues/343
[#344]: https://github.com/dbrucknr/ironbgp/issues/344
[#351]: https://github.com/dbrucknr/ironbgp/issues/351
[#359]: https://github.com/dbrucknr/ironbgp/issues/359
[#621]: https://github.com/dbrucknr/ironbgp/issues/621
[PR #337]: https://github.com/dbrucknr/ironbgp/pull/337
[PR #379]: https://github.com/dbrucknr/ironbgp/pull/379
