## 2026-12-09 (pathvector: output into a closed pipe ends quietly — issue #432)

`pathvector route list | head` printed "failed printing to stdout: Broken
pipe" and exited 101 once `head` had its lines: Rust ignores `SIGPIPE`, so
the write failed with `EPIPE` and `println!` panicked. The CLI now writes
its output through `outln!` (`crates/pathvector/src/stdout.rs`), which
treats a closed pipe as the end of the output and exits with status 0 and
nothing on standard error. The status is 0, not the 141 of a process killed by
`SIGPIPE`, because the reader had what it wanted and a `set -o pipefail`
script should not fail. Restoring `SIGPIPE` would also need `unsafe`, which
the workspace forbids. Any other write error is reported on standard
error, and the CLI exits 1.

`tests/closed_pipe.rs` runs the binary against an in-process server
(`pathvector_client::test_server::spawn_gated_route_server`, `test-util`)
that answers only after the test has closed the pipe's read end, so the
first line is already a write into a closed pipe, whatever a pipe holds. It
covers `route list` and `watch routes` (an endless stream). Both exited 101
before the fix.
