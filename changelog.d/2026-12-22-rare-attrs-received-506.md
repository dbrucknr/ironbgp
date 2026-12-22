## 2026-12-22 (ironbgpd, ironbgp-rib: received routes share attribute sets across UPDATEs and peers — part of #506)

Received routes with equal communities (and the other rarely set attributes: large and
extended communities, CLUSTER_LIST, AGGREGATOR, OTC, unknown attributes) now share one
allocation daemon-wide, as originated routes have since ADR-025, instead of one per
UPDATE. On a full table from 8 peers the memory study counted 958,378 such sets holding
224,350 distinct values: about 134 MiB, 16 bytes a route-peer, saved. Unused sets are
freed by the next sweep, or within two heartbeats once routes stop changing, and their
number is published as `ironbgpd_rib_shared_attribute_sets{kind}`. Nothing selected,
stored or sent changes: a differential test runs a daemon with and without the sharing
through random announcements, withdrawals, Graceful Restart, End-of-RIB and policy
re-runs and requires identical tables and UPDATEs. A new `invariants` cargo feature
(off by default) checks in a running daemon that every received route holds the shared
allocation. ADR-103.
