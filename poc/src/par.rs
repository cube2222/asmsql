use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Hands out item indexes to threads. Each worker calls `next` until it returns `None`.
pub struct Queue {
    next: AtomicUsize,
    len: usize,
}

impl Queue {
    pub fn next(&self) -> Option<usize> {
        let i = self.next.fetch_add(1, Relaxed);
        (i < self.len).then_some(i)
    }
}

/// Runs `worker` on `threads` threads over `len` items and collects one result per thread.
pub fn run<R: Send>(threads: usize, len: usize, worker: impl Fn(&Queue) -> R + Sync) -> Vec<R> {
    let queue = Queue { next: AtomicUsize::new(0), len };
    if threads == 1 {
        return vec![worker(&queue)];
    }
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(|| worker(&queue))).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}
