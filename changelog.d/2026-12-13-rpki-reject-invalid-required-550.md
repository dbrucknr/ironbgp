## 2026-12-13 (ironbgpd: **breaking config change** — `[daemon.rpki] reject_invalid` is required — issue #550)

**Action needed:** a configuration with a `[daemon.rpki]` table must now set
`reject_invalid`. A file without it is refused at startup and by
`ironbgpd check`, with an error that names the setting and the reason. To keep
the old behaviour, add `reject_invalid = true`; for monitoring only, add
`reject_invalid = false`.

A missing `reject_invalid` used to mean `true`, so configuring an RPKI cache
also installed a reject-Invalid term on every peer's import policy, in both
families. RFC 8481 §5, which updates RFC 6811, says "Absent specific operator
configuration, policy MUST NOT be applied": a cache is a source of validation
data, not a choice of what to do with it. Defaulting to `false` instead would
have made existing files silently stop filtering, so the setting has no
default at all. The meaning of an explicit `true` or `false` is unchanged:
startup peers and peers added with `AddPeer` get the same term, and authorized
BLACKHOLE requests stay exempt from it (RFC 7999 §3.3).

Tests: `a_cache_without_reject_invalid_is_refused_with_what_to_set_and_why`
and `the_written_reject_invalid_decides_at_startup_and_for_added_peers`
(`daemon::tests::rpki_rov`: the file as startup reads it, startup and
`AddPeer` peers, IPv4 and IPv6, Invalid, NotFound and BLACKHOLE routes), and
`a_cache_without_reject_invalid_is_refused_by_both` (`tests/check_command.rs`:
`check` and a real start refuse it alike and write nothing).
