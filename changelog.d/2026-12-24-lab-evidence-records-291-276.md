## 2026-12-24 (ironbgp-lab, CI: evidence records and the lab in CI — issues #291, #276)

Every run of the block lab, the route judge and the soak now ends with `record.json`, one small
file of the same form (schema `ironbgp-lab.record/1`): commit, image, topology hashes, router and
its version, host, every assertion's outcome, latencies and resource use, and the SHA-256 of every
evidence file. A run whose record is incomplete or invalid fails. Assertions and scenarios have
versions, and results of different versions are never counted together.

`just lab-records` says, for a commit, which scenarios passed against which routers, by category,
and which have no record. Records are kept as one file attached to the release they are about, and
raw files may be deleted (ADR-118). `ironbgp-lab record --dir` makes a record again from a run's
files, judging a soak again first.

The formats the runs already wrote are unchanged, but `results.json` of the block lab also lists
the assertions it declared. A soak made before this change can still be judged again; it cannot
have a record.

CI's End-to-end job runs ten block-and-unblock cycles against FRR and a run with a killed probe
sink, which must fail, and uploads the evidence of both whether the job passes or not. The lab's
README now says that macOS is not supported, and what is known about it.

New faults `incomplete-record` and `invalid-record` in `just lab-controls` show that a run whose
assertions all pass fails without a whole, valid record.

The soak no longer fails for ironbgpd's "management requests refused: too many in progress". Its
bursts cause it on purpose, and a request that is never taken still fails `soak.complete`.
