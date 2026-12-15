## 2026-12-15 (ironbgp-lab judge: messages tshark's reassembly loses)

The judge now checks that the BGP messages tshark decoded account for every
payload octet captured on each side of the session. tshark 4.6 can lose a
message whose first octets end a segment it marked "window full", leaving
only an empty "Continuation". This happened in a large load run,
where it failed `harness.capture`. Where octets are unaccounted for,
the runner frames that side's messages from the captured segments by their
own lengths, and has tshark decode those in each frame it read short. New
hidden command `ironbgp-lab decode-capture --dir <run>/captures` repeats
the decoding offline.
