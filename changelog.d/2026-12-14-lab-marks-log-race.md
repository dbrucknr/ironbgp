## 2026-12-14 (ironbgp-lab tests: replace marks.log whole, as the exporter polls it)

`a_marks_log_that_cannot_be_replayed_stops_the_run_until_it_can` failed once
on main's MSRV job (run 49377869772): `/cycles` judged no marks instead of
the two the test wrote. The test replaced `marks.log` with `std::fs::write`,
which truncates the file before writing it. If the exporter polled between
the two steps, it replayed an empty `marks.log`, which is valid because no
marks were made. The run was then judged with no marks, and `marks.log` is
not read again for a run once it is replayed. The exporter was right; the
test let it see a state the test did not mean.

The tests now replace `marks.log` whole, by rename, as they already did for
the sender and sink logs. The root-only path of
`an_unreadable_marks_log_stops_the_run_until_it_reads` swaps a link to a
directory for the file by rename, instead of removing the directory first.
The new test `a_marks_log_read_half_written_is_replayed_without_its_marks`
makes the race certain by truncating, waiting for the exporter's replay and
then writing. It shows the CI failure's `[]`.
