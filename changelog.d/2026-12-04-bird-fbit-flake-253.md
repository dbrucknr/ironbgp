## 2026-12-04 (pathvector-e2e: the BIRD Forwarding State tests assert the bit BIRD received — #253)

`without_the_setting_a_planned_restart_flushes_at_bird` and
`with_the_setting_a_crash_still_flushes_at_bird` failed intermittently in CI. Each required BIRD to
log the removal of a kept block, and sometimes BIRD logged none.

With F clear, BIRD ends the restart as soon as the session is established, and a table prune then
removes the stale routes. If the daemon's updates for the kept blocks reach BIRD before the prune
runs, they replace the stale copies and nothing is removed. Which comes first depends on
scheduling, not on the daemon. Under load, the old tests failed 11 times in 60 runs. The daemon was
not at fault: BIRD received F clear in every run.

The tests now assert what decides the case (RFC 4724 §4.2), from two of BIRD's own records:

- **The bit itself.** `birdc show protocols all` lists it under "AF preserved:".
- **When BIRD ended the restart.** It ends at establishment, before "Got END-OF-RIB", if F is
  clear, and at End-of-RIB if F is set.

Instead of a fixed 3 s sleep, each test waits, up to 30 s, until BIRD has logged the end of the
prune that removes stale routes. A log missing any step fails the test. Whether a kept block is
removed is still printed as a measurement.

Results with a daemon image built from `main`, under load average 32–42:

- 0 failures in 150 runs of the three tests.
- In 5 of the 40 F-clear runs, no removal was logged, which is the case that failed before.
- Negative controls fail as expected. If the daemon sends F set to an F-clear test, the bit check
  fails, and so does the order check on its own. If End-of-RIB is not logged, the test fails at the
  deadline rather than passing on part of the log.
