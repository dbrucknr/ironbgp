## 2026-12-18 (ironbgp-stress: `limits`, a ceiling test with a receiver of its own — issue #286)

`limits climb` takes the originated table through 2.9M, 4M, 6M, 8M and 10M
routes, and further on request, until something gives, and says whether that was
ironbgpd, the receiver, the client or the machine. Each step loads, replaces,
withdraws, loses the session and reloads, and runs into
`max_originated_routes_*`, with urgent blocks timed throughout. `limits exhaust`
takes the limit away, caps the daemon's memory, and reports what happens when it
runs out. Neither has been run at full size yet.

Verdicts rest on the client's record of its requests and on a small BGP receiver
written from the RFCs, which shares no code with ironbgpd. `limits controls`
breaks what the checks look for and confirms that the right one fails.
`capacity` now shares its workload and host-reading code with `limits`; what it
does is unchanged.
