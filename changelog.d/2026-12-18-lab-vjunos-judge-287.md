## 2026-12-18 (ironbgp-lab: the route-by-route judge at Juniper vJunos-router — issue #287)

`ironbgp-lab judge --router vjunos --router-image <tag>` (`lab/vjunos-judge`)
runs the FRR judge's scenarios, ledger, session capture and verdicts against
Juniper vJunos-router. The router is read in Junos's own JSON over SSH: the
routing table, the routes as received before the import policy, and the
forwarding table. A reply that does not hold as many routes as Junos's own
header counts fails the run.

Two more verdicts per family: `judge.installed` (the forwarding table discards
exactly the accepted routes) and `judge.forwarding` (pings through the router:
blocked addresses do not answer, unblocked ones do). New negative controls:
`keep:N` leaves routes nobody wants at the router, and `short-read:1|2` cuts
the router's reply or takes one route out of it. The README records how Junos
behaves as a Graceful Restart helper.

The vJunos image is the user's own and is never committed or used in CI.
