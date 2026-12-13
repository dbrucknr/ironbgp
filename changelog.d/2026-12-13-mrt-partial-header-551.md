## 2026-12-13 (ironbgp-mrt: a dump cut inside a record header is an error — issue #551)

The MRT readers read each RFC 6396 §2 common header with `read_exact` and
took any `UnexpectedEof` as the end of the dump, so a file cut after 1 to 11
header octets, alone or after complete records, was accepted as complete
(`parse(&[0][..])` succeeded). `parse` documents an error for a truncated
record. All record readers (`parse`, `parse_with_stats`, `peer_entry_counts`,
`parse_peer_views`) now share one `next_record`, which accepts the end of the
stream only before the first octet of a record and returns `UnexpectedEof`
for a partial header or Message. Tests cover every header fragment length
alone and after a record, zero-length records of skipped and read types, a
truncated Message, short and interrupted reads, a non-EOF read error, and a
property test cutting a generated multi-record stream at every offset; the
old blanket catch fails them.
