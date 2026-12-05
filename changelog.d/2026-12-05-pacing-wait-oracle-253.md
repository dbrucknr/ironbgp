## 2026-12-05 (pathvectord tests: the large-dump lock test bounds work and waits, not wall-clock time — issue #253)

`no_hold_of_the_state_lock_during_a_large_dump_outlasts_its_bound` failed
on `main` after #440 ("a management write waited 0.0434 s; bound 0.042 s").
It measured wall-clock time. On a loaded machine, that includes time the OS
keeps a thread off the CPU, which is not the daemon's work. With every core
busy (`just stress-tests ... load`), it failed 11 of 12 runs. Waits ran up to
2.9 s.

Two more defects in the test:
- **The hold check was vacuous.** The test read the histogram's samples
  twice, and `metrics_util`'s `Snapshotter::snapshot` drains histograms. The
  second read, which the hold assertion used, was always empty. In the CI
  failure the printed `outbound_pump` maximum was 46 ms, over the 42 ms
  bound, and the check still passed.
- **The test peer sent no KEEPALIVEs.** A dump that outlasted the 90 s hold
  time under load ended with Hold Timer Expired. The daemon was right to
  close it (RFC 4271 §4.4).

The test now traces the state lock's holds with `lock_timing::trace`, a
test-only record of each hold. It records the holding thread's CPU time
and, on Linux, the time the thread was blocked (from `schedstat`). The test
checks three things:
- No hold does more than `HOLD_TIME` + 40 ms of work, measured in CPU time.
- A management write waits through at most one of the event loop's holds.
  This is counted from the trace: the holds that began while the write was
  queued.
- The block and unblock calls also wait through at most one hold each.

So "a writer waits for at most one bounded hold" no longer depends on a
real-time tolerance. Wall-clock and blocked times are printed, not bounded.
Under load, a pump hold that used 2.5 ms of CPU time was blocked for 179 ms.
The likeliest cause is a lock shared with a descheduled thread (the
allocator's or the kernel's), which a test cannot tell apart from the daemon
blocking.

Negative controls:
- `the_hold_bound_check_fails_against_a_one_pass_mark` now catches its
  whole-table hold by CPU time (0.5 s).
- `the_trace_checks_catch_what_they_bound` gives the checks a writer that
  was overtaken twice, and a hold over the bound. Both are caught. A hold
  that is long only in wall-clock time is not flagged.
- `lock_timing::tests::a_trace_separates_work_from_time_off_the_cpu` tests
  the trace itself.
