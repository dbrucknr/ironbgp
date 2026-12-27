## 2026-12-27 (ironbgpd: changes that share no attributes go out as fast as they are built — issue #286)

How many prefixes an UPDATE will hold is guessed from the last ones sent. The guess came from the
table, and changes made later used it without correcting it. After a table whose routes share their
attributes (about 800 an UPDATE), a batch of changes that each had their own was built by the
hundred or thousand in every hold of the state lock, and 16 of them were sent. In a release build,
160,000 such changes took about 21 s; now they take 0.5 s.

Later changes have a guess of their own, and so have withdrawals that wait for a route that replaces
theirs. It is lowered when more were built than could be sent and doubled
when all that was built went and more waits, so a slow peer gets full UPDATEs again. A single
change, which goes alone, does not lower it, so batches are packed as full as before. Tests count the
decisions built and the UPDATEs sent, not time.
