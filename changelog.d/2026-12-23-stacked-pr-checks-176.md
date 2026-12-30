## 2026-12-23 (CI: stacked and retargeted pull requests get checks — issue #176)

CI ran only for pull requests into `main`, and not when a pull request's base
changed. So a stacked one had no checks, and could reach `main` that way once
its parent merged: #728 merged with no pull request run at all. `ci.yml` now
runs for a pull request into any branch. A new workflow, `ci-base-changed.yml`,
calls it again when the base changes, and shows the results as
`Base changed / ...`. Editing a title or description adds one skipped check and
neither re-runs, cancels nor replaces the real ones.
