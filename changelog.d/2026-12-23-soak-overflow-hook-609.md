## 2026-12-23 (ironbgp-loadtest: the soak's batch hook fills a queue itself — issue #609)

The required hook `batch-larger-than-update-channel` sent one batch of 1000 distinct routes to peers
that were all reading, and failed the run if no queue happened to fill. That depends on how fast the
peers read, so it failed on a correct daemon: 3 of 12 `--reproduce` runs here.

One observer now stops reading first, and changes are made until its queue is full and nothing
leaves it any more. The batch then has to reach the reading observers meanwhile, and the stopped one
once it reads again, on the session it had, with nothing left pending.

A hook that never reached the state it is for now reports `NOT MET` instead of `FAIL`
(`PRECONDITION NOT MET`, exit 2, with `--reproduce`). A required one still fails the run. The table
dump hook uses it too, but still relies on the load to fill the queue.

Controls: a daemon that drops pending work at a full queue fails the hook, and a run that may not
fill the queue ends `NOT MET`. `distinct_batch_verdict` has unit tests for both, for a session that
is reset and for a reader that misses routes; a broken contract is a failure even if no queue was
full.

The hook `stalled-peer-closed-by-send-hold-timer` allowed the daemon 480 s and a 30 s margin to
close a peer that stopped reading. The daemon looks for acknowledgements every 60 s and is
documented to take up to 540 s (ADR-067), so the hook failed on a correct daemon in 3 of 3 smoke
runs. It now allows the documented bound and the same margin.
