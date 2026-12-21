//! Deterministic seeded RNG (SplitMix64) — frozen copy.
//!
//! This is a byte-for-byte behavioral copy of `benchmark_qa::SeededRng`
//! (the QA machinery crate's RNG). It lives here, duplicated, so that
//! `benchmark-qa-build` keeps ZERO dependencies on runtime crates: the
//! `benchmark-qa` build script depends on this crate, and any
//! `benchmark-qa-build` → `benchmark-qa` edge would close a package cycle
//! cargo rejects.
//!
//! The converter's choice shuffle MUST stay bit-identical to this algorithm:
//! every converted artifact is pinned by sha256 in `qa.lock.yaml`, so any
//! drift here fails every downstream verification. Do not "improve" this
//! code — if the RNG must change, it changes in `benchmark-qa` first, is
//! copied here verbatim, and the lock is re-pinned deliberately.

/// Deterministic seeded RNG (SplitMix64). Frozen copy of
/// `benchmark_qa::SeededRng` — see the module docs above.
#[derive(Debug, Clone)]
pub struct SeededRng(u64);

impl SeededRng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next raw SplitMix64 state output. Public so the determinism
    /// guarantee is testable; sampling itself goes through
    /// [`SeededRng::below`] and [`SeededRng::shuffle`].
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    /// Uniform index in `0..bound` (bound must be > 0).
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    /// Fisher–Yates shuffle in place.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}
