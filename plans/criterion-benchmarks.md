# Plan: Criterion Benchmark Suite

## Motivation

pathvector is a BGP control-plane implementation. Control-plane work is inherently
low-throughput compared to data-plane forwarding, but predictable latency still matters:
a slow decision process delays convergence, and a slow outbound pipeline delays
advertisement to peers. We want concrete numbers on M2 Max hardware to answer three
questions before the system-level stress test:

1. How fast is `select_best` as the candidate set grows?
2. How does `LocRib::insert` scale with RIB size?
3. How does the outbound pipeline scale with peer count?

All results reported with three sizes and a Takeaway column (established convention).

## Benchmark targets

| Crate | Benchmark | Sizes | What to measure |
|---|---|---|---|
| `ironbgp-types` | `as_path_prepend` | 0 / 10 / 100 hops | Cost of prepend as path grows |
| `ironbgp-types` | `community_match` | 1 / 10 / 100 communities | Set lookup cost |
| `ironbgp-policy` | `policy_evaluate` | 1 / 10 / 50 terms | Term evaluation per route |
| `ironbgp-rib` | `select_best` | 2 / 10 / 100 candidates | Decision process cost |
| `ironbgp-rib` | `loc_rib_insert` | 1k / 10k / 100k routes | Insert + best-path recompute |
| `ironbgp-rib` | `loc_rib_lpm` | 10k routes, random addrs | Longest-prefix-match cost |
| `ironbgp-rib` | `outbound_pipeline` | 1 / 10 / 50 peers | `prepare_outbound` × N peers |
| `ironbgp-session` | `codec_decode_update` | 1 / 100 / 1k NLRIs | Decode throughput |
| `ironbgp-session` | `codec_encode_update` | 1 / 100 / 1k NLRIs | Encode throughput |
| `ironbgp-session` | `codec_roundtrip` | all 5 message types | End-to-end encode→decode |

## Files to create / modify

| Action | Path |
|---|---|
| Edit | `Cargo.toml` (workspace) — add `criterion = { version = "0.8", features = ["html_reports"] }` to `[workspace.dependencies]` |
| Edit | `crates/ironbgp-types/Cargo.toml` — add `criterion` dev-dep + `[[bench]]` targets |
| Edit | `crates/ironbgp-policy/Cargo.toml` — add `criterion` dev-dep + `[[bench]]` target |
| Edit | `crates/ironbgp-rib/Cargo.toml` — add `criterion` dev-dep + `[[bench]]` targets |
| Edit | `crates/ironbgp-session/Cargo.toml` — add `criterion` dev-dep + `[[bench]]` targets |
| Create | `crates/ironbgp-types/benches/as_path_prepend.rs` |
| Create | `crates/ironbgp-types/benches/community_match.rs` |
| Create | `crates/ironbgp-policy/benches/policy_evaluate.rs` |
| Create | `crates/ironbgp-rib/benches/select_best.rs` |
| Create | `crates/ironbgp-rib/benches/loc_rib_insert.rs` |
| Create | `crates/ironbgp-rib/benches/outbound_pipeline.rs` |
| Create | `crates/ironbgp-session/benches/codec_decode_update.rs` |
| Create | `crates/ironbgp-session/benches/codec_encode_update.rs` |
| Create | `crates/ironbgp-session/benches/codec_roundtrip.rs` |
| Edit | `Justfile` — add `bench: cargo bench --workspace` recipe |

## `prepare_outbound` migration

`prepare_outbound` currently lives in `crates/ironbgpd/src/main.rs` as a private function.
The `outbound_pipeline` benchmark needs to call it from `ironbgp-rib`. Move it to
`crates/ironbgp-rib/src/outbound.rs` as `pub fn prepare_outbound(...)` — it uses only
`ironbgp-rib` and `ironbgp-types` types, so no daemon deps are introduced.

Update `ironbgpd` to import it as `use ironbgp_rib::outbound::prepare_outbound`.
Add `pub mod outbound;` to `crates/ironbgp-rib/src/lib.rs`.

## Shared fixture pattern

Each bench file defines a local `make_route` helper (no shared module needed — three
similar lines is better than a premature abstraction):

```rust
fn make_route(nlri: Nlri<Ipv4Addr>, lp: u32, path_len: usize, pt: PeerType) -> Route<Ipv4Addr> {
    let asns = (0..path_len).map(|i| Asn::new(65000 + i as u32)).collect();
    RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(asns))
        .local_pref(LocalPref::new(lp))
        .peer_type(pt)
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .build()
}
```

## CI integration (follow-on)

Once a baseline is established, store criterion JSON output as a CI artifact and
fail the build if any benchmark regresses by more than 10%. The `critcmp` tool
compares criterion baselines and integrates cleanly into a GitHub Actions step.

## Order of execution

1. Add `criterion` to workspace `Cargo.toml`
2. Move `prepare_outbound` to `crates/ironbgp-rib/src/outbound.rs`
3. Write `ironbgp-rib` benches first (highest value, most coverage)
4. Write `ironbgp-session` codec benches
5. Write `ironbgp-types` and `ironbgp-policy` benches
6. `cargo bench` smoke run; fix compilation errors
7. Commit with baseline numbers in the commit message

## Expected order of magnitude (M2 Max)

| Benchmark | Expected range |
|---|---|
| `select_best/2` | 10–50 ns |
| `select_best/100` | 500 ns–2 µs |
| `loc_rib_insert/1k` | 1–5 µs |
| `loc_rib_insert/100k` | 5–20 µs |
| `outbound_pipeline/50` | 2–10 µs |
| `codec_decode_update/1k NLRIs` | 50–200 µs |

## Related TODO entries

- TODO.md §Performance: "Per-crate criterion benchmarks"
- TODO.md §Performance: concern #2 (no NLRI batching)
