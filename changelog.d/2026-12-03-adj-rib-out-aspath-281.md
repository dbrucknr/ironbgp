## 2026-12-03 (pathvector-rib, pathvectord: share the exported AS_PATH and pre-size the Adj-RIB-Out — issue #281)

**Shared `AS_PATH`.** `AdjRibOut::insert` stored a separate copy of the
exported `AS_PATH` for every route. That came to about 184 B per route per
peer, although a table exported with one attribute set carries a single path.
The copy came from `strip_confed_segments`, which allocated a new path on
every insert even when there was nothing to strip.

The function now strips only when the path has a confederation segment. It
still always strips one toward a peer outside the confederation (RFC 5065
§4.1 (c)(1), §5). A stored route whose path equals the previous one's now
shares that `Arc<AsPath>`.

**Pre-sized table.** The new `AdjRibOut::reserve` and `AdjRibOut::capacity`
let a table be sized up front. When a session is established, its new
Adj-RIB-Outs reserve room for the Loc-RIB. This happens after the previous
session's tables are freed, so the initial dump does not grow the hash table
step by step.

**Results.** At 3M routes with 4,096-octet messages
(`pathvector-stress/results/2026-12-03-adj-rib-out-aspath.md`):

- with 1 receiver, steady RSS falls from 2,745 to 2,190 MiB, and the run's
  peak, including a session reset, from 3,302 to 2,246 MiB;
- with 2 receivers, steady RSS falls from 3,784 to 2,705 MiB, and the peak
  from 4,110 to 2,761 MiB.

**Tests.**

- A wire test checks that the UPDATEs built from the stored routes of a
  fixed export are byte-identical to those recorded on `main`. The export
  includes a route learned with an `AS_CONFED_SEQUENCE`.
- Unit tests cover:
  - sharing equal paths (`Arc::ptr_eq`);
  - unequal paths;
  - a stripped path not shared with its input;
  - no stripping toward internal peers;
  - copy-on-write independence;
  - `reserve`.
- A daemon test checks the reservation at Established and again after a
  reset.

The RFC 5065 citation for confederation stripping now names §4.1 (c)(1) and
§5. §5.1 covers NEXT_HOP.
