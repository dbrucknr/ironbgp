## 2026-12-03 (pathvectord, pathvector-rib: paced table walks with bounded state-lock holds — issue #281, part 3)

**What was wrong.** A session's initial update, an export-policy change and a
ROUTE-REFRESH each evaluated export policy for the whole table in one pass
under the daemon's write lock. At 3M routes that pass took seconds, and every
other peer's events and every management request waited behind it. A block
or unblock made at that moment waited for the whole pass.

**What it does now.**

- **Walks.** Each of these starts a walk per session and family. A walk is a
  cursor over the Loc-RIB in prefix order (address, then length), resumed in
  O(log n) from a new sorted index of the Loc-RIB's prefixes. It holds no copy
  of the table. The pump steps it a few UPDATEs ahead of what it sends, and
  evaluates export policy and updates the Adj-RIB-Out as each prefix is
  visited.
- **Bounded holds.** Every pump and walk step under the lock stops after
  4,096 prefixes or 2 ms, whichever comes first. It then asks the event loop
  for another turn through the existing room wake-up. Tokio's `RwLock` is
  first-in, first-out, so anyone already queued for the lock goes in between.
- **Changes during a walk.** Every change is sent as a later change, whether
  or not the walk has reached the prefix. A block made during a dump does not
  wait for the walk. During the initial walk, a changed prefix the walk had
  yet to reach is remembered, so the walk does not send it again. If its
  UPDATE is still pending when the walk arrives, it goes before End-of-RIB.
- **Sending is never starved by walking.** With anything pending to send, a
  walk step gets at most half of what is left of a hold, and an owed
  later-change turn goes before any step. A walk over routes the export
  rejects, or a re-evaluation that finds them unchanged, sends nothing, but
  later changes of both families still go out within a few holds.
- **End-of-RIB.** It goes once the initial walk has visited the last prefix
  the table had when the walk began, and every UPDATE it marked has been
  accepted (RFC 4724 §2, §4). Prefixes added beyond that point are later
  changes, so they cannot hold it back.
- **Follow-up passes.** A ROUTE-REFRESH or policy change during a pass is a
  follow-up pass from the start, never a resumption of the current one
  (RFC 2918 §4).
- **Sharing.** The 3:1 share between walked prefixes and later changes, and
  the per-kind rotation between families, are unchanged.

**New metrics:**

- `pathvectord_bgp_outbound_walk_prefixes_walked{peer,afi}`
- `pathvectord_bgp_outbound_walk_prefixes_remaining{peer,afi}`

Also:

- gRPC reads are now in the state-lock hold and wait histograms, as
  `kind="grpc_read"`, as are the remaining writers (`peer_add`,
  `peer_remove`, `replay_*`, `policy_forget`).
- The histogram buckets are finer around a few milliseconds.

**Tests.**

- **Model test.** The outbound model test adds:
  - bounded walk steps;
  - changes ahead of and behind the cursor;
  - a refresh oracle (everything held is re-advertised after the refresh).

  Two mutants fail it: one that leaves a change behind the cursor unmarked,
  and one where a refresh joins the current walk at its cursor. End-of-RIB
  is checked on the daemon's side: no other UPDATE goes once it is ready.
- **200,000-route dump against a loopback peer.** No hold exceeds the bound
  plus a stated tolerance, and a writer on another thread never waits longer
  than that. A block of a prefix the walk had yet to reach, and its unblock,
  reach the peer before End-of-RIB, behind what the connection had buffered.
  Two mutants fail these checks: one where a walk step visits the whole
  table in one hold, as before, and one where a change ahead of the cursor
  is left to the walk.
- **Both families.** A test checks that both families' later changes are
  served during a walk, at room sizes that are multiples of the share cycle.

**Capacity.** Against #379 on the same host (3 interleaved runs per build;
see `pathvector-stress/results/2026-12-03-outbound-walk.md`), at 3M routes:

- the longest state-lock hold during a dump fell from up to 5 s to 4 ms or
  less;
- a block made mid-dump returned from the API in 3 ms (p50) and reached the
  receiver in 1.7 s, against 2.9 s;
- the dump took 4.0 s, against 5.2 s;
- RSS after the dump was 143 MiB lower.

Part of #281; the PR-1 gate stays open.
