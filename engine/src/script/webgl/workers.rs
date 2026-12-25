// threads that stay around to share out the work of a draw call, since a page makes many short
// calls each frame and starting threads for each costs more than many of them take

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

// a call's work, which each thread that joins in runs once
#[derive(Clone, Copy)]
struct Task(*const (dyn Fn() + Sync));

// safety: the work may run on any thread, and `Turn` keeps it alive while one runs it
unsafe impl Send for Task {}

#[derive(Default)]
struct State {
    task: Option<Task>,
    // how many more threads may join in, and how many are at work
    wanted: usize,
    running: usize,
    panicked: bool,
}

struct Workers {
    count: usize,
    state: Mutex<State>,
    wake: Condvar,
    finished: Condvar,
    // held by the one call that has the threads
    turn: Mutex<()>,
}

impl Workers {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self) {
        let mut state = self.state();
        loop {
            let Some(task) = state.task.filter(|_| state.wanted > 0) else {
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            state.wanted -= 1;
            state.running += 1;
            drop(state);
            // safety: the turn that set the task waits for `running` to be zero before it ends
            let outcome = catch_unwind(AssertUnwindSafe(|| unsafe { (*task.0)() }));
            state = self.state();
            state.running -= 1;
            state.panicked |= outcome.is_err();
            if state.running == 0 {
                self.finished.notify_all();
            }
        }
    }
}

// ends once no thread works on the task any more, also when the caller's own share panics
struct Turn<'a>(&'a Workers);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.task = None;
        state.wanted = 0;
        while state.running > 0 {
            state = self
                .0
                .finished
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn workers() -> &'static Workers {
    static WORKERS: OnceLock<&Workers> = OnceLock::new();
    WORKERS.get_or_init(|| {
        let helpers = std::thread::available_parallelism()
            .map_or(1, |count| count.get())
            .min(8)
            - 1;
        let workers: &Workers = Box::leak(Box::new(Workers {
            count: helpers,
            state: Mutex::default(),
            wake: Condvar::new(),
            finished: Condvar::new(),
            turn: Mutex::default(),
        }));
        for _ in 0..helpers {
            // with fewer threads than asked for, the caller does more of the work
            let _ = std::thread::Builder::new()
                .name("ceri-webgl".to_string())
                .spawn(|| workers.work());
        }
        workers
    })
}

// how many threads can work at once, the caller's included
pub(crate) fn most() -> usize {
    workers().count + 1
}

// does the work for each item, on the calling thread and up to `threads` less one others
pub(crate) fn each<T: Send>(items: Vec<T>, threads: usize, work: impl Fn(T) + Sync) {
    let items = Mutex::new(items.into_iter());
    let share = || {
        let next = || items.lock().unwrap_or_else(PoisonError::into_inner).next();
        while let Some(item) = next() {
            work(item);
        }
    };
    let workers = workers();
    let helpers = threads.saturating_sub(1).min(workers.count);
    let turn = workers.turn.try_lock();
    if helpers == 0 || turn.is_err() {
        return share();
    }
    let task: *const (dyn Fn() + Sync + '_) = &share;
    // safety: only the lifetime changes, and the turn below ends before `share` does
    let task: *const (dyn Fn() + Sync) = unsafe { std::mem::transmute(task) };
    {
        let mut state = workers.state();
        state.task = Some(Task(task));
        state.wanted = helpers;
        state.panicked = false;
    }
    for _ in 0..helpers {
        workers.wake.notify_one();
    }
    let ended = catch_unwind(AssertUnwindSafe(|| {
        let _turn = Turn(workers);
        share();
    }));
    let panicked = workers.state().panicked;
    // let go of before a panic goes on, so later calls get the threads again
    drop(turn);
    if let Err(panic) = ended {
        resume_unwind(panic);
    }
    assert!(
        !panicked,
        "a thread sharing the work of a draw call panicked"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_item_is_worked_on_once_from_many_callers() {
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for round in 0..200 {
                        let done: Vec<AtomicUsize> = (0..round % 17).map(|_| 0.into()).collect();
                        each(done.iter().collect(), 1 + round % 5, |count| {
                            count.fetch_add(1, Ordering::Relaxed);
                        });
                        assert!(done.iter().all(|count| count.load(Ordering::Relaxed) == 1));
                    }
                });
            }
        });
    }

    #[test]
    fn a_panic_reaches_the_caller_and_later_work_goes_on() {
        let panicking = catch_unwind(|| each((0..8).collect(), 8, |item| assert_ne!(item, 5)));
        assert!(panicking.is_err());
        let sum = AtomicUsize::new(0);
        each((0..8).collect(), 8, |item| {
            sum.fetch_add(item, Ordering::Relaxed);
        });
        assert_eq!(sum.into_inner(), 28);
    }
}
