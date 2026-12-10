## 2026-12-09 (pathvectord: with `RUST_LOG` unset the daemon logs WARN and above — issue #489, ADR-078)

The daemon built its log filter with `EnvFilter::from_default_env()`, which
enables ERROR only when `RUST_LOG` is unset or empty. Every WARN an operator
is meant to act on was therefore discarded by default: an unconfirmed
NOTIFICATION delivery at a `withdraw` stop (ADR-075), a missing IPv6 next hop
(ADR-076), an RTR answer near its bound (ADR-077), close-drain expiry, and a
start's configuration warnings. The default is now WARN. A `RUST_LOG` that
names a directive still replaces it.

WARN and not INFO because some INFO lines are written once per received
UPDATE and once per single-route management call, so their number grows with
the table and with what the peer and the controller send (ADR-078). The deploy
and health pages document the default and what `RUST_LOG=info` adds.

`tests/default_log_level.rs` runs the binary with `RUST_LOG` removed and
empty, and asserts that a configuration warning is logged at WARN and an INFO
line is not; it fails on the previous filter. With `RUST_LOG=error` the
warning is not logged, and with `RUST_LOG=info` the INFO line is.
