## 2026-12-16 (ironbgp-types, tooling: cargo-mutants configuration and the first crate's survivors — issue #617)

`cargo mutants -p ironbgp-types` left 51 mutants that no test caught. 33 were
in `kani_proofs.rs`, which only Kani compiles. Two are equivalent mutants: a
`|` that is a `^` on operands with no common bit (`Community::from_parts`), and
the length switch between the two dedup strategies in `LargeCommunities`, which
give the same result. The other 16 had no test in the crate. Eight of them
were caught by other crates' tests; the other eight (the `AS4_PATH`
reconstruction count and join, both `is_empty`s, `clear`, the allocation check
and `SpeakerAsn`'s `Display`) survived every test in the workspace. All 16 now
have tests in the crate whose expected values come from the RFCs, not from the
code:

- `AsPath::reconstruct_with_as4_path`: counting down across a whole segment
  and joining the prepended AS numbers to the `AS4_PATH` sequence (RFC 6793
  §4.2.3, RFC 4271 §5.1.2 and §9.1.2.2).
- `AsPathSegment::is_set`, `AsPath::contains_as_set`, and `is_empty` for a path
  of zero-length segments (RFC 4271 §4.3, RFC 5065 §3).
- `Community::is_no_export_subconfed` and `is_blackhole` against the RFC 1997
  and RFC 7999 §5 values and their neighbours.
- `LargeCommunities::clear`, iteration by reference, and keeping the
  allocation when there is no repeat to drop.
- `Display` for `SpeakerAsn` and `ReservedAsZero`.

No test showed the code wrong. The new `.cargo/mutants.toml` runs the tests
with nextest, excludes `kani_proofs.rs` and the harness crates (`ironbgp-e2e`,
`ironbgp-stress`, `ironbgp-mrt`, `ironbgp-loadtest`, `ironbgp-fuzz`), and lists
the two equivalent mutants with their reasons. With it, the crate has no
survivors. The mutation-checks docs describe how to run the tool and triage
its results.
