## 2026-12-28 (ironbgpd: a limit on how fast a peer is sent routes — part of issue #789)

A router can take routes from a session faster than it installs them. During a large load
it then has a backlog of its own, and a change made meanwhile takes effect only after it.

`send_rate_limit` (config file, `AddPeer`, `ironbgp peer add --send-rate-limit`) is the most
prefixes a second a peer is sent of whole tables, ordinary batches and changes from other
peers. Single changes, urgent ones and End-of-RIB never wait for it, and always leave a
quarter of it for the rest, so an initial update always completes (RFC 4724 §4). Without the
setting nothing changes. There is no default: the number depends on the router, and
`docs/src/deploy/send-rate-limit.md` says how to measure it and when not to use it.

`GetPeer` and `ironbgp peer get` report the limit,
`ironbgpd_bgp_send_rate_limited_milliseconds_total{peer}` counts the time routes waited only
for it, and an INFO line at the start of a limited initial update has the least time it takes.
The documented alert on old pending routes no longer fires for a peer that is only waiting for
its limit. A saved peer that has the setting is written in sidecar version 4, which an older
daemon refuses to read.

Tests: `daemon::send_limit_tests`, `daemon::send_limit`, and both random models with limited
peers, with a control for each rule (ADR-123).
