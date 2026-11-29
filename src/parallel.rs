//! Running blocking hardware calls for several monitors at once.

use std::panic;
use std::sync::{Mutex, PoisonError};
use std::thread;

const MAX_THREADS: usize = 8;

/// Applies `f` to every item and returns the results in order. With more
/// than one item, work runs across up to `MAX_THREADS` threads, so the total
/// time is bounded by the slowest items rather than the sum.
pub(crate) fn map_parallel<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 {
        return items.into_iter().map(f).collect();
    }

    let worker_count = items.len().min(MAX_THREADS);
    let results: Vec<Mutex<Option<R>>> = (0..items.len()).map(|_| Mutex::new(None)).collect();
    let queue = Mutex::new(items.into_iter().enumerate());

    thread::scope(|scope| {
        let f = &f;
        let queue = &queue;
        let results = &results;
        let run_worker = || {
            loop {
                let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
                let Some((index, item)) = next else {
                    break;
                };
                let value = f(item);
                *results[index]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(value);
            }
        };

        let handles = (1..worker_count)
            .map(|_| scope.spawn(run_worker))
            .collect::<Vec<_>>();
        run_worker();
        for handle in handles {
            handle
                .join()
                .unwrap_or_else(|payload| panic::resume_unwind(payload));
        }
    });

    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .expect("every item should have produced a result")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::map_parallel;

    #[test]
    fn results_keep_the_input_order() {
        assert_eq!(
            map_parallel(vec![3, 1, 2], |value| value * 10),
            [30, 10, 20]
        );
        assert_eq!(map_parallel(Vec::<i32>::new(), |value| value), []);
    }

    #[test]
    fn items_run_concurrently() {
        // Every item waits for all the others, so this only finishes if they
        // all run at the same time.
        let barrier = Barrier::new(3);
        let results = map_parallel(vec![1, 2, 3], |value| {
            barrier.wait();
            value
        });
        assert_eq!(results, [1, 2, 3]);
    }

    #[test]
    fn many_items_run_across_capped_workers_in_order() {
        let input = (0..20).collect::<Vec<_>>();
        let expected = (0..20).map(|value| value * 3).collect::<Vec<_>>();
        assert_eq!(map_parallel(input, |value| value * 3), expected);
    }
}
