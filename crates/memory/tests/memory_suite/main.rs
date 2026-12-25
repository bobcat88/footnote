//! Footnote Memory integration tests, linked once.

#[path = "../candidate_cache_738.rs"]
mod candidate_cache_738;
#[path = "../candidate_pool_clone_781.rs"]
mod candidate_pool_clone_781;
#[path = "../hot_index_983.rs"]
mod hot_index_983;
#[path = "../merge.rs"]
mod merge;
#[path = "../recovery.rs"]
mod recovery;
#[path = "../scale_baseline_bench.rs"]
mod scale_baseline_bench;

/// One lock for every test that clears, toggles or inspects the process-wide candidate cache or hot index (#1034).
/// A test that failed while holding it must not fail the others, so poisoning is ignored.
pub(crate) fn cache_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
