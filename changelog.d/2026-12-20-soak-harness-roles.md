## 2026-12-20 (PR-6: one release-gate soak, `lab/soak`; the loadtest soak's inactive workflow removed)

`PRODUCTION_READINESS.md` PR-6 and `tools/ironbgp-loadtest/README.md` both
described a 24-hour release-gate soak, so which soak the gate meant was
unclear. PR-6 now names `lab/soak` (`just lab-soak`) as the release-gate
soak. `ironbgp-loadtest`'s `soak` (`just soak`) stays: it covers the
multi-peer exit criteria that `lab/soak` does not (malformed-peer isolation,
RPKI changes, a slow outbound peer, several peers), and its recorded failing
workloads (`fixtures/`, re-run with `--reproduce`) are what the learning labs
and `config_examples_tests` use.

- Removed `tools/ironbgp-loadtest/ci/` (`soak-workflow.not-active.yml`,
  `run-bounded.sh`, its README): a proposed workflow that never ran.
- The loadtest README and PR-6 no longer list #164 and #237 as outstanding:
  both issues are closed, and their hooks are required.
