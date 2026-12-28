## 2026-12-27 (ironbgpd: a new session is sent the last urgent withdrawals early — issue #789)

A router with Graceful Restart keeps our routes when a session is lost. A route withdrawn while the session
was down, or whose withdrawal was queued and never delivered, stayed there until End-of-RIB, after the whole
table.

- The daemon remembers the last 10,000 prefixes of `WithdrawUrgentRoutes` for each family. A new session with
  such a router is sent their withdrawals in the urgent share, after the routes last made as urgent.
- Each session is sent all of them that are not in the table again, so a session that ends early loses none.
- A block that was replaced is withdrawn after the routes that replace it.
- Older ones, and those of the ordinary calls, still go at End-of-RIB. The list is not kept over a restart of
  the daemon. ADR-122.
