//! CI budget for per-TU cache-miss overhead (zccache#1670).
//!
//! Uses `test_support::miss_overhead`, the same fixture as the
//! `miss_overhead` criterion bench. Run by the `miss-overhead` job in
//! `.github/workflows/ci.yml`, which has `clang++`:
//! `soldr cargo test -p zccache-daemon-core --features test-support --lib
//! miss_overhead_budget -- --ignored --nocapture`.

use crate::test_support::miss_overhead::{
    DependencySource, MissOverheadFixture, MissOverheadSample,
};

/// Unjudged compiles (daemon caches, system-include probe) before measuring.
const WARMUP: u64 = 3;
/// Compiles per measured batch; the fastest of `BATCHES` is checked.
const PER_BATCH: u64 = 12;
const BATCHES: usize = 3;
async fn best_sample(source: DependencySource) -> Option<MissOverheadSample> {
    let mut fixture = MissOverheadFixture::start(source).await?;
    fixture.warm_up(WARMUP).await;
    let mut best: Option<MissOverheadSample> = None;
    for _ in 0..BATCHES {
        let sample = fixture.measure(PER_BATCH).await;
        eprintln!(
            "{source:?}: wall {:?} compiler {:?} overhead/TU {:?} budget/TU {:?}",
            sample.wall / PER_BATCH as u32,
            sample.compiler_process / PER_BATCH as u32,
            sample.overhead_per_compile(),
            sample.budget_per_compile()
        );
        if best.is_none_or(|best| sample.budget_used() < best.budget_used()) {
            best = Some(sample);
        }
    }
    fixture.shutdown().await;
    best
}

/// The budget is `MissOverheadSample::budget_per_compile`: it catches a
/// miss-path regression like FastLED/fbuild#1464 (tens of ms per TU) without
/// reading a loaded runner as one.
async fn assert_budget(source: DependencySource) {
    let Some(sample) = best_sample(source).await else {
        eprintln!("clang++ not found; skipping {source:?} miss-overhead budget");
        return;
    };
    assert!(
        sample.within_budget(),
        "{source:?} miss overhead {:?}/TU exceeds the {:?} budget",
        sample.overhead_per_compile(),
        sample.budget_per_compile()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs clang++; run by the ci.yml miss-overhead job (zccache#1670)"]
async fn miss_overhead_budget_include_scan() {
    assert_budget(DependencySource::IncludeScan).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs clang++; run by the ci.yml miss-overhead job (zccache#1670)"]
async fn miss_overhead_budget_depfile() {
    assert_budget(DependencySource::Depfile).await;
}
