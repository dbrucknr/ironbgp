## 2026-12-28 (deploy: an Ansible playbook that installs ironbgpd — part of issue #275)

`deploy/ansible` installs a version of `ironbgpd` as a systemd service with a named,
repeatable setup, and waits until it is ready and its sessions are up. The new version checks
the new configuration before it replaces the old one. A running daemon is restarted only with
`-e ironbgp_restart=true`; otherwise the play says that a restart is due. Each version keeps
its own directory, so going back is the same command with the earlier version. The service may
change kernel routes only if the setup has `fib_install` on.

The operator's guide notes that `sudo` on Red Hat does not find programs in `/usr/local/bin`.

Tests: `deploy/ansible/tests/scenarios.sh`, run on Rocky Linux 8.10 with SELinux enforcing.
A unit test keeps the playbook's service file the same as the guide's.
