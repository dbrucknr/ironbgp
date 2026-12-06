## 2026-12-06 (pathvectord, pathvector-client: an accepted origination batch is always answered — issue #461)

`OriginateRoutes` committed a batch and then answered each route with what every
peer had for it, so its response grew with routes times peers and could pass a
client's 4 MiB receive limit after the batch had been applied: the client saw
`OUT_OF_RANGE` for routes that were advertised. Measured before the fix: 50,000
/32s to four peers drew a 5.9 MB response; a 4 MiB request drew 6.2 MB with one
peer and 17 MB with four.

The response now carries the count only, at most 8 bytes whatever the batch or the
number of peers (ADR-061); what each peer has is read with `ListOriginatedRoutes`.
`results` stays in the schema, deprecated and always empty, and
`pathvector-client`'s `OriginateRoutesOutcome` drops it (with `OriginatedPrefix`).
The 4 MiB request limit is now stated on every service (`MAX_REQUEST_BYTES`); a
larger request is refused with `OUT_OF_RANGE` before the method runs, documented
in the proto, and counted in the new `pathvectord_grpc_requests_too_large_total{method}`.
The client docs said `RESOURCE_EXHAUSTED` for size failures; tonic returns
`OUT_OF_RANGE`, and they now say so.

Tests: `crates/pathvectord/tests/originate_response_bound.rs` (a batch whose old
response passed 4 MiB with four peers; a request of exactly 4 MiB applied and
answered in the same bytes with one and with four peers; 4 MiB + 1 refused,
nothing applied, counted), all failing on the previous `main`; unit tests of the
counting layer.
