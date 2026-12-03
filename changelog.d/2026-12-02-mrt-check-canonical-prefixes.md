## 2026-12-02 (pathvector-mrt: the exact check compares destinations, not raw prefix bytes)

Follow-up review of #324: the prefix-by-prefix check keyed each dump entry by
its raw prefix bytes, while the daemon reports the network address. RFC 6396
§4.3.2 stores the prefix as an UPDATE does, and RFC 4271 §4.3 makes the bits
after the prefix length irrelevant, so a valid record for `/25` can hold
`203.0.113.255` and name `203.0.113.128/25`. Such a route was installed but
reported as "left out", and the run exited 1 — a false failure (the RIPE
RIS dump used for the measurements has none).

`RibEntry::destination` clears the padding bits (`RibEntry::network`), and
the check keys every entry by it. The bytes sent on the wire are unchanged,
so replays still exercise the daemon's own canonicalization. Tests:
`destination_ignores_padding_bits` (two encodings of one `/25` are one
destination; `/9`, `/32`, `/0`), `parse_keeps_raw_padding_and_destination_masks_it`.
Live control: a one-route dump holding `203.0.113.255/25` replays with
`Loc-RIB: 1`, no mismatch, exit 0.
