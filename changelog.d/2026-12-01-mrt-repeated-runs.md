## 2026-12-01 (just mrt: repeated runs with median, minimum and maximum)

`just mrt <dump> <runs>` replays the dump `runs` times, each against a
freshly started daemon, prints every run's report, then the median, minimum
and maximum processing time and the median daemon RSS. One run is still the
default. A single run varied by up to 0.4 s on the same build earlier in
this work, so comparisons between changes should use the median.
