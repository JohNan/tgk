//! Scoped multi-threading helpers for heavy per-frame stages.
//!
//! Call [`share`] to decide how many worker threads a workload warrants, then pass the work
//! chunks to [`run_at_once`] to execute them in parallel.

use std::ops::Range;
use std::sync::OnceLock;

/// Upper bound on threads used by a single frame-processing stage.
pub const MOST_THREADS: usize = 8;

/// Returns the cached hardware concurrency reported by the OS (defaulting to `1`).
#[must_use]
pub fn threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from))
}

/// Computes how many threads to split `work` across so each handles at least `least` units.
///
/// Returns `1` when `work < 2 * least`, and caps the result at `threads().min(MOST_THREADS)`.
#[must_use]
pub fn share(work: u64, least: u64) -> usize {
    usize::try_from(work / least.max(1))
        .unwrap_or(usize::MAX)
        .clamp(1, threads().min(MOST_THREADS))
}

/// Splits `0..len` into `count` ranges that differ by at most one in length, in order.
///
/// ```
/// use tgk_core::parallel::split;
///
/// assert_eq!(split(10, 3).collect::<Vec<_>>(), [0..3, 3..6, 6..10]);
/// ```
pub fn split(len: usize, count: usize) -> impl ExactSizeIterator<Item = Range<usize>> + Clone {
    (0..count).map(move |index| len * index / count..len * (index + 1) / count)
}

/// Runs `job` on every item in parallel using scoped threads, returning once all finish.
///
/// The first item runs on the calling thread and the remaining items run on spawned worker
/// threads. A single-item iterator runs inline with zero thread overhead or allocation.
pub fn run_at_once<T: Send>(items: impl IntoIterator<Item = T>, job: impl Fn(T) + Sync) {
    let mut items = items.into_iter().peekable();
    let Some(first) = items.next() else {
        return;
    };
    if items.peek().is_none() {
        job(first);
        return;
    }
    let job = &job;
    std::thread::scope(|scope| {
        for item in items {
            scope.spawn(move || job(item));
        }
        job(first);
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::thread::ThreadId;

    use super::*;

    #[test]
    fn work_is_shared_by_the_least_each_thread_takes() {
        assert_eq!(share(0, 100), 1);
        assert_eq!(share(199, 100), 1);
        let most = threads().min(MOST_THREADS);
        assert_eq!(share(200, 100), 2.min(most));
        assert_eq!(share(u64::MAX, 1), most);
        // No least is taken as one.
        assert_eq!(share(3, 0), 3.min(most));
    }

    #[test]
    fn every_item_runs_once_the_first_on_this_thread() {
        for count in [0, 1, 2, 9] {
            let ran: Mutex<Vec<(usize, ThreadId)>> = Mutex::new(Vec::new());
            run_at_once(0..count, |item| {
                ran.lock()
                    .unwrap()
                    .push((item, std::thread::current().id()));
            });
            let mut ran = ran.into_inner().unwrap();
            ran.sort_by_key(|&(item, _)| item);
            let items: Vec<usize> = ran.iter().map(|&(item, _)| item).collect();
            assert_eq!(items, (0..count).collect::<Vec<_>>());
            if let Some(&(_, thread)) = ran.first() {
                assert_eq!(thread, std::thread::current().id());
            }
            let others = ran
                .iter()
                .skip(1)
                .filter(|&&(_, thread)| thread == std::thread::current().id());
            assert_eq!(others.count(), 0, "{count} items");
        }
    }
}
