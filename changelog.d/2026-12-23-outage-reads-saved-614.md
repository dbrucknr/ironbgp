## 2026-12-23 (ironbgp-lab: the router's reads during an outage are saved with the run — issue #614)

The judge reads the router's table while the session is down and decides `judge.gr.retained.*` from
it, but kept the read only in memory. `ironbgp-lab rejudge` therefore had none, and reported the
verdict as "recorded pass, now absent" for every Graceful Restart run with an outage.

Each read is now saved as the router printed it (`router/outage-<n>-…`, at FRR and vJunos), and
`outage-reads.json` lists the reads with their times. `rejudge` parses them with the code the run
used. A saved table that is missing or damaged fails the verdict and is named; a run from before this
change is still judged without it, as before, and says so. XRd is unchanged: its table is its BMP
stream, read at the end.

Tests: `a_saved_outage_read_is_judged_again_as_it_was` compares the verdict, reason and detail for a
run that retained its routes and one that lost one, then alters and removes a saved table and
requires the verdict to change.
