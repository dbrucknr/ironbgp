## 2026-12-23 (tests: two that failed because of what ran beside them)

Neither was a fault of the daemon.

- The RPKI test of the early warning about a large answer could capture no log lines, because another
  test in the process reached the same line first. The log tests of ironbgp-rpki now install the guard
  that ironbgpd's have, and so do those in ironbgp-session's `session_log.rs`.
- `metrics_bind.rs` checks that the metrics endpoint does not answer at an address it was not given.
  Another process could listen there on the same port number. The port is now held closed there.
