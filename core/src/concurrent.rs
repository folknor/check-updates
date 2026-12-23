//! Bounded concurrency on plain threads.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

/// Work that panicked instead of returning, with the panic's message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("panicked: {0}")]
pub struct TaskPanic(String);

/// The payload of a caught panic or of a failed thread join.
impl From<Box<dyn Any + Send>> for TaskPanic {
    fn from(payload: Box<dyn Any + Send>) -> Self {
        let message = payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".to_string());
        Self(message)
    }
}

/// Run `work`, turning a panic into an error.
pub fn catch_panic<R>(work: impl FnOnce() -> R) -> Result<R, TaskPanic> {
    catch_unwind(AssertUnwindSafe(work)).map_err(TaskPanic::from)
}

/// Run `work` on every item with at most `limit` items in progress, and
/// return the outcomes in item order.
///
/// `finished` runs on the calling thread, once per item in completion order,
/// with the item's position. A panic in `work` is that item's outcome and
/// leaves the other items unaffected.
pub fn run_bounded<T, R>(
    items: &[T],
    limit: usize,
    work: impl Fn(&T) -> R + Sync,
    mut finished: impl FnMut(usize, &Result<R, TaskPanic>),
) -> Vec<Result<R, TaskPanic>>
where
    T: Sync,
    R: Send,
{
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    let mut outcomes: Vec<Option<Result<R, TaskPanic>>> = items.iter().map(|_| None).collect();

    thread::scope(|scope| {
        for _ in 0..limit.max(1).min(items.len()) {
            let sender = sender.clone();
            let (next, work) = (&next, &work);
            scope.spawn(move || {
                loop {
                    let position = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(position) else {
                        break;
                    };
                    let outcome = catch_panic(|| work(item));
                    // The receiver is gone only if `finished` panicked.
                    if sender.send((position, outcome)).is_err() {
                        break;
                    }
                }
            });
        }
        // The loop below ends when the last worker drops its sender.
        drop(sender);
        for (position, outcome) in receiver {
            finished(position, &outcome);
            outcomes[position] = Some(outcome);
        }
    });

    outcomes
        .into_iter()
        .map(|outcome| outcome.expect("every item has an outcome"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn outcomes_follow_item_order_and_a_panic_stays_with_its_item() {
        let mut finished = Vec::new();
        let outcomes = run_bounded(
            &[1, 2, 3, 4],
            2,
            |item| {
                assert!(*item != 2, "item {item} failed");
                item * 10
            },
            |position, _| finished.push(position),
        );
        assert_eq!(outcomes[0], Ok(10));
        assert_eq!(outcomes[1], Err(TaskPanic("item 2 failed".to_string())));
        assert_eq!(outcomes[2..], [Ok(30), Ok(40)]);
        finished.sort_unstable();
        assert_eq!(finished, [0, 1, 2, 3]);
    }

    #[test]
    fn items_in_progress_never_exceed_the_limit() {
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        run_bounded(
            &[(); 12],
            3,
            |()| {
                peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(5));
                active.fetch_sub(1, Ordering::SeqCst);
            },
            |_, _| {},
        );
        assert!((1..=3).contains(&peak.load(Ordering::SeqCst)));
    }

    #[test]
    fn no_items_is_no_work() {
        let outcomes = run_bounded(&[(); 0], 4, |()| (), |_, _| panic!("nothing finished"));
        assert!(outcomes.is_empty());
    }
}
