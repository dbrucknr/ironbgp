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
- **Changes during a walk.** During the initial walk, a change ahead of the
  cursor is left for the walk to send as it then is. A change behind the
  cursor is a later change, as before. Re-evaluation and refresh passes mark
  every change, withdrawals included.
- **End-of-RIB.** It goes once the initial walk has visited the last prefix
  the table had when the walk began, and every prefix it marked has been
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
  and one where a refresh joins the current walk at its cursor.
- **200,000-route dump against a loopback peer.** No hold exceeds the bound
  plus a stated tolerance, and a writer on another thread never waits longer
  than that. A block and unblock made mid-dump reach the peer before
  End-of-RIB. The same check fails when a walk step visits the whole table in
  one hold, as before.
- **Both families.** A test checks that both families' later changes are
  served during a walk, at room sizes that are multiples of the share cycle.
