# Set up Graceful Restart

> **You'll need to know:** what [Graceful Restart](../glossary.md#graceful-restart),
> a [controller](../glossary.md#controller) and a [replay](../glossary.md#replay)
> are. The protocol is explained in
> [Graceful Restart and End-of-RIB](../bgp/graceful-restart.md), and what the
> daemon does in [Restart and persistence](../how/restart.md).

**With the defaults, the router drops every route we originated as soon as
`ironbgpd` stops or crashes.** If those routes are blocks, all of them lift at
once. To keep them, **both sides must be set**: `ironbgpd` has Graceful Restart
off by default (`graceful_restart_time = 0`), and some routers do too.

Graceful Restart lets the router keep *its* copy. A new `ironbgpd` starts with
no originated routes, so it also needs a controller that sends the whole set
again after every start and then calls `CompleteReplay`.

## What do you want to survive?

| Event | `ironbgpd` | Router | Without them |
|---|---|---|---|
| **A planned restart or upgrade** | the [configuration below](#the-ironbgpd-configuration) | Graceful Restart helper | With the default `shutdown_mode = "withdraw"`, the router drops every route at the stop. With `"retain"` alone, it keeps them until the session returns, then drops them until they are sent again |
| **A crash** of `ironbgpd` | the same | the same | Dropped at the crash; or, without `forwarding_state_after_crash`, when the session returns |
| **The router's own routing process restarting** | `connect_retry_time = 5`, `automatic_retry_limit = 0`: it reconnects and sends the whole table by itself | Graceful Restart for the router's *own* restarts, a separate setting on Junos | The router may stop forwarding on the routes until the session is back and the table sent |
| **Loss of the host** or of the path to it | the same configuration, and a replacement host with the same address | Helper, **and** the RFC 8538 "N" bit | The router notices only when its Hold Timer expires. Without "N" it then drops every route |

Graceful Restart only bridges an outage shorter than its timers. Where no gap
is acceptable, or a host may stay down, run two speakers that announce the same
set and restart one at a time.

## The ironbgpd configuration

For a speaker that only originates routes given to it over the API:

```toml
[daemon]
local_as    = 64496
bgp_id      = "198.51.100.2"
fib_install = false                   # this host forwards nothing on these routes

# Keep our routes at the router across a stop, a crash and the return.
graceful_restart_time        = 120    # the router waits this long for the session
restart_marker               = "/var/lib/ironbgpd/restart-marker"
shutdown_mode                = "retain"
replay_timeout               = 60     # longer than a full replay takes
forwarding_state_after_crash = "replay"

# Stay below the router's maximum-prefix limit and this host's memory.
max_originated_routes_v4 = 100000
max_originated_routes_v6 = 100000

[[peers]]
address               = "198.51.100.1"
remote_as             = 64497
export_default        = "accept"
connect_retry_time    = 5             # default 120: one failed dial uses up the whole wait
automatic_retry_limit = 0             # default 10; alert on a session that stays down
```

| Setting | If you leave it out |
|---|---|
| `graceful_restart_time` | The router keeps nothing. Above 0, the "N" bit is sent too. Use 120 to 300; the most the protocol can carry is 4095 |
| `restart_marker` | The configuration is refused. Put it on storage that survives a reboot, in a directory the daemon's user can write (systemd's `StateDirectory=ironbgpd` creates one), not in `/run` or a container's own layer. Never delete it: the next start would count as a first start |
| `shutdown_mode = "retain"` | Every planned stop tells the router to drop the routes |
| `replay_timeout` | Sessions open before the controller has sent the set again, and the next setting is refused |
| `forwarding_state_after_crash = "replay"` | The router drops what it kept as soon as the session returns. Despite its name, the setting covers planned restarts too. It works only if `CompleteReplay` arrives **before** `replay_timeout` |

`forwarding_state_after_restart` (planned restarts only) and
`forwarding_state_after_crash = "store"` are narrower alternatives; you don't
need them with `"replay"`
([PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#setting-the-f-bit-after-a-planned-restart-opt-in)).
Use any of the three only if the routes' next hops forward, or discard, without
this host. No check can see that for you.

**The price:** a route the controller withdraws while the daemon is down stays
at the router until the replay is complete, or until a router timer ends. To
stop announcing on purpose, withdraw the routes or call `RemovePeer` first and
check the router; then stop the daemon.

The new process does not know what the controller removed meanwhile. A
controller that calls `WithdrawOriginatedRoute(s)` for those prefixes during
its replay has them withdrawn at once, before End-of-RIB, although the daemon
never announced them (ADR-103). The call answers `OK` either way. Until
End-of-RIB, any route withdrawn before the session announced it again is sent
as a withdrawal at once, not left to End-of-RIB. At most 262,144 of these are
owed at a time per session and family; past that,
`ironbgpd_bgp_stale_withdrawals_deferred_total{peer,afi}` counts them, a
WARN names the peer and family once, and End-of-RIB removes them as before.
That removal depends on End-of-RIB being sent, or on the router's stale timer
being finite: if the session fails first, a router with no stale timer (RFC
8538's N bit with the timer disabled) can keep them until a later session's
End-of-RIB. A full window costs some 60 MiB per peer, and its withdrawals
compete with the table dump for the session, so test restarts under load.

## The router side

"Lab" is what this project saw on one virtual router of each kind:
Junos 26.2R1 (vJunos-router), IOS-XR 25.2.21 (XRd vRouter) and FRR 10.7.1.
"Vendor" is the linked documentation, which may differ from your release.

| | Junos | IOS-XR | FRR |
|---|---|---|---|
| Helps a restarting peer by default? | **Yes** (lab; [vendor][junos-bgp]) | **No**: "support is not enabled" ([vendor][xr]). Our labs always set it | **Yes**, "default global mode is helper" ([vendor][frr-peer]). Lab: an FRR without any Graceful Restart setting [kept the routes](../tutorials/containerlab/index.md#keep-routes-across-a-reset-graceful-restart) |
| Setting to help us | none. Check that nothing disables it: `graceful-restart disable` or `helper-disable` | `router bgp <as>` / `bgp graceful-restart` | none. Check for `graceful-restart-disable` |
| Setting for its **own** restarts | `routing-options graceful-restart` | the same `bgp graceful-restart` | `bgp graceful-restart`, with `bgp graceful-restart preserve-fw-state` ([vendor][frr-gr]) |
| How long it waits for our session | our `graceful_restart_time` (lab) | our `graceful_restart_time` (RFC 4724 §4.2; the lab had 120 s on both sides, so it cannot tell whose applied) | our `graceful_restart_time` ([source][frr-fsm]) |
| How long it keeps routes not yet sent again | **300 s from the end of the old session** (lab). `stale-routes-time` under `protocols bgp graceful-restart`, 1 to 600 s ([vendor][junos-stale]) | 360 s, `bgp graceful-restart stalepath-time`, 1 to 4095 s ([vendor][xr]). Lab: counted from the session's return | 360 s ([source][frr-h]) from the end of the old session ([source][frr-fsm]), `bgp graceful-restart stalepath-time`, 1 to 4095 s ([vendor][frr-gr]) |
| "N" bit: keeps routes after its Hold Timer expires? | yes (lab) | **no**: drops them (lab) | yes (lab) |
| Effect of the setting on a live session | Committing `routing-options graceful-restart` **resets it and every route goes** until sent again (lab; [vendor][junos-bgp]) | Nothing until the session is restarted ([vendor][xr]); a plain `clear bgp` drops every route (lab) | Nothing until the session is reset: "reset all peers to take effect" ([source][frr-vty]). `clear bgp` drops every route (lab) |

IOS-XR, as our labs set it (both timers are the defaults):

```text
router bgp 64497
 bgp graceful-restart
 bgp graceful-restart restart-time 120
 bgp graceful-restart stalepath-time 360
```

`restart-time` (and Junos's) is what the router announces for **its own**
restarts. It does not change how long it waits for us.

- **Turning it on costs one gap.** A running `ironbgpd` stops by the settings it
  started with, and the router waits for the time agreed when the session
  opened. Set the router first, then restart `ironbgpd`: one lapse covers both
  (two on Junos if you commit `routing-options graceful-restart` too).
- **Junos, its own restart.** Without `routing-options graceful-restart`,
  restarting the routing process took the routes out of forwarding until the
  session was back. With it they stayed (lab, one run each).
- **A link that goes down is not a restart.** FRR dropped the routes at once
  when its interface went down, Graceful Restart or not (lab). Try it on yours.
- **Never disable the router's stale timer.** If the controller never calls
  `CompleteReplay`, that timer alone removes obsolete routes.

Lab records:
[FRR](https://github.com/dbrucknr/ironbgp/blob/main/lab/frr-judge/README.md#graceful-restart---graceful-restart),
[XRd restarts](https://github.com/dbrucknr/ironbgp/blob/66dc78f314324601b81850afa0ba6c6941ba7433/lab/xrd-restart/README.md#results) (a lab since retired),
[XRd](https://github.com/dbrucknr/ironbgp/blob/main/lab/xrd-judge/README.md);
Junos: [PR #659](https://github.com/dbrucknr/ironbgp/pull/659).

**Not tested:** any hardware router; a full-size table inside Junos's 300 s;
the effect on a live session of committing `bgp graceful-restart` on IOS-XR or
`stale-routes-time` on Junos (plan for a reset); whether IOS-XR and FRR keep
forwarding through their own restart; and a lost host whose replacement connects
before the router's Hold Timer expires.

## The time budget

Count from the moment the old session ended. Two deadlines apply:

> 1. time down + replay (at most `replay_timeout`) + reconnecting
>    < `graceful_restart_time` **of the process that stopped**
> 2. all of that + sending the whole table < the router's stale timer

An example with made-up durations and the configuration above, at Junos's
default 300 s:

| Step | Takes | Clock |
|---|---|---|
| Crash; systemd starts it again (`RestartSec=5`) | 6 s | 6 s |
| Controller replays, calls `CompleteReplay` | 40 s | 46 s, inside `replay_timeout` |
| Session back | 4 s | **50 s < 120 s**: the routes are still there |
| Whole table sent, End-of-RIB | 90 s | **140 s < 300 s**: none is dropped |

If sending the table took 260 s, it would end at 310 s: the router would drop
whatever had not arrived by 300 s, and get it back seconds later. Raise the
router's stale timer, or shorten the outage. If the replay took 70 s, the hold
would end at 60 s without `CompleteReplay`: the router would drop every route as
the session returned, and get each back as it was sent. Raise `replay_timeout`, and
`graceful_restart_time` with it.

Use your own measured worst case at your largest table, with room to spare.
Longer timers also keep obsolete routes longer.
`ironbgpd_bgp_initial_export_seconds` gives the time from session up to
End-of-RIB. After a lost host, the router starts counting when its Hold Timer
expires, not when the host died.

## Verify it before you rely on it

**1. The configuration.** `ironbgpd check <file>`, as the daemon's user, must
report no error and no warning. It checks the settings against each other, not
the router, your downtime or your controller.

**2. The session.** On `ironbgpd`:

- The log must not have the `peer sent no Graceful Restart capability` WARN at
  session up: such a router will keep nothing. A router that sends the
  capability with a Restart Time of 0 gets no WARN: that time is for its own
  restarts, and it can still keep our routes (RFC 4724 §3).
  `peer_gr_restart_time` in the API's `GetPeer` is that same time, so a 0 there
  proves nothing.
- `/readyz` lists neither `restart_detection_unavailable` nor `replay_incomplete`.

On the router, see that our restart time (120 here) arrived:

| Router | Command | Look for |
|---|---|---|
| Junos | `show bgp neighbor 198.51.100.2` | `Restart time requested by this peer: 120`, `Stale routes from peer are kept for: 300` |
| IOS-XR | `show bgp neighbor 198.51.100.2` | `Graceful Restart Capability advertised and received`, `Remote Restart time is 120 seconds`, `Maximum stalepath time is 360 seconds` |
| FRR | `show bgp neighbors 198.51.100.2` | `Graceful Restart Capability: advertised and received`, `Received Restart Time(sec): 120` |

**3. A rehearsal**, with test routes first, then at full size on a router that
nothing depends on yet:

1. Originate a few routes; see them installed at the router.
2. Kill the daemon: `systemctl kill --signal=SIGKILL ironbgpd`. Before the
   replay, have the controller drop one route and add another.
3. During the outage, the router must still hold every route, marked stale.
4. After the return, the routes you kept must never have left the forwarding
   table, the dropped one must be gone and the new one present. The log must
   have `replay complete: starting BGP sessions` (INFO: run with
   `RUST_LOG=info`), not `replay timeout passed`. On IOS-XR,
   `show bgp neighbor` must say `Neighbor preserved the forwarding state`; on
   FRR, `F bit: True`.
5. Repeat with `systemctl restart ironbgpd`, then with the router's routing
   process restarted.
6. Note the times, and put them in the budget above.

**4. Alerts.** Keep the session and replay alerts of the
[operator's guide](../operator-guide.md#metrics-and-alerts).

## When it goes wrong

| Symptom at the router | Cause | Fix |
|---|---|---|
| Every route goes the moment `ironbgpd` stops or crashes | `graceful_restart_time` is 0, or the router sent no Graceful Restart capability ([check the session](#verify-it-before-you-rely-on-it)) | Set both sides, then restart the session |
| They go at a planned stop but survive a crash | `shutdown_mode = "withdraw"`, the default | `"retain"`, then one more restart for it to apply |
| They survive the outage, then go when the session returns | The new session made no claim to have kept them: `forwarding_state_after_crash` is off, or the log has `their first OPENs clear the Forwarding State bit` because the replay outlasted `replay_timeout` | Set it; raise `replay_timeout`; find out why the controller was late |
| They go during the outage, after about `graceful_restart_time` | The session was not back in time | Shorten the outage or raise the time. Check `connect_retry_time` |
| Some go and return during a long resend | The router's stale timer ended before the table was sent | Raise the stale timer (Junos: at most 600 s) |
| They go when the host or the path is lost, about a hold time later | No "N" bit: IOS-XR | Graceful Restart can't help here. Use two speakers |
| They go the moment a link drops | The router resets the session when its interface goes down | As above, or a path that doesn't depend on one link |
| They go when someone runs `clear bgp` | A hard reset is meant to drop them | IOS-XR: `clear bgp <neighbour> graceful` kept them (lab) |
| Withdrawn routes linger; `/readyz` has `replay_incomplete` | The controller has not called `CompleteReplay` | Have it finish and call it. With no controller, set `replay_timeout = 0` and remove `forwarding_state_after_crash` |
| Our routes linger after we stopped for good | `"retain"` did its job | They go after `graceful_restart_time`. Next time, withdraw first |
| `/readyz` has `restart_detection_unavailable` or a `planned_restart_record_…` reason | A state file could not be read or written | [Troubleshooting](troubleshooting.md#degraded-start-after-a-planned-restart) |

[junos-bgp]: https://www.juniper.net/documentation/us/en/software/junos/cli-reference/topics/ref/statement/graceful-restart-edit-protocols-bgp.html
[junos-stale]: https://www.juniper.net/documentation/us/en/software/junos/cli-reference/topics/ref/statement/stale-routes-time-edit-protocols-bgp.html
[xr]: https://www.cisco.com/c/en/us/td/docs/iosxr/ncs5500/bgp/b-ncs5500-bgp-cli-reference/b-ncs5500-bgp-cli-reference_chapter_01.html
[frr-gr]: https://docs.frrouting.org/en/latest/bgp.html#bgp-graceful-restart
[frr-peer]: https://docs.frrouting.org/en/latest/bgp.html#bgp-per-peer-graceful-restart
[frr-fsm]: https://github.com/FRRouting/frr/blob/frr-10.7.1/bgpd/bgp_fsm.c
[frr-h]: https://github.com/FRRouting/frr/blob/frr-10.7.1/bgpd/bgpd.h
[frr-vty]: https://github.com/FRRouting/frr/blob/frr-10.7.1/bgpd/bgp_vty.c
