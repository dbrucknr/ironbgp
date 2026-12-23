## 2026-12-23 (tests: three that failed now and then)

Neither was a fault of the daemon.

- The RPKI test of the early warning about a large answer could capture no log lines, because another
  test in the process reached the same line first. The log tests of ironbgp-rpki now install the guard
  that ironbgpd's have, and so do those in ironbgp-session's `session_log.rs`.
- `metrics_bind.rs` checks that the metrics endpoint does not answer at an address it was not given.
  Another process could listen there on the same port number. The port is now held closed there.
- A live kernel test adds an IPv6 address and expects the first read of the kernel's tables to have it.
  The kernel adds the address's local route a moment after it answers (absent right after the add in 139
  of 400 tries). The test now waits for that route before it starts the read. It failed on `main` once,
  and in 8 of 200 local runs.
