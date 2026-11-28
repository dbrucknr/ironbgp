## 2026-11-28 (pathvectord: make the dynamic-peer sidecar readable by its owner only)

`dynamic_peers.toml` holds TCP MD5 passwords in clear text, but it was written
with the process umask, typically `0644`, so any local user could read them. On
Unix every write now creates a new file with mode `0600`, whatever the umask. A
leftover `dynamic_peers.tmp` is deleted instead of reused: reusing it kept its
looser mode, and a symlink there had the passwords written through it.

**Behaviour change:** other accounts can no longer read the sidecar, including
through a umask such as `027` or a `chmod 640`. As before, a write replaces the
file, so a mode, owner or ACL set on it by hand is not kept; this is now
documented. Startup also removes group and other access from an existing sidecar
and logs a warning; if untrusted users could have read it, change the passwords.
The config file's mode is not touched.

The atomic write and the handling of rejected entries and of an unreadable file
are unchanged. The write logic is in a new module with an `OwnerOnlyFile`
newtype. No RFC governs the file. Tests: `owner_only_file::tests` and the file
permission tests in `config::sidecar_tests`, among them
`stale_tmp_with_looser_mode_does_not_loosen_sidecar`.
