## 2026-12-04 (pathvectord: RIB-size gauges refreshed when a batch's first UPDATE ends in a NOTIFICATION — issue #172)

When the first event of an event-loop batch was an UPDATE that needed a
NOTIFICATION (a max-prefix Cease, or an RFC 7606 session reset), the loop
flushed, sent the NOTIFICATION and returned without calling
`update_rib_sizes`, so `pathvectord_bgp_loc_rib_prefixes` and
`pathvectord_bgp_adj_rib_out_prefixes` kept their old values. A max-prefix
Cease deletes the connection's routes (RFC 4271 §8.2.2), so the Loc-RIB gauge
went on reporting routes that were gone. That path now refreshes the gauges as
the `Terminated` and `Retired` paths do. Test:
`notification_ending_first_update_refreshes_loc_rib_gauge`.
