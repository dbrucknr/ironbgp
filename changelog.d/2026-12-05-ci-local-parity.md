## `just ci` runs the fuzz lockfile check and the e2e lint; `just stress-tests` added

- `just ci` now also runs `fuzz-lockfile` (CI's "Fuzz lockfile is current" step) and
  `lint-e2e` (CI's "Lint pathvector-e2e" step). A stale `pathvector-fuzz/Cargo.lock`
  previously passed `just ci` and failed CI. The recipe's comment no longer claims
  "green here = green on push"; it names the jobs it covers and the ones it leaves out
  (e2e, fuzz smoke, coverage).
- `just stress-tests <filterset> [count] [load]` runs matching tests `count` times
  (default 50), optionally with every core kept busy. It builds first, then adds the
  load. The timing-dependent tests found so far failed only under load or on slow
  runners.
