## 2026-12-14 (ironbgpd: a session's outbound gauges are registered once — issue #509)

The pump publishes each session's outbound gauges (pending prefixes, oldest
pending age, walk progress, per family) after every turn it gives the session.
It set them by name, which formatted the peer's address and looked eight series
up in the recorder's registry each time: about 4% of the daemon's instructions
for a 1M-route origination to one peer. Each session now registers its eight
series once, when its queue is made, and sets them through the handles. The
series, their labels and their values are unchanged, and a session that ends
still leaves them at 0. A counted-cost test bounds the registrations at eight
per session, whatever the number of turns, with setting by name as its
negative control. On a 300,000-route origination and withdrawal to one peer
the daemon runs about 4.5% fewer instructions (about 1,700 per route).
