## 2026-12-24 (ironbgpd: no false warning when a daemon without sessions stops)

A daemon with no BGP session could log "the event loop did not give up its events; sessions are not
waited for" at a normal stop, and then took a quarter of a second longer. Nothing was wrong: with no
session left, the event loop had ended by itself. It now warns and waits only if there is a session
to wait for.
