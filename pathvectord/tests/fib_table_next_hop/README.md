# Next-hop resolution with a non-default `fib_table`

Regression fixture for [issue #186](https://github.com/dbrucknr/pathvector/issues/186).
It changes no daemon behaviour; it records it.

## The workload that fails

On Linux, `[daemon] fib_table` names the table BGP routes are **installed** into. It
is also the only table next hops are **resolved** against
(`daemon/bootstrap.rs`: the same value goes to `KernelFib::new` and `FibWriter::new`).
With a non-default table that holds no route to the next hops, such as a fresh table
used with `ip rule`, every IPv4 route is held back: nothing is selected, installed
or advertised, although the host reaches the next hops through `main`.

Smallest form:

```toml
[daemon]
fib_table = 100   # empty table; the next hop is on a connected subnet
```

```text
pathvector route originate 100.64.1.0/24 --next-hop 10.1.0.2   # succeeds
# no peer is sent the route. `route list-originated` still shows it: since #295 it
# returns every originated route, whether or not it is the best one
```

## Running it

```bash
pathvectord/tests/fib_table_next_hop/run.sh
```

`run.sh` needs Docker. It builds the working tree in a container and runs `lab.sh`
there. On a Linux host with BIRD 2 and iproute2, `lab.sh` also runs directly:

```bash
sudo PATHVECTORD=target/debug/pathvectord PATHVECTOR=target/debug/pathvector pathvectord/tests/fib_table_next_hop/lab.sh
```

It creates its own network namespaces, so no route is added to the host's tables.
It is not part of CI.

## Topology

```text
 BIRD eBGP source (AS 65002) ──┐                      ┌── BIRD eBGP observer (AS 65003)
   10.1.0.2, fd00:1::2         ├── pathvectord (65001) ──┤     10.3.0.2
 BIRD iBGP source (AS 65001) ──┘   own: 10.255.0.1    └── BIRD iBGP observer (AS 65001)
   10.2.0.2, fd00:2::2                                      10.4.0.2
```

The daemon also originates one route per next-hop class through its API. No
namespace has a default route.

| Scenario | `fib_table` | Contents of table 100 |
|---|---|---|
| `default` | 254 | one route not in `main` (class `t100`) |
| `empty` | 100 | nothing |
| `covering` | 100 | copies of the connected routes and of most static routes |
| `all` | 0 | nothing |

Next-hop classes (the fourth column of `baseline.tsv`):

| Class | The next hop is |
|---|---|
| `conn` | on a connected link |
| `static`, `mainonly` | behind a static route in `main` (`mainonly` is never copied to table 100) |
| `ospf` | behind a route in `main` installed with `proto ospf` |
| `t100` | behind a route in table 100 only |
| `bgp` | behind a route in `main` tagged `proto bgp` |
| `bh` | behind a `blackhole` host route in `main` beneath a unicast route |
| `none` | covered by no route anywhere |
| `own` | the daemon's own loopback address |
| `self` | inside the announced prefix itself |
| `peerdef` | whatever BIRD chooses, over an IPv4 session (a global IPv6 address) |
| `linklocal` | BIRD's global and link-local pair, over an IPv6 session |

## Reading the result

The script prints one row per route (`selected`, `to_ebgp`, `to_ibgp`,
`installed_in`) and applies two different kinds of check.

**Invariants** hold under any choice of semantics and come from the RFC, not from the
daemon. A failure exits 2.

- A next hop no route covers is never selected or advertised (RFC 4271 §9.1.2).
- With the default table, a next hop reachable through `main` is advertised
  (RFC 4271 §3.2).
- A selected route received from a peer is installed, with the immediate next hop of
  the route resolving `NEXT_HOP`, and follows that route when it moves
  (RFC 4271 §5.1.3, §9.1.2).
- A route that would resolve its own next hop (`self`) is not selected (§9.1.2).
- The sources' routes all reached the daemon, so "not advertised" is not "not sent".
- In `default`, the daemon is killed, static routes and another speaker's route are added
  at its metric, and it is started again: those survive, its own routes are removed and
  reinstalled, the blocked prefixes stay advertised (as the daemon does now; whether it
  should is open, [#317](https://github.com/dbrucknr/pathvector/issues/317)), and they install once the static routes are removed.
- Then a read-only filesystem is mounted over the journal's directory: `/readyz` is 503
  naming it, the kernel table does not change although the resolving routes move, and after
  unmounting, what waited is applied. Finally an unusable journal stops startup.

Most rows record an absence, which is evidence only if the question was answered. A
query that fails, or an observer whose session is down, ends the run with status 2. At the
removal step, negative controls replace each query helper with a failing one and require the
observation to fail; and a scenario that produced no rows fails.

**`baseline.tsv`** records what the daemon is expected to do. A difference exits 1.
Rows not covered by an invariant record behaviour and are not a statement that it is
correct. When a change alters
behaviour on purpose, derive the expected rows from the agreed semantics and the RFC
first, compare, and only then update the file.

## What the recorded run shows

Open gaps, none of them decided here:

1. `empty`: 20 of 20 IPv4 and received IPv6 routes with a next hop reachable via
   `main` are held back. The exception is `linklocal`: the oracle accepts a
   link-local address that no route covers, so those routes are advertised and
   installed into table 100.
2. `covering`: resolution follows table 100 alone, so `mainonly` is held back and
   `bh` is accepted although `main` blackholes it.
3. IPv6 origination ignores the supplied next hop
   (`grpc.rs::parse_originate_request_v6`), so it is never checked: even `none` is
   advertised to the eBGP peer, and the iBGP peer is sent `::`, which BIRD rejects
   ("Invalid NEXT_HOP attribute - zero address"). The script reports this as a known
   defect ([#280](https://github.com/dbrucknr/pathvector/issues/280)).

Fixed since the fixture was added: routes with a next hop behind a gateway were
advertised but not installed (issue #299). IPv4 originated routes are installed only
after a routing change makes them best, not when originated ([#280](https://github.com/dbrucknr/pathvector/issues/280)).

Not covered: `ip rule` chains, VRF devices, ECMP ([#247](https://github.com/dbrucknr/pathvector/issues/247)), nexthop objects
([#186](https://github.com/dbrucknr/pathvector/issues/186)), and kernels other than the one recorded in `baseline.tsv`.
