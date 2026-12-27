## 2026-12-27 (CI: cargo-mutants on a pull request's changed lines — issue #617)

Line coverage shows that a line ran, not that a test would notice it being wrong. Each pull request
that changes Rust code now has the lines it changed mutated, and the mutants that no test notices are
listed as warnings. The job is advisory: it fails only when it could not test. In BMP step 2, whose
changed lines were all covered, the same run by hand had found five gaps.
