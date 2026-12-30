## 2026-12-28 (ironbgp-lab: the soak can send its loads at a chosen rate — part of issue #286)

`ironbgp-lab soak --load-rate N` sends each full load at no more than N routes a
second. Without it a load goes as fast as ironbgpd takes it, as before. Bursts
are not slowed. The report's first line names the rate.
