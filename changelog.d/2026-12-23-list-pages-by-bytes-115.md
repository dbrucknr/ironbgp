## 2026-12-23 (ironbgpd, ironbgp-client: a listing is whole or fails, whatever the size of its routes — issue #115)

`ListRoutes` counted a page in routes only, so routes with many communities made
pages over gRPC's 4 MiB limit and `list_all_routes` failed with `OUT_OF_RANGE`.
A page now also ends before 3 MiB, as `ListOriginatedRoutes` pages do, and no
longer sorts the whole table first. `ironbgp route list` and the client's
`list_routes` read pages, so they work for a table of any size.

The client fails a listing whose page token repeats
(`ConvertError::RepeatedPageToken`) instead of reading for ever, and asks an
older daemon for smaller pages when one is too large to decode.

**Behaviour changes.** Without `page_size`, `ListRoutes` and
`ListOriginatedRoutes` answer `FAILED_PRECONDITION` for a table over 4 MiB, also to a
client that accepts more: use `page_size`. `ListRoutes` pages are in address
order, IPv4 first, not in the order of the prefix text, and a `page_token` that
is not a prefix is refused with `INVALID_ARGUMENT`.
