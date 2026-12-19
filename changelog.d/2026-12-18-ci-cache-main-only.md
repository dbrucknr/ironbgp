## 2026-12-18 (CI: only main saves caches)

Every pull request saved its own copy of the Cargo and image caches, about 3 GB,
and the repository was over GitHub's 10 GB limit, past which caches are evicted.
Only runs on `main` save now; pull requests still restore from `main`. A pull
request that changes a dependency or an image's early layers rebuilds them on
each push. No change to what CI checks.
