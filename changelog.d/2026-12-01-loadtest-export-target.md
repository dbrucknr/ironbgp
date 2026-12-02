## 2026-12-01 (pathvector-loadtest: the export scenario dumps to a peer that needs the table)

`export` flipped loader 1's export policy to accept and expected its
Adj-RIB-Out to fill with the Loc-RIB. A peer is never sent the prefixes it
is itself best for, and after `teardown` and `reconverge` loader 1 holds the
older routes, which the daemon prefers between otherwise-tied eBGP routes,
so it was best for every prefix and nothing was sent. The scenario reported
a size mismatch on every run and never exercised a full dump.

It now exports to the loader that is best for the fewest prefixes and
expects the Loc-RIB minus that loader's own best routes. Doing so is what
showed the 61.7 s lock hold and the outbound channel overflow above.
