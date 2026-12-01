# Next-hop resolution, `fib_table` and `next_hop_table`

Regression fixture for issues
[#186](https://github.com/dbrucknr/pathvector/issues/186),
[#299](https://github.com/dbrucknr/pathvector/issues/299) and
[#300](https://github.com/dbrucknr/pathvector/issues/300).

## The workload that failed

`[daemon] fib_table` names the table BGP routes are installed into. It used to be the
only table next hops were resolved against too. With a table of its own that held no
route to the next hops, such as a fresh table used with `ip rule`, every IPv4 route was
held back, although the host reached the next hops through `main`:

```toml
[daemon]
fib_table = 100   # empty table; the next hop is on a connected subnet
```

```text
pathvector route originate 100.64.1.0/24 --next-hop 10.1.0.2   # succeeded
# no peer was sent the route. `route list-originated` did not show it then; since
# #295 it returns every originated route, whether or not it is the best one
```

Now that configuration is refused at startup until `next_hop_table` says what to resolve
against. `next_hop_table = 254` advertises the routes (scenario `split`);
`next_hop_table = 100` keeps holding them (scenario `empty`).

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

The daemon also originates one route per next-hop class through its API. Only the
`defaultroute` scenario has a default route.

| Scenario | `fib_table` | `next_hop_table` | Extra routes |
|---|---|---|---|
| `default` | 254 | unset (254) | table 100: one route not in `main` (class `t100`) |
| `split` | 100 | 254 | none |
| `empty` | 100 | 100 | table 100 empty |
| `covering` | 100 | 100 | table 100: the connected routes and most static routes |
| `all` | 0 | unset (0) | none |
| `defaultroute` | 254 | unset (254) | a default route in `main` |
| `refused` | 100 | unset | the daemon must not start |

Next-hop classes (the fourth column of `baseline.tsv`):

| Class | The next hop is |
|---|---|
| `conn` | on a connected link |
| `static`, `mainonly` | behind a static route in `main` (`mainonly` is never copied to table 100) |
| `ospf` | behind a route in `main` installed with `proto ospf` |
| `t100` | behind a route in table 100 only |
| `bgp` | behind a route in `main` tagged `proto bgp` |
| `bh` | behind a `blackhole` host route in `main` beneath a unicast route |
| `none` | covered by no route (other than a default route) |
| `own` | the daemon's own loopback address |
| `self` | inside the announced prefix itself |
| `peerdef` | whatever BIRD chooses, over an IPv4 session (a global IPv6 address) |
| `linklocal` | BIRD's global and link-local pair, over an IPv6 session |

## Reading the result

The script prints one row per route (`selected`, `to_ebgp`, `to_ibgp`,
`installed_in`) and applies two different kinds of check.

**Invariants** come from the RFC and the settings' documented meaning, not from the
daemon. A failure exits 2.

- A next hop no route covers is never selected or advertised (RFC 4271 §9.1.2). A
  blackholed one is not either, nor one only a BGP route covers.
- Where next hops are resolved against `main`, one reachable through it is advertised
  (RFC 4271 §3.2). This includes `split`, the workload above.
- A selected route received from a peer is installed, with the immediate next hop of
  the route resolving `NEXT_HOP`, and follows that route when it moves
  (RFC 4271 §5.1.3, §9.1.2).
- A route that would resolve its own next hop (`self`) is not selected (§9.1.2), except
  in `split`: installed into table 100 while `main` resolves, it cannot affect
  resolution, so it is selected, advertised and installed.
- The sources' routes all reached the daemon, so "not advertised" is not "not sent".
- The `refused` configuration exits 1 and names the setting to add.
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
correct. When a change alters behaviour on purpose, derive the expected rows from the
agreed semantics and the RFC first, compare, and only then update the file.

## What the recorded run shows

- With `defaultroute`, `none`, `own` and `bgp` are resolvable: the default route is the
  best route that is not BGP's. For `bgp` the kernel itself would reach the address
  through the BGP route, while the daemon installs through the default route's gateway.
- `empty` and `covering`: resolution follows table 100 alone, so `empty` holds back 20
  of 20 routes reachable through `main`, `covering` holds `mainonly` back and accepts
  `bh` although `main` blackholes it. That is what `next_hop_table = 100` asks for. The
  exception is `linklocal`: the oracle accepts a link-local address no route covers.

Open gaps:

- IPv6 origination ignores the supplied next hop
  (`grpc.rs::parse_originate_request_v6`), so it is never checked: even `none` is
  advertised to the eBGP peer, and the iBGP peer is sent `::`, which BIRD rejects
  ("Invalid NEXT_HOP attribute - zero address"). The script reports this as a known
  defect ([#280](https://github.com/dbrucknr/pathvector/issues/280)) and does not apply the next-hop invariants to those rows.
- IPv4 originated routes are installed only after a routing change makes them best, not
  when originated ([#280](https://github.com/dbrucknr/pathvector/issues/280)).

Not covered: `ip rule` chains, VRF devices, ECMP ([#247](https://github.com/dbrucknr/pathvector/issues/247)), nexthop objects
([#186](https://github.com/dbrucknr/pathvector/issues/186)), and kernels other than the one recorded in `baseline.tsv`.
