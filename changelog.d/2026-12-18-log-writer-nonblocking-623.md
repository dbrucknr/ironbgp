## 2026-12-18 (ironbgpd: a log nobody reads no longer stops the daemon — issue #623, ADR-094)

Every log line was written to standard output by the thread that logged it.
When the reader stopped (a stuck journald, a full pipe), each such thread
blocked: once every async worker had, KEEPALIVEs stopped and peers dropped their
sessions. The heartbeat also logged the originated-route summary while holding
the state lock, so one blocked line could hold up every change.

Lines now go into a queue in memory, written out by one thread. At its bound
(4 MiB; INFO and below may use half, WARN three quarters, ERROR all) a line is
dropped, counted in the new `ironbgpd_log_lines_dropped_total{reason}` and
reported in the log once the reader is back. `ironbgpd_log_queue_bytes` shows
how much waits. The per-route lines of a batch wait for a reader that is slow
but reading, as before. A stop, a failed start and a panic in `main` wait up to
2 s for the last lines to be read. SIGKILL or an abort can now lose lines that
had been logged and not yet written.

The summary, and the other lines that could simply be moved, are logged with
the state lock released. `ironbgpd check` and `sidecar` still write directly;
an answer that cannot be printed is now exit status 1 with the reason, not a
panic.

Tests: `tests/stalled_log_reader.rs` (the real binary on a pipe that is
stalled, slow or closed), `log_queue_tests.rs` (the queue's contract), and a
probe that checks lines are logged with the state lock released.
