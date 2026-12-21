//! Cross-crate RNG equivalence — the frozen-copy contract, machine-checked.
//!
//! `benchmark_qa_build::rng` is a deliberate byte-for-byte behavioral copy
//! of [`benchmark_qa::SeededRng`]: the build crate must stay dependency-free
//! of runtime crates (the `benchmark-qa` build script depends on it, so a
//! `benchmark-qa-build` → `benchmark-qa` edge would close a package cycle),
//! and the converter's choice shuffle MUST stay bit-identical — every
//! converted artifact is pinned by sha256 in `qa.lock.yaml`.
//!
//! The two copies are currently identical, but the repo has a
//! duplicate-implementation history: these tests make drift a test failure
//! instead of a review finding. For several seeds (including the GPQA
//! freeze seed `20261221`), the two RNGs must produce identical `next_u64`
//! streams, identical `below` draws, and identical shuffles of the same
//! slice.

const SEEDS: [u64; 4] = [0, 1, 42, 20261221];

/// The raw SplitMix64 streams of the two copies never diverge.
#[test]
fn next_u64_streams_are_identical_across_the_two_copies() {
    for &seed in &SEEDS {
        let mut a = benchmark_qa::SeededRng::new(seed);
        let mut b = benchmark_qa_build::rng::SeededRng::new(seed);
        for draw in 0..64 {
            assert_eq!(
                a.next_u64(),
                b.next_u64(),
                "seed {seed}: next_u64 diverged at draw {draw} — the frozen \
                 copy in benchmark_qa_build::rng drifted from \
                 benchmark_qa::SeededRng"
            );
        }
    }
}

/// The uniform-index draws never diverge (the shuffle's primitive).
#[test]
fn below_draws_are_identical_across_the_two_copies() {
    for &seed in &SEEDS {
        let mut a = benchmark_qa::SeededRng::new(seed);
        let mut b = benchmark_qa_build::rng::SeededRng::new(seed);
        for bound in [1usize, 2, 4, 7, 198] {
            for _ in 0..16 {
                assert_eq!(
                    a.below(bound),
                    b.below(bound),
                    "seed {seed}, bound {bound}: below diverged"
                );
            }
        }
    }
}

/// Shuffles of the same slice with the same seed are identical — including
/// the pool shape the converter shuffles (four choices per question) and
/// larger shapes.
#[test]
fn shuffles_are_identical_across_the_two_copies() {
    for &seed in &SEEDS {
        for len in [4usize, 5, 16, 64] {
            let base: Vec<u32> = (0..len as u32).collect();
            let mut a = base.clone();
            benchmark_qa::SeededRng::new(seed).shuffle(&mut a);
            let mut b = base.clone();
            benchmark_qa_build::rng::SeededRng::new(seed).shuffle(&mut b);
            assert_eq!(
                a, b,
                "seed {seed}, len {len}: shuffle diverged — the converter's \
                 choice shuffle would drift from the runtime RNG"
            );
        }
    }
}
