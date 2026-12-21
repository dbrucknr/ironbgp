## 2026-12-21 (ironbgpd tests: a peer on its own listener no longer takes a dead daemon's connection)

When a port the test harness chose is taken, `Site::start` stops that daemon,
discards the connections it made, and starts another. It could only do so for
peers made by `FakePeer::new`. `originate_response_bound.rs` and
`urgent_during_batch.rs` built `FakePeer` directly, on a listener at their own
address, so after a port collision they shook hands with the daemon that had
been stopped and failed with "Broken pipe". This turned CI red on `main` once.

`FakePeer`'s listener is now private, so every peer goes through
`FakePeer::new`. `port_retry.rs` has a test for a peer on its own listener with
a taken metrics port; it fails if `new` does not register the peer. Test code
only; the daemon is unchanged.
