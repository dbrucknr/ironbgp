## 2026-12-02 (pathvector-stress: `capacity` harness for large origination with receiving peers)

New `capacity` binary (`just capacity`): pathvectord and GoBGP 4.12 originate
1–4M IPv4 prefixes with identical attributes through their APIs and advertise
them over eBGP to one or two BIRD receivers. Phases: origination, advertisement
to the receivers, bursts on the full table, a session reset with the other
peer checked for disturbance, and (pathvectord) restart and replay through
`CompleteReplay`. Every verdict is read from the receivers' own tables; a
count that does not reach its target, an unexpected session drop or low host
memory fails the run. First results: a pathvectord table dump that needs more
than 256 UPDATEs resets the session (issue #281), which with 4,096-byte
messages is any table above about 208,000 such routes.

Each report opens with the run's context (commit, CPU, RAM, kernel, OS,
Docker version, image tags). Recorded runs are kept in
`pathvector-stress/results/`: one report per run, with its context, commands
and limits, and `capacity.csv` with one row per scenario so later runs can be
compared; the first is the 2026-12-02 run at 100k–4M routes.

The receiver verdicts are judged from the recorded time of each reading: a
first full reading after the deadline fails, a receiver that is full must
keep its count and session until every receiver is full, and the reset
phase's isolation check fails on failed or missing readings of the other
receiver instead of passing. Each reading is stamped with when it was
launched and when it returned: deadlines use the return time, a coverage
gap runs from one reading's launch to the next one's return, and reported
times stay on the launch time. The origination wait bounds each query of the
daemon's table by the time left and fails on a matching answer that arrives
after the deadline; setup and counter queries are bounded too. Fixed-time unit tests cover each case and run in `cargo test`, including
one through the real polling path with an observer that answers after the
deadline. The daemon under test is owned by a guard from the moment it is
started, so a failed setup step kills and reaps pathvectord, or removes the
GoBGP container, instead of leaving it running for the next run. After a
reset or restart, BIRD's update counter is read before the action, so the
resend check no longer depends on polling catching the old session. A
memory-guard trip or daemon exit after the last wait now fails the run.
