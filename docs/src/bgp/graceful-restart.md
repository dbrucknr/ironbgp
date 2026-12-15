# Graceful Restart and End-of-RIB

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md), and
> the glossary entries for [Graceful Restart](../glossary.md#graceful-restart),
> [End-of-RIB](../glossary.md#end-of-rib),
> [NOTIFICATION](../glossary.md#notification) and
> [capability](../glossary.md#capability).

**In short.** When a BGP session ends, the router on the other side normally
forgets every route it learned over it, at once, and traffic that followed
those routes stops following them. [Graceful Restart](../glossary.md#graceful-restart)
(RFC 4724) is an agreement made when the session opens: "if I go away
briefly, keep using my routes, marked [stale](../glossary.md#stale-route),
until I am back and have sent them again". [End-of-RIB](../glossary.md#end-of-rib)
is the message that says "that was everything"; the router then drops
whatever is still stale. RFC 8538 extends the agreement to sessions that end
with a NOTIFICATION, and adds a Hard Reset for when the routes really must go.

For ironbgpd the routes in question are mostly the ones it
[originates](../glossary.md#origination) for a
[controller](../glossary.md#controller). **Graceful Restart lets a router keep
them while ironbgpd is away; it does not make ironbgpd remember them.** A
restarted ironbgpd starts with an empty table and the controller sends the
routes again. What Graceful Restart decides is whether the router keeps its
copy in the meantime, and until when. The settings that govern that are at
the end of [How ironbgpd uses it](#how-ironbgpd-uses-it); the daemon's side of
a restart, step by step, is [Restart and persistence](../how/restart.md).

## How it works

Two speakers take two roles (RFC 4724 §4): the **Restarting Speaker** is the
one whose BGP went away; the **Receiving Speaker** is its peer, which keeps
the routes. Either side can be either; ironbgpd is usually the restarting one,
and the router the receiving one.

### What is agreed in the OPEN

Each speaker puts a Graceful Restart capability (code 64) in its
[OPEN](../glossary.md#open):

| Field | Meaning |
|---|---|
| **R** bit (Restart State) | "I have just restarted: don't wait for my End-of-RIB before you send me your routes." It avoids two restarting speakers each waiting for the other. |
| **N** bit (RFC 8538) | "I support Graceful Restart for sessions that end with a NOTIFICATION too." Counts only if both sides set it. |
| **Restart Time** | Seconds the peer should keep my routes while the session is down: my estimate of how long I take to come back. At most 4095 (12 bits). See [Restart Time](../glossary.md#restart-time). |
| A list of address families, each with an **F** bit (Forwarding State) | "Keep my routes for this family", and, per family, "my forwarding state for these routes was preserved through the restart" when F = 1. |

A capability that lists **no** family says: "I can't preserve anything
myself, but I will keep *your* routes, and I'll send End-of-RIB." RFC 4724
recommends sending at least that much.

### A restart, seen from the router

```text
 restarting speaker (ironbgpd)                 receiving speaker (router)
 ─────────────────────────────                 ──────────────────────────
 session up, routes sent  ───────────────────▶ routes installed
 process stops or dies    ── TCP closes ─────▶ keep its routes, mark them stale,
                                               start the Restart Time clock
         ... down: no session ...              stale routes still forward traffic
 new process, new OPEN    ── OPEN (R, F) ────▶ F = 0 for a family: remove its
                                               stale routes NOW
                                               F = 1: keep them until End-of-RIB
 initial update           ── UPDATEs ────────▶ each one replaces a stale route
 End-of-RIB               ── End-of-RIB ─────▶ remove whatever is still stale
```

Three clocks can end the retention early at the router:

- the **Restart Time** the stopped speaker advertised, if the session is not
  back in time (all stale routes deleted);
- the router's own **stale timer** (RFC 8538 made it mandatory, suggested
  180 s), however the session is doing;
- any local limit the router's operator configured.

### The F bit, the hinge of the whole thing

The F bit in the **new** OPEN decides what happens at reconnection. F = 0
means "I preserved nothing", and the router must remove the stale routes
immediately, before the restarting speaker has had a chance to send anything.
So for a router following RFC 4724, Graceful Restart with F = 0 keeps routes
only while the speaker is *away*, and there is still a gap when it *returns*:
from the OPEN until each route is sent again. F = 1 closes that gap: the
router keeps the stale routes until End-of-RIB.

RFC 4724 lets a speaker set F = 1 only if its forwarding state "has indeed
been preserved", unless configuration allows it, and names one use of
configuration explicitly: F = 1 after a planned restart, F = 0 otherwise.

### NOTIFICATIONs, the N bit and Hard Reset

RFC 4724 on its own says that a session ended by a NOTIFICATION, sent or
received, follows the normal BGP rules: the routes are deleted. Only a
session that ended without one (the TCP connection closed or failed) is
retained. RFC 8538 changes that for peers that both set N: any NOTIFICATION
except a **Hard Reset** (Cease subcode 9, which wraps the real NOTIFICATION)
leaves the routes retained, and an expired Hold Timer does too. A Hard Reset
is how a speaker says "really drop them".

| How the session ended | N exchanged | N not exchanged |
|---|---|---|
| TCP closed or failed, no NOTIFICATION | retained | retained |
| NOTIFICATION other than Hard Reset (a Cease, an error) | retained | **deleted** |
| Hold Timer expired | retained | deleted (a NOTIFICATION is sent) |
| Hard Reset | deleted | deleted (any NOTIFICATION resets) |

"Retained" assumes the speaker that went away listed the family in its last
capability.

## How ironbgpd uses it

### ironbgpd as the restarting speaker

What ironbgpd sends (`fn build_local_capabilities`,
[`crates/ironbgpd/src/daemon/capabilities.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/capabilities.rs);
the bits in
[`gr_local.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/gr_local.rs)):

| Field | ironbgpd's value |
|---|---|
| Restart Time | `[daemon] graceful_restart_time`, clamped to 4095. **0 (the default) lists no family**: peers keep nothing of ours, and ironbgpd still sends End-of-RIB. |
| Families | IPv4 and IPv6 unicast when `graceful_restart_time > 0`; none otherwise |
| N | set whenever `graceful_restart_time > 0` |
| R | set on the first OPEN to each peer when this start counts as a restart: it found the restart marker an earlier start left (`restart_marker`; after a clean stop or a crash alike, however the replay hold ends), or `restarting = true` forces it (`fn first_open_restart`, #531). Clear on a first start, and as a fallback when the marker cannot be read or created (`restart_detection_unavailable`). Clear once this process has had an Established session with the peer. Decided apart from F |
| F | the same for both families. **0** on the first OPEN to each peer after a start, unless an opt-in setting has its evidence (below). **1** on every OPEN to a peer this process has already had an Established session with (it kept running, so nothing was lost; RFC 8538 §4 asks for F = 1 once re-established). |

**When the first OPEN after a start has F = 1** (`fn first_open_forwarding`).
Both settings are off by default, and validation refuses either unless
`graceful_restart_time > 0`, `replay_timeout` is above zero and below the
advertised Restart Time, `fib_install = false` and `shutdown_mode = "retain"`:

- `forwarding_state_after_restart` and the previous process made a **planned
  stop**: SIGTERM or SIGINT with `shutdown_mode = "retain"`, which wrote a
  record that this start found, removed and believed
  ([ADR-027](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart)).
  This is RFC 4724 §4.1's "1 after a planned restart, and 0 in all other
  cases".
- `forwarding_state_after_crash = "store"` and this start read the
  **originated-route store** whole and intact before any session, however the
  previous process ended
  ([ADR-073](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-073--opt-in-forwarding-state-bit-after-a-crash-on-the-evidence-of-a-durable-originated-route-store)).
- `forwarding_state_after_crash = "replay"` and the controller's
  `CompleteReplay` released the replay hold before any session started,
  however the previous process ended. This is the claim by configuration
  alone (§4.1, "Unless allowed via configuration"; ADR-073's amendment,
  #569): End-of-RIB never goes without `CompleteReplay`, so the peer's
  End-of-RIB sweep removes exactly what the controller did not replay. If
  the replay timeout releases the hold instead, F is 0 for every session of
  the process.

**What "forwarding state preserved" means for ironbgpd.** With
`fib_install = false` ironbgpd forwards no traffic; the routes it advertises
point at next hops elsewhere, and the router does the forwarding. ADR-073
defines the claim precisely: ironbgpd's state for the routes it advertised is
the **set of routes it had originated**. *Preserved* means that set, every
route a peer could have been sent, was on stable storage, and the new process
read all of it back, intact, before any session existed. The new process holds
that set as stale until the controller's replay (its route selection) is
declared complete with `CompleteReplay`. The routes read back are never
advertised and never put back in the table: the router already has them. A
planned stop under ADR-027 relies on the same argument, with the record in
place of the store. Anything less (no store, a damaged one, a failed write)
is not preservation, and F stays 0.

**End-of-RIB** (RFC 4724 §2) is sent once per family when the initial update
is complete. With `replay_timeout > 0`, "complete" means the controller has
called `CompleteReplay`: End-of-RIB is withheld until then, even after the
timeout has started the sessions, so a router that kept our routes with
F = 1 does not sweep away the blocks the controller has yet to replay
([ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions)).
With `replay_timeout = 0` it follows the initial walk of whatever is there.

**Stopping.** `shutdown_mode` chooses what each peer is sent on SIGTERM or
SIGINT, decided per session from the OPENs it exchanged
([ADR-026](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-026--a-retain-shutdown-closes-a-graceful-restart-peer-without-n-with-no-notification),
`fn Fsm::stop_for_restart` in
[`crates/ironbgp-session/src/fsm/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/fsm/mod.rs)):

| `shutdown_mode` | Graceful Restart peer with N | Graceful Restart peer without N | Peer without Graceful Restart |
|---|---|---|---|
| `withdraw` (default) | Hard Reset carrying Cease / Administrative Shutdown: drops our routes | Cease: drops our routes | Cease: drops our routes |
| `retain` | Cease, not a Hard Reset: keeps our routes stale | **no NOTIFICATION**, the TCP connection is closed: keeps our routes stale | Cease: drops our routes |

"Graceful Restart peer" means our last OPEN listed families and the peer's
carried the capability. The `retain` middle cell skips RFC 4486's advised
Cease on purpose: any NOTIFICATION would make that peer drop the routes
`retain` exists to keep.

**A crash** (SIGKILL, a panic, power loss) sends nothing. The kernel closes
the TCP connection, and the router retains our routes as it would for any
TCP failure. If the host itself vanished, the router may only notice when its
Hold Timer expires or when the new process connects; with N exchanged it
retains in both cases, without N only in the second.

### ironbgpd as the receiving speaker

The same rules run the other way for routes ironbgpd learns from a peer that
restarts (`crates/ironbgpd/src/daemon/gr.rs` and `gr_rules.rs`):

- When a Graceful Restart peer's session ends without a NOTIFICATION, or with
  one other than a Hard Reset where N was exchanged, its routes for the
  families it listed stay, marked stale, and still compete in best-path
  selection on their attributes. Routes still stale from an earlier restart
  are deleted first unless N was exchanged.
- If the peer is not back within the Restart Time it advertised, all its
  stale routes are deleted.
- When it returns, a family's stale routes are kept only if the new OPEN lists
  the family with F = 1; otherwise they are removed at once.
- Each route the peer sends again replaces its stale copy; its End-of-RIB
  removes what is still stale.
- Per peer, `stale_route_time` (default 180 s, `0` disables) bounds how long
  a route may stay stale, from the session loss that made it so.
- As a restarting speaker ironbgpd can defer route selection until its
  peers' End-of-RIB or `selection_deferral_time`, whichever comes first.
  Routes received meanwhile wait in the Adj-RIB-In; the Loc-RIB, the kernel
  and the peers are updated only at release (ADR-089).

### The settings

| Setting | Section | Default | Effect |
|---|---|---|---|
| `graceful_restart_time` | `[daemon]` | 0 | the Restart Time we advertise; 0 lists no family |
| `restarting` | `[daemon]` | false | force the R bit on every start, a first start included; only where the restart marker cannot be kept |
| `restart_marker` | `[daemon]` | none; required when `graceful_restart_time > 0` | the marker that tells a restart from a first start, for the R bit; must be on persistent storage |
| `selection_deferral_time` | `[daemon]` | 0 | how long to wait for peers' End-of-RIB before selecting, installing and advertising |
| `shutdown_mode` | `[daemon]` | `withdraw` | what a stop sends, above |
| `replay_timeout` | `[daemon]` | 0 | hold sessions until `CompleteReplay` or this many seconds; End-of-RIB waits for `CompleteReplay` |
| `forwarding_state_after_restart` | `[daemon]` | false | F = 1 on the first OPEN after a planned stop |
| `forwarding_state_after_crash` | `[daemon]` | false | `"store"` (or `true`): F = 1 on the first OPEN when the originated-route store was read intact; `"replay"`: F = 1 when `CompleteReplay` came before any session |
| `stale_route_time` | `[[peers]]` | 180 | our stale timer for that peer's routes |

[Configuration](../deploy/configuration.md) has the rest of each setting.

## The precise rules

Quoted from <https://www.rfc-editor.org/rfc/rfc4724.txt> and
<https://www.rfc-editor.org/rfc/rfc8538.txt>, re-read for this page. The
RFC Editor lists RFC 8538 as the only update to RFC 4724, and nothing as
updating RFC 8538.

**End-of-RIB.** RFC 4724 §2: "An UPDATE message with no reachable Network
Layer Reachability Information (NLRI) and empty withdrawn NLRI is specified as
the End-of-RIB marker that can be used by a BGP speaker to indicate to its
peer the completion of the initial routing update after the session is
established. For the IPv4 unicast address family, the End-of-RIB marker is an
UPDATE message with the minimum length \[BGP-4\]. For any other address family,
it is an UPDATE message that contains only the MP_UNREACH_NLRI attribute
\[BGP-MP\] with no withdrawn routes for that <AFI, SAFI>."

RFC 4724 §4: "The End-of-RIB marker MUST be sent by a BGP speaker to its peer
once it completes the initial routing update (including the case when there is
no update to send) for an address family after the BGP session is
established."

**The capability.** RFC 4724 §3, the R bit: "When set (value 1), this bit
indicates that the BGP speaker has restarted, and its peer MUST NOT wait for
the End-of-RIB marker from the speaker before advertising routing information
to the speaker." The Restart Time: "This is the estimated time (in seconds) it
will take for the BGP session to be re-established after a restart." The F
bit: it "can be used to indicate whether the forwarding state for routes that
were advertised with the given AFI and SAFI has indeed been preserved during
the previous BGP restart. When set (value 1), the bit indicates that the
forwarding state has been preserved."

RFC 4724 §3, no families: "When a sender of this capability does not include
any <AFI, SAFI> in the capability, it means that the sender is not capable of
preserving its forwarding state during BGP restart, but supports procedures
for the Receiving Speaker (as defined in Section 4.2 of this document)."
Duplicates: "If more than one instance of the Graceful Restart Capability is
carried in the capability advertisement, the receiver of the advertisement
MUST ignore all but the last instance of the Graceful Restart Capability."
ironbgpd reads the last instance (`PeerGracefulRestart::from_capabilities`).

RFC 8538 §2, the N bit: "It is used to indicate Graceful Restart support for
BGP NOTIFICATION messages. A BGP speaker indicates support for the procedures
in this document by advertising a Graceful Restart Capability with its "N" bit
set (value 1)."

**NOTIFICATIONs.** RFC 4724 §4: "It is noted that the normal BGP procedures
MUST be followed when the TCP session terminates due to the sending or
receiving of a BGP NOTIFICATION message." RFC 8538 §4 amends this where N was
exchanged: "When such a BGP speaker has received the "N" bit from its peer,
and receives from that peer a BGP NOTIFICATION message other than a Hard
Reset, it MUST follow the rules for the Receiving Speaker mentioned in
Section 4.1. The BGP speaker generating the BGP NOTIFICATION message MUST also
follow the rules for the Receiving Speaker." ("Section 4.1" is RFC 8538's own
section, which modifies RFC 4724 §4.2.) And: "When a BGP speaker resets its
session due to a HOLDTIME expiry, it should generate the relevant BGP
NOTIFICATION message as mentioned in \[RFC4271\] but subsequently MUST follow
the rules for the Receiving Speaker mentioned in Section 4.1."

RFC 8538 §3.1: "When the "N" bit has been exchanged, a Hard Reset message is
used to indicate to the peer that the session is to be fully terminated."
§3.2: "Whenever a BGP speaker receives a Hard Reset, the speaker MUST
terminate the BGP session following the standard procedures in \[RFC4271\]."
§4: "A BGP speaker SHOULD NOT send a Hard Reset to a peer from which it has
not received the "N" bit." §5.2: with an Administrative Shutdown message,
"the subcode of the outermost Cease MUST be Hard Reset, with the
Administrative Shutdown or Administrative Reset subcodes encapsulated within."

**The Restarting Speaker.** RFC 4724 §4.1: "When the Restarting Speaker
restarts, it MUST retain, if possible, the forwarding state for the BGP routes
in the Loc-RIB and MUST mark them as stale." "Unless allowed via
configuration, the "Forwarding State" bit for an address family in the
capability can be set only if the forwarding state has indeed been preserved
for that address family during the restart." "It is noted that prior to route
selection, the speaker has no routes to advertise to its peers and no routes
to update the forwarding state." "After the BGP speaker performs route
selection, the forwarding state of the speaker MUST be updated and any
previously marked stale information MUST be removed. The Adj-RIB-Out can then
be advertised to its peers. Once the initial update is complete for an address
family (including the case that there is no routing update to send), the
End-of-RIB marker MUST be sent." "If one wants to apply graceful restart only
when the restart is planned (as opposed to both planned and unplanned
restart), then one way to accomplish this would be to set the Forwarding State
bit to 1 after a planned restart, and to 0 in all other cases."

RFC 4724 §4.1 also has the restarting speaker defer route selection until it
"either (a) receives the End-of-RIB marker from all its peers (excluding the
ones with the "Restart State" bit set in the received capability and excluding
the ones that do not advertise the graceful restart capability) or (b) the
Selection_Deferral_Timer referred to below has expired." With
`selection_deferral_time` set, ironbgpd does so (ADR-089, since #546; before,
it deferred advertisement only). While a family is deferred, what peers send
is kept in their Adj-RIBs-In and not selected, so nothing reaches the Loc-RIB,
the kernel or another peer. Locally originated routes enter the Loc-RIB but
are neither installed nor advertised. Non-GR peers are not waited for, but
their routes are deferred like any other. At release the family is selected
in bounded steps, the kernel follows each step, and then every peer is sent
the table and End-of-RIB. ironbgpd preserves no forwarding state across its
own restart (on Linux, startup removes the routes it installed), so there is
nothing stale to remove at release.

**The Receiving Speaker.** RFC 4724 §4.2 as amended by RFC 8538 §4.1 ("NEW"
text): "When the Receiving Speaker detects termination of the TCP session for
a BGP session with a peer that has advertised the Graceful Restart Capability,
it MUST retain the routes received from the peer for all the address families
that were previously received in the Graceful Restart Capability and MUST mark
them as stale routing information. The router MUST NOT differentiate between
stale and other routing information during forwarding. If the "N" bit has not
been exchanged with the peer, then to deal with possible consecutive restarts,
a route (from the peer) previously marked as stale MUST be deleted."

RFC 4724 §4.2: "If the session does not get re-established within the
"Restart Time" that the peer advertised previously, the Receiving Speaker MUST
delete all the stale routes from the peer that it is retaining." "Once the
session is re-established, if the "Forwarding State" bit for a specific
address family is not set in the newly received Graceful Restart Capability,
or if a specific address family is not included in the newly received
Graceful Restart Capability, or if the Graceful Restart Capability is not
received in the re-established session at all, then the Receiving Speaker MUST
immediately remove all the stale routes from the peer that it is retaining for
that address family." "The Receiving Speaker MUST replace the stale routes by
the routing updates received from the peer. Once the End-of-RIB marker for an
address family is received from the peer, it MUST immediately remove any
routes from the peer that are still marked as stale for that address family."

RFC 4724 §4.2, a restart the receiver did not notice: it "MUST treat the
subsequent open connection from the peer as an indication of the termination
of the old TCP session and act accordingly", and "no NOTIFICATION message
should be sent -- the previous TCP session is simply closed."

RFC 8538 §4.1, the stale timer, replacing RFC 4724's "MAY": "To put an upper
bound on the amount of time a router retains the stale routes, an
implementation MUST support a (configurable) timer, called the "stale timer",
that imposes this upper bound. A suggested default value for the stale timer
is 180 seconds. An implementation MAY provide the option to disable the timer
(i.e., to provide an infinite retention time) but MUST NOT do so by default."

RFC 8538 §4, after a re-established session: "Once the session is
re-established, both BGP speakers SHOULD set their Forwarding State bit to 1.
If the Forwarding State bit is not set, then, according to the procedures in
Section 4.2 of \[RFC4724\], the relevant routes will be flushed, defeating the
goals of this specification."

**How ironbgpd meets each clause**, with the test for each, is in the
compliance tables: [ironbgpd](../gen/rfc/ironbgpd.md) and
[ironbgp-session](../gen/rfc/ironbgp-session.md).

## Where it is tested

ironbgpd as the restarting speaker:

- The F and R bits on the first OPEN and on a reconnection:
  `crates/ironbgpd/src/daemon/gr_f_bit_tests.rs`; every combination of the
  two opt-in settings and their evidence for F, and the restart marker for R:
  `gr_local.rs`, `restart_marker.rs`; against the real binary (first start,
  clean restart, SIGKILL, a reconnection, failed starts, an unusable marker):
  [`tests/restart_marker.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/restart_marker.rs).
- After a planned stop, against the real binary:
  [`tests/forwarding_state_after_restart.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_restart.rs)
  (`after_a_planned_restart_the_first_open_claims_preserved_forwarding`,
  `after_a_crash_the_first_open_claims_nothing`,
  `a_planned_restart_whose_replay_outlasts_the_timeout_withholds_end_of_rib`).
- After a crash, with SIGKILL:
  [`tests/forwarding_state_after_crash.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_crash.rs)
  (`after_a_crash_with_an_intact_store_the_first_open_claims_preserved_forwarding`,
  `a_damaged_store_claims_nothing`, `consecutive_crashes_each_claim_preserved_forwarding`).
- After a crash, F by configuration:
  [`tests/forwarding_state_after_crash_replay.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/forwarding_state_after_crash_replay.rs)
  (`after_a_crash_complete_replay_before_the_sessions_claims_preserved_forwarding`,
  `a_release_by_the_timeout_clears_f_and_end_of_rib_waits_for_complete_replay`,
  `a_controller_gone_mid_replay_gets_no_end_of_rib_until_one_completes`,
  `a_reconnect_within_the_process_is_not_a_restart`).
- What each `shutdown_mode` sends:
  [`tests/shutdown.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/shutdown.rs)
  (`withdraw_mode_sends_a_hard_reset_to_a_peer_that_exchanged_the_n_bit`,
  `retain_mode_closes_without_a_notification_to_a_graceful_restart_peer_without_n`,
  `retain_mode_sends_the_cease_when_the_daemon_lists_no_family`), and in the
  state machine, `crates/ironbgp-session/src/fsm/stop_for_restart_tests.rs`.
- A real peer keeping our routes across a `retain` stop (GoBGP, Docker):
  [`tools/ironbgp-e2e/tests/graceful_restart_phase2.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/graceful_restart_phase2.rs)
  (`retain_shutdown_leaves_a_graceful_restart_peer_without_n_holding_our_routes_stale`,
  `retain_shutdown_leaves_a_peer_that_exchanged_n_holding_our_routes_stale`).
- End-of-RIB waiting for `CompleteReplay`:
  [`tests/replay_gate.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/replay_gate.rs)
  (`end_of_rib_follows_every_route_accepted_before_complete_replay`,
  `without_complete_replay_end_of_rib_is_never_sent`).
- At a GoBGP peer, what is retained and for how long:
  [`tests/gr_restart_gobgp.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/gr_restart_gobgp.rs).

ironbgpd as the receiving speaker:

- A NOTIFICATION with and without N, and a Hard Reset:
  [`tests/gr_notification.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/gr_notification.rs)
  (`a_graceful_cease_retains_the_route_until_the_restart_time`,
  `the_same_cease_without_the_peers_n_bit_flushes_at_once`,
  `a_hard_reset_flushes_at_once_with_the_n_bit`).
- F clear, family missing or capability missing at reconnection, and F set
  until End-of-RIB, against GoBGP and FRR:
  [`tools/ironbgp-e2e/tests/graceful_restart_reconnect.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/graceful_restart_reconnect.rs);
  End-of-RIB pruning:
  [`graceful_restart_phase2.rs`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/graceful_restart_phase2.rs)
  (`gr_phase2_eor_prunes_stale_routes_not_refreshed_by_peer`).
- The stale timer and consecutive restarts:
  `crates/ironbgpd/src/daemon/gr_stale_timer_tests.rs`,
  `gr_consecutive_restart_tests.rs`, `gr_forwarding_state_tests.rs`.

## Sources

- [Restart and persistence](../how/restart.md): what ironbgpd does across a
  stop, a crash and a start.
- [Learn ironbgp, chapter 7](../learn/07-restart.md): the same ground as a
  guided lesson with exercises.
- [crates/ironbgpd/PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#graceful-restart-does-not-preserve-originated-routes):
  observations at BIRD and GoBGP, and the bounds on how long a block can be
  missing or linger.
- [DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md):
  ADR-019 (the replay hold), ADR-026 (`retain`), ADR-027 (F after a planned
  restart), ADR-062 (End-of-RIB waits for `CompleteReplay`), ADR-073 (F after
  a crash).
