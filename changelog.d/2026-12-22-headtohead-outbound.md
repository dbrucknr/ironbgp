## 2026-12-22 (ironbgp-loadtest: head-to-head outbound mode — part of #669)

`headtohead --mode outbound` (`just headtohead-outbound`) times how long
ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP each take to send N
originated routes to one BIRD receiver: session established to End-of-RIB and
first UPDATE to End-of-RIB from the receiver's log, established to the last
route from polls of the receiver, plus load time, peak RSS and CPU. Routes are
`capacity`'s base set. ironbgpd, GoBGP and RustyBGP are loaded through their
gRPC APIs, ExaBGP through its process API, and BIRD, FRR and OpenBGPD through
generated static configuration; `HEADTOHEAD.md` states the difference. ExaBGP
5.0.15 joins `just headtohead-images`.

A run fails, with its cause, if the receiver never logs End-of-RIB, holds more
routes than were sent, loses its session, or does not get every route in time,
or if the sender exits. GoBGP gets graceful restart on its session, since it
sends End-of-RIB only with it. No figures yet.
