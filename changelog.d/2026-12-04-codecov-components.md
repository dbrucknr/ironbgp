## 2026-12-04 (ci: Codecov components and patch coverage)

Codecov reported one number for the whole workspace, so adding the soak and head-to-head
benchmark tooling lowered it from about 98% to about 92% although daemon coverage did not
change. A new `codecov.yml` reports two components, the product crates (daemon, CLI,
libraries) and the test tooling crates, and the headline `codecov/project` status and the
README badge now track the product crates only. Tooling coverage is still uploaded, under
an informational `codecov/project/tooling` status. The coverage job now also runs on pull
requests, and `codecov/patch` reports coverage of each PR's changed lines; it is
informational and never fails. Rationale in DECISIONS.md ADR-031.
