## 2026-12-08 (pathvectord: no hold grows a table of the table's size; teardown and flush bounded — ADR-071)

A hash table that ran out of room moved every entry into a new one in the
insert that found it full. At 3M routes that was a 62 ms hold for the
Loc-RIB, and 1.7 s when eight peers' tables grew in the same management
batch hold. The tables that grow to the size of the table (the Loc-RIB,
each Adj-RIB-In and Adj-RIB-Out, each session's queue of changes, and each
peer's MRAI stamps) are now extendible hash tables: a directory of small
segments, of which a full one is split in two. No insert moves or allocates
more than one segment, whatever the size of the table. The Adj-RIB-Out is no
longer reserved for the whole table when a dump starts.

A session's teardown looked at every prefix of the Loc-RIB for the peer's
routes: 50–55 ms per peer at 3M routes, even for a peer that had sent
nothing. It now looks only where the peer's Adj-RIB-In says its routes are,
and not at all for a peer with none. The peer's Adj-RIB-In, MRAI stamps and
outbound queue are freed off the state lock.

An event batch's flush pumped each session with buffered decisions for a
hold's budget of its own, so eight sessions pumped for eight. They now share
one, and a session the budget does not reach gets a turn of its own.

Segments are allocated and freed as tables grow, and jemalloc returned freed
pages to the kernel inline, in whichever lock hold allocated next (up to
28.5 ms of system time in one hold at 8 receivers). The daemon's allocator now
purges on background threads (`tikv-jemallocator` feature
`background_threads`). At 3M routes, 1 and 8 receivers, every pump hold is
now at most 2.33 ms, and every management batch hold 2.46 ms (1.8 s before).
The phases take 5–14 % longer.

Still unbounded: the teardown of a peer that sent N routes withdraws them in
one hold, O(N) (out of the first deployment's profile, where peers send
nothing).
