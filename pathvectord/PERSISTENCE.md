# What survives a pathvectord restart

The config file is the source of truth at startup. Of the changes made over the management API,
only the set of **dynamic peers** is saved. Everything else is lost when the process ends,
however it ends.

- [Persistence matrix](#persistence-matrix)
- [Why it is this way](#why-it-is-this-way)
- [Replaying state from a controller](#replaying-state-from-a-controller)
- [Graceful Restart does not cover originated routes](#graceful-restart-does-not-cover-originated-routes)
- [The dynamic-peer sidecar](#the-dynamic-peer-sidecar)
- [Back up and restore](#back-up-and-restore)

## Persistence matrix

Every mutating RPC, what its response reports in `persistence`, and what the next start does.
Each row is checked against the real binary, killed with SIGKILL and started again, in
[`tests/restart.rs`](tests/restart.rs).

| RPC | Reports | After a restart | Test |
|---|---|---|---|
| `AddPeer`, address not in the config file | `DURABLE` | the peer is back, with the settings `AddPeer` gave | `dynamic_peer_changes_survive_a_restart` |
| `AddPeer`, address in the config file | `EPHEMERAL` | the config file's settings apply | same |
| `RemovePeer`, dynamic peer | `DURABLE` | stays removed | same |
| `RemovePeer`, peer in the config file | `EPHEMERAL` | **the peer returns** | same |
| `SoftReset` | `NONE` | nothing to keep | `policy_defaults_revert_to_the_config_file` |
| `SetImportDefault` | `EPHEMERAL` | the config file's value, or `AddPeer`'s for a dynamic peer | same |
| `SetExportDefault` | `EPHEMERAL` | the same | same |
| `OriginateRoute` | `EPHEMERAL` | **not originated** | `originated_routes_are_lost_and_the_instance_id_changes` |
| `OriginateRoutes` | `EPHEMERAL` | **not originated** | same |
| `WithdrawOriginatedRoute` | `EPHEMERAL` | nothing is originated either way | same |
| `WithdrawOriginatedRoutes` | `EPHEMERAL` | nothing is originated either way | same |

Not an RPC, but runtime state an operator may rely on: a peer held down by a
maximum-prefix limit is **not** held after a restart
(`a_max_prefix_latch_is_cleared_by_a_restart`). Received routes, counters and sessions are
rebuilt from the peers.

`persistence` names the class of the change. It is **not** a confirmation that anything was
written: `AddPeer` and `RemovePeer` answer before the daemon has applied them
([#182](https://github.com/dbrucknr/pathvector/issues/182)). If the sidecar then cannot be
written, the change is in effect but will be undone by a restart. The only signs are an
`ERROR` log line naming the peer and the counter `pathvectord_sidecar_write_failures_total`.
Alert on that counter. `pathvectord sidecar check <config.toml>` lists what is saved.

## Why it is this way

- **Originated routes are not saved.** A saved route would be advertised again at startup even if
  whoever asked for it has since stopped wanting it, and a stale originated route can do harm
  (a blackhole for traffic that should now flow, for example). The cost is that after a restart
  nothing is originated until a controller sends it again.
- **Policy defaults are not saved**, so the config file shows the policy a fresh daemon runs.
  The cost: a runtime change to export policy is undone by a restart. If the config file is the
  more permissive of the two, put the stricter setting in the config file.
- **Dynamic peers are saved**, because a session that silently disappears at restart is hard to
  notice.
- **The config file wins** over a saved peer with the same address. Such an entry stays in the
  sidecar, is logged at startup, and takes effect again if the peer is later deleted from the
  config file.
- **A sidecar that cannot be used stops the start.** Running without peers an operator added
  would silently change routing. The cost is availability: a damaged file needs an operator.

## Replaying state from a controller

For a controller that reconciles a desired set of originated routes.

`ListOriginatedRoutesResponse.daemon_instance_id` identifies the daemon process. It is constant
while the process lives and different after every restart. Compare it for equality only.
`pathvector-client` returns it from `originated_routes()`.

One reconcile pass:

1. Call `ListOriginatedRoutes` and note the instance ID. If the call fails, try again later.
2. If the ID differs from the one recorded at the last completed pass, the daemon has nothing:
   send the **whole** desired set with `OriginateRoutes`, split into several calls if it would
   exceed the 4 MiB gRPC message limit. Otherwise send only the differences, withdrawals
   included. Replay any runtime policy defaults first, so that routes are not advertised under
   the config file's policy.
3. After the last response, call `ListOriginatedRoutes` again.
4. Record the pass as complete only if every call succeeded **and** the ID is the one from
   step 1. Otherwise start again at step 1.

Then keep calling step 1 on a timer: a restart after a completed pass is found only that way.

**A restart in the middle of a pass.** Routes sent to the old process are gone, routes sent to
the new one are kept, and some calls may have failed. Step 4 catches every case: a process lives
for one unbroken stretch, so if the same ID is read before and after, one process handled every
call in between. A request that a client library retries into the new process does no harm,
because originate and withdraw are idempotent.

Things the procedure does not give you:

- **Proof that peers have the routes.** A successful RPC and `ListOriginatedRoutes` show what
  the daemon holds, not what any peer was sent. Check at the peers.
- **A complete listing.** `ListOriginatedRoutes` does not include IPv6 originated routes
  ([#120](https://github.com/dbrucknr/pathvector/issues/120)). Track the IPv6 routes you asked
  for yourself, and withdraw the ones you no longer want: they cannot be discovered from the
  daemon.
- **Confirmation of dynamic peers.** After a restart, check `ListPeers` for the peers you added,
  since a failed sidecar write is not reported to the caller (see above).

## Graceful Restart does not cover originated routes

With `graceful_restart_time > 0`, a peer keeps your routes while the daemon is down, for at most
that long. It does **not** keep them until the controller has replayed:

1. The new process's first OPEN to each peer has the Forwarding State (F) bit clear, because
   startup removes the kernel routes of the previous run.
2. [RFC 4724 §4.2](https://www.rfc-editor.org/rfc/rfc4724#section-4.2) then has the peer remove
   every route it retained **as soon as the session is re-established**.
3. pathvectord sends its initial update, which holds no originated routes yet, and End-of-RIB
   (§4: required even when there is nothing to send).
4. The controller replays, and the peers learn the routes again.

So there is a gap from session re-establishment until the replay reaches each peer.
`originated_routes_are_lost_and_the_instance_id_changes` shows the cleared F bits and the empty
update ending in End-of-RIB on the wire. The removal in step 2 is what the RFC requires of a
peer; it has not been measured here against other implementations.

**Holding End-of-RIB alone would not help:** the routes are gone at step 2, before End-of-RIB
matters. `selection_deferral_time` does not help either: it delays the initial update, not the
F bit, and ends as soon as the peers' own End-of-RIB markers arrive, so it is not a way to wait
for a controller.

Closing the gap needs a product decision. **None of these is implemented.**

| Option | Effect | Cost and risk |
|---|---|---|
| Leave it, and replay quickly | gap = session re-establishment to replay | none; the gap is real |
| Do not open or accept BGP sessions until a controller says it has replayed, with a timeout | peers keep retained routes while there is no session; when it comes up the first update already holds the routes, so removal and re-learning are back to back | needs a new RPC and a timeout shorter than the restart time less the downtime; delays all routing, including received routes; brief churn remains |
| Set the F bit by configuration (§4.1 permits it: "Unless allowed via configuration") **and** hold End-of-RIB until the controller has replayed, with a timeout | peers keep the retained routes and replace them as they are replayed; no gap | asserts that forwarding was preserved, which is only safe for a speaker that does not forward the traffic; stale routes live until End-of-RIB or the peer's own timers |

## The dynamic-peer sidecar

`dynamic_peers.toml`, beside the config file. It holds TCP MD5 passwords in clear text; see
[the permission notes](README.md#tcp-md5-authentication-rfc-2385).

```toml
version = 1

[[peers]]
address = "192.0.2.1"
port = 179
remote_as = 65001
```

- **Atomic and flushed writes.** A new file is written and flushed, renamed over the old one,
  and the directory is flushed. After a crash or power loss the file holds the old peers or the
  new ones. A leftover `dynamic_peers.tmp` from an interrupted write is ignored and replaced.
- **Format versions.** `version = 1` is current. The unversioned format of earlier releases is
  still read and becomes version 1 at the next write. Earlier releases ignore the `version` key,
  so going back to one still finds the peers; it drops any setting it does not know the next
  time it writes.
- **Startup fails** if the file exists but cannot be read, is not TOML, is empty or has no
  `peers` list, has a version newer than the daemon reads, has an unknown key, has an entry that
  is not a valid peer, or has two entries for one address. The file is left as it was, and the
  error never quotes it. Earlier releases started without the affected peers instead, so a file
  they tolerated can stop this one: fix the entry it names, restore a backup, or move the file
  aside to start with no dynamic peers.
- **No file** means no dynamic peers.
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

- `check` reports the format and the saved peers, or why startup would refuse the file. It
  changes nothing.
- `export` writes a mode-0600 copy in the current format. It refuses to overwrite a file and is
  safe while the daemon runs. The copy holds the passwords.
- `restore` checks the backup, then replaces the sidecar, even a damaged one. **Stop the daemon
  first:** a running one does not load the restored peers.

The commands read and write files only; there is no RPC for them, because the file holds
passwords. Run them as the daemon's user, or `restore` leaves a sidecar the daemon cannot read.
