## 2026-12-21 (ironbgpd: a stalled log reader costs one logged batch a second, not every batch)

With per-route logging on (DEBUG on the route-log target), each origination or
withdrawal batch waits up to 1 s for a log reader that has stopped, then drops
the rest of its lines. That decision was forgotten when the batch ended, so
every later batch waited another second for as long as the stall lasted. With
at most four batches in progress, the API then answered about four a second
and refused the rest. The queue now remembers the stall, and no line waits for
the reader again until it takes something (#709, ADR-094).

The lab soak's controller now sends a request again when it is refused with
`ABORTED`, as the API asks clients to, after waits of 50 ms doubling up to
1.6 s (3.15 s in all). Before, a refusal counted as a change that never
arrived. The report gives how many requests were refused and sent again; one
still refused after the last wait fails the run.
