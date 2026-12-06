## 2026-12-06 (pathvectord: an origination batch is applied in bounded holds, so a single change is not held up by it — ADR-064, part of #281)

`OriginateRoutes` and `WithdrawOriginatedRoutes` applied a whole batch, up to
4 MiB of entries (about 144,000 routes), in one hold of the state lock. A
single change made meanwhile, such as a block, waited for all of it: 147 ms
during a batch of the largest size in a release build, 28 ms during one of
1 MiB.

- A batch is now checked whole, then applied in request order in holds of at
  most 4,096 entries or 2 ms, like the outbound walk (ADR-022). The lock is
  first come, first served, so a single change waits for one hold of a batch,
  whatever its size: at most 13.9–15.9 ms during a batch of the largest size,
  3.4–4.5 ms during one of 1 MiB (three runs each).
- The `EXACT` next-hop check of a batch runs in holds of the read lock with
  the same limits (`grpc_originate_batch_check`), and still refuses the whole
  batch before any entry is applied.
- **Behaviour change:** a batch is no longer atomic to readers. A listing, a
  `WatchRoutes` stream or a peer can see its first entries before the rest,
  and a concurrent change to a prefix the batch also names is replaced by the
  batch's entry or replaces it, whichever is applied later. An answered batch
  is applied whole. A cancelled call may have applied its first entries and
  no others. A batch under way when the daemon begins to shut down stops and
  fails with `UNAVAILABLE`, naming how many of its first entries were
  applied.
- **A refusal reaches the client.** A refused origination request is answered
  with a message of at most 1 KiB: the number of problems, the first that
  fit, and how many are not shown. Before, a 4 MiB batch of conflicting
  entries was refused with a message of megabytes, and a tonic client got
  `RESOURCE_EXHAUSTED` ("h2 protocol error") instead of `INVALID_ARGUMENT`.
- Each hold is one sample of `pathvectord_state_lock_hold_seconds{kind}`
  (`grpc_originate_batch`, `grpc_withdraw_batch`, `grpc_originate_batch_check`).
- Tests: the largest batch and one a quarter of its size, with every hold
  traced and a single change waiting through at most one hold of bounded work
  (with a negative control applying the batch in one hold); a property test
  against a model of per-prefix last-writer-wins, down to one entry a hold;
  shutdown and cancellation part way; and an end-to-end test against the
  daemon binary that fails on the previous code.
