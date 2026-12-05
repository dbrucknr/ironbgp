## 2026-12-05 (pathvectord: an unknown key in the configuration is an error — issue #438)

**Breaking change.** A configuration that started before can now be refused. Until now
only `[daemon.management]` and `[daemon.management.tls]` refused a key they do not define.
The top level, `[daemon]`, `[daemon.rpki]` and `[[peers]]` read the file as if the key
were not there, so a misspelt setting was silently left at its default and
`pathvectord check` said `ok`. The worst case was a prefix limit: there is no
`max_prefixes` key, only `max_prefixes_v4` and `max_prefixes_v6`, and a `config.rs` doc
comment still showed `max_prefixes = 500000`. A peer configured from it had no limit.

Every table now refuses an unknown key, at startup and in `pathvectord check`, with exit
status `1` and nothing bound or written. The error names the key, its table and its line:

```text
failed to parse config pathvectord.toml: unknown field `max_prefixes` in [[peers]], expected one of `address`, `port`, … (line 11)
```

The table is found by parsing the file, so a key in an inline table (`management = { … }`)
or written as a dotted key is named with its own table, and the name is printed from a
fixed list of the tables pathvectord defines, never copied from the file: a line inside a
multiline `md5_password` that looks like a table header cannot appear in the message (PR
#441 review). As before, decoding stops at the first such error, so a file with several
misspellings shows them one at a time. No value is quoted, so a misspelt `md5_password`
does not reveal the password. The stale doc comment now shows `max_prefixes_v4` and
`max_prefixes_v6`.

No key has ever been renamed, so no old spelling is kept as an alias. The dynamic-peer
sidecar already refused unknown keys and keeps doing so; DECISIONS.md, ADR-056, records
both rules and why.

**What to do when upgrading.** Run `pathvectord check <config>` with the new binary before
restarting. If it reports an unknown key, correct its spelling from the `expected one of`
list or the field tables in `pathvectord/README.md`, or delete it: before this release the
key had no effect.

Tests: `config::examples_tests` refuses a misspelling in each table kind, with its table
and line, and loads every example configuration in the repository (`config.toml`, the e2e
and soak fixtures, and each TOML example in the READMEs, `PILOT_RUNBOOK.md` and
`config.rs`'s doc comments, which fails on the old `max_prefixes` example).
`tests/check_command.rs` drives `check` and a start against each table kind and the
issue's own file.
