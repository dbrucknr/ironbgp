## 2026-12-18 (ironbgp-stress: `limits bursts`, changes faster than the receiver takes them — issue #286)

`limits bursts` makes bursts of 1k to 1M additions and withdrawals of the same
routes, with no pause, on a table of 2.9M, from one connection and from four.
Meanwhile the receiver reads normally, slowly, or not at all (for less than the
Hold Time, for more, or for more than the Send Hold Time of RFC 9687), or is
still taking the full table. It passes if the receiver ends with the last state
the client asked for, the sessions end only when an RFC says they must, memory
comes back, urgent blocks keep their limit, and the client heard of every
refusal. Where connections race for the same routes, every end that some order
of the requests allows is accepted and nothing else. It has not been run at full
size yet.
