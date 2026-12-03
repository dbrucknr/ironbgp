## 2026-12-01 (pathvector-loadtest: End-of-RIB completion, daemon CPU, kernel install off)

`converge` waited for the Loc-RIB gauge to stop changing for 1.5 s, and
`reconverge` for the write-lock counters to go quiet. Both now send the IPv4
End-of-RIB marker after the table (RFC 4724 §2) and poll `get_peer` until the
daemon reports it processed, which, because one peer's UPDATEs are applied in
order, is when that loader's table has been applied. Each report gives every
loader's completion time and the aggregate prefixes per second.

Every window now reports the daemon's CPU time and average cores used (Linux,
from `/proc/<pid>/stat`). The generated config sets `fib_install = false`
unless `--fib-install` is given: unprivileged, every kernel install fails with
EPERM, is journaled, and is retried as a removal on the next start.
