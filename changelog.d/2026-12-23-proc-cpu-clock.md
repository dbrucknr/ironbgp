## 2026-12-23 (headtohead: the CPU reader's test no longer assumes an idle core)

`proc_cpu_reports_cpu_a_process_burned` (#718) required a child spinning for 0.5 s of wall time to
be charged at least 0.3 s of CPU. On a busy runner a correct reader fails that: sharing one CPU
with three other processes, the child was charged 0.12 s. The test now burns 0.3 s by the kernel's
own CPU clock (`CLOCK_PROCESS_CPUTIME_ID`) and requires the reader's figure to agree with that
clock before and after, whatever the wall time (TESTING.md lesson 5). `a_wrong_cpu_reader_is_caught`
is its negative control: a reader stuck at one figure, and one that misreads the tick.
