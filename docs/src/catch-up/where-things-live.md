# Where things live

Each question has one document that answers it. This book links to them and
does not copy them, so they stay the single source of truth.

## Design and architecture

| Question | Document |
|---|---|
| How do the crates fit together? Inbound and outbound route paths, session events, management plane, supervision, shutdown, key invariants | [ARCHITECTURE.md](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md) |
| Why was it built this way? | [DECISIONS.md](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md): numbered ADRs. Newer ones are at the end; numbers are not strictly in order |
| What must every change respect? | [ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/pathvector/blob/main/ENGINEERING_PRINCIPLES.md) and [AGENTS.md](https://github.com/dbrucknr/pathvector/blob/main/AGENTS.md) |
| What survives a restart? | [crates/pathvectord/PERSISTENCE.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md) |

## Status

| Question | Document |
|---|---|
| Can it be deployed, and what still blocks it? | [PRODUCTION_READINESS.md](https://github.com/dbrucknr/pathvector/blob/main/PRODUCTION_READINESS.md): the current assessment, blocking gates, and evidence recorded against each gate |
| Which RFCs are implemented, by which crate, and how completely? | [RFC_REQUIREMENTS.md](https://github.com/dbrucknr/pathvector/blob/main/RFC_REQUIREMENTS.md), one line per RFC, linking to each crate's `RFC.md` |
| What did the clause-by-clause audit find? | [RFC_AUDIT.md](https://github.com/dbrucknr/pathvector/blob/main/RFC_AUDIT.md) |
| What is deferred or planned? | [TODO.md](https://github.com/dbrucknr/pathvector/blob/main/TODO.md), [plans/](https://github.com/dbrucknr/pathvector/blob/main/plans/README.md), and open [issues](https://github.com/dbrucknr/pathvector/issues) |
| What changed recently? | [changelog.d/](https://github.com/dbrucknr/pathvector/tree/main/changelog.d) (not yet collected) and [CHANGELOG.md](https://github.com/dbrucknr/pathvector/blob/main/CHANGELOG.md) |

## The route-origination deployment

| Question | Document |
|---|---|
| What shape of deployment is being prepared, and its failure policy and latency targets? | [ROUTE_ORIGINATION_PROFILE.md](https://github.com/dbrucknr/pathvector/blob/main/ROUTE_ORIGINATION_PROFILE.md) |
| How is the pilot run beside the existing daemon, and rolled back? | [PILOT_RUNBOOK.md](https://github.com/dbrucknr/pathvector/blob/main/PILOT_RUNBOOK.md) |

## Testing and release

| Question | Document |
|---|---|
| Which kind of test should I write, and what does each layer cover? | [TESTING.md](https://github.com/dbrucknr/pathvector/blob/main/TESTING.md) |
| How do I set up, and what does `just ci` run? | [CONTRIBUTING.md](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md) |
| How is a release cut? | [RELEASING.md](https://github.com/dbrucknr/pathvector/blob/main/RELEASING.md): push a `v*.*.*` tag; `.github/workflows/publish.yml` builds the image and binaries |
| How fast is it? | [Performance and comparisons](../performance/index.md) |

## Commands for a quick status check

```sh
gh pr list --state open                       # what is in flight
gh issue list --state open --limit 50         # what is known to be wrong or missing
gh run list --workflow ci.yml --branch main --limit 5   # is main green?
ls changelog.d/                               # changes since the last collection
grep -n '^## ADR-' DECISIONS.md | tail        # the newest decisions
git log --oneline --first-parent origin/main -20        # recent merges
```
