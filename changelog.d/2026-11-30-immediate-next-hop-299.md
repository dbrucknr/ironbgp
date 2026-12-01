## 2026-11-30 (fib: install BGP routes with the immediate next hop — issue #299)

A route whose `NEXT_HOP` is behind a gateway was advertised but never installed: the
daemon gave `NEXT_HOP` itself to the kernel. It now installs the gateway and interface of
the route that resolves `NEXT_HOP` (RFC 4271 §5.1.3), for IPv4 and IPv6, and rewrites the
route when that one changes (§9.1.2).

Behaviour changes on Linux:

- Routes that failed to install now appear in the kernel table and carry traffic.
- Installed routes name an output interface.
- A route covering its own `NEXT_HOP` more specifically than the gateway route resolving
  it is no longer selected, nor is one whose installation would replace or be preferred
  over the route of the same prefix that resolves it (§9.1.2).
- An IPv4 originated route with a next hop behind a gateway is now installed when a
  routing change makes it best.
- A route that cannot be installed leaves no BGP route for its prefix. It stays
  advertised ([#317](https://github.com/dbrucknr/pathvector/issues/317), open), is counted in the new
  `pathvectord_bgp_fib_routes_uninstalled` gauge, and is retried when the resolving table
  changes.

Not covered: next hops behind routes that use nexthop objects ([#186](https://github.com/dbrucknr/pathvector/issues/186)), link-local next
hops (no interface is known for them, [#62](https://github.com/dbrucknr/pathvector/issues/62)), more than one leg of a multipath route
([#247](https://github.com/dbrucknr/pathvector/issues/247)), a next hop that is another of the host's own addresses ([#318](https://github.com/dbrucknr/pathvector/issues/318)), and
what an originated route's next hop means ([#280](https://github.com/dbrucknr/pathvector/issues/280)).

### The daemon no longer touches routes it did not add

**Upgrade action needed:** routes left by an earlier version are not on record, so they stay
and block installation of their prefixes. Remove them before starting this version (see
`pathvectord/README.md`, "Routes the daemon did not add").

It used to replace a static, IGP or other speaker's route with the same prefix, table and
metric, delete it on withdrawal, and remove every `proto bgp` route at startup. It now does
none of these. A blocked route is not installed, stays advertised ([#317](https://github.com/dbrucknr/pathvector/issues/317)), is counted in
`pathvectord_bgp_fib_routes_blocked` and installs once the other route has gone. What is the
daemon's own is recorded in `[daemon] fib_journal` (default `<config file>.fib-journal`),
which should be writable (issue #61). A route of its own that it cannot delete stays on
record and is retried, including both routes of a replacement that failed halfway.

### The route journal is required to install routes

**Upgrade action may be needed:** on Linux the daemon now exits at startup, before dialling
any peer, if it cannot use `[daemon] fib_journal` — for example when the configuration
file's directory is read-only. Set `fib_journal` to a writable path, or the new
`fib_install = false` to run without installing routes.

No kernel route is changed unless the change is first synced to the journal. If it stops
being writable while running, the kernel table is left as it is (withdrawals included),
`/readyz` fails with `kernel_fib_journal_unwritable`,
`pathvectord_bgp_fib_journal_failing` is 1, and the daemon rewrites the journal on a backoff
and then applies what waited.

A route covering its own next hop that only a default route resolves is not selected; the
end-to-end tests that announced one now use a next hop outside the prefix.

API: `RouteLedger` records changes before they are made and can fail; `FibWrite` gains
`prepare`, `recover`, `unfinished` and `cleanup`.

API: `KernelFib::stale_bgp_routes` is replaced by `FibWriter::bgp_routes` (listing only) and
`FibWriter::remove_left_behind`; `FibWriter::with_ledger` takes a `RouteLedger`.

API: `FibWrite::install_v4` / `install_v6` take an `ImmediateNextHop`, `NextHopPath` has an
`onlink` field, and `NextHopOracle` has `is_resolvable_for`.
