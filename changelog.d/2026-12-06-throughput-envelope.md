## 2026-12-06 (docs: measured pump and re-send figures in the flow model)

The flow model's "Measured" column now gives, for 3M IPv4 routes to one BIRD
receiver, how long the pump held the state lock during a first send (94–96 %
of it: the pump is the narrow stage) and its hold sizes. It also corrects the
re-send figure. A re-send takes 11.6–12.5 s only under the capacity harness's
default change load, which keeps BIRD busy; with about 8 changes per re-send
it takes 3.1–3.4 s, about as long as a first send. The old text said the slow
re-send went to a receiver that already held the routes; the receiver had
cleared its table first. A new "Measured 2026-12-06" section gives the
commands and all three runs of each.

The observe lab's documented build now passes `--build-arg
CARGO_PROFILE=release`. Before, it built the Dockerfile's debug default, so
the flow diagram's evidence (pump busy up to 98.6 %, pump hold p99 6.5 ms and
14.9 ms) described a debug build, not the daemon. `lab/observe/FLOW-DIAGRAM.md`
now says so and gives release-build figures: pump hold p99 2.06–2.09 ms,
longest 2.42 ms. `scripts/check-docs.py` (CI's Book job) fails if the lab's
build line loses the release profile.
