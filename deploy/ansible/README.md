# Deploy ironbgpd with Ansible

Installs one version of `ironbgpd` on a Linux host as a systemd service, with a
configuration from a *setup* you can name, keep and repeat. It does what the
[operator's guide](../../docs/src/operator-guide.md) describes by hand.

It never changes a router, and it never restarts a running `ironbgpd` unless you
say so.

## What you need

- **The host:** Linux with systemd, SSH access and `sudo`. Tried on Rocky Linux 8.10
  (as Red Hat Enterprise Linux 8.10), with SELinux enforcing.
- **Your computer:** Ansible. For a host with Python 3.6, as Red Hat 8 has, use
  ansible-core 2.16: later versions don't support it.
- **The two programs,** `ironbgpd` and `ironbgp`, in one directory: from a release
  ([check them first](../../docs/src/deploy/index.md#verifying-what-you-downloaded)), or
  built statically (the `x86_64-unknown-linux-musl` target), so that the host's C library
  doesn't matter.

## First deployment

1. Copy `inventories/example` to a **private** place and put your host in it. Real
   addresses, names and passwords don't belong in this repository.
2. Copy `setups/one-router.yml` there too, and set the AS numbers and addresses. Its
   `ironbgp_daemon` and `ironbgp_peers` are the tables of the configuration file, so every
   key in the [reference](../../crates/ironbgpd/README.md#configuration) works.
3. If a peer has an `md5_password`, encrypt the file: `ansible-vault encrypt my-setup.yml`,
   and add `--ask-vault-pass` below.
4. Run it from this directory:

   ```sh
   ansible-playbook -i /private/hosts.yml deploy.yml -e @/private/my-setup.yml \
     -e ironbgp_version=0.2.0 -e ironbgp_programs=/path/to/programs
   ```

It ends once `/readyz` answers and every peer's session is Established. After a start that
can take `replay_timeout` (60 s in the example): `ironbgpd` waits that long for its
controller to send the routes again.

## Change something, or upgrade

Run the same command with the changed setup or another `ironbgp_version`. The new files
are checked by the new version before they replace the old ones, and an error leaves
everything as it was.

If `ironbgpd` is running, it goes on as before and the play says that a restart is due. It does
not check the sessions then: the running daemon doesn't have the new setup yet.
When you are ready, add `-e ironbgp_restart=true`.

> **A restart loses every originated route** until the controller sends it again. A router
> keeps its copy meanwhile only with [Graceful Restart](../../docs/src/deploy/graceful-restart.md)
> on at both ends. If `ironbgpd` stops for another reason first, it starts with the new
> files then, so don't leave a restart due for long.

To go back, give the earlier `ironbgp_version` and its programs, with
`-e ironbgp_restart=true`. Each version stays in `/opt/ironbgp/<version>`. A version that
does not know a key in the setup, or cannot read the peers saved on the host, refuses them, and
what runs stays as it was: see [format versions](../../crates/ironbgpd/PERSISTENCE.md).

## Collect

When something is wrong, or to compare later with a good day:

```sh
ansible-playbook -i /private/hosts.yml collect.yml -e @/private/my-setup.yml \
  -e ironbgp_collect_to=/private/collected
```

It copies one archive to your computer: the version, the configuration, the saved peers, the
service, `/livez` and `/readyz`, every session, the route limits, `/metrics` twice (10 s apart, for
rates), the log, the kernel's log, memory, sockets and the clock. It changes nothing on the host.
`ironbgp_collect_since` says how far back the logs go (`"2 hours ago"`).

- **What could not be read is listed as missing,** at the end of the play and in `manifest.json`.
  A daemon that does not answer is not a daemon without problems.
- **No peer's password is in it.** Each `md5_password` is replaced, and then every file is searched
  for all of them: if one is found, nothing is kept. A password shorter than 6 characters can't be
  searched for, and the play says so.
- **It is still private.** It has your addresses, AS numbers and peers, and log lines can name
  prefixes. Keep it out of public issues.

The routes themselves are not in it, only how many there are.

## The service

It has only the capability to listen on port 179. With `fib_install` on (the daemon's default) the
play adds `CAP_NET_ADMIN`, for kernel routes. Files that the setup names, such as TLS keys, are
yours to put on the host: the user `ironbgpd` must be able to read them, and the play refuses the
setup if it can't. Your own additions go in another file in
`/etc/systemd/system/ironbgpd.service.d/`.

## Settings

| Variable | Default | What |
|---|---|---|
| `ironbgp_version` | required | A name for the version. The same name always means the same programs |
| `ironbgp_programs` | required | The directory on your computer with `ironbgpd` and `ironbgp` |
| `ironbgp_daemon`, `ironbgp_peers` | required, none | The configuration file's tables |
| `ironbgp_restart` | `false` | Whether a running `ironbgpd` may be restarted |
| `ironbgp_check_sessions` | `true` | Whether to wait for every peer's session |
| `ironbgp_session_wait` | `180` | For how many seconds |
| `ironbgp_client` | from the setup | How the check reaches the management API. With `[daemon.management.tls]`, set `tls_ca`, `tls_cert` and `tls_key`: files on the host, for one of its `read_clients`. `tls_server_name` and `address` if the defaults don't fit |
| `ironbgp_collect_to` | required by `collect.yml` | A private directory on your computer |
| `ironbgp_collect_since` | `2 hours ago` | How far back to take the logs, as in `journalctl --since` |

## Test it

`tests/scenarios.sh` runs the play against a host that can be thrown away, and checks the
promises above: nothing changes on a second run, a bad configuration is refused, nothing
restarts by itself, going back works, saved peers and mutual TLS are respected, and a password
is never shown. `tests/test_collect.py` tests how `collect.yml` hides passwords.
