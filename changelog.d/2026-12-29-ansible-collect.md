## 2026-12-29 (deploy: a playbook that collects what is needed to look into a problem — part of issue #275)

`deploy/ansible/collect.yml` copies the state of `ironbgpd` and its host to one archive on your
computer: configuration, sessions, health, metrics, logs, memory and clock. It changes nothing on
the host, lists what it could not read, and keeps nothing at all if a peer's password is found in
any file.
