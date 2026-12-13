## 2026-12-13 (ironbgpd: the originated-route store flushes by group commit — issue #548)

With `forwarding_state_after_crash` on, the originated-route store flushed (`fdatasync`)
once for every hold of a batch and once for every single change, one flush after
another (#536). Loading 2.9M routes took 53.1 s against 5.9 s with the store off.

The store now flushes by group commit (ADR-088). Writes do not flush; one thread flushes
in a loop, each flush covering every write made before it began, the next beginning as soon
as one ends. A batch of originations writes all its entries first and applies them as
flushes cover them, so it makes a few flushes rather than one per hold; a single change
waits for its flush without holding the store's lock. Nothing is answered, and no
origination is applied, before a flush covers its record, so ADR-073's guarantee is
unchanged. An origination written ahead and overtaken by a later change to its prefix is
written again before it is applied, so the store still replays to the RIB and the state
lock still decides the order. A flush that fails (EIO) turns the store off, as a failed
write does.

New metrics: `ironbgpd_originated_store_syncs_total` and
`ironbgpd_originated_store_writes_per_sync`.

Not yet benchmarked: re-run the 2.9M load with the store on in a quiet window.
