## 2026-12-22 (ironbgp-loadtest: head-to-head adds OpenBGPD, RustyBGP and Holo — part of #669)

`headtohead` now runs the inbound full-table workload against three more
open-source daemons, each pinned to its latest stable release: OpenBGPD 9.3
(portable, built from the release tarball), RustyBGP 0.2.0 (release binary,
queried with GoBGP's CLI) and Holo 0.9.0 (holod built from its tag, holo-cli
pinned to a commit of the same day). `just headtohead-images` builds them; the
Dockerfiles are in `tools/ironbgp-loadtest/headtohead/`. Each daemon's
configuration and every setting that differs from its defaults is explained in
`HEADTOHEAD.md`, including what Holo cannot be configured to match (it listens
on port 179 only, attempts a kernel installation for every best route, and its
by-key state lookups walk the Loc-RIB, so the harness gates them on its table
size).

Each simulated peer now prepends its own AS to every replayed AS_PATH, as a
real eBGP neighbour does (RFC 4271 §5.1.2), so every daemon runs with its
default first-AS check (RFC 4271 §6.3): FRR's `enforce-first-as` and
OpenBGPD's `enforce neighbor-as` are no longer turned off, and Holo, which
always makes the check, takes the table in. Paths are one AS longer, so
earlier results are not strictly comparable. The harness refuses to start if
a peer's route does not begin with that peer's AS.

A run now counts only if the daemon's table holds at least 99 % of the
distinct prefixes sent, so a daemon that discards the workload cannot read as
the fastest. A daemon process that exits during a run fails that run at once with the
crash as its cause, and a run that times out says how many sentinels the
daemon held; containers are kept until the harness removes them, so each run's
directory has the daemon's output in `daemon.log`. `--routes-per-peer N`
truncates every peer's table for a quick check that a daemon runs. The
configurations moved to `configs.rs` and the output parsers to `parse.rs`,
each with unit tests; the four daemons measured on 2026-12-11 keep exactly the
configurations they were measured with, which a test pins. No new figures: the
new daemons are measured later, on a quiet machine.
