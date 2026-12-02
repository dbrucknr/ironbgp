## 2026-12-01 (pathvector-loadtest: the equivalence observer expects only exportable routes)

Review of #324: `equivalence --observer` required the observer, an external
peer with an accepting export policy, to hold every Loc-RIB prefix. RFC 1997
forbids advertising a route carrying NO_EXPORT ("MUST NOT be advertised
outside a BGP confederation boundary"), NO_ADVERTISE or NO_EXPORT_SUBCONFED
to such a peer, and the daemon correctly withholds them, so any input with
one made even a build compared against itself report INCONSISTENT and fail.

The expected set is now derived from the Loc-RIB snapshot with those routes
removed (`observed::exportable_to_external`), and differences are reported
as missing and unexpected prefixes (`ExportCheck`). The baseline/candidate
byte comparison of the observer's view is unchanged and separate. Tests: a
NO_EXPORT route in the Loc-RIB is not expected at the peer, a leaked one is
reported (negative control), a missing one is reported. On real data,
`--skip 91900 --limit 300` covers the dump's first NO_EXPORT route: 305
Loc-RIB routes, 304 at the observer, consistent for both builds.

New `--skip N` picks a window of the dump. The module documentation now
states the comparison's scope: final per-prefix attribute bytes at the
observer, not the UPDATE sequence; and only the attributes the management
API reports for the Loc-RIB.
