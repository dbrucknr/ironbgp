## Docs: seven daemons compared, taking tables in and sending them (#669)

`HEADTOHEAD.md` has results for 2026-12-24, with OpenBGPD and RustyBGP measured
for the first time and the outbound mode's first results. ironbgpd uses the least
memory of all of them, is the fastest at taking in one full table and is level
with BIRD at sending 1M routes. RustyBGP is faster with four and eight peers.
Holo stopped with a panic on full tables.
