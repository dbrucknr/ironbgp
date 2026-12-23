## 2026-12-23 (ironbgpd: `WatchRoutes` reports every IPv6 change, as it does IPv4 — issue #169)

A `WatchRoutes` subscriber got IPv6 routes in its snapshot, but no event when a
received UPDATE, an import-policy change or a next hop that stopped or started
resolving changed them. It kept showing routes that were gone and never showed
new ones. Those three paths now report IPv6 changes. Session loss, Graceful
Restart and originated routes already did.
