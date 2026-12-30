## 2026-12-23 (ironbgpd: `AddPeer` says whether the peer was added — issue #182)

`AddPeer` answered `OK` as soon as the request was queued. If the daemon then
refused the peer, or could not save it, only the log said so. It now answers
once the peer is saved and added, and otherwise adds nothing and fails:

- `FAILED_PRECONDITION`: the address is still being removed, also when the
  removal overtakes the call;
- `INTERNAL`: the TCP MD5 key cannot be put on the BGP listener, or the peer
  cannot be saved;
- `UNAVAILABLE`: the daemon stopped with the call waiting, so the peer may or
  may not have been added.

**Behaviour changes.** Where the sidecar cannot be written (a read-only
directory), `AddPeer` now fails; it used to add a peer that the next restart
lost. A peer the config file names is still added. A peer whose required MD5 key
the listener cannot take is refused; it used to be added with its inbound
connections rejected. `GetFeatures` lists `FEATURE_PEER_ADD_CONFIRMED`.
`RemovePeer` still answers before it is applied and saved.
