# What survives a pathvectord restart

The config file is the source of truth at startup, except for what a sidecar next to it records:

- **dynamic peers** (`AddPeer`, `RemovePeer`), and
- **policy changes** (`SetImportDefault`, `SetExportDefault`).

Everything else is lost when the process ends, however it ends. **Originated routes are not
preserved across a restart**, neither by pathvectord nor, as far as pathvectord can promise, by
its peers.

- [Persistence matrix](#persistence-matrix)
- [Stored policy changes](#stored-policy-changes)
- [Why it is this way](#why-it-is-this-way)
- [Reconciling originated routes](#reconciling-originated-routes)
- [Graceful Restart does not preserve originated routes](#graceful-restart-does-not-preserve-originated-routes)
- [The sidecar](#the-sidecar)
- [Back up and restore](#back-up-and-restore)

## Persistence matrix

Every mutating RPC, what its response reports in `persistence`, and what the next start does.
"Restart tests" run the real binary, kill it with SIGKILL and start it again
([`tests/restart.rs`](tests/restart.rs)).

| RPC | Reports | After a restart | Restart test |
|---|---|---|---|
| `AddPeer`, address not in the config file | `DURABLE` (not confirmed) | the peer is back, with the settings `AddPeer` gave | `dynamic_peer_changes_survive_a_restart` |
| `AddPeer`, address in the config file | `EPHEMERAL` | the config file's settings apply | same |
| `RemovePeer`, dynamic peer | `DURABLE` (not confirmed) | stays removed, and its stored policy changes are gone | same |
| `RemovePeer`, peer in the config file | `EPHEMERAL` | **the peer returns**, with its stored policy changes | same, and `removing_a_static_peer_keeps_its_stored_restriction` |
| `SetImportDefault` | `DURABLE` (saved before the reply) | the change is in force from the start | `an_acknowledged_restriction_survives_a_restart` |
| `SetExportDefault` | `DURABLE` (saved before the reply) | the same | same, and `a_config_file_restriction_added_later_wins_over_a_stored_permission` |
| `ClearStoredPolicy` | `DURABLE` (saved before the reply) | stays cleared | `an_acknowledged_restriction_survives_a_restart` |
| `SoftReset` | `NONE` | nothing to keep | |
| `OriginateRoute` | `EPHEMERAL` | **not originated** | `originated_routes_are_lost_and_the_instance_id_changes` |
| `OriginateRoutes` | `EPHEMERAL` | **not originated** | same |
| `WithdrawOriginatedRoute` | `EPHEMERAL` | nothing is originated either way | same |
| `WithdrawOriginatedRoutes` | `EPHEMERAL` | nothing is originated either way | same |

Not RPCs, but runtime state an operator may rely on: a peer held down by a maximum-prefix limit is
**not** held after a restart (`a_max_prefix_latch_is_cleared_by_a_restart`). Received routes,
counters and sessions are rebuilt from the peers.

**`AddPeer` and `RemovePeer` are not confirmed.** They answer before the daemon has applied them
([#182](https://github.com/dbrucknr/pathvector/issues/182)). If the sidecar then cannot be
written, the change is in effect but will be undone by a restart. The only signs are an `ERROR`
log line naming the peer and the counter `pathvectord_sidecar_write_failures_total`. Alert on that
counter. Policy changes are different: the call fails if they cannot be saved.

**Open decision: removing a peer the config file names does not last.** The response says
`EPHEMERAL` and the daemon logs a warning. To remove such a peer for good, take it out of the
config file.

## Stored policy changes

`SetImportDefault` and `SetExportDefault` are written to the sidecar **before the call succeeds**,
and are in force before any session starts.

- **A write that fails, fails the call** with `INTERNAL`, and neither the running policy nor the
  file changes. If the directory is read-only, policy cannot be changed at runtime at all, not
  even to tighten it.
- **A client that gives up does not stop a change half way.** A call abandoned before the write
  starts (a deadline passed while it waited for an earlier change, say) changes nothing. Once the
  write has started, the daemon saves and applies the whole change, and later changes wait for it.
  The client cannot tell which happened: read `ListStoredPolicies` before assuming either.
- **The listing never shows half a change.** `ListStoredPolicies` waits for a write in progress,
  then lists what the sidecar holds and the daemon uses; a write that fails changes neither. It can
  therefore take as long as the writes ahead of it. `RemovePeer` answers before it is applied
  ([#182](https://github.com/dbrucknr/pathvector/issues/182)), so a dynamic peer's entries leave
  the listing only once its removal has been saved, which can be after `ListPeers` has stopped
  showing the peer: poll the listing itself.
- **A stored change overrides the peer's definition**: its entry in the config file or, for a peer
  the file does not name, what `AddPeer` gave.
- **If the definition has changed since the change was stored, reject wins** over accept. The
  daemon warns at startup, and `ListStoredPolicies` marks it. The comparison is with the value at
  the time of storing, after RFC 8212's rule for an unset value, so a config edit that is later
  taken back leaves the stored change in force again. Call the RPC again to record a new
  baseline, or clear it.
- **Per address family.** `SetImportDefault` sets IPv4 and IPv6 together, while the config file
  can set them apart (`import_default_v6`). The rule above is applied to each family, so one
  stored change can be in force as accept for IPv4 and reject for IPv6. `export_default` is one
  setting for both.
- **Inspect and clear** with `ListStoredPolicies` and `ClearStoredPolicy`
  (`pathvector policy list`, `pathvector policy clear <ADDRESS> import|export`). Clearing returns
  the peer to its definition.
- **Removing a dynamic peer removes its stored policy**, in the same write. A peer the config
  file names **keeps** it when removed at runtime, because that removal does not last and the
  peer must not come back without its restriction. `AddPeer` for an address with a stored change
  applies it, by the same rule, and logs it.
- A stored change for a peer that nothing defines any more (deleted from the config file) is kept,
  warned about at startup, and applies if the peer is defined again.

Only the default action is stored. RFC 9234 role terms and RPKI rejection come before it, and an
authorized RFC 7999 blackhole is honored instead of import policy, as before.

## Why it is this way

- **Policy changes are saved** because a restart must not silently undo a restriction an operator
  was told had been made. The cost: runtime policy can now differ from the config file. The
  startup warnings and `policy list` show where.
- **Originated routes are not saved.** A saved route would be advertised again at startup even if
  whoever asked for it has since stopped wanting it, and a stale originated route can do harm
  (a blackhole for traffic that should now flow, for example). The cost is that after a restart
  nothing is originated until a controller sends it again.
- **Dynamic peers are saved**, because a session that silently disappears at restart is hard to
  notice.
- **The config file wins** over a saved *peer* with the same address. Such an entry stays in the
  sidecar, is logged at startup, and takes effect again if the peer is later deleted from the
  config file.
- **A sidecar that cannot be used stops the start.** Running without it would silently drop peers
  and restrictions. The cost is availability: a damaged file needs an operator.

## Reconciling originated routes

For a controller that keeps a desired set of originated routes. The loop is level-triggered: it
compares what the daemon holds with what is wanted, so it recovers from a restart, from changes it
did not see and from calls whose outcome it never learned. It assumes **it is the only writer** of
originated routes: another writer's routes are withdrawn as extras.

Run a pass periodically and after any error:

1. Read the whole inventory with `ListOriginatedRoutes`, and note `daemon_instance_id`.
2. Compare it with the desired set (below). Originate what is missing or different, withdraw what
   is extra. If there is nothing to do, the pass is complete.
3. Read the inventory again. The pass is complete only if it matches the desired set **and**
   `daemon_instance_id` is the one from step 1. Otherwise start again.

After a timeout or a lost connection, **assume nothing**: the change may or may not have been made,
and a late request may still be applied. Read again; convergence comes from repeating the loop.

**What to compare.** The prefix in the daemon's spelling, with host bits cleared
(`10.1.2.3/8` is `10.0.0.0/8`), and every attribute a request can set:

| Attribute | Note |
|---|---|
| `next_hop` | compare as addresses. For IPv6, `""` and `::` mean this speaker and the inventory returns none |
| `origin` | |
| `communities`, `large_communities`, `extended_communities` | returned in the order given |
| `local_pref`, `med` | absent and 0 are different |

**The inventory** holds both address families and returns each route as originated, whether or not
it is the best path for its prefix. Read it a page at a time (`page_size`, `next_page_token`) for
large tables; `pathvector-client`'s `originated_routes()` does, and starts again if the daemon
restarts between pages. With a page size, the daemon also ends a page before its routes pass 3 MiB
encoded, so large attribute sets do not push a page over a client's message limit: follow
`next_page_token` rather than counting routes. A route larger than 3 MiB is returned alone. One
accepted close to the daemon's 4 MiB request limit lists as slightly more than 4 MiB, gRPC's
default receive limit; `pathvector-client` accepts 8 MiB, and other clients need to raise theirs to
read it. Tested with 30,000 routes carrying 40 communities each, with 2,500 carrying 600 each, and
with single routes near the request limit. No supported maximum has been established.

**`daemon_instance_id`** is constant while a daemon process lives and different after every
restart. Compare it for equality only. It detects a restart; it is not enough on its own, which is
why the loop compares the inventory.

**The inventory and a successful call are not evidence that a peer has the routes.** On Linux a
route whose next hop does not resolve in `fib_table` is held and listed, but not advertised.
Check at the peers, and allow for the daemon's pacing: a *replacement* of a route already advertised to an
external peer can wait up to 30 seconds (MinRouteAdvertisementInterval, RFC 4271 §9.2.1.1).
Withdrawals are not delayed. pathvectord also sends no `MULTI_EXIT_DISC` to external peers,
whatever was set.

**Also replay what else is not saved**, and check `ListPeers` for dynamic peers you added, since a
failed write for those is not reported to the caller.

[`tests/reconcile.rs`](tests/reconcile.rs) runs this loop against the real daemon and checks a
peer's received routes: replacement, withdrawal, changes made behind its back, a lost response,
and a restart in the middle of a pass.

## Graceful Restart does not preserve originated routes

**Do not rely on Graceful Restart to carry originated routes across a daemon restart.** With
`graceful_restart_time > 0` a peer holds them as stale while the daemon is down, for at most that
long, and what happens when the session returns depends on the peer:

1. The new process's first OPEN to each peer has the Forwarding State (F) bit **clear**, because
   startup removes the kernel routes of the previous run.
2. [RFC 4724 §4.2](https://www.rfc-editor.org/rfc/rfc4724#section-4.2) then has the peer
   "immediately remove all the stale routes" as soon as the session is re-established. RFC 8538 §4
   relies on the same rule: with the bit clear "the relevant routes will be flushed".
3. pathvectord sends its initial update, which holds no originated routes yet, and End-of-RIB
   (required even when there is nothing to send).
4. The controller replays, and the peers learn the routes again.

Observed:

| Peer | Session re-established, End-of-RIB held back | How |
|---|---|---|
| BIRD 2.0.12 | routes removed **at once** | by hand, one run, `selection_deferral_time = 15` |
| GoBGP 4.5.0 | routes **kept** until End-of-RIB; it does not read the F bit | `gobgp_keeps_retained_routes_until_end_of_rib` |

FRR and hardware routers were not observed. In both runs the peer retained the routes while the
daemon was down.

So **holding End-of-RIB back does not preserve routes** with a peer that follows RFC 4724, though
it happens to with GoBGP 4.5.0. `selection_deferral_time` is not a way to wait for a controller: it
delays the initial update, not the F bit, and ends as soon as the peers' own End-of-RIB markers
arrive.

At a GoBGP peer, [`tests/gr_restart_gobgp.rs`](tests/gr_restart_gobgp.rs) shows: with no
controller the routes are gone after reconnection; a partial replay leaves exactly the replayed
routes; a full replay restores them; and if the daemon is away longer than the restart time the
routes go without waiting for it. There is no replay timeout in pathvectord to test.

### Proposed design (not implemented; needs agreement)

**Hold BGP sessions until the controller has replayed.**

- New RPC `CompleteReplay(daemon_instance_id)`: the controller says its whole set is in. The ID
  stops a late call meant for an earlier process.
- New setting `[daemon] replay_timeout` in seconds, `0` (off) by default. While it is running and
  `CompleteReplay` has not been called, pathvectord neither dials nor accepts BGP sessions.
- On timeout it starts the sessions anyway, with a log line and a counter. Routes not replayed
  are simply absent.
- The timeout plus the restart's downtime must be less than `graceful_restart_time`, or peers drop
  the routes before the sessions open.

Effect: peers keep the retained routes while there is no session; when it opens, the first update
already holds the replayed routes, so removal and re-learning happen back to back. It works the
same for either kind of peer and **claims nothing about forwarding state**. Cost: nothing is
routed, and no routes are received, until the replay or the timeout; and there is still a brief
removal. Readiness should not wait on it, or a deployment that gates the controller on readiness
deadlocks.

**Not recommended: set the F bit by configuration and hold End-of-RIB until `CompleteReplay`.**
§4.1 permits setting the bit "Unless allowed via configuration", and this would leave no gap with
either kind of peer. But it asserts that forwarding was preserved, which is only defensible for a
speaker that does not forward the traffic, and a controller that never returns leaves stale routes
in place until the timeout or the peer's own timers.

## The sidecar

`dynamic_peers.toml`, beside the config file. It holds dynamic peers (with any TCP MD5 password
in clear text; see [the permission notes](README.md#tcp-md5-authentication-rfc-2385)) and stored
policy changes.

```toml
version = 1

[[peers]]
address = "192.0.2.1"
port = 179
remote_as = 65001

[[policy]]
address = "192.0.2.1"
direction = "export"
action = "reject"
base_ipv4 = "accept"
base_ipv6 = "accept"
```

- **Atomic and flushed writes.** A new file is written and flushed, renamed over the old one,
  and the directory is flushed. After a crash or power loss the file holds the old state or the
  new. A write reported as failed is undone. A leftover `dynamic_peers.tmp` from an interrupted
  write is ignored and replaced.
- **Format versions.** `version = 1` is current. The unversioned format of earlier releases is
  still read and becomes version 1 at the next write.
- **Going back to an earlier release loses stored policy.** Earlier releases ignore the `version`
  key and `[[policy]]`, so they run **without the stored restrictions**, and their next write
  deletes them. Put restrictions you cannot lose into the config file before a rollback.
- **Startup fails** if the file exists but cannot be read, is not TOML, is empty or has no
  `peers` list, has a version newer than the daemon reads, has an unknown key, has an entry that
  is not a valid peer or policy, or has two entries for one thing. The file is left as it was, and
  the error never quotes it. Earlier releases started without the affected peers instead, so a
  file they tolerated can stop this one: fix the entry it names, restore a backup, or move the
  file aside to start with nothing saved.
- **No file** means nothing saved.
- Do not edit it while the daemon runs.

## Back up and restore

The state to keep is the **config file and the sidecar**.

```bash
pathvectord sidecar check /etc/pathvector/config.toml
```

```bash
pathvectord sidecar export /etc/pathvector/config.toml /var/backups/dynamic_peers.toml
```

```bash
pathvectord sidecar restore /etc/pathvector/config.toml /var/backups/dynamic_peers.toml
```

- `check` reports the format, the saved peers and the stored policy changes, or why startup would
  refuse the file. It changes nothing.
- `export` writes a mode-0600 copy in the current format. It refuses to overwrite a file and is
  safe while the daemon runs. The copy holds the passwords.
- `restore` checks the backup, then replaces the sidecar, even a damaged one. **Stop the daemon
  first:** a running one does not load what was restored. Restoring an old backup also restores
  its policy, which may be looser than what is saved now.

The commands read and write files only; there is no RPC for them, because the file holds
passwords. Run them as the daemon's user, or `restore` leaves a sidecar the daemon cannot read.
