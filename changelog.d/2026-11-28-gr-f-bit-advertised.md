## 2026-11-28 (pathvectord: claim preserved forwarding only when it was — issue #221)

Issue [#221](https://github.com/dbrucknr/pathvector/issues/221). RFC 4724 §4.1: unless configuration allows otherwise, the Forwarding State (F) bit "can be set only
if the forwarding state has indeed been preserved". With the default `restarting = false`, a freshly
started pathvectord set it after removing its kernel routes at startup, so a peer kept forwarding
towards an empty table until End-of-RIB.

- The F bit is now clear until this process has had an Established session with the peer, whatever
  `restarting` says, and set in every OPEN after that, including `RemovePeer` then `AddPeer`.
  `restarting` governs only the R bit.
- **Behaviour change:** after pathvectord restarts, peers remove its routes when the new session
  establishes and learn them again. With `selection_deferral_time` set, that gap lasts until the
  deferred advertisement. Keeping the kernel routes across a restart is still open (`TODO.md`).
- Also fixed: an attempt that failed in OpenConfirm switched the next OPEN to F=1; and with
  `restarting = true`, a connection replacing an Established session (§4.2) was answered with R=1,
  F=0, which makes the peer flush our routes.
- **Breaking (`pathvector-session`):** `SessionHandle::set_capabilities` and
  `SessionCommand::SetCapabilities` are replaced by `set_reconnect_capabilities` and
  `SetReconnectCapabilities`: a set given before `Start` that the session itself switches to once it
  has been Established. This replaces the capability refresh the daemon sent after each teardown
  (issue #148), which could not arrive in time for a replacement connection.
  The session also negotiates Extended Message and AS width from the set its OPEN carried, not
  from `SessionConfig`.
- The R and F bits are types in the new `daemon/gr_local.rs`.
