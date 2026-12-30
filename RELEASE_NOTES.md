**A release candidate.** It is for trying `ironbgpd` with a controller in a lab, not
for production: [what is still missing](https://github.com/dbrucknr/ironbgp/blob/v0.2.0-rc1/PRODUCTION_READINESS.md).
It has not run for longer than a day, nor been tried with a hardware router.

This is the first release under the name ironbgp. Since v0.1.0:

- **A controller announces routes through the API**: in batches, with a limit you
  set, with urgent changes that go ahead of a full table, and with a readback of what
  each peer was sent.
- **Graceful Restart** can keep a router's routes across a planned restart or a crash,
  while the controller replays.
- **The API is closed by default**: loopback only, mutual TLS for anything else.
- **It says what is wrong**: `/readyz` names each problem, and Prometheus, Grafana and
  email alerts are ready to start.
- **Sending is paced and bounded**, so a slow router holds up no other, and a limit per
  peer protects a router that falls behind.
- **Many RFC corrections**, and an RFC compliance table that says what is not done.
- **The image doesn't run as root**, and what is published can be verified.

[What happens when…](https://dbrucknr.github.io/ironbgp/overview/what-happens-when.html)
says how it behaves, and what has not been shown.

## Coming from v0.1.0

Treat it as a new installation. Nothing is promised to or from v0.1.0, and going back
to it is not supported. What will stop you first:

- **Names.** The programs are `ironbgpd` and `ironbgp`, the image is
  `ghcr.io/dbrucknr/ironbgp`, metrics start with `ironbgp`.
- **The API and `/metrics` listen on 127.0.0.1.** For another address set
  `[daemon.management]` with mutual TLS, or `metrics_address`.
- **An unknown key in the configuration is an error.** Run `ironbgpd check <file>` first.
- **`reject_invalid` is required** in `[daemon.rpki]`.
- **Changed routes to eBGP peers are no longer held for 30 s.** Set
  `advertisement_interval = 30` on a peer to have that back.

From this version on, one release reads the next one's files and back, or refuses them by
name ([the contract](https://github.com/dbrucknr/ironbgp/blob/v0.2.0-rc1/crates/ironbgpd/PERSISTENCE.md#compatibility-between-versions)),
and no API field is removed.

## Get it

```sh
docker pull ghcr.io/dbrucknr/ironbgp:0.2.0-rc1
```

Or take the static binaries below. [Check what you
downloaded](https://dbrucknr.github.io/ironbgp/deploy/index.html#verifying-what-you-downloaded).
Every change: [CHANGELOG.md](https://github.com/dbrucknr/ironbgp/blob/v0.2.0-rc1/CHANGELOG.md).
