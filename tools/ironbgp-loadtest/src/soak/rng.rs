//! A small seeded generator (`SplitMix64`).
//!
//! Hand-rolled so that a seed printed in an evidence file keeps producing the
//! same operation sequence whatever versions of third-party crates are in the
//! lock file. A seed fixes *what* the workload does, not *when*: scheduling
//! and timing still vary between runs.

#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..n`. Returns 0 when `n` is 0.
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        // The modulo bias is irrelevant for picking workload items.
        usize::try_from(self.next_u64() % n as u64).expect("below n, which is a usize")
    }

    /// True with probability `percent`/100.
    pub fn percent(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    /// `k` distinct indexes in `0..n` (all of them when `k >= n`), ascending.
    pub fn sample(&mut self, n: usize, k: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..n).collect();
        let k = k.min(n);
        for i in 0..k {
            let j = i + self.below(n - i);
            all.swap(i, j);
        }
        all.truncate(k);
        all.sort_unstable();
        all
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference output of `SplitMix64` seeded with 0, so the sequence a
    /// recorded seed stands for cannot change unnoticed.
    #[test]
    fn matches_the_published_splitmix64_sequence() {
        let mut r = Rng::new(0);
        assert_eq!(r.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(r.next_u64(), 0x6E78_9E6A_A1B9_65F4);
        assert_eq!(r.next_u64(), 0x06C4_5D18_8009_454F);
    }

    #[test]
    fn same_seed_same_choices_and_samples_are_distinct() {
        let (mut a, mut b) = (Rng::new(42), Rng::new(42));
        let x = a.sample(100, 30);
        assert_eq!(x, b.sample(100, 30));
        assert_eq!(x.len(), 30);
        assert!(x.windows(2).all(|w| w[0] < w[1]) && x.iter().all(|&i| i < 100));
        assert_eq!(a.sample(3, 10), vec![0, 1, 2]);
        assert_eq!(a.below(0), 0);
    }
}
