## 2026-12-04 (pathvector-session: no unused-constant warning off Linux)

`NOTSENT_LOWAT` is only applied on Linux and Android, where the daemon sets
`TCP_NOTSENT_LOWAT` (ADR-022 amendment). On other platforms, such as macOS,
the constant was unused and every build warned about dead code. It is now
allowed there; behaviour is unchanged on every platform.
