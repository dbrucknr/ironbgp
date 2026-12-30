## 2026-12-22 (ironbgpd tests: the slow-reader log test checks that its reader read — part of #253)

`a_slow_reader_gets_every_line_up_to_the_last_of_a_stop` failed once in CI with
lines dropped. The daemon was right: under back-pressure it stops waiting for
a reader that takes nothing for a second (ADR-094), and on a loaded runner the
test's own reader, or the machine, had stopped that long. Freezing the test
process for 1.5 s reproduces it; 0.6 s does not. The test now records its
reader's longest gap between reads and how late a 10 ms watchdog wakes, and
runs again (at most three times) only when lines were lost and one of them
reached 500 ms. Lines lost without such a stop still fail it, as do a torn
line or a failed stop in any run. Controls: with both measurements blinded the
freeze fails the test; a daemon that gives up after 1 ms fails it at once.
