## 2026-12-14 (ironbgpd: the packer encodes a run of routes with the same attributes once — issue #509)

To group announcements into UPDATEs, the packer built and encoded every
route's path attributes and looked the bytes up among its groups: about a
dozen allocations and an encoding a route. A route with the same path
attributes as the route grouped before it (`Route::same_path_attributes`, new
in ironbgp-rib) now joins that route's group without either. Consecutive
routes often share their attributes: an origination batch, or a peer's routes
from one UPDATE. What is sent is unchanged: a property test packs random
batches for both families, every peer type and both message limits with and
without the shortcut, and compares the UPDATEs, the withheld prefixes and
what a message limit leaves over. A counted-cost test bounds the encodings at
one per run of routes that share attributes, with an encoding per route as
its negative control.
