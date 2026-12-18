## 2026-12-18 (ironbgpd tests: a daemon that is ending is not killed — coverage job)

The coverage job failed with every test passed: `llvm-profdata` refused one
process's profile ("file header is corrupt"). An instrumented process writes its
profile as it exits, and a SIGKILL during that write cuts the file short.

When a BGP port is taken on both families, the daemon reports its management API
listening, then gives up and exits. The test harness could see the first, read
"cannot bind" and kill the daemon while it was exiting. `common::Daemon` now
leaves a daemon that has said it is ending to finish, for at most 20 s, before it
kills it. Test: `a_daemon_that_is_ending_by_itself_is_left_to_finish`. No change
to the daemon.
