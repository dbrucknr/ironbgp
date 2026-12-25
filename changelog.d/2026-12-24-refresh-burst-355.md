## Tests: a burst of ROUTE-REFRESH requests is answered once (#355)

A peer that sends 200 requests during its first table gets one more pass over the
table, not one for each, and another peer is served meanwhile. The daemon already
did this; nothing tested it.
