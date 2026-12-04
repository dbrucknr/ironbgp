## 2026-12-04 (contributor docs: tests that come with a change)

**AGENTS.md.** A new section, "Tests that come with a change", makes the
project's testing practice a rule for every contributor and coding agent. A
bug fix must include a regression test shown to fail without the fix. A new
check must have a negative control: a deliberate break of the code it
protects that makes it fail, named in the PR description. Changes to how the
daemon handles an error must test that path. Expected results come from the
RFC, the design record or a model, not from the implementation. Coverage is
treated as a pointer to untested code rather than as evidence.
