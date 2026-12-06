# End-to-end tests (Docker)

The e2e suite runs pathvectord and real peers (GoBGP, BIRD, FRR, and purpose-built
mock peers) as Docker containers, one isolated bridge network per test. The
scenario tables, with the RFC clause each test proves, are in
[TESTING.md, End-to-end tests](https://github.com/dbrucknr/pathvector/blob/main/TESTING.md#end-to-end-tests).
Docker must be running.

## The whole suite

| Command | What it does / when |
|---|---|
| `just e2e` | Builds every image (`just e2e-images`), runs `cargo clippy -p pathvector-e2e --all-targets -- -D warnings`, then `cargo nextest run -p pathvector-e2e --test-threads 8` |
| `just e2e-images` | Only builds the images. Idempotent; the Docker layer cache keeps it fast |
| `cargo nextest run -p pathvector-e2e --test-threads 4` | The suite as CI runs it, once the images exist |

**Rebuild the image after changing daemon code.** The tests run whatever
`pathvector-e2e:latest` holds; a stale image silently ignores new
`#[serde(default)]` config fields and is the usual cause of confusing e2e
failures. `just e2e` rebuilds for you; a bare `cargo nextest run` does not.

## One file or one test

| Command | What it does |
|---|---|
| `cargo nextest list -p pathvector-e2e --test origination` | Test names in `tools/pathvector-e2e/tests/origination.rs` |
| `cargo nextest run -p pathvector-e2e --test origination` | One test file |
| `cargo nextest run -p pathvector-e2e --test origination originated_route_appears_in_rib` | One test |
| `NEXTEST_RETRIES=0 cargo nextest run -p pathvector-e2e --test <file> --no-fail-fast` | No retries, so a flaky pass cannot hide a failure. `pathvector-e2e` otherwise gets 2 retries for a known host-port race (`.config/nextest.toml`) |

## Against an image of your own

`pathvector-e2e:latest` is shared by every checkout on the machine: another
worktree's `just e2e-images` replaces it under your run. For a result you will
cite, or when several worktrees run e2e at once, build a uniquely tagged image
and point the harness at it with `PATHVECTOR_E2E_DAEMON_IMAGE` (`name:tag`):

```sh
tag="pathvector-e2e-$(git rev-parse --short HEAD):latest"
docker build --target pathvectord -f tools/pathvector-e2e/Dockerfile.pathvectord -t "$tag" .
docker image inspect --format '{{.Id}}' "$tag"      # record the image digest with the result
PATHVECTOR_E2E_DAEMON_IMAGE="$tag" NEXTEST_RETRIES=0 \
  cargo nextest run -p pathvector-e2e --test originated_next_hop_receivers --no-fail-fast
```

The variable replaces only the pathvectord image, for harnesses started
through testcontainers and through `docker run` alike; the peer images
(`pathvector-gobgpd-test`, `pathvector-bird-test`, `pathvector-frr-test`, the
`pathvector-mock-*-test` images) still come from `just e2e-images`.

The same variable runs a new test against an older daemon, which is how a
negative control is shown: build `main` (or the commit before a fix) into its
own tag and check that the test fails there.

## Manual inspection

| Command | What it does |
|---|---|
| `just e2e-up` | Starts the `tools/pathvector-e2e/docker-compose.yml` environment (GoBGP and pathvectord) in the background |
| `just e2e-logs` | Follows its logs |
| `just e2e-down` | Stops and removes it |

## Without Docker: local interop

GoBGP and pathvectord as local processes, on non-privileged ports, using the
repository's `gobgp.toml` and `config.toml`. On macOS first run
`sudo ifconfig lo0 alias 127.0.0.2 up`.

| Command | What it does |
|---|---|
| `just gobgp-up` | Terminal 1: `gobgpd -f gobgp.toml` |
| `just dev` | Terminal 2: pathvectord on `config.toml` with debug logging (BGP 1180, gRPC 50052) |
| `just exchange` | Terminal 3: a scripted announce/withdraw exchange between the two |
| `just pv <args>` | Any CLI command against that daemon, e.g. `just pv peer list` |
