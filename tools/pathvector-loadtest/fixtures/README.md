# Recorded failing workloads

One file per behaviour that failed against `pathvectord`, with everything needed
to run it again by itself: every workload parameter and the seed, the daemon
configuration and peer topology, what was expected, what was seen, the issue,
and the platform and daemon commit it was seen on. All addresses, AS numbers and
scales are synthetic.

```bash
cargo build --release -p pathvectord -p pathvector-loadtest
./target/release/soak --reproduce tools/pathvector-loadtest/fixtures/batch-larger-than-update-channel.toml
```

| Exit | Verdict | Meaning |
|---|---|---|
| 0 | `REPRODUCED` | still fails as recorded |
| 3 | `NO LONGER FAILS` | promote it (harness README, "Promoting an expected failure") |
| 0 / 1 | `PASS` / `FAIL` | once the hook is required, or given `--require` |
| 1 | `FAIL` | failed some other way, or the setup did not converge |
| 2 | `CANNOT RUN HERE` | for example the `fib_table` case outside Linux |

Peers are identified by source address, so `127.0.0.2`–`.9` must be bindable
(Linux; on macOS add `lo0` aliases). A seed fixes the operations, not their
timing.
