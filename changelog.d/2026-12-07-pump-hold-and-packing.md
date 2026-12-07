## 2026-12-07 (pathvectord: pump holds end within their time; a dump's UPDATEs go out full — ADR-068)

In a release build the pump's lock holds ran past their 2 ms budget (p99
2.06–2.15 ms, 1.8–5.1 % of holds past 2.05 ms): the clock was read every 64
units of work and only ended a hold once the time had passed, and a window's
attribute grouping ran unpaced after the last reading. Now every kind of work
is paced (walk visits; each decision, its Adj-RIB-Out lookup and its attribute
encoding; each UPDATE handed over), the clock is read every 16 units, and each
reading predicts the next so a hold stops before its time. Pump hold p99 is
now 1.99–2.02 ms and 0.01–0.05 % of holds pass 2.05 ms, by up to 0.35 ms; each
such hold examined was the kernel's (page faults on first writes to the
Adj-RIB-Out, interrupts, or the thread descheduled).

A dump's UPDATEs carried 623–678 prefixes where 813 fit, because each hold
flushed its last, part-filled UPDATE. A new flush rule holds that UPDATE back
for the next hold to fill, but never a later change, never the oldest pending
prefix, never past the walk's end or ahead of End-of-RIB; and the walk marks
only what its hold can then send in whole UPDATEs, so nothing marked waits for
a later hold with its entries out of the cache. UPDATEs fall 17–20 % for a
dump of 1M or 3M routes and 38 % with changes during it. At 3M routes to 8
receivers the send takes 1.5–6 % longer (a quarter more, shorter holds, and
dearer Loc-RIB lookups in the walk); at 1M routes or one receiver, no longer.

`outbound_packing_tests` decodes every UPDATE of a dump (with changes, and
with RFC 8654 Extended Messages) and checks it against RFC 4271 §4.3's layout,
the size limit, no repeated prefix, the peer's final table and End-of-RIB's
place; it counts UPDATEs against the fewest the layout allows, the work done
between clock readings, the prefixes built twice and what a pump leaves walked
but unsent. Each check has a mutant that fails it.
