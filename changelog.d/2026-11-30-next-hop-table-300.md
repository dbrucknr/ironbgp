## 2026-11-30 (daemon: `next_hop_table`, apart from `fib_table` — issue #300)

**Upgrade action needed if `fib_table` is neither 254 nor 0:** add
`[daemon] next_hop_table`, or the daemon does not start.

`fib_table` was both the table BGP routes are installed into and the only table next
hops were resolved against. With an empty table of its own, nothing IPv4 was advertised.
`next_hop_table` now names the resolving table.

| `fib_table` | `next_hop_table` unset |
|---|---|
| 254 | 254, as before |
| 0 | 0, as before |
| other | startup error naming the choices |

To upgrade such a configuration, before or after installing the new version:
`next_hop_table = <same as fib_table>` keeps resolving as before;
`next_hop_table = 254` installs into your table and resolves with `main`, which
advertises routes that were held back and stops advertising any only your table can
reach. Older versions ignore the setting.

A route covering its own next hop is excluded only where it would be installed into the
resolving table; with separate tables it is selected and installed.

Unreachable, blackholed and BGP-only next hops are not resolvable. A default route in the
resolving table does resolve next hops.
