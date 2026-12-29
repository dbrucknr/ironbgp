## 2026-12-29 (ironbgpd: a batch goes out in full UPDATEs — issue #834)

`OriginateRoutes` and `WithdrawOriginatedRoutes` sent a peer that keeps up 16 prefixes an UPDATE, however large the batch:
64 UPDATEs for 1,024 /32s with the same attributes, which fit in two. Each hold of the state lock now applies its entries
first and sends once. Applying gets half of the hold's 2 ms, and sending the rest (ADR-064, amended).
