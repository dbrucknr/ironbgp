# Manual soak workflow (not active)

`soak-workflow.not-active.yml` is a proposed GitHub Actions workflow, kept
outside `.github/workflows/` so that it can be reviewed and does nothing yet. It
has one trigger, `workflow_dispatch`: no schedule and no pull-request run.

## Activating it

1. Move the file to `.github/workflows/soak.yml`. Pushing to that directory
   needs a token with the `workflow` permission; GitHub's web editor also works.
2. Merge it into the default branch. A `workflow_dispatch` workflow
   [can only be run once its file is on the default branch](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_dispatch).
3. Run it from the Actions tab, or:

```bash
gh workflow run soak.yml -f mode=smoke
```

```bash
gh workflow run soak.yml -f mode=long -f duration_secs=14400 -f require="164 281"
```

It has never run. Its YAML parses, and `run-bounded.sh` has been exercised with
a stand-in for the harness, not inside GitHub Actions.

## Limits

| | |
|---|---|
| Long workload | at most 18000 s (5 h), enforced by `run-bounded.sh` |
| Process | stopped 30 minutes after the workload time, still writing evidence |
| Job | `timeout-minutes: 355`, inside the [6-hour limit](https://docs.github.com/en/actions/reference/limits) of a hosted job |

**This is not the release soak.** The uninterrupted 24-hour (and longer) run is
a separate gate, run by hand on a dedicated machine; see
[the harness README](../README.md#c-release-gate-the-uninterrupted-soak).
