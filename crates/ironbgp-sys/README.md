# ironbgp-sys

Linux kernel integration for the ironbgp BGP stack: kernel FIB (routing table) access
via rtnetlink, and TCP MD5SIG socket option for RFC 2385 BGP session authentication.

This is the **only crate in the workspace that contains `unsafe` code**. All other crates
inherit `unsafe_code = "forbid"` from the workspace `Cargo.toml`. `ironbgp-sys`
overrides this to `"allow"` and is the designated home for all syscall-level code.

---

## What does this crate do?

### Kernel FIB (Forwarding Information Base)

BGP does not just exchange routing information — it is supposed to install the best routes
into the kernel's routing table so the OS can actually forward packets. On Linux, this is
done via the **rtnetlink** interface.

`ironbgp-sys` provides:

- **`KernelFib`** — watches for kernel route events and reads the current routing table
- **`FibWriter`** — installs (`RTPROT_BGP`), changes and removes its own routes via rtnetlink

Every `FibWrite` method sets the state of the writer's own route for one prefix: after it
succeeds the kernel holds the writer's unicast route, its null route or neither, whatever the
writer held before. `withdraw_v4` and `withdraw_blackhole_v4` do the same thing. Routes the
writer did not add are never replaced or deleted (below). A caller that keeps only the latest
operation per prefix therefore ends in the same state as one that makes them all (issue #266).

Routes installed by `ironbgpd` use the `RTPROT_BGP` protocol identifier so they can
be distinguished from kernel-native (`KERNEL`), static (`STATIC`), or IGP routes (`OSPF`,
`ISIS`, etc.).

### TCP MD5SIG (RFC 2385)

BGP speakers can authenticate sessions by adding an MD5 signature to every TCP
segment. This requires the `setsockopt(TCP_MD5SIG)` syscall on the listening and
connecting sockets. `ironbgp-sys` provides `install_tcp_md5_key` and
`remove_tcp_md5_key`, which wrap this call and report exactly what happened.

---

## Platform scope

This crate is **Linux-only in production**. On non-Linux platforms:

- `FibWriter::new` returns `ErrorKind::Unsupported`, so nothing can be reported as
  installed; `KernelFib::spawn` reads nothing and returns
- `install_tcp_md5_key` / `remove_tcp_md5_key` return
  `Err(TcpMd5Error::Unsupported(TcpMd5Unsupported::Platform))`: no key is installed,
  and the crate says so instead of returning success
- All tests still compile and pass

This design lets `ironbgpd` compile and run on macOS for development without needing
a Linux kernel.

The FIB and TCP MD5 paths are gated with `#[cfg(target_os = "linux")]`. What a peer
with `md5_password` does on a host that cannot enforce it is decided by the caller, not
this crate: ironbgpd refuses to connect unless `[daemon] tcp_md5_enforcement =
"best-effort"` is set (see `crates/ironbgpd/README.md`).

---

## TCP MD5 (`install_tcp_md5_key` / `remove_tcp_md5_key`)

```rust,ignore
use std::os::fd::AsFd;
use ironbgp_sys::{TcpMd5Key, install_tcp_md5_key, remove_tcp_md5_key};

let key: TcpMd5Key = "shared-bgp-secret".parse()?;   // 1–80 bytes, Debug-redacted
install_tcp_md5_key(socket.as_fd(), peer_ip, &key)?; // before connect() / before SYNs arrive
remove_tcp_md5_key(socket.as_fd(), peer_ip)?;        // explicit, separately named delete
```

A configured password, `ironbgp_credentials::Md5Password`, converts with
`TcpMd5Key::from(&password)`. The conversion cannot fail: both accept 1 to 80
bytes, which a compile-time assertion keeps true.

`TcpMd5Port` is the port (trait) over these two calls and `KernelTcpMd5` is the real
adapter, so callers can test their policy with a fake.

### Outcomes

| Input / kernel answer | Result | Source |
|---|---|---|
| Empty key | `TcpMd5Key` construction fails (`TcpMd5KeyError::Empty`) | Linux `tcp_v4_parse_md5_keys`: zero `tcpm_keylen` → `tcp_md5_do_del` (delete) |
| Key over 80 bytes | `TcpMd5KeyError::TooLong` | `TCP_MD5SIG_MAXKEYLEN 80`; kernel returns `EINVAL` |
| Non-Linux build | `Err(Unsupported(Platform))` | no adapter |
| Peer of another family than the socket | `Err(Os(e))`, `EINVAL` | `tcp_v4_parse_md5_keys`, `tcp_v6_parse_md5_keys` |
| `ENOPROTOOPT` / `EOPNOTSUPP` | `Err(Unsupported(Kernel { errno }))` | `do_tcp_setsockopt`: `TCP_MD5SIG` only handled under `CONFIG_TCP_MD5SIG`, else `-ENOPROTOOPT` |
| `remove` with no key installed | `Err(Os(e))`, `e.kind() == NotFound` | `tcp_md5_do_del` returns `-ENOENT` |
| Other OS error | `Err(Os(e))` | |
| Success | `Ok(())`: the kernel now signs and verifies every segment for that peer | RFC 2385 §2.0 |

`Ok(())` never means "not enforced". RFC 5925 §8: an endpoint configured to require
TCP MD5 must add it "to all outgoing segments and validate[] [it] on all incoming
segments".

Docker Desktop's `LinuxKit` kernel is built with `# CONFIG_TCP_MD5SIG is not set`, so
there every install reports `Unsupported(Kernel { errno: ENOPROTOOPT })`.

### IPv6 peers

The kernel takes the same option with a `sockaddr_in6`, on an IPv6 socket. A key is for an
address, without a scope:

- For a **link-local** peer it applies on every link. `tcp_v6_parse_md5_keys` ignores
  `sin6_scope_id`, and `TCP_MD5SIG_EXT` ties a key only to a VRF. Another host with that
  address on another link needs the key too.
- For an **IPv4-mapped** peer the kernel stores it under the IPv4 address and checks the
  IPv4 segments of that socket. An IPv4 listener needs its own key.

### The struct

`struct tcp_md5sig` comes from `linux-raw-sys`, generated from the UAPI headers, since `libc`
does not have it on every target. Compile-time assertions hold its size and offsets to
`<linux/tcp.h>`.

### Linux permissions

`setsockopt(TCP_MD5SIG)` needs no capability: `tcp_v4_parse_md5_keys` performs no
permission check, and the loopback tests below run unprivileged. (Binding port 179 still
needs `CAP_NET_BIND_SERVICE`.)

---

## FIB

The FIB layer uses the [`rtnetlink`](https://docs.rs/rtnetlink) crate for async
netlink communication. Routes are installed with:

- Protocol: `RTPROT_BGP`
- Table: `RT_TABLE_MAIN` (or a configured alternate table), given to `FibWriter`.
  `KernelFib` may track a different one: the table next hops are resolved against
- Metric: `0` (ironbgpd does not set a kernel metric by default)

`RTPROT_BGP` is the IANA-assigned protocol ID for BGP routes. It lets operators
distinguish ironbgpd-installed routes from other BGP implementations and from static
or IGP routes when running tools like `ip route show proto bgp`.

### Reading the kernel FIB: route identity

`KernelFib` keeps a `FibSnapshot` of the kernel routing table and answers next-hop
reachability and IGP-metric queries from its *tracked* routes: unicast, blackhole,
unreachable, prohibit and throw routes not installed by BGP (`RTPROT_BGP`).

A prefix does not identify a kernel route. Linux keeps several routes for one prefix,
and the snapshot stores each under the identity the kernel itself uses:

| Family | Slot (the kernel's grouping) | Route within the slot |
|---|---|---|
| IPv4 | table, prefix, TOS, priority (`fib_table_insert`: "[prefix,dscp,priority]") | type, protocol, scope, preferred source, next hop(s) |
| IPv6 | table, prefix, source prefix, metric (`fib6_add_rt2node`) | next hop (each ECMP sibling is its own route); type, protocol and preference are recorded but, as in `rt6_duplicate_nexthop`, not compared |

Prefixes are validated newtypes (`Ipv4Prefix`, `Ipv6Prefix`: length within range, no
host bits) and table IDs cannot be zero (`TableId`), so a route identity can only hold
values the kernel can report. `RTM_DELROUTE` removes exactly the route it names.
`RTM_NEWROUTE` with `NLM_F_REPLACE` displaces the route the kernel replaced, which never
gets an `RTM_DELROUTE` of its own.

Every route is mirrored, tracked or not, because the kernel's replace rules act on a
slot's real order: if a BGP alias sits ahead of a static alias, replacing the BGP alias
must leave the static one in place. Untracked routes are kept only as a 64-bit identity
hash. They never count for reachability and never signal a change, so BGP route churn
does not wake the decision process. The cost is memory proportional to the kernel
table: about 86 MB for 1M BGP routes in the tracked table (≈170 MB peak while the hash
table grows; release build, M2 Max). Inserts and deletes are hashed, about 0.26 µs each.

An IPv6 multipath message describes only its first leg; the other legs carry no protocol
of their own, and Linux lets one ECMP set mix static and BGP routes. Dumps do not help:
`fib6_dump_node` dumps a sibling set once and skips the other siblings. The dump of a
BGP-first static+BGP set is byte-for-byte the dump of an all-BGP set (a live test checks
this), so a policy has to decide what an unreported sibling is.

**Policy:** an unreported sibling takes the protocol of the sibling the message describes,
marked `protocol_inferred: true`, and a message that later reports its protocol replaces
the inference. ECMP sets are almost always installed by one daemon, so this is exact for
every single-protocol set, BGP or IGP. Those sets give the same answer after a restart's
dump as from live events, and the BGP exclusion holds for all-BGP ECMP sets. The
alternatives are worse in the common case: counting every unreported sibling as IGP makes
each all-BGP ECMP set count as IGP reachability after a restart, and counting none loses
the second path of every all-static set.

**Re-read after a delete:** a delete changes which sibling the kernel describes. When an
`RTM_DELROUTE` leaves a set headed by a route whose protocol is inferred, the supervisor
dumps that route's table again and applies the set's new description: the new head's
protocol is now reported, a lone remaining route is described in full, and the other
siblings take the new head's protocol as their inference (what a restart's dump would
give). No request can target one prefix: a strict-checked dump rejects a nonzero
`rtm_dst_len` and filters only by table, protocol, type and device
(`ip_valid_fib_dump_req`), and `RTM_GETROUTE` with `RTM_F_FIB_MATCH` answers a policy
lookup with whichever sibling the multipath hash picks. So the dump is filtered by table
and by the device of the inferred head (Linux 4.20+, `NETLINK_GET_STRICT_CHK`; older
kernels dump everything and the set is picked out here). It runs on a netlink socket of
its own, opened for that read: the notification socket's full dumps would be filtered
by their own header fields under strict checking, and an abandoned read must not leave
a dump running there. Notifications already received (up to 1024) are applied before the
dump, so a burst of deletes costs one dump per table and device; each change is still
signalled at once, and the snapshot lock is not held during the dump. An untracked route
with an inferred protocol is kept whole rather than as a hash so that it can be found and
settled.

A lookup takes the longest matching prefix and, among its routes, the lowest priority,
as the kernel does. For IPv6, routes of that priority are then ranked by router
preference (`RTA_PREF`; `rt6_score_route` adds `IPV6_DECODE_PREF(pref) << 2`, and
`find_match` keeps only a strictly better score), and only then by list order. Negative
IPv6 routes are always medium preference: `ip6_route_info_create` overwrites a reject
route's flags with `RTF_REJECT | RTF_NONEXTHOP`, dropping `RTF_PREF`. IPv4 routes with a
non-zero TOS and IPv6 source-specific routes are kept but not selected, because a
best-effort lookup from an unspecified source cannot use them.
`FibSnapshot::routes_v4` / `routes_v6` list the tracked routes.

### Reading the kernel FIB: negative routes

The route is selected **before** its type is looked at, so a negative route beneath a
covering unicast route makes the destinations it covers unreachable. `ip-route(8)`:
blackhole, unreachable and prohibit destinations "are unreachable"; a selected throw
route ends the lookup in the table "pretending that no route was found". In the kernel,
`fib_table_lookup` returns the selected alias's `fib_props` error without backtracking to
a shorter prefix, and `fib6_table_lookup` only backtracks when a node yields no route.

`FibSnapshot::lookup_v4` / `lookup_v6` return a `FibLookup`:

| Selected route | `FibLookup` | Reachable | Kernel error for local senders |
|---|---|---|---|
| unicast | `Forward(route)` | yes | none |
| blackhole | `Reject { kind: Blackhole, .. }` | no | `EINVAL` |
| unreachable | `Reject { kind: Unreachable, .. }` | no | `EHOSTUNREACH` |
| prohibit | `Reject { kind: Prohibit, .. }` | no | `EACCES` |
| throw | `Throw(route)` | no (see below) | `ENETUNREACH` with the default rules |
| none | `NoRoute` | no | `ENETUNREACH` |

`is_v4_reachable` / `is_v6_reachable`, `igp_metric_v4` / `igp_metric_v6` and
`route_to_v4` / `route_to_v6` only ever use a `Forward` result, so a negative route can
never supply an IGP metric.

`is_v6_reachable` treats a link-local address (`fe80::/10`) as on-link **only when no
route covers it**, because the oracle has no output interface to find the per-interface
`fe80::/64` route with. A negative route over link-local space is honoured, as the
kernel honours it (`RTM_GETROUTE` for an address beneath a `prohibit` route answers
`EACCES`).

**Throw.** A throw route ends the lookup in its table with `-EAGAIN`, which is also what
a table returns when nothing matches; the kernel then tries the next policy rule. With
the default rules (local, main, default for IPv4; local, main for IPv6) a throw in `main`
leaves only the normally empty `default` table, so the lookup fails. The snapshot mirrors
one table and does not model rules, so it reports a throw as "no route in the mirrored
table": not reachable. If you use policy rules that send thrown traffic to another
table, the oracle does not follow them.

`FibWriter`'s own RFC 7999 blackholes carry `RTPROT_BGP` and stay untracked, like every
BGP route (see "BGP route exclusion" in the `fib` module docs).

**Cached exceptions.** A path MTU or a redirect the kernel learned for one destination is
not a route, although a dump lists it as a host route (flag `RTM_F_CLONED`, Linux 5.3+).
The snapshot leaves it out: no notification says when it expires or goes with its route.

Known limits ([#186](https://github.com/dbrucknr/ironbgp/issues/186) tracks the reachability modelling ones):

- **Mixed-protocol IPv6 ECMP sets learned from a dump (or a multipath `NLM_F_APPEND`)**
  are the one case the inference gets wrong, in either direction, because netlink reports
  only the head sibling's protocol. The re-read limits how long that lasts:
  - BGP first, static second: the static sibling is **not used while the BGP sibling is
    installed**. Once the BGP sibling is deleted, the re-read restores the static path.
  - static first, BGP second: the BGP sibling counts as a path while the static sibling
    is installed. No lookup result changes (the static sibling is in the same slot and
    comes first), only what `routes_v6` lists. Once the static sibling is deleted, the
    re-read stops counting the BGP one.
  - Sets of three or more: a re-read settles only the new head. The other inferred
    siblings take its protocol as a fresh inference, which is still wrong for a sibling
    of a third protocol until it becomes the head itself.
  - A re-read whose dump fails or outlasts the dump timeout keeps the inference until a
    later delete re-reads the set. Notifications wait meanwhile, so a stalled read
    delays them by up to the dump timeout; it is not counted as a loss.
  - A delete notified while a resynchronization's IPv6 dump runs is not re-read: it is
    replayed onto a dump that may predate it. An overrun met while notifications are
    read ahead of a re-read drops the re-read, since the resynchronization that follows
    dumps every set afresh.

  Such sets need two daemons (or an operator) appending into one ECMP set. `FibWriter`
  replaces rather than appends, so it never creates them. The re-read also runs for
  single-protocol sets learned from a dump whenever their head is deleted (their other
  siblings are inferred too), for example in an all-BGP ECMP set installed by another
  daemon. Each such delete costs a dump of the table filtered to one device, which for a
  full BGP table behind one interface is a full-table read.
- Untracked identities are compared by a 64-bit hash within one slot; a collision
  between two routes of the same slot is possible in principle but negligible.
- IPv4 aliases that differ only in `RTA_METRICS` are treated as one route.
- With table `0` (all tables) the tables are compared as one; policy routing rules are
  not modelled.
- IPv6 ECMP eligibility uses `RTPROT_RA` as a stand-in for the kernel's `RTF_ADDRCONF`
  flag, which netlink does not expose.
- A route through a nexthop object (`RTA_NH_ID`) is classified by the type the kernel
  reports. The kernel reports a route through a blackhole nexthop as `blackhole`, but
  changing the nexthop object later sends no route notification.
- An IPv6 unicast route via the loopback device is turned into a reject route by the
  kernel (`fib6_is_reject`) but still reported as unicast, so the oracle treats it as
  reachable.
- IPv6 selection within a metric group follows preference and list order, but not the
  kernel's round-robin pointer (`fn->rr_ptr`, moved only when a gateway's neighbour
  fails), neighbour reachability, or the early return `__find_rr_leaf` takes for a route
  through a blackhole nexthop object.

### Installing: the immediate next hop

`NEXT_HOP` may be several hops away, and Linux accepts only a gateway that is on a link.
RFC 4271 §5.1.3 determines the immediate next hop "by performing a recursive route lookup
operation for the IP address in the NEXT_HOP attribute". `resolve_v4` / `resolve_v6` on
`FibSnapshot` and `KernelOracle` do that lookup, and `FibWrite::install_v4` / `install_v6`
take its result, an `ImmediateNextHop`:

| Resolving route | Gateway | Interface | `onlink` |
|---|---|---|---|
| Attached subnet (no gateway) | `NEXT_HOP` | the route's | no, unless the route's scope is wider than link (IPv4), where the kernel requires it |
| Via a gateway | the route's gateway (an IPv6 one for an IPv4 route uses `RTA_VIA`) | the route's | as the route |
| IPv4 multipath | the first leg's | the first leg's | as the leg |
| Link-local `NEXT_HOP` | `NEXT_HOP` | none (not knowable from the table) | no |
| Through a nexthop object | `NEXT_HOP` (not resolved) | none | no |
| Default route | the default route's gateway | its interface | as the route |
| `blackhole`, `unreachable`, `prohibit`, `throw`, or none | unresolvable | | |

One lookup is enough because the kernel already requires every gateway to be on its
interface. BGP routes are never used to resolve.

**This host.** "A BGP speaker SHALL NOT install a route with itself as the next hop"
(§5.1.3). `next_hop_v4` / `next_hop_v6` are the same lookup for a route about to be
installed: they refuse (`NoNextHop::ThisHost`) a `NEXT_HOP`, or a resolving gateway, that
is one of the host's own addresses. Those are the destinations of the kernel's `local`
routes, in table `local` and in the tracked table (a VRF keeps its own there); the
snapshot follows them, and an address added or removed is signalled like a route. IPv6
link-local addresses and `::1` are not counted, because another host may have the same
one. An address in a VRF whose table is not tracked is not seen.

**Limits.** A route through a nexthop object (`RTA_NH_ID`, which some routing daemons use)
is not resolved: a `NEXT_HOP` behind it is not installed, and the kernel's refusal is
logged ([#186](https://github.com/dbrucknr/ironbgp/issues/186)). Only one leg of a multipath route is used ([#247](https://github.com/dbrucknr/ironbgp/issues/247)). A link-local
`NEXT_HOP` is installed only if the kernel can tell the interface, which it cannot without
one being named ([#62](https://github.com/dbrucknr/ironbgp/issues/62)).

### Routes the writer did not add

RFC 4271 §3.2 makes it local policy "whether a BGP route should override a route to the same
destination installed by another source". `FibWriter`'s policy is that it never does: a
static, IGP or connected route, or another BGP speaker's, is neither replaced nor deleted,
even with the writer's own prefix, table and metric. An install over one fails with
`AlreadyExists`.

**Ownership** is not `RTPROT_BGP`, which every speaker uses. The writer remembers exactly
what it added (prefix, table, metric, type, gateway, interface) and deletes only a route
matching all of it. A `RouteLedger` keeps that record beyond the process;
`remove_left_behind` removes a recorded route. `bgp_routes` lists every `RTPROT_BGP` route,
for reporting only: all of them or an error, also when the reply is cut short.

**No write is made that the ledger has not recorded.** `RouteLedger::record` must be durable
when it returns; if it fails, the write fails with an error `is_unrecorded` recognises and the
kernel is left as it was. Both sides of a change are recorded before either kernel operation,
so a process that stops anywhere leaves a record naming every route it may hold.
`FibWrite::prepare` records a batch in one step, and `recover` rewrites a failed ledger from
what the writer holds.

`FibWrite::held_count` is how many routes the writer holds, by family, counted as it adds and
removes them; a route whose delete failed counts until `cleanup` removes it.

**Operations.** `NLM_F_REPLACE` is never used. A new route is added with `NLM_F_EXCL`,
which checks and writes in one step. The writer's own route is changed by appending the new
one and then deleting the old by all its attributes, so the prefix is never without a route
(IPv6 passes through a two-member ECMP set).

**Limits**, since netlink has no compare-and-swap:

- If another writer has replaced one of this writer's routes, the next change appends beside
  the newcomer before finding the old one gone. IPv6 shares traffic between them for that
  instant.
- A route another writer appends or prepends beside one of this writer's is left alone, and
  may be the one the kernel prefers.
- A route another speaker puts in place of one of this writer's, identical in every
  attribute above, cannot be told apart from it.

The writer keeps one entry per installed route in memory.

### Reading the kernel FIB: lost notifications and recovery

netlink(7): "Netlink is not a reliable protocol." When a listener's receive buffer is
full "the message will be dropped and the kernel and the user-space process will no
longer have the same view of kernel state. It is up to the application to detect when
this happens (via the `ENOBUFS` error returned by recvmsg(2)) and resynchronize."
Subscribing before the first dump only closes the startup race; it does nothing about
later losses.

`KernelFib::spawn` therefore runs a supervisor over one `NETLINK_ROUTE` socket that is
subscribed to IPv4 and IPv6 route notifications and also carries the dumps. A second
socket hears of the flushes the kernel does not notify (below):

| Detected | How it surfaces | Cause reported |
|---|---|---|
| Notifications dropped | `recvmsg` fails with `ENOBUFS`; `netlink-proto` 0.12 turns it into an `NLMSG_OVERRUN` message | `NotificationsLost` |
| IPv4 routes flushed without `RTM_DELROUTE` | a link went down, an IPv4 address was removed, or a nexthop object was deleted | `RoutesFlushed` |
| Connection ended | any other socket error ends `netlink-proto`'s connection task and the notification stream | `ConnectionLost` |
| Dump cut short | the reply stream ends without `NLMSG_DONE` (`NLMSG_DONE` forwarding is switched on for this) | `ConnectionLost` |
| Dump failed | `NLMSG_ERROR`, or a negative error in `NLMSG_DONE` | `DumpFailed(errno)` |
| Dump may have missed routes | `NLM_F_DUMP_INTR`, or a notification for the same family arriving during that family's dump | `DumpInconsistent` |
| Dump stopped | an overrun while the dump runs, or no `NLMSG_DONE` within `DumpTimeout` (60 s by default) | `NotificationsLost` / `DumpStalled` |
| New socket refused | `socket` / `bind` / `setsockopt` failed | `ConnectFailed(errno)` |
| Nothing was reported, yet the table differs | the periodic check (below) | `Diverged` |

The last detection rule matters because the kernel's route dumpers never set
`NLM_F_DUMP_INTR` (only dumpers that call `nl_dump_check_consistent` do), yet
`fib6_dump_table` restarts from the root after a tree change and skips as many routes as
it had already sent, which can drop an unchanged route. Every such change is also
notified on the subscribed socket, so it is visible.

A dump can also stop without ending: when `netlink_dump` cannot allocate or charge its
next chunk it returns `-ENOBUFS`, leaves the dump running, and `netlink_recvmsg` retries
it only after it has received another queued message. The supervisor therefore reads
notifications while a dump runs, gives each dump a deadline, and replaces the socket when
it abandons a running dump (a new dump on that socket would get `EBUSY` from
`__netlink_dump_start`). A busy notification channel cannot hold either back: the dump
and the deadline are checked before every notification, and the supervisor yields to the
runtime as it works through a long queue.

**Unnotified flushes** (#184). When a link goes down, an interface loses its last IPv4
address or a nexthop object is deleted, `fib_table_flush` removes the IPv4 routes concerned
and sends `RTM_DELROUTE` only for those whose preferred source address went. IPv6 notifies
every one. The messages that imply a flush (`RTM_NEWLINK` without `IFF_UP`, `RTM_DELADDR`,
`RTM_DELNEXTHOP`) do not say which routes went, or whether any did, so each starts a
resynchronization. The kernel sends them *before* it flushes, but holds the RTNL mutex until
it has finished; so each IPv4 dump first asks for one link, which the kernel answers only
with that mutex (`src/fib/flush.rs`). `ResyncBackoff` spaces the dumps, however fast links
or addresses come and go.

**Periodic check** (#187, ADR-114). The kernel can also mislead a listener without any
error: from Linux 6.16, an IPv6 multipath route deleted by one process and added again by
another can be notified in the wrong order, and the snapshot then lacks a route the kernel
has. So while the snapshot is ready the supervisor dumps one family every `CheckInterval`
(5 minutes by default, the families in turn, and at least 100 times as long as the last
check took) and compares the routes lookups use. A difference counts only if no notification
of that family arrived during the dump and a second dump 1 s later also differs, with no
change in between. Then the cause is `Diverged`, which names one prefix, and the snapshot is
resynchronized. `FibStatus::checks()` counts the results.

After a detection the snapshot becomes `Degraded`, the supervisor waits (`ResyncBackoff`:
100 ms doubling to 10 s by default, applying the notifications it still receives), dumps
IPv4 then IPv6 into a fresh snapshot, and swaps it in with one move under the write lock.
An overrun during an attempt abandons it: the kernel drops every notification while the
socket is congested but reports `ENOBUFS` only once (`netlink_overrun`,
`netlink_broadcast_deliver`, `netlink_rcv_wake`). A lost connection is reopened with the
same delays; an overrun keeps the socket.

`KernelFib::status()` / `KernelOracle::status()` publish a `FibStatus`: the
`SnapshotHealth` (`Starting`, `Ready { since }`, `Degraded { since, cause, attempts }`)
plus counters of losses, completed resyncs and checks. **Lookups never refuse:** while degraded
they answer from the last snapshot (stale but flagged), because declaring every next hop
unreachable would make BGP withdraw everything on a transient overrun. `spawn` returns
only if the very first socket cannot be opened. `KernelFib::builder` sets the backoff,
the per-dump deadline (`dump_timeout`), the check's interval (`check_interval`) and the
socket's `SO_RCVBUF` (`receive_buffer`).
`ironbgpd` logs the status it finds when its logger starts, every change of cause,
recovery, and a reminder when a single-cause outage reaches 4, 8, 16, … retries.

Known limits:

- **A link that loses its carrier but is not set down** keeps its routes in the kernel, in
  both families, marked `linkdown`. The snapshot does not read that mark, so next hops
  through the link still count as reachable.
- A flush is noticed, but not what it did to this writer's own routes. If the link is back
  before the dump, the snapshot looks as it did, and an IPv4 route `FibWriter` installed
  through it is gone while its caller believes it is there.
- A multipath IPv4 route with one leg on a link that is down stays in the kernel, and
  resolves to its first leg even if that is the dead one.
- A message `netlink-proto` 0.12 cannot decode is logged and skipped (`NetlinkCodec`), so a
  route notification with one is missed until the periodic check, whose dump misses it too
  if the route itself cannot be decoded.
- A divergence nothing reports lasts until the check of its family finds it: up to 10
  minutes by default, or longer where a dump takes over 3 s. In a table that changes during
  every dump, or whose non-BGP routes change every second, none is ever confirmed, and only
  the `inconclusive` count shows it.
- The check compares what lookups use. It does not see a BGP route that is missing, nor the
  protocol an IPv6 multipath route's later paths were added with, which a dump does not say.

---

## Unsafe code audit

All `unsafe` for TCP MD5 lives in `crates/ironbgp-sys/src/tcp/linux.rs`. The socket is passed as a `BorrowedFd`, so it
is guaranteed open for the duration of the call. The unsafe surface is:

1. Zero-initialising a `tcp_md5sig` (`md5sig`) — safe because it is a C struct of integers
   and byte arrays, for which zero is a valid value.
2. Copying a `sockaddr_in` or `sockaddr_in6` into its address field (`put_address`) — safe
   because neither has padding and both fit, which is asserted at compile time.
3. Calling `setsockopt` via `libc::setsockopt` with a pointer to that struct — safe
   because the pointer is valid for the struct's lifetime and the size is correct.

The FIB code uses `rtnetlink`, which handles its own kernel communication; no `unsafe`
blocks are needed there.

---

## Running tests

```bash
# All tests (runs on macOS and Linux)
cargo test -p ironbgp-sys

# Live TCP MD5 enforcement over loopback (Linux, no privileges needed)
cargo test -p ironbgp-sys --test tcp_md5_loopback

# The same for one link-local address on two links (needs a network namespace)
cargo test -p ironbgp-sys --test tcp_md5_link_local_netns --no-run
sudo unshare --net -- <test binary> --ignored
```

`tests/tcp_md5_loopback.rs` opens real connections over IPv4 and IPv6 and checks that matching keys connect
while unsigned, wrongly signed and unexpectedly signed SYNs are dropped, that a second
install replaces the key, and that `remove_tcp_md5_key` really stops enforcement. On a
kernel without `CONFIG_TCP_MD5SIG` (Docker Desktop) these tests check that `Unsupported`
was reported and skip the rest; with `CI` set (GitHub Actions) an unsupported kernel fails
them instead.

See [TESTING.md](../../TESTING.md#tcp-md5-authentication-safety-ironbgp-sys) for how
each layer is checked.

---

## License

MIT
