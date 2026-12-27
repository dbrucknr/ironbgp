## 2026-12-27 (ironbgpd: a new session is sent the last urgent routes first — issue #789)

After a session came back, blocks made as urgent went in address order with the rest of the table.

- The daemon remembers the prefixes last originated with `OriginateUrgentRoutes`, up to 10,000 for each
  family, until they are withdrawn. A new session is sent them first: 3 UPDATEs of them, then 1 of the rest
  of the table. Changes made urgent since the session began go before them, 3 UPDATEs to 1 while both
  are waiting.
- Every other route goes in its place in the table, each route is sent once, and End-of-RIB still follows
  all of it.
- The list is not kept over a restart of the daemon: replaying those routes with the urgent call fills it
  again. ADR-122.
