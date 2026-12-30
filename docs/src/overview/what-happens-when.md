# What happens when…

> **You'll need to know:** what a [session](../glossary.md#session), a
> [controller](../glossary.md#controller) and
> [Graceful Restart](../glossary.md#graceful-restart) are.
> [Start here](../start/index.md) explains the rest.

**In short.** How `ironbgpd` behaves when something goes wrong, or when a lot
happens at once: what it does, what you see, and how we know. It is written for
a speaker that announces routes a controller gives it.

The evidence is of three kinds, and they are not worth the same:

- **Test**: an automated test in this repository, run on every change.
- **Lab**: a run you can repeat against FRR in containers ([Try it](#try-it-yourself)).
- **Not shown**: what nothing has proved yet. Read these before you rely on the
  answer above them.

Three things hold for the whole page. No **hardware router** has been observed.
No run has lasted **longer than a day**. And
[PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md)
decides whether `ironbgpd` is fit for a deployment, not this page.

## During an attack

### Blocks are needed while a full table is being sent

A single change (`OriginateRoute`, `WithdrawOriginatedRoute`) or an urgent one
(`OriginateUrgentRoutes`, `WithdrawUrgentRoutes`) goes **ahead of the table**. It
also doesn't wait for a `send_rate_limit`. A route in an ordinary batch waits its
turn, however important it is, so the controller must say what is urgent.

- **You see:** nothing, if all is well. If such a change waits 5 s, `/readyz` says
  `peer_urgent_changes_waiting`.
- **Test:** `a_single_change_does_not_wait_for_a_batch_of_the_largest_size` in
  [originate_response_bound.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/originate_response_bound.rs).
- **Not shown:** when the router *acts* on it. BGP has no message that says
  "installed", and a router can hold a queue of its own: a virtual one installed a
  block made during a full send only after the whole table. See
  [Limit how fast a peer is sent routes](../deploy/send-rate-limit.md).

### More routes are asked for than the limit allows

With `max_originated_routes_v4`/`_v6` set, a call that would pass the limit is
**refused whole**, with `RESOURCE_EXHAUSTED`. Routes already announced stay, and
withdrawals still work. **There is no limit unless you set one.** Set it below the
router's own prefix limit: passing that one can end the session, and every block with it.

- **You see:** `originated_routes_near_limit` from 90%, then
  `ironbgpd_originated_routes_refused_total` going up. The daemon stays ready.
- **Test:** `at_the_limit_the_peer_keeps_every_route_and_the_daemon_stays_ready` in
  [originated_limit.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/originated_limit.rs).
- **Lab:** `just lab-judge --scenario limit-own`

## When the router has trouble

### It stops reading, but the connection stays up

Its changes wait in `ironbgpd`, each prefix once, in its latest state. **Other
routers are not held up.** If nothing gets through for about 8 minutes, the session
is closed (RFC 9687); when it comes back, the router is sent the whole table.

- **You see:** `peer_not_taking_updates` after 10 s (on Linux).
- **Test:** `a_peer_that_stops_reading_is_said_to_until_it_reads_again` in
  [peer_conditions.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/peer_conditions.rs),
  and `a_stuck_peer_is_closed_by_the_send_hold_timer_and_a_healthy_one_is_unaffected` in
  [outbound_pacing_tests.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/outbound_pacing_tests.rs).
- **Not shown:** a router that reads its routes and doesn't act on them.
  `ironbgpd` can't see that.

### The link goes dead, or the router does

Nobody says goodbye, so each side waits for its hold time, then ends the
session. `ironbgpd` keeps the routes it was given, keeps accepting changes, tries
to reconnect, and sends the table **as it is by then**. A cut shorter than the
hold time costs nothing but the delay.

- **You see:** `ironbgpd_bgp_session_up` at 0, and `peer_down` a minute later.
  `peer_flapping`, if three sessions end within 15 minutes.
- **Lab:** `just lab-judge --scenario partition-short,partition-long,router-restart`
- **Know this:** after a failed attempt the next can take two minutes
  (`connect_retry_time`, default 120 s). [Set up Graceful
  Restart](../deploy/graceful-restart.md) uses 5.

### It sends something malformed

One bad route doesn't cost the session where the RFCs allow keeping it: the route is
treated as withdrawn, or the bad attribute is dropped (RFC 7606). A message that
can't be read at all still ends the session.

- **You see:** `ironbgp_session_malformed_attributes_total`, and a log line for the
  first few.
- **Test:** [malformed_update.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/malformed_update.rs),
  and a deliberately faulty peer in
  [fault_injection.rs](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/fault_injection.rs).

## When ironbgpd stops

### You stop or upgrade it

**By default the router drops every route**: `shutdown_mode = "withdraw"`. To keep
them in place across a restart, set up [Graceful
Restart](../deploy/graceful-restart.md) on **both** ends, and have the controller
send its routes again.

- **You see:** exit status 0, or 3 if a router didn't confirm in time.
- **Lab:** `just lab-judge --graceful-restart --scenario withdraw-stop,restart`

### It crashes

Nothing in `ironbgpd` starts it again: that is systemd's job, or the container's. The
new process announces **nothing** until the controller has sent its routes again;
they are never kept on disk. What the router does meanwhile depends on the setup:

| Setup | The router |
|---|---|
| Defaults | drops every route at the crash |
| Graceful Restart | keeps them, then drops them when the session returns, until they are sent again |
| Graceful Restart, and `forwarding_state_after_crash = "replay"` | keeps them throughout, if the controller replays in time |

**The price:** a block the controller removed during the outage stays at the router
until the replay is complete.

- **Test:** `with_the_replay_setting_a_crash_leaves_no_gap_at_bird` in
  [forwarding_state_bird.rs](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/tests/forwarding_state_bird.rs).
- **Lab:** `just lab-judge --graceful-restart --scenario speaker-outage,retain-no-f`
- **Not shown:** that your outage and your table fit within the router's timers.
  [Work out the time budget](../deploy/graceful-restart.md#the-time-budget).

### Its whole host is lost

The router notices only when its hold timer ends. Then it keeps the routes only if
both ends agreed to RFC 8538's "N" bit, which not every router has. Where no gap is
acceptable, run two speakers.

- **Lab:** `just lab-judge --graceful-restart --scenario host-loss`

## When something beside it fails

### The controller stops

`ironbgpd` **keeps announcing what it was last told**, for as long as it runs. No block
expires by itself. A controller that comes back can read what is announced and send
its whole set again; routes that haven't changed are not sent to the router twice.

- **You see:** nothing. `ironbgpd` has no signal for a controller that is gone, so
  watch the controller itself.
- **Lab:** `just lab-judge --scenario controller-restart,cuts`

### Nobody reads the log

Routing goes on. Up to 4 MiB of lines wait; past that they are dropped, the least
important first, and the loss is reported.

- **You see:** `ironbgpd_log_lines_dropped_total`.
- **Test:** `a_log_nobody_reads_stops_neither_keepalives_nor_changes` in
  [stalled_log_reader.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/stalled_log_reader.rs).

### The configuration has a mistake

`ironbgpd` **doesn't start**, and names what is wrong. An unknown key is an error
too, so a misspelt setting is not ignored. `ironbgpd check <file>` says the same
without starting it. It can't know your router's settings.

- **Test:** [check_command.rs](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/check_command.rs).

## Try it yourself

You need Linux, Docker and containerlab ([set-up](../tutorials/containerlab/index.md#2-install-and-prerequisites)).
Use a machine you can spare: containerlab runs its containers with full privileges.

- **Let the lab judge.** The `just lab-judge` commands above start `ironbgpd` and an FRR
  router, cause the event, and compare every route the router holds with what was
  asked for. They end in `PASS` or `FAIL`.
  [What it checks](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-judge/README.md).
- **Do it by hand.** The [guided labs](../learn/labs/index.md) go step by step:
  [restarts](../learn/labs/03-restarts.md), a [slow link](../learn/labs/04-back-pressure.md),
  [failures](../learn/labs/06-failure-drills.md) and [an attack during a full
  send](../learn/labs/07-under-attack.md). Each says at the top how much of it has been
  checked against a real run.
- **On your own router.** [Verify it before you rely on
  it](../deploy/graceful-restart.md#verify-it-before-you-rely-on-it) is a rehearsal for restarts, and
  [Measure your router](../deploy/send-rate-limit.md#measure-your-router) one for a full load. Use a
  router nothing depends on.

If something behaves differently from this page, that is a defect in one of the two:
please [open an issue](https://github.com/dbrucknr/ironbgp/issues).
