## 2026-12-01 (pathvectord: ListRoutes resumes correctly after a withdrawn cursor, and converts only the page)

`ListRoutes` pages are ordered by prefix and continue after
`page_token`, the last prefix of the previous page. The server found that
prefix by searching for it, and if the route had left the table in the
meantime the search failed and the page started again from the first
route: a client paging through a changing table (`list_all_routes`, the CLI)
got routes twice. The start is now the first prefix after the token in the
same order (`partition_point`), which is correct whether or not the token's
route is still there.

Each page request also converted every best route to its proto form,
sorted those, and returned one page of them, so listing a full table cost one
full conversion per page: about six minutes for 1.13M routes in 227 pages of
5,000. Routes are now sorted by their prefix string, the same key and order
as before, and only the returned page is converted.

Test: `test_list_routes_pagination_survives_a_withdrawn_cursor` withdraws
the cursor's route between pages and expects the next remaining prefix; with
the old lookup it gets the first prefix again.
