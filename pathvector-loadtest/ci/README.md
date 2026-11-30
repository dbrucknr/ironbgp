# Soak workflow (not active)

`soak-workflow.not-active.yml` is the proposed GitHub Actions workflow, kept
outside `.github/workflows/` so that it does nothing until someone adds it.

| Trigger | Runs |
|---|---|
| `pull_request` into `main`, when the daemon or a crate it or the harness is built from changes | smoke, seed 236 |
| `workflow_dispatch` | smoke or a bounded long run, with a chosen or per-run seed |

There is no schedule. A failed check makes the harness exit non-zero, which
fails the job; the evidence is uploaded whether the run passes or fails.

## Activating it

1. Copy the file, unchanged, to `.github/workflows/soak.yml` and delete this
   copy. Pushing to that directory needs a token with the `workflow` permission;
   GitHub's web editor also works. The branch needs `run-bounded.sh`.
2. The pull-request run starts with the pull request that adds it.
3. A manual run is only possible once the file is
   [on the default branch](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_dispatch):

```bash
gh workflow run soak.yml -f mode=smoke
```

```bash
gh workflow run soak.yml -f mode=long -f duration_secs=14400 -f require="164 281"
```

It has never run. Its YAML parses, and `run-bounded.sh` has been exercised with
a stand-in for the harness, not inside GitHub Actions.

Because of the path filter, do not make this job a required status check as it
is: a pull request outside those paths would wait for it forever.

## Limits

| | |
|---|---|
| Long workload | at most 18000 s (5 h), enforced by `run-bounded.sh` |
| Process | stopped 30 minutes after the workload time (smoke: 30 minutes in all), still writing evidence |
| Job | `timeout-minutes`: 55 on a pull request, 355 by hand, inside the [6-hour limit](https://docs.github.com/en/actions/reference/limits) of a hosted job |

**This is not the release soak.** The uninterrupted 24-hour (and longer) run is
a separate gate, run by hand on a dedicated machine; see
[the harness README](../README.md#c-release-gate-the-uninterrupted-soak).
