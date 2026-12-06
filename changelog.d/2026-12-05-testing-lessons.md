## 2026-12-05 (docs: testing lessons log)

New `TESTING_LESSONS.md` records eight mistakes this project's tests actually
made in December 2026: one-off failures that were real bugs (#440, #446,
#447), assertions that could not fail (#442, #444, #445), choosing equality for
the property under test, test peers that sent no KEEPALIVEs,
wall-clock bounds under load, released ports, sleeps standing in for
ordering, and an unchecked design premise (#344). Each entry has the rule,
the real case and a review check. `AGENTS.md` and `ENGINEERING_PRINCIPLES.md`
point to it; `TODO.md` lists ways to enforce four of the entries in code.
