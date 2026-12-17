## 2026-12-17 (ironbgp-rib tests: the crate's cargo-mutants survivors — issue #617)

`cargo mutants -p ironbgp-rib` at ef41d30a left 85 mutants that no crate test
caught, and 4 that timed out. The 4 timeouts already failed crate tests before
they hung. Against the tests of `ironbgpd` and `ironbgp-session` as well, 23
more were caught. 30 are equivalent or harmless (debug text, diagnostics,
memory hysteresis, fast paths, code reached only with a hand-made control on).
The other 33 now have tests in the crate, whose expected values come from the
types' documented contracts and the RFCs:

- `GrowingTable`: a split while the directory is two bits deeper than the
  segment renames exactly that segment's slots (the module invariant, checked
  directly), which uniform hashes never reach at test sizes; churn at a steady
  size rebuilds a mostly deleted segment in place and never splits it; the
  growth and split counters; `insert`, `clear` and `values`.
- `RareAttrsInterner`: the documented sweep policy on both sides of 1,024
  entries and of the operation count, and a large release giving back table
  space.
- `AdjRibOut`: `contains`, and `AS_PATH` sharing between routes whose
  attribute sets differ.
- `LocRib::best_win_counts_consistent`: negative controls for the audit that
  other tests rely on.
- `CanonicalNlri`'s order, `Staleness::is_stale`, `EffectiveRouterId::is_known`,
  `next_hop_required`, the shared empty `AS_PATH`, and clearing empty large and
  extended community lists without copying.

No test showed the code wrong. Test-only change.
