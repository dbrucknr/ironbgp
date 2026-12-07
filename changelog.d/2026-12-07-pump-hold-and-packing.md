## 2026-12-07 (pathvectord: pump holds end within their time; a dump's UPDATEs go out full — ADR-068)

In a release build the pump's lock holds ran past their 2 ms budget (p99
2.06–2.12 ms, longest 2.49 ms): the clock was read every 64 units of work and
only ended a hold once the time had passed, and a window's attribute grouping
ran unpaced after the last reading. Now every kind of work is paced (walk
visits; each decision, its Adj-RIB-Out lookup and its attribute encoding; each
UPDATE handed over), the clock is read every 16 units, and each reading
predicts the next so a hold stops before its time. Pump hold p99 is now
2.00–2.02 ms and holds past 2.05 ms fell from 2–3.7 % to 0.07–0.6 %; a few
holds per run still reach 2.26–2.73 ms, not yet explained.

A dump's UPDATEs carried 643–673 prefixes where 814 fit, because each hold
flushed its last, part-filled UPDATE. A new flush rule holds that UPDATE back
for the next hold to fill, but never a later change, never the oldest pending
prefix, never past the walk's end or ahead of End-of-RIB. UPDATEs fall 17–19 %
for a dump of 1M or 3M routes and 38 % with changes during it. With 8
receivers the send takes 5–7 % longer; with one, the same.

`outbound_packing_tests` decodes every UPDATE of a dump (with changes, and
with RFC 8654 Extended Messages) and checks it against RFC 4271 §4.3's layout,
the size limit, no repeated prefix, the peer's final table and End-of-RIB's
place; it counts UPDATEs against the fewest the layout allows, the work done
between clock readings, and the prefixes built twice. Each check has a mutant
that fails it.
