## 2026-12-10 (pathvectord: per-route origination lines, a timed summary, syslog priorities — issue #258)

The origination API can now log each route it originates or withdraws, as the replaced
speaker did, without making the default log grow with the table:

- `route originated` (`prefix`, `next_hop`, `afi`) and `route withdrawn` (`prefix`, `afi`) at
  DEBUG on the target `pathvectord::route`, written after the call applied them and off the
  state lock. `RUST_LOG=warn,pathvectord::session=info,pathvectord::route=debug` turns them
  on alone. When they are off a batch checks once and copies nothing.
- `originated routes changed` at INFO: routes originated and withdrawn per family since the
  last one, and how many are originated now, at most once every 10 s and only after a
  change. It is in the default filter, now `warn,pathvectord::session=info,pathvectord::route=info`.
- When standard output is the journal (`JOURNAL_STREAM`, systemd.exec(5)), each line starts
  with its syslog severity (`<4>` for WARN, RFC 5424 §6.2.1), which journald takes as the
  line's priority, so syslog sees WARN as `warning`. Colour escapes are written only to a
  terminal.

The book's Logging page has the measured cost at 2.9 million routes, the journald rate
limit that would drop most per-route lines, and how to get the log into syslog. ADR-080.
