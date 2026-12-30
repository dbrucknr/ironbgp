## 2026-12-23 (ironbgpd: maximum-prefix restarts months apart are not consecutive — issue #737)

With `max_prefixes_restart`, a peer that exceeds its prefix limit is started again at most
`automatic_retry_limit` times in a row (default 10). A long stable session did not end the row, so a
peer that overran its limit now and then, with months of normal service between, was held down in the
end until an operator called `StartPeer`.

RFC 4486 §4 bounds "the number of consecutive automatic retries". A session that stays Established
for an hour now clears the count, however it ends. Reaching Established does not: a peer that always
sends too many routes establishes every time, and is still held down after the same number of
restarts. Neither does the time spent held down. The RFC names no time; why an hour, and not the 60 s
of the reconnect damping, is in ADR-023.

Tests, on a paused clock: `overruns_months_apart_are_not_consecutive` and
`a_recovered_session_ends_the_run_however_it_ends` failed before the fix;
`a_peer_over_its_limit_after_every_restart_is_held_down` guards the bound.
