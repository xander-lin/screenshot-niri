//! One budget for conversion, matching, preview expansion and overlay drawing.
//! These synchronous passes run in sequence. Each count includes the caller.

use std::cell::Cell;
use std::sync::OnceLock;

const MAX_THREADS: usize = 4;

thread_local! {
    static LIMIT: Cell<usize> = const { Cell::new(MAX_THREADS) };
}

/// Limit per-pass parallelism on the calling thread for a replay or test.
/// Worker closures process independent slices and never schedule another pass.
/// Nested limits can only reduce the budget. Restore it even on unwinding.
pub fn with_thread_limit<T>(limit: usize, run: impl FnOnce() -> T) -> T {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            LIMIT.set(self.0);
        }
    }
    let _restore = Restore(LIMIT.replace(limit.clamp(1, LIMIT.get())));
    run()
}

fn available_threads() -> usize {
    static AVAILABLE: OnceLock<usize> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
    })
}

/// How many threads should split `items` units of work.
///
/// `min_items_per_thread` is the smallest amount of work that pays for a
/// thread wake-up; below it the pass stays serial. The result is also bounded
/// by the machine and by [`MAX_THREADS`].
pub(crate) fn helper_threads(items: u64, min_items_per_thread: u64) -> usize {
    let per_thread = min_items_per_thread.max(1);
    if items < per_thread {
        return 1;
    }
    cap_threads(items / per_thread)
}

/// [`helper_threads`] for a caller that already knows how many ways it wants
/// to split the work.
pub(crate) fn cap_threads(desired: u64) -> usize {
    let desired = desired.clamp(1, LIMIT.get() as u64) as usize;
    if desired == 1 {
        1
    } else {
        available_threads().min(desired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_local_and_restored_after_unwinding() {
        let original = cap_threads(u64::MAX);
        assert!((1..=MAX_THREADS).contains(&original));
        with_thread_limit(2, || {
            assert_eq!(helper_threads(499_999, 250_000), 1);
            assert_eq!(helper_threads(500_000, 250_000), original.min(2));
            let result = std::panic::catch_unwind(|| {
                with_thread_limit(1, || {
                    with_thread_limit(4, || assert_eq!(cap_threads(4), 1));
                    assert_eq!(
                        std::thread::spawn(|| cap_threads(4)).join().unwrap(),
                        original
                    );
                    panic!("end replay");
                })
            });
            assert!(result.is_err());
            assert_eq!(cap_threads(4), original.min(2));
        });
        assert_eq!(cap_threads(4), original);
    }
}
