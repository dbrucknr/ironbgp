## 2026-12-02 (pathvector-stress: `capacity` harness for large origination with receiving peers)

New `capacity` binary (`just capacity`): pathvectord and GoBGP 4.12 originate
1–4M IPv4 prefixes with identical attributes through their APIs and advertise
them over eBGP to one or two BIRD receivers. Phases: origination, advertisement
to the receivers, bursts on the full table, a session reset with the other
peer checked for disturbance, and (pathvectord) restart and replay through
`CompleteReplay`. Every verdict is read from the receivers' own tables; a
count that does not reach its target, an unexpected session drop or low host
memory fails the run. First results: a pathvectord table dump that needs more
than 256 UPDATEs resets the session (issue #281), which with 4,096-byte
messages is any table above about 210,000 such routes.
