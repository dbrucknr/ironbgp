## 2026-12-18 (ironbgpd, ironbgp-client: the limits on originated routes through the API — issue #656, ADR-099)

A controller could learn the limit on originated routes (ADR-093) only from a
metric on another port or from the text of a refusal, and only once it was
refused.

- **`OriginationService.GetOriginationLimits`** returns, for each family, the
  limit (absent if none is set), the routes originated now and the places held
  by requests in progress, with the `daemon_instance_id`. The numbers are of one
  instant. It takes no state lock, so it is answered while batches run and at
  the limit. `FEATURE_ORIGINATION_LIMITS` in `GetFeatures` announces it.
- **A refusal carries the numbers.** The `RESOURCE_EXHAUSTED` of
  `OriginateRoute` and `OriginateRoutes` has the status detail
  `OriginationLimitExceeded`, for each family whose limit would be passed. Its
  code and text are unchanged.
- **`ironbgp-client`:** `origination_limits()`, a new required method of
  `DaemonClient`, and `ClientError::origination_limit_exceeded()`.
- **`ironbgp route limits`** shows the limits.
- The client crate's copy of `management.proto` had fallen behind in its
  comments. It is the same again, and a test now keeps it so.
