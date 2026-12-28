use std::{sync::Mutex, thread};

pub const WORKERS: usize = 4;

// Two independent reads with different result types. As with map, fall
// back to the calling thread when the system cannot start another worker.
pub fn join<A: Send, B>(left: impl Fn() -> A + Sync, right: impl FnOnce() -> B) -> (A, B) {
    thread::scope(|scope| {
        let Ok(worker) = thread::Builder::new().spawn_scoped(scope, &left) else {
            return (left(), right());
        };
        let b = right();
        (worker.join().expect("worker panicked"), b)
    })
}

// Bound simultaneous Git/SSH processes and filesystem walks. Workers take
// the next job as they finish, but write into slots in the original order.
pub fn map<T, R: Send>(
    items: impl IntoIterator<Item = T, IntoIter: ExactSizeIterator + Send>,
    run: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let items = items.into_iter();
    let workers = items.len().min(WORKERS);
    if workers < 2 {
        return items.map(run).collect();
    }

    let mut results: Vec<_> = (0..items.len()).map(|_| None).collect();
    let jobs = Mutex::new(items.zip(&mut results));
    let work = || loop {
        let Some((item, slot)) = jobs.lock().expect("job queue poisoned").next() else {
            break;
        };
        *slot = Some(run(item));
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
    results.into_iter().map(Option::unwrap).collect()
}
