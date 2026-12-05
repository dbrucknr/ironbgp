# Start here

This is the maintainer handbook for [pathvector](https://github.com/dbrucknr/pathvector),
a BGP implementation in Rust. It is for finding the command you need and for
getting back up to speed after time away. It is not the specification of the
daemon: the documents in the repository are, and this book links to them
rather than copying them.

## Coming back after a while?

1. Read the [changelog fragments](https://github.com/dbrucknr/pathvector/tree/main/changelog.d)
   added since you left (newest names sort last), then
   [`CHANGELOG.md`](https://github.com/dbrucknr/pathvector/blob/main/CHANGELOG.md)
   for anything already collected.
2. Check the [current assessment](https://github.com/dbrucknr/pathvector/blob/main/PRODUCTION_READINESS.md#current-assessment)
   and the blocking gates in `PRODUCTION_READINESS.md`.
3. Skim the newest ADRs at the end of
   [`DECISIONS.md`](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md).
4. Look at open issues and pull requests:

   ```sh
   gh issue list --state open
   gh pr list --state open
   ```

5. Run `just ci` once to warm the build and confirm your toolchain still works.

## Where to go next

| I want to… | Page |
|---|---|
| Find a command quickly | [Cheat sheet](commands/README.md) |
| Run one test, or the same lint CI runs | [Build and test](commands/build-test.md), [Lint](commands/lint.md) |
| Run the Docker end-to-end suite | [End-to-end tests](commands/e2e.md) |
| Measure performance | [Benchmarks and harnesses](commands/benchmarks.md), [Performance results](performance.md) |
| Start the daemon and talk to it | [Running the daemon and CLI](commands/daemon-cli.md) |
| Open and land a pull request | [Maintainer workflow](workflow.md) |
| Find which crate does what | [Crate map](catch-up/crates.md) |
| Find decisions, readiness, RFC status | [Where things live](catch-up/where-things-live.md) |

## Rules that apply to every change

- Read [`ENGINEERING_PRINCIPLES.md`](https://github.com/dbrucknr/pathvector/blob/main/ENGINEERING_PRINCIPLES.md)
  and [`AGENTS.md`](https://github.com/dbrucknr/pathvector/blob/main/AGENTS.md)
  before planning a change. Protocol behaviour is implemented and tested from a
  fresh read of the RFC text, not from memory.
- Changelog entries go in `changelog.d/`, never directly in `CHANGELOG.md`.
- The repository is public. Keep host names, user names, local paths and
  details of any deployment out of code, docs, results and commit messages.
