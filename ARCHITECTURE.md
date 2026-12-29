# Architecture

A guide to how the ironbgp crates compose at runtime. Intended for contributors
who want to understand how a BGP message travels from a peer's TCP socket into the
RIB, and how a route change travels back out to all established peers.

---

## Crate dependency graph

```
ironbgp-types          (zero external deps — primitive types only)
    ↑
ironbgp-policy         (route evaluation engine)
    ↑
ironbgp-rib            (RIB tables and best-path selection)
    ↑
ironbgp-session        (wire codec, BGP FSM, TCP transport)
    ↑
ironbgpd               (daemon — wires everything together)

ironbgp-credentials    (secret newtypes, no required deps — leaf)
    ↑                ↑            ↑
ironbgp-client  ironbgp-sys  ironbgpd

ironbgp-client         (gRPC client library — only the leaf above)
ironbgp-bmp            (BMP monitoring station — uses ironbgp-session's codec
                           and ironbgp-rib's AdjRibIn; nothing depends on it)
```

**`ironbgp-client` depends on no BGP implementation crate.** Its one internal
dependency is `ironbgp-credentials`, which has no required dependencies and holds
the secret types both ends of the management API must agree on (`Md5Password`).
All other domain types are defined independently in `src/types.rs`. This is intentional: the client is a
trust boundary — it communicates with the daemon over the network and must treat
daemon responses as untrusted input. Keeping it isolated also lets external consumers
depend on the client without pulling in the full BGP implementation.

---

## Inbound route path

How a BGP UPDATE from a remote peer reaches the Loc-RIB, the FIB and the
other peers. Paths are as of this writing; the function names are the ones to
search for.

```
Peer TCP socket (port 179)
  │
  ▼
FramedBgpTransport                     crates/ironbgp-session/src/transport/link.rs
  │  FramedRead<OwnedReadHalf, BgpCodec>
  │  → BgpCodec::decode()              crates/ironbgp-session/src/framing/mod.rs
  │    strips 16-byte marker, validates length and type field
  │  → BgpMessage::decode()            crates/ironbgp-session/src/message/
  │    parses OPEN / UPDATE / KEEPALIVE / NOTIFICATION / ROUTE-REFRESH;
  │    RFC 7606 attribute errors become treat-as-withdraw or attribute
  │    discard here, session resets only where RFC 7606 still requires one
  │
  ▼
Session<T>::run()                      crates/ironbgp-session/src/transport/mod.rs
  │  The per-peer session task. Turns each message into an FsmInput.
  │
  ▼
Fsm::process(FsmInput)                 crates/ironbgp-session/src/fsm/mod.rs
  │  Pure state machine — no I/O.
  │  Returns Vec<FsmOutput>; the session task executes each output (send a
  │  message, start/stop a timer, emit a SessionEvent).
  │  On UPDATE in Established: FsmOutput::RouteUpdate(UpdateMessage)
  │
  ▼
SessionEvent::RouteUpdate(msg)         crates/ironbgp-session/src/transport/outbox.rs
  │  Into the session's event channel (64). When it is full the events are
  │  held in order and the session stops reading the peer (TCP back-pressure);
  │  64 held events reset the session (Cease / Out of Resources).
  │
  ▼
forward_events()                       crates/ironbgpd/src/daemon/event_loop/forward.rs
  │  One task per session, spawned where the session is (daemon/bootstrap.rs
  │  for configured peers, daemon/peer.rs for AddPeer and replacements).
  │  event_tx.send((peer_addr, event))
  │
  ▼
event_rx  ←──────────────────────────── single mpsc channel (256); all peers multiplex in
  │
  ▼
run_event_loop_quiescable()            crates/ironbgpd/src/daemon/event_loop/mod.rs
  │  Takes one event plus what is queued behind it, under the state's write
  │  lock for at most MAX_BATCH_HOLD (10 ms) of further events
  │  (event_loop/batch.rs), then one flush.
  │
  ▼
DaemonState::on_route_update()         crates/ironbgpd/src/daemon/route.rs
  │  Ignored unless the session is Established and not closing.
  │  → apply_update()
  │    ├─ families the session did not negotiate: discarded and counted (ADR-057)
  │    ├─ End-of-RIB (RFC 4724 §2): sweep this peer's stale routes, return
  │    ├─ route-reflection loop check (RFC 4456 §8, iBGP only)
  │    ├─ Graceful Restart: re-announced prefixes are no longer stale
  │    │
  │    ├─ process_update()             crates/ironbgpd/src/daemon/route.rs
  │    │    IPv4 and IPv6 unicast, traditional fields and MP_REACH/MP_UNREACH
  │    │    ├─ each withdrawal: withdraw_route()       daemon/import.rs
  │    │    │    AdjRibIn::withdraw, LocRib::withdraw  crates/ironbgp-rib/src/
  │    │    └─ each announcement:
  │    │         IngressGate (AS loop, own NEXT_HOP)    daemon/ingress.rs
  │    │         import_announcement()                 daemon/import.rs
  │    │           AdjRibIn::insert(raw)   pre-policy, for soft reconfiguration
  │    │           ImportPipeline::classify(): BLACKHOLE agreement (RFC 7999)
  │    │             or the peer's import policy (Policy::evaluate,
  │    │             crates/ironbgp-policy/src/term.rs; RFC 8212 default for
  │    │             eBGP; RPKI origin validation is part of it)
  │    │           ImportDecision::apply() → LocRib::insert / withdraw
  │    │             → best_path::select_best_among()   crates/ironbgp-rib/src/best_path.rs
  │    │
  │    ├─ max-prefix check (RFC 4486 §4): over the limit → Cease and every
  │    │    route of the connection deleted (delete_over_limit_connection)
  │    ├─ program_fib_v4 / _v6: best-path changes and RFC 7999 null routes
  │    └─ propagate_to_all_peers(_v6): each changed prefix toward every
  │         established peer (see Outbound route path)
  │
  ▼
A NOTIFICATION, if one is returned, is sent to the session, which closes.
```

`select_best_among` applies the decision process in this order (the table
and the clause behind each step are in `best_path.rs`): `NEXT_HOP`
resolvable (RFC 4271 §9.1.2); highest `LOCAL_PREF`; shortest AS path; lowest
`ORIGIN`; lowest `MED` among routes from the same neighbouring AS; locally
originated, then eBGP, then iBGP and confederation peers; lowest IGP cost to
the next hop; lowest BGP Identifier or
`ORIGINATOR_ID`; shortest `CLUSTER_LIST`; lowest peer address. A route kept
stale for Graceful Restart competes on its attributes like any other.

---

## Outbound route path

How a best-path change reaches a peer's TCP socket:

```
LocRib::insert / withdraw              (best path may have changed)
  │
  ▼
DaemonState::on_route_update (cont.)
  │  for each affected NLRI, for each established peer:
  │
  ▼
propagate_prefix(nlri, loc_rib, adj_rib_out, export_policy, ...)
  │
  ├─ LocRib::best(nlri) → Some(route)
  │    prepare_outbound(route, peer_type, local_as, local_bgp_id)
  │      eBGP only: prepend local AS to AS_PATH
  │                 rewrite NEXT_HOP to local BGP identifier
  │                 strip LOCAL_PREF
  │
  ├─ export_policy.evaluate(&mut outbound_route) → Decision
  │
  ├─ if Accept:
  │    AdjRibOut::insert(route) → InsertOutcome  crates/ironbgp-rib/src/adj_rib_out.rs
  │      iBGP split-horizon enforced here:
  │        routes learned from iBGP not re-advertised to iBGP peers
  │      confederation segment stripping for eBGP peers applied here
  │    if route changed vs. previously advertised:
  │      update_tx.try_send(route_to_update(route))
  │
  └─ if Reject or no best:
       AdjRibOut::withdraw(nlri)
       if previously advertised:
         update_tx.try_send(withdraw_msg(nlri))

update_tx: mpsc::Sender<UpdateMessage>  ──────────────────────────────────────┐
                                                                               │
  ┌────────────────────────────────────────────────────────────────────────────┘
  ▼
Session::wait_for_input()              crates/ironbgp-session/src/transport/mod.rs
  │  the one place the session task waits; overdue timers alternate with input
  │  takes UPDATEs only while the writer is idle, one bounded batch at a time
  │
  ▼
Outbound::queue() / flush_some()       crates/ironbgp-session/src/transport/link.rs
  │  BgpCodec::encode() into a buffer (transport/sink.rs); written to the
  │  socket concurrently with everything else the loop waits for, which hears
  │  of each message as its last byte goes out
  │
  ▼
Peer TCP socket
```

---

## Session lifecycle events

Four `SessionEvent` variants drive all daemon state changes:

| Event | Trigger | DaemonState method |
|---|---|---|
| `Established(SessionInfo)` | FSM reaches Established after KEEPALIVE exchange | `on_established` — records peer type, resets `AdjRibOut`, performs full-table dump to new peer |
| `Terminated` | TCP close, NOTIFICATION received, hold timer expired | `on_terminated` — clears `AdjRibIn`, withdraws peer's routes from `LocRib`, propagates best-path changes to other established peers |
| `RouteUpdate(UpdateMessage)` | UPDATE received in Established state | `on_route_update` — `apply_update` → `process_update`; programs the FIB and propagates the prefixes whose best path changed to all peers |
| `Retired` | The session acted on `SessionCommand::Retire`; its last event. The forwarding task adds it for a session task that died | `handle_session_retired` — completes a `RemovePeer`; the address stays taken until then |

`RemovePeer` stops the session and then retires it. Retiring ends the session task, which closes
the event stream and so ends the daemon's forwarding task.

The tasks that serve every peer (the command processor, the event loop, the BGP listeners) never
wait for one session to take a command (`daemon/session_queue.rs`). A command that finds the
session's queue full waits in a task of its own, in its place in line; an inbound connection that
does is closed. A session that takes no commands therefore holds up nobody else, but a removal of
its peer does not complete until it ends.

---

## Management plane

The gRPC server and the BGP event loop share state via `Arc<RwLock<DaemonState>>`:

```
gRPC request (HTTP/2 + protobuf)
  │
  ▼
tonic server                           crates/ironbgpd/src/grpc.rs
  │  TLS handshake (mutual TLS when configured), then the access gate:
  │  read or write by client certificate  crates/ironbgpd/src/management/
  │
  │  PeerService  — list_peers(), get_peer()
  │  RibService   — get_best_route(), list_routes(), list_candidates()
  │
  │  Arc<RwLock<DaemonState>>::read().await
  │    tokio RwLock, fair: a read waits for a write hold in progress or
  │    queued, and a write waits for the reads ahead of it (see below)
  │
  ▼
Query DaemonState fields directly:
  peer_types, established_at, hold_times,    → PeerState proto
  peer_remote_as, adj_ribs_in (prefix counts)
  loc_rib.best(prefix)                       → Route proto
  Loc-RIB, 2,048 prefixes per read hold      → ListRoutes proto (ADR-033)
  loc_rib.candidates(prefix)                 → ListCandidates proto
  │
  ▼
Type conversion (domain → proto)       crates/ironbgpd/src/grpc.rs
  │
  ▼
gRPC response
```

Reads and writes do contend. `tokio::sync::RwLock` is fair: a read queues behind
a write that holds or awaits the lock, and a write waits until the reads ahead
of it release. What keeps both waits short is that every hold is bounded:

- the event loop coalesces session events into one write hold of at most 10 ms
  (`MAX_BATCH_HOLD`), though a single event that touches the whole table, such
  as tearing down a peer that sent a full table, is still one hold (#666);
- a whole-table send walks the table, at most 4,096 prefixes or 2 ms per hold
  (ADR-022);
- an `OriginateRoutes` or `WithdrawOriginatedRoutes` batch is checked whole,
  then applied in request order with the same limits per hold, so a single
  change waits for one hold of it, not the batch; a batch is not atomic to
  readers (ADR-064);
- whole-table listings (`ListRoutes`, `WatchRoutes`'s initial snapshot,
  `ListOriginatedRoutes`) read 2,048 entries per read hold, release the lock
  between chunks and build their response outside it, so a listing is not an
  atomic view (ADR-033);
- no handler keeps a clone of the RIB snapshot across a listing, so a write
  never has to copy the table under the lock.

A listing grows and sends its response outside the lock, so a slow client
reading a long stream does not hold it. The daemon's
`ironbgpd_state_lock_hold_seconds` and `ironbgpd_state_lock_wait_seconds`
histograms measure both sides per lock kind.

---

## Configuration validation

`crates/ironbgpd/src/validation/` holds every rule about what an operator may configure:
`Config::validate()` and `validate_peer()` are pure functions of the configuration, and
the filesystem checks run against a `Host` port (`OsHost` only inspects metadata).
`crates/ironbgpd/src/preflight.rs` is the one place that reads the config file and the
sidecar, merges them, runs the rules and decides. `ironbgpd <config>` calls it before
binding, spawning or writing anything, `ironbgpd check <config>` calls it and stops,
and `AddPeer` calls `validate_peer` with the daemon's context, so the three cannot drift.
See `crates/ironbgpd/README.md`, "Checking a configuration", and ADR-015.

---

## Supervision and health

`crates/ironbgpd/src/supervision/` classifies failures and watches the long-lived tasks,
except the per-session event forwarders, which have no code path that can panic (ADR-032).

### Failure classes

| Class | Result |
|---|---|
| **Startup failure**: configuration that does not parse; a sidecar of saved state that is corrupt or incompatible; the management server or health listener cannot bind; no BGP listener can bind; `fib_required` and the route writer cannot be opened | exit 1, never ready |
| **Task termination** while running, by panic, return or cancellation | required task: exit 1. Optional task: degraded |
| **Backend failure**: the task is alive, but netlink or the RPKI cache is failing | never exits. Required: not ready until it recovers. Optional: degraded |

Each session task retries its own protocol failures. The only task the daemon
replaces is a peer's session task that has died (ADR-032); every other lost task
is handled as the table below says.

### What is required

| Subsystem | Required when | Otherwise |
|---|---|---|
| Event loop, command processor, management server, health listener (if configured) | always | |
| BGP listeners | at least one | one of the two down is degraded. One that is only without a socket is retried, also when it is the last: not ready, not an exit |
| Kernel FIB | `[daemon] fib_required = true` | degraded |
| RPKI | `[daemon.rpki] reject_invalid = true` | without rejection: degraded; not configured: no requirement |
| Metrics exporter, peer session tasks | never | degraded |

### Task termination

| Lost | Result | Code |
|---|---|---|
| Event loop | exit | `event_loop_stopped` |
| Command processor (`AddPeer` / `RemovePeer`) | exit | `command_processor_stopped` |
| Management gRPC server | exit | `management_api_stopped` |
| A management handler, by panic (the state it was changing may be half-changed; ADR-087) | exit | `management_handler_panicked` |
| Health listener | exit | `health_listener_stopped` |
| FIB writer, in either FIB mode: installed routes could no longer be withdrawn | exit | `fib_writer_stopped` |
| One BGP listener | degraded | `bgp_listener_ipv4_down`, `bgp_listener_ipv6_down` |
| The last BGP listener | exit | `bgp_listeners_stopped` |
| Kernel route tracking | required: exit. Optional: degraded | `kernel_fib_tracking_stopped` / `kernel_fib_tracking_unavailable` |
| RPKI client, RPKI import re-evaluation | required: exit. Optional: degraded | `rpki_client_stopped`, `rpki_reevaluation_stopped` |
| Metrics exporter | degraded | `metrics_exporter_down` |
| A BMP station's task | degraded | `bmp_station_task_dead` |
| A configured peer's session task | torn down as a lost connection and replaced after a backoff; degraded until the replacement is Established or the peer is removed (ADR-032) | `peer_session_task_dead` |

Startup failures are coded `management_server_bind_failed`,
`health_listener_bind_failed`, `no_bgp_listener`, `fib_writer_unavailable` and
`fib_journal_unusable`.

### Conditions that do not end the process

| Condition | Code | Not ready when |
|---|---|---|
| Kernel route snapshot resynchronizing, or (required only) not yet loaded. If the table could not be read at startup, no next hop but an IPv6 link-local one resolves, so other routes are not selected or advertised (RFC 4271 §9.1.2) | `kernel_fib_tracking_unavailable` | FIB required |
| Prefixes whose latest kernel write failed | `kernel_fib_routes_not_applied` | FIB required |
| FIB optional and the route writer could not be opened. The kernel table is read all the same, so next hops resolve; learned routes are selected and advertised, not installed | `kernel_fib_unavailable` | never |
| Kernel route changes cannot be recorded, so none are made | `kernel_fib_journal_unwritable` | routes are installed (`fib_install`) |
| A BGP listener could not be bound again after a TCP MD5 key change; retried every 100 ms (#312) | `bgp_listener_ipv4_down`, `bgp_listener_ipv6_down` | no other BGP listener accepts |
| RPKI holds no usable data: not synchronized, expired (RFC 8210 §6) or flushed (§5.1) | `rpki_data_unavailable` | RPKI required |
| RPKI cache disconnected | `rpki_cache_disconnected` | never; usable data is retained |
| `forwarding_state_after_restart` is on but its record's directory cannot be written, so every restart clears the F bit (ADR-027); found at startup | `planned_restart_record_unwritable` | never |
| A planned-restart record exists and could not be removed: this start cleared the F bit, and the record was tainted, if possible, so that a later start does not believe it; the detail says "NOT tainted" when it was not (ADR-027). Set for the life of the process; the detail names the path, the error and the taint | `planned_restart_record_stuck` | never |
| The planned-restart record path is a symlink, a directory or another non-file: not a record, left untouched, and this start cleared the F bit (ADR-027) | `planned_restart_record_not_a_file` | never |
| A planned-restart record was removed, but its directory could not be flushed, so it could reappear after a power loss: this start cleared the F bit (ADR-027) | `planned_restart_record_not_durable` | never |
| A family has originated at least `originated_routes_warn_percent` (default 90) of `max_originated_routes_v4`/`_v6`: an origination past the limit is refused, routes already originated stay (ADR-093) | `originated_routes_near_limit` | never |
| A configured peer has had no session for `peer_down_after` (default 60 s), or three of its sessions have ended within 15 minutes (ADR-124). The detail names the peers | `peer_down`, `peer_flapping` | never |
| A peer whose session is up has acknowledged nothing it was sent for 10 s (ADR-125; Linux) | `peer_not_taking_updates` | never |
| A single or urgent change has waited 5 s to be handed to a peer's session (ADR-126) | `peer_urgent_changes_waiting` | never |
| The replay timeout started the BGP sessions and `CompleteReplay` has not come since: End-of-RIB is withheld until it does (ADR-062). The detail says for how long | `replay_incomplete` | never: readiness does not wait for the controller |

The route journal is recovered by the FIB writer itself: it rewrites it on a backoff and
then applies what waited (`crates/ironbgpd/README.md`, "The route journal").

A refused kernel write is retried only when the resolving table changes (a blocked one also
on a timer), so `kernel_fib_routes_not_applied` clears only when
a later write for the same prefix succeeds. A route the kernel keeps refusing therefore
keeps a deployment that requires the FIB not ready (`PRODUCTION_READINESS.md` PR-10).

### States

- **Live**: nothing fatal has happened. `/livez` answers 200.
- **Ready**: live, startup complete, the event loop has made progress in the last 10
  seconds, and no requirement is unmet. `/readyz` answers 200.
- **Degraded**: ready, with something optional impaired.

Ready does **not** mean that any peer is Established (none need be), or that a
management client has replayed the routes it originates, which are not persisted.

The event loop beats once per iteration, and once a second while idle after taking the
state read lock, so a loop stuck in a handler or behind a held lock goes quiet
(`event_loop_unresponsive`). A stall makes the daemon not ready but leaves it live:
restarting a daemon that is only busy would drop every session.

The endpoints are served on their own listener (`[daemon] health_port`, off unless set,
bound to `health_address`, loopback by default), take no lock on the routing state and
need no management API credentials. Both return the same JSON, which keeps unmet
requirements (`not_ready`) apart from optional impairments (`degraded`):

```json
{"status":"not_ready","live":true,"ready":false,"failed":[],
 "not_ready":[{"reason":"rpki_data_unavailable","detail":"no validation data: Connection refused (os error 111)"}],
 "degraded":[{"reason":"rpki_cache_disconnected","detail":"Connection refused (os error 111)"}]}
```

`status` is `ok`, `degraded`, `not_ready` or `failed`. `reason` values are stable;
`detail` is for people.

### What a daemon that lost a required task still does

The exit status is 1 and the last line of the log is the failure, whatever happens here
(`Task::last_acts`, `daemon/last_acts.rs`, ADR-120):

| Lost | Before the exit |
|---|---|
| Management gRPC server, health listener, last BGP listener, RPKI client, kernel route tracking | the shutdown sequence below, as for a restart, within 2 s (or `shutdown_deadline` if that is shorter) |
| Event loop, command processor, a management handler, RPKI re-evaluation | nothing: the lost task may have left routes or peers half-changed |
| FIB writer | nothing: only it can finish the kernel routes |

The sequence is `Ending::TaskLost`: sessions stop for a restart in either `shutdown_mode`, so
a Graceful Restart peer goes on holding our routes, and the kernel routes stay until the
next start removes them. The supervisor goes on watching, and the loss of a task from the
other rows ends the sequence. A panic in it is caught, and a thread outside the runtime
ends the process if the runtime is blocked. Where nothing is done the peers just see the
connection close. Run the daemon under something that restarts it on failure.

---

## Shutdown

`crates/ironbgpd/src/shutdown/` is the coordinator and `daemon/shutdown.rs` its adapters.
SIGINT and SIGTERM (`signals`) reach `daemon::bootstrap::run_until`, which stops
supervising (every task from here ends on purpose) and runs `coordinator::shut_down`
over three ports, each with its own part of the deadline (`policy::ShutdownDeadline`). The
loss of some required tasks runs the same sequence, as described
[above](#what-a-daemon-that-lost-a-required-task-still-does):

| Step | Port | What the daemon does |
|---|---|---|
| refuse changes | `Management` | the `Lifecycle` flag, read by the management `AccessGate`, turns every write RPC into `UNAVAILABLE`; health reports `shutting_down` |
| close sessions | `Sessions` | the command processor and the event loop hand over their channels (`Quiesce`), then each session is sent `[HardStop or Notification, Retire]` (`policy::closing_commands`) and the daemon waits for each `SessionEvent::Retired`, which a session sends once the closing connection has written the NOTIFICATION or given up, and which says which (`NotificationDelivery`); one not written counts against a clean exit. Everything else the sessions say is discarded |
| kernel | `Kernel` | `FibManager::finish` has the writer task, which owns all kernel writes, withdraw everything it holds (`withdraw` mode: pending changes dropped, journal emptied) or apply what is pending and leave it (`retain`) |
| confirm, beside the kernel step | `Sessions` | before anything is closed, every close drain (`CloseDrains`) is held until 250 ms before the deadline (`hold_drains`); after the sessions step, `confirm` waits for each peer to end its side of the connection, the only sign that it read the NOTIFICATION. Those that did not are `Closed::unconfirmed`, and a `withdraw` stop with any exits 3 (ADR-075) |

The order matters: sessions first, so a peer is told before it stops receiving; the kernel
last, so routes forward until the peers know. The sequence is plain data and ports, so it
is tested with paused time (`coordinator.rs`) and, with the real daemon over mock sessions
and a recording kernel, in `daemon/supervision_tests.rs`. A second request while it runs
abandons it (exit 1). Startup uses the same signals: `boot` checks for a pending request
after the listeners are bound and before `replay::start_initial` starts the first session.

The policy, exit codes and what is not covered are in `crates/ironbgpd/README.md`,
"Stopping ironbgpd".

---

## The `BgpTransport` trait seam

`Session<T: BgpTransport>` is generic over its I/O layer, which splits into the
two directions the session drives independently:

```
BgpTransport::into_split() → (BgpReader, BgpWriter)
  BgpReader   recv()            cancel safe
  BgpWriter   queue()           never waits
              flush()           cancel safe; resolves as soon as at least one
                                more message is written, with how many

  ├─ FramedBgpTransport   production: FramedRead + MessageSink over TcpStream
  └─ mock transports      tests: in-memory channels, with writes that can block
```

`transport::spawn()` is non-generic and always produces `Session<FramedBgpTransport>`.
`transport::spawn_with<T: BgpTransport>()` injects a pre-built transport, bypassing
real TCP. The first `InitiateTcpConnect` output from the FSM activates the
injected transport and queues `TcpConnected` — the FSM never knows it isn't talking
to a real socket.

This seam is what lets the write-path, backpressure and timer tests run with paused
tokio time and no ports (`tests/deadline_supervision.rs`, `tests/send_hold_timer.rs`).

Around the I/O sit two modules with no I/O of their own: `transport/schedule.rs`
(which timer to service, and the budgets) and `transport/outbox.rs` (ordered,
non-blocking event delivery). `transport/sink.rs` keeps the message boundaries of
the write buffer over any `AsyncWrite`.

---

## `DaemonState` owns no I/O

`DaemonState` holds all BGP routing state — `LocRib`, per-peer `AdjRibIn` / `AdjRibOut`,
import/export policies, session metadata — but it does no I/O itself. Outbound messages
are queued onto per-peer `mpsc::Sender<UpdateMessage>` channels; the session tasks drain
them. This means every method on `DaemonState` is a plain synchronous function and is
fully unit-testable without spawning tasks or binding sockets:

```rust
// From the test suite — no async, no network:
let (mut state, mut receivers) = make_state(65001, &[(peer_a, 65002), (peer_b, 65003)]);
state.on_established(peer_a, PeerType::External, 65002, 90);
state.on_route_update(peer_a, update_message);
let msg = receivers.get_mut(&peer_b).unwrap().try_recv().unwrap();
assert_eq!(msg.announced, vec![nlri("10.0.0.0/8")]);
```

---

## Key design invariants

- **The FSM is pure.** `Fsm::on_input` takes an input and returns outputs; it never
  reads from or writes to a socket. All side effects (TCP connect, message send, timer
  start/stop) are encoded as `FsmOutput` variants and executed by the transport layer.

- **`ironbgp-types` has no external dependencies.** It is the shared vocabulary for
  the entire workspace. Nothing in the codec, RIB, or policy engine depends on anything
  that isn't in this crate or the standard library.

- **iBGP split-horizon lives in `AdjRibOut`.** The invariant that routes learned from
  an iBGP peer are not re-advertised to other iBGP peers is enforced at insertion time
  in `AdjRibOut::insert`, not scattered across the propagation logic.

- **`propagate_prefix` is idempotent.** It reads the current best from `LocRib`,
  applies export policy, and sends an UPDATE or WITHDRAW only when the advertised state
  actually changes (by comparing against what is in `AdjRibOut`). It is safe to call
  for any NLRI at any time without producing spurious wire messages.

- **`unsafe` lives in `ironbgp-sys` alone.** Every other crate root, and every
  binary, fuzz target and build script, starts with `#![forbid(unsafe_code)]`,
  in addition to `unsafe_code = "forbid"` in the manifests, so a manifest edit
  cannot let `unsafe` in. `ironbgp-sys` denies `unsafe_op_in_unsafe_fn` and
  `clippy::undocumented_unsafe_blocks`, and asserts at compile time every size
  it passes to the kernel (ADR-085).
