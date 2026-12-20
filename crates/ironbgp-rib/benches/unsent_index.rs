//! `UnsentIndex` (ADR-101): what it adds to marking, sending and withdrawing
//! a prefix, at 1k / 100k / 1M pending announcements, IPv4 and IPv6, with one
//! prefix length and with mixed ones (most of them nested).
//!
//! - `fill`    — every announcement inserted.
//! - `send`    — every announcement removed, in address order.
//! - `ask`     — for every prefix, whether a withdrawal may go: nothing older
//!   is waiting, the usual case.
//! - `inherit` — for every prefix, a time taken over what overlaps it.
//!
//! Run on a quiet machine: `cargo bench -p ironbgp-rib --bench unsent_index`.

#![forbid(unsafe_code)]

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::hint::black_box;
use std::net::{Ipv4Addr, Ipv6Addr};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ironbgp_rib::UnsentIndex;
use ironbgp_types::{IpAddress, Nlri};

/// The `i`-th prefix: host-sized blocks in order, or, mixed, with one in four
/// shortened by one to eight bits, so that it is around its neighbours.
fn prefix<A: IpAddress>(i: usize, mixed: bool) -> Nlri<A> {
    let longest = if A::BITS == 32 { 32 } else { 64 };
    let base = if A::BITS == 32 {
        0x0a00_0000
    } else {
        0x2001_0db8 << 96
    };
    let address = base | (i as u128) << (A::BITS - longest);
    let shorter = if mixed && i.is_multiple_of(4) {
        1 + u8::try_from(i / 4 % 8).expect("below 8")
    } else {
        0
    };
    Nlri::new(A::from_u128(address), longest - shorter)
        .expect("a valid length")
        .masked()
}

fn filled<A: IpAddress>(all: &[Nlri<A>]) -> UnsentIndex<A> {
    let mut index = UnsentIndex::new();
    for &p in all {
        index.insert(p, 10);
    }
    index
}

fn family<A: IpAddress>(c: &mut Criterion, name: &str) {
    for mixed in [false, true] {
        let lengths = if mixed { "mixed" } else { "one_length" };
        let mut group = c.benchmark_group(format!("unsent_index/{name}/{lengths}"));
        group.sample_size(10);
        for n in [1_000, 100_000, 1_000_000] {
            let all: Vec<Nlri<A>> = (0..n).map(|i| prefix(i, mixed)).collect();
            group.throughput(Throughput::Elements(n as u64));
            group.bench_function(BenchmarkId::new("fill", n), |b| {
                b.iter_with_large_drop(|| filled(&all));
            });
            group.bench_function(BenchmarkId::new("send", n), |b| {
                b.iter_batched(
                    || filled(&all),
                    |mut index| {
                        for &p in &all {
                            black_box(index.remove(p));
                        }
                        index
                    },
                    BatchSize::PerIteration,
                );
            });
            let index = filled(&all);
            group.bench_function(BenchmarkId::new("ask", n), |b| {
                b.iter(|| {
                    all.iter()
                        .filter(|&&p| index.blocking(p, 9).next().is_some())
                        .count()
                });
            });
            group.bench_function(BenchmarkId::new("inherit", n), |b| {
                b.iter_batched(
                    || filled(&all),
                    |mut index| {
                        for &p in &all {
                            index.inherit(p, 5);
                        }
                        index
                    },
                    BatchSize::PerIteration,
                );
            });
        }
        group.finish();
    }
}

fn benches(c: &mut Criterion) {
    family::<Ipv4Addr>(c, "ipv4");
    family::<Ipv6Addr>(c, "ipv6");
}

criterion_group!(unsent, benches);
criterion_main!(unsent);
