## 2026-12-23 (ironbgp-rpki: TCP keep-alive on the cache connection — issue #408)

RFC 8210 §9: caches and routers "SHOULD enable keep-alives when available in the chosen
transport protocol". The RTR client didn't, so a connection that died while idle was
noticed only at the next query, up to a Refresh Interval later (an hour by default).

The kernel now sends a probe after 60 s of silence and one every 10 s after that, and ends
the connection when 6 go unanswered: about two minutes. The times are set explicitly
because Linux's own default waits two hours. A connection ended this way is a lost one like
any other: the validated prefixes and the serial are kept, and the client reconnects after
the Retry Interval.

One test reads the options back from the socket. Another (Linux) reads the kernel's
keep-alive timer for a running client's connection.
