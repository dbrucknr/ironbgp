## 2026-12-26 (ironbgpd: metrics for memory in use and memory held — issue #667)

The process's resident size can't tell a leak from an allocator that keeps freed memory. Two gauges now can:
`ironbgpd_memory_allocated_bytes`, what the daemon has allocated and not freed, and `ironbgpd_memory_resident_bytes`, the
physical memory the process holds. A leak raises both. The heartbeat refreshes them outside the state lock. The soak
records the first next to the resident size it already judges. jemalloc is now built with its statistics, which is its own
default.
