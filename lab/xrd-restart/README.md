# xrd-restart: ironbgpd restarts, judged at Cisco XRd

Issue #283. ironbgpd originates a table to Cisco XRd vRouter with
Graceful Restart (RFC 4724) on both sides. `restart.py` stops and starts
ironbgpd in each way an operator or a fault can, or resets the session
from the router, and judges what XR did with the routes: whether it kept or
removed them, when, for how long they were missing from its RIB and CEF,
when it received End-of-RIB, and whether any route was removed and
installed again. Every verdict comes from the router.

The lab is the [xrd lab](../xrd/README.md)'s router with Graceful Restart
turned on, and a single speaker. Getting XRd, host settings (hugepages,
inotify, CPUs) and why the session runs over XR's management interface are
in that README; read it first.

```text
 host: restart.py ── grpcurl (the controller) ──► speaker 198.51.100.2  AS 64496  ironbgpd
                  ├─ docker kill / start ─────────► speaker
                  └─ docker exec xr_cli ──────────► router  198.51.100.10 AS 64497  XRd vRouter
 management network ironbgp-xrd-restart-mgmt, 198.51.100.0/24 (RFC 5737)
```

Lab values only: RFC 5398 AS numbers, RFC 5737 addresses, RFC 6598
`100.64.0.0/10` for the routes, and the lab block community `64496:666`.

## What a run does

The **desired set** is the table T (the first N /32s of `100.64.0.0/10`) plus
the new blocks W (`100.120.1.0/24`). Before the event the speaker originates
T and the obsolete blocks O (`100.120.0.0/24`) instead of W. So every run has
a block withdrawn and a block added inside the outage, as #283 asks: after
it, the router must hold T and W, and no route of O.

`restart.py run --scenario S --count N --out DIR`:

1. **Prepare.** Writes the speaker's configuration for the scenario (into
   `IRONBGP_XRD_RESTART_STATE/speaker`, which the speaker mounts), restarting it
   if that changes; brings the speaker to T + O; waits until the router
   holds exactly T + O in BGP, the RIB and CEF. The configuration sets
   `restart_marker = "/lab/restart-marker"` (#531): the marker is in the same
   state directory, so after the speaker's first start every start, and every
   restart in a scenario, sends the Restart State bit. Remove it to make the
   next start a first start.
2. **Before.** Reads the RIB `Installed` and CEF `Updated` times of 200 routes
   of T, evenly spaced, and starts polling the router back to back: its BGP
   summary, RIB summary and CEF summary (as `../xrd/measure.py` does), and the
   RIB entries under `100.120.0.0/23` (O and W).
3. **The event** (below), and the controller's part: after a restart it waits
   for the new process's API, replays T + W with `OriginateRoutes` (10,000
   routes per call, 8 calls at a time) and calls `CompleteReplay`. After a
   reset from the router it withdraws O and originates W on the running
   speaker.
4. **Converged.** Waits until the router holds exactly T + W in BGP, the RIB
   and CEF, no route of O, all of W, and XR's BGP trace shows End-of-RIB
   received from the speaker after the session came back
   (`EOR rx-ed from ... nbr '198.51.100.2'`). It then polls for 10 s more:
   the counts must not move.
5. **After.** Reads the same 200 routes' times again, the 13 sampled routes
   of W, the whole BGP RIB (`show route ipv4 bgp`, below), XR's log, its
   BGP trace for this neighbour and stale paths, `show bgp neighbor`, and
   the speaker's log.

| Scenario | Speaker configuration | Event | Controller |
|---|---|---|---|
| `sigterm-withdraw` | `shutdown_mode = "withdraw"` | SIGTERM | replays at once |
| `sigterm-retain` | `shutdown_mode = "retain"`, F bit setting off | SIGTERM | replays at once |
| `sigkill` | `retain`, `forwarding_state_after_restart = true` | SIGKILL (no record, so F = 0) | replays at once |
| `planned` | `retain`, `forwarding_state_after_restart = true` | SIGTERM (a planned restart, F = 1) | replays at once |
| `sigkill-slow` | as `sigkill` | SIGKILL | replays at an even pace over 90 s, so `replay_timeout` (60 s) starts the session with about two thirds of the table and the rest follows over 30 s; then `CompleteReplay` |
| `planned-slow` | as `planned` | SIGTERM | as `sigkill-slow` |
| `sigkill-retain` | `retain`, `forwarding_state_after_crash = true` (ADR-073) | SIGKILL (the originated-route store is read back intact, so F = 1) | replays at once |
| `sigkill-replay` | `retain`, `forwarding_state_after_crash = "replay"` (#569) | SIGKILL (`CompleteReplay` releases the hold before any session, so F = 1) | replays at once |
| `sigkill-replay-timeout` | as `sigkill-replay` | SIGKILL (`replay_timeout` releases the hold, so F = 0) | as `sigkill-slow`; its late `CompleteReplay` answers `TIMED_OUT` |
| `clear` | as `planned` | XR `clear bgp 198.51.100.2` | withdraws O, originates W |
| `clear-graceful` | as `planned` | XR `clear bgp 198.51.100.2 graceful` | withdraws O, originates W |

Every configuration has `graceful_restart_time = 120` and
`replay_timeout = 60`, so sessions wait for `CompleteReplay` (ADR-019) and
End-of-RIB always waits for it (ADR-062). The speaker is down for 3 s
(`--down`). The router has `bgp graceful-restart` with XR's default
`restart-time 120` and `stalepath-time 360`, written out in
`router/xrd.cfg`.

### How the verdicts are taken

- **Kept or flushed.** The table was *short* at the router if any poll of
  the RIB or of CEF counted fewer than N BGP routes. O and W are at most 254
  each, so a shortfall smaller than that can hide behind them; so can a
  route removed and installed again between two polls. The **census**
  catches both: it reads every BGP route in the RIB with its age and lists
  those installed after the router was seen to hold T + O. An entry
  installed at time I shows age floor(Q − I) at a read time Q ≥ q0 (the
  start of the read), so one installed before the pre-event poll ended
  shows at least floor(q0 − that time); a smaller age proves a later
  install. The converse needs a short read: XR lists an entry at some Q up
  to q1 (the end of the read), so one installed just after the event can
  show an old age if the read is long. Nothing is installed between the
  settled table and the event, so a read with (q1 − q0) + 1 < event −
  settled separates the two exactly; a longer one makes the run stop as
  inconclusive rather than call routes kept. After the run, the census
  must list exactly the routes of W as young, and, for a kept table, no
  route of T; and its prefixes must be exactly T + W, each once (equal
  counts do not show that: a prefix missing and another in its place keep
  every count).
  The 200 sampled `Installed` and `Updated` times say the same for those
  routes, and when: a time after the event is an install after it. (Not "a time that differs": CEF's `Updated`
  can read differently between two queries of an entry nothing changed.)
- **When.** XR's BGP trace logs each tree walk that purges the speaker's
  stale routes ("prefixes from nbr ..., purged N"). A walk after the event
  that purged more than O's 254 removed routes of T, and its time against
  the session's Up says whether XR flushed at the stop or when the session
  returned: the purge is XR's decision, and emptying the RIB and CEF of a
  large table can take longer than the session takes to come back. With no
  such walk, a shortfall that starts before Up is a flush at the stop, one
  that starts after is a flush when the session returned, and routes
  installed again with no shortfall seen were missing for less time than
  the polls resolve, so not for the outage: a flush after the session
  returned.
- **How long.** Each shortfall is bounded by the polls around it: it began
  after the last poll that held N started and before the first that did not
  ended, and it ended before the first poll that held N again ended. XR's
  trace gives when it marked the routes stale and when it walked the table
  to remove them; the sampled CEF times give when removed routes were back.
- **End-of-RIB.** XR's trace time for `EOR rx-ed`, which must come after
  `CompleteReplay`.

A planned restart (`planned`, `planned-slow`) is ironbgpd's contract
(ADR-027), and so is a crash with `forwarding_state_after_crash`
(`sigkill-retain`, ADR-073; `sigkill-replay`, #569): the run **fails** if the table was short at any poll or any route
of T was installed again. The `sigkill-replay*` runs also **fail** unless
XR's own record of the speaker's last OPEN (`show bgp neighbor`: "Neighbor
preserved the forwarding state during latest restart", or "did not
preserve") shows the Forwarding State bit the scenario requires: set for
`sigkill-replay`, clear for `sigkill-replay-timeout`. Each run also saves
`show running-config router bgp` and records XR's Graceful Restart timers
for the neighbour (`gr_lines` in `result.json`), the stale-path timer among
them (`stale_path_s`); a `sigkill-replay*` run fails if XR reports no
finite stale-path time. For the other scenarios, what XR did is recorded
against what RFC 4724 predicts; it is the finding, not an ironbgp failure.
Every run fails if the router does not converge on exactly the desired set,
or gets no End-of-RIB, or if a poller failed or stopped before the end of
the settling interval.

### Negative controls

`restart.py run --scenario planned --control NAME` (or `--scenario
sigkill-replay`) breaks one thing. The run
must stop on the check that thing breaks; it then reports the control passed
and exits 0. A stop on any other check, or a run that completes, fails the
control.

| Control | Breaks | Must stop on |
|---|---|---|
| `short-replay` | the controller leaves 1,000 routes of T out of the replay | "routes missing" (End-of-RIB sweeps them; the router never holds the desired set) |
| `keep-obsolete` | the controller replays O too | "obsolete routes still held" |
| `no-complete` | the controller never calls `CompleteReplay`, so ironbgpd sends no End-of-RIB (ADR-062) | "no End-of-RIB at the router" |
| `flap` | one route of T, not one of the 200 sampled, is withdrawn after the session is back and originated again 2 s later | "installed again": only the census can see it |
| `dip` | the same with a tenth of T, for 5 s | "table short at the router": the count polls |

`test_restart.py` checks the verdict logic (shortfall bounds, kept against
flushed, the census, which log and trace lines are this neighbour's) on
synthetic router answers: `cargo test -p ironbgp-lab --test xrd_restart`.

## Running it

As in [`../xrd`](../xrd/README.md#running-it): a release image of
ironbgpd, and grpcurl on the host (1.9.3 was used; `IRONBGP_GRPCURL` names it
if it is not on `PATH`). Only one XRd vRouter fits in the hugepages
`../xrd` sets up, so take down the xrd lab first.

```sh
export IRONBGP_LAB_SPEAKER_IMAGE=ironbgp-lab:xrd
export IRONBGP_LAB_ROUTER_IMAGE=<the XRd vRouter tag you loaded>
export IRONBGP_XRD_RESTART_STATE=/tmp/ironbgp-xrd-restart     # the speaker's config dir
mkdir -p $IRONBGP_XRD_RESTART_STATE/speaker
export CLAB_LABDIR_BASE=/tmp
cd lab/xrd-restart
containerlab deploy -t topology.clab.yml

# wait until `show bgp ipv4 unicast summary` lists 198.51.100.2, then, in
# increasing table size (the speaker's table only grows):
./restart.py run --scenario planned --count 100000 --out <dir>/planned-100k
./restart.py run --scenario sigkill --count 100000 --out <dir>/sigkill-100k
...
./restart.py run --scenario planned --count 100000 --control flap --out <dir>/c-flap
./restart.py report <dir>/*            # the verdicts; --timings adds durations
containerlab destroy -t topology.clab.yml --cleanup
```

## What RFC 4724 predicts

Re-read from <https://www.rfc-editor.org/rfc/rfc4724.txt> on 2026-12-08.
RFC 4724 is updated only by RFC 8538, which changes §4.2 only where the "N"
bit was exchanged; XR does not send it (ironbgpd logs "Graceful Restart
without the "N" bit" for this peer).

- §4: "the normal BGP procedures MUST be followed when the TCP session
  terminates due to the sending or receiving of a BGP NOTIFICATION
  message." So `sigterm-withdraw` (ironbgpd sends Cease) and `clear`
  (XR sends Cease) remove the routes when the session ends:
  **flushed at the stop**.
- §4.2: "When the Receiving Speaker detects termination of the TCP session
  for a BGP session with a peer that has advertised the Graceful Restart
  Capability, it MUST retain the routes received from the peer ... and MUST
  mark them as stale routing information." ironbgpd's `retain` stop to
  a peer without "N" closes the connection with no NOTIFICATION; SIGKILL
  does too. So every other scenario keeps the routes while the speaker is
  down.
- §4.2: "Once the session is re-established, if the "Forwarding State" bit
  for a specific address family is not set in the newly received Graceful
  Restart Capability, ... then the Receiving Speaker MUST immediately remove
  all the stale routes from the peer that it is retaining for that address
  family." The first OPEN after SIGKILL, or after a SIGTERM without
  `forwarding_state_after_restart`, has F = 0 (§4.1: "the "Forwarding
  State" bit ... can be set only if the forwarding state has indeed been
  preserved"; ADR-027): `sigterm-retain`, `sigkill`, `sigkill-slow` are
  **flushed when the session returns**.
- §4.2: "The Receiving Speaker MUST replace the stale routes by the routing
  updates received from the peer. Once the End-of-RIB marker for an address
  family is received from the peer, it MUST immediately remove any routes
  from the peer that are still marked as stale for that address family."
  With F = 1 (`planned`, `planned-slow`, and `clear-graceful`, whose OPEN
  comes from the same ironbgpd process), the table is **kept**, and only
  O is removed, at End-of-RIB.
- §4.1: "If one wants to apply graceful restart only when the restart is
  planned ... one way to accomplish this would be to set the Forwarding
  State bit to 1 after a planned restart, and to 0 in all other cases."
  That is ADR-027, and the `planned` against `sigkill` pair.
- §4.1 also says "Unless allowed via configuration, the "Forwarding State"
  bit ... can be set only if the forwarding state has indeed been preserved".
  `forwarding_state_after_crash = "replay"` is that configuration (#569):
  F = 1 after a crash when `CompleteReplay` came before any session
  (`sigkill-replay`, **kept**, O removed at End-of-RIB), F = 0 when
  `replay_timeout` released the sessions (`sigkill-replay-timeout`,
  **flushed when the session returns**). End-of-RIB waits for
  `CompleteReplay` in both (ADR-062). What bounds the retention of a route
  the controller never replays is the peer's stale timer, which RFC 8538
  §4.1 makes mandatory: "an implementation MUST support a (configurable)
  timer, called the "stale timer" ... MAY provide the option to disable the
  timer (i.e., to provide an infinite retention time) but MUST NOT do so by
  default." XR's is `stalepath-time` (360 s here, written out in
  `router/xrd.cfg`); each run records what XR reports for it.

## Results

The measured durations and counts are not published: run the lab with your
own XRd image to get them for your release and host. `result.json` keeps
every observation, and `router/` the CLI answers they came from.

### XRd vRouter 25.2.21, 2026-12-08

One run of each scenario at each size; every run passed its checks (the
router ended on exactly the desired set, End-of-RIB after `CompleteReplay`,
and for `planned` and `planned-slow` no shortfall and no route of the table
installed again). All five negative controls stopped on their check.

| Scenario | RFC 4724 predicts | 100k | 1M | 2.9M |
|---|---|---|---|---|
| `sigterm-withdraw` | flushed at the stop | flushed at the stop | flushed at the stop | flushed at the stop |
| `clear` | flushed at the stop | flushed at the stop | flushed at the stop | flushed at the stop |
| `sigterm-retain` (F = 0) | flushed when the session returns | **kept** (see below) | flushed when the session returns, most of the table | flushed when the session returns, most of the table |
| `sigkill` (F = 0) | flushed when the session returns | flushed when the session returns, part of the table | flushed when the session returns, most of the table | flushed when the session returns, most of the table |
| `sigkill-slow` (F = 0) | flushed when the session returns | flushed when the session returns, the part not yet replayed | the same | the same |
| `planned` (F = 1) | kept | kept | kept | kept |
| `planned-slow` (F = 1) | kept | kept | kept | kept |
| `clear-graceful` | kept | kept | kept | kept |
| `sigkill-retain` (F = 1, ADR-073; see below) | kept | kept | kept | kept |

In every scenario O was removed (at End-of-RIB where the table was kept)
and W installed. Where the table was kept, no route of it was removed and
installed again (the census), so nothing flapped; where it was flushed,
the replay installed each removed route again.

`sigkill-retain` was run later the same day, in one lab session, with the
build that added `forwarding_state_after_crash` (#282). It passed its hard
checks at each size (no shortfall, no route of the table installed
again); XR reported "Neighbor preserved the forwarding state"; and O went
at End-of-RIB, after `CompleteReplay`. In the same session `sigkill`
(F = 0) at 2.9M again lost most of the table, so the verdict tells the two
apart.

**What XR's trace shows.** When the session drops without a NOTIFICATION,
XR runs a tree walk shortly after that marks every one of the speaker's
paths stale ("marked gr stale") and starts the Restart Time purge timer.
When the new OPEN has F = 1 ("Neighbor preserved the forwarding state") it
restarts that timer with the stale-path time; at End-of-RIB it stops the
timer and a second walk purges what is still stale: O alone. When the new
OPEN has F = 0, XR does not remove the stale routes at once: it schedules
a walk a fixed short delay after the session is up, and that walk purges
only the paths still stale then ("prefixes from nbr ..., purged N"). Every
path the replay has already re-sent by then has been replaced and survives.
`clear bgp` (with a Cease) purges every path at the drop; `clear bgp ...
graceful` sends no NOTIFICATION and is handled as a graceful restart, and
ironbgpd, which has not restarted, reopens with F = 1.

**"The whole replay arrives as the session opens."** An earlier test saw
no loss after a crash with F = 0 at 100,000 routes and suspected this.
It is right in part: ironbgpd holds the session until the replay is in
(ADR-062), so updates start the moment the session is up. But XR's F = 0
removal is not immediate: it is the deferred walk above, and it races the
replay. At 100k the replay reached XR before the walk for all of the table, its
End-of-RIB too (`sigterm-retain`), or for most of it (`sigkill`: only a part was purged, and
the RIB polls never saw the table short, though CEF did and the census
found the purged routes installed again). At 1M and 2.9M the walk came
first for most of the table, so most of it was removed and was missing
until the replay reached it again. This is a timing race, not a guarantee:
at 100k a slower or busier router can lose the whole table, and the 100k
`sigterm-retain` result is "kept" by that race, not by RFC 4724.

### `forwarding_state_after_crash = "replay"`, XRd vRouter 25.2.21, 2026-12-14

Issue #569 (the ADR-073 amendment's option 2), with the build of #572.
Two lab sessions: one at 100k with the five negative controls, one at 2.9M.
Every run passed its checks.

| Scenario | RFC 4724 predicts | F at XR | 100k | 2.9M |
|---|---|---|---|---|
| `sigkill-replay` (hard) | kept | 1 ("preserved") | kept, no route of the table installed again | kept, no route of the table installed again |
| `sigkill-replay-timeout` | flushed when the session returns | 0 ("did not preserve") | flushed when the session returns, the part not yet replayed | the same |
| `sigkill` (F = 0, for comparison) | flushed when the session returns | 0 | **kept** (the 100k race described above) | flushed when the session returns, most of the table |

In both `sigkill-replay` runs O, withdrawn during the outage, was removed
only after XR received End-of-RIB, which came after `CompleteReplay`; W was
installed; the table never fell short at any RIB or CEF poll. In
`sigkill-replay-timeout` the late `CompleteReplay` answered `TIMED_OUT`, and
XR received End-of-RIB only after it (ADR-062). XR reported
`stalepath-time` 360 s for the neighbour in every run ("Stale path timeout
time is 360 seconds"; "Maximum stalepath time is 360 seconds").

All five negative controls, run with `--scenario sigkill-replay` at 100k,
stopped on their check: `short-replay` ("routes missing"), `keep-obsolete`
("obsolete routes still held"), `no-complete` ("no End-of-RIB at the
router": with no `CompleteReplay` the timeout releases the session with
F = 0 and ironbgpd never sends End-of-RIB), `flap` ("installed again") and
`dip` ("table short at the router").

## Scope

- One XRd vRouter release in a container on one shared host; one session.
  Its BGP, RIB and CEF are IOS XR's, but its FIB is software. Hardware
  programming after CEF is not measured.
- XR runs Graceful Restart with its default timers. It does not advertise
  the "N" bit of RFC 8538, so any NOTIFICATION ends Graceful Restart
  (RFC 4724 §4).
- The controller is this script: it replays as fast as the speaker's API
  takes it. A slower controller lengthens a restart's hold (ADR-019), not
  what the router does once the session is back, except as `*-slow` shows.
- Not tested here: host loss, a link partition, the router restarting,
  gRPC calls cut mid-batch, a restart during a replay, expiry. #283 lists
  them.
