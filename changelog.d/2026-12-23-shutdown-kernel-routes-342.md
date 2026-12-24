## 2026-12-23 (e2e: stops, crashes and the next start, on a real kernel — issue #342)

Until now only in-process tests, against a recording kernel, showed what a stop
does to the kernel routes. `tools/ironbgp-e2e/tests/shutdown_fib.rs` runs the real
binary in a container, in a network namespace that outlives it, and reads the
table with `ip` in both families, null routes (RFC 7999) included:

- `shutdown_mode = "withdraw"` removes every route the daemon installed and
  empties the route journal.
- `"retain"` leaves them, and the next start removes them before it has a
  session. The exit status is 0, or 1 with a route still blocked by another
  program's.
- After a SIGKILL the next start removes exactly the routes the journal names.
- With the journal gone, a start removes nothing.

Another program's routes, in the same table with the same protocol number, survive
every case, those equal in every field to one of the daemon's included. Originated
routes never appear (ADR-109).

No change to the daemon.
