## 2026-12-20 (ironbgpd: after a panic with the log queue's lock held, the exit flush could lose the last lines)

ADR-098 says the log goes on after a panic, including one on a thread holding the log queue's lock;
the queue recovers the poisoned lock. But its waits used `Condvar::wait_timeout_while` and
`Condvar::wait_while`, which return at the first wake-up once the lock is poisoned, whatever the
condition says: each wait in their loop returns the poison as an error, and `?` ends the loop. So
from then on a flush (at `log_output::exit`, when `main` unwinds, and the panic hook's 100 ms wait)
ended as soon as the writing thread took the lines or wrote one chunk of them, and reported success.
The process then exited with the rest unwritten. The queue now waits with a loop of its own that
re-checks the condition after every wake-up, poisoned or not.

Found as a one-off CI failure of
`panic_hook::tests::where_the_log_cannot_take_it_the_line_is_on_standard_error` (the `locked`
scenario lost `the log goes on`). With every core kept busy it failed 21 times in 300 runs, and 0
in 300 with the fix. A 20 ms delay injected between taking a batch and writing it made
that test fail 8 times in 10; with the fix, 10 of 10 passed. Regression test:
`log_queue::tests::after_a_panic_with_the_lock_held_a_flush_still_waits_for_the_lines`, which fails
on the old wait. Nothing in the daemon is known to panic with that lock held today.
