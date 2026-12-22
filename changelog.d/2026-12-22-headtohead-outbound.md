## 2026-12-22 (ironbgp-loadtest: head-to-head outbound mode — part of #669)

`headtohead --mode outbound` (`just headtohead-outbound`) times how long
ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP each take to send N
originated routes to one BIRD receiver: session established and first UPDATE
to the last route at the receiver, End-of-RIB
where the sender sends it, plus load time, peak RSS and CPU. Routes are
`capacity`'s base set. ironbgpd, GoBGP and RustyBGP are loaded through their
gRPC APIs, ExaBGP through its process API, and BIRD, FRR and OpenBGPD through
generated static configuration; `HEADTOHEAD.md` states the difference. ExaBGP
5.0.15 joins `just headtohead-images`.

A send ends when the receiver holds every prefix sent, measured at the
receiver; End-of-RIB is recorded where a sender sends it, and does not decide
the run (GoBGP, at its defaults, sends none). A run fails, with its cause, if
the receiver's table is not exactly the prefixes sent (one missing fails it),
it holds more routes than were sent, its session drops, it does not get every
route in time, or the sender exits. Holo is left out of outbound for now. No
figures yet.
