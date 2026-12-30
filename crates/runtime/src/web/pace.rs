//! How many requests to send at once, and when to stop waiting for one. The numbers are measured in
//! `docs/research/20261228-s3.md`.

use futures_util::future::select_ok;
use std::{
    io,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::sleep,
};

/// Limits how many requests run at once, but allows more if they are small.
///
/// A small request mostly waits for its first byte, while a large one receives data most of the time. So
/// each takes permits for the share of the time in which it receives data. With too few requests, the
/// network isn't busy. With too many, it loses packets, and S3 takes a while to send them again.
pub struct Limit {
    permits: Semaphore,
    /// The fewest that a request takes.
    least: usize,
}

/// Permits for a connection that receives data all the time.
const FULL: usize = 1024;

/// How many of those fill the network, for each core. Cloud instances with more cores have faster
/// networks as well. This is measured on one with 8 cores and 17 Gbit/s.
const PER_CORE: usize = 2;

/// The fewest permits that a request takes, which limits the connections to 128 for each core.
const LEAST: usize = 16;

/// What a connection could receive in the time that it takes until the first byte.
const LATENCY_BYTES: usize = 3 << 20;

fn permits(bytes: usize, least: usize) -> usize {
    (FULL * bytes / (bytes + LATENCY_BYTES)).max(least)
}

fn all_permits() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    PER_CORE * cores.max(8) * FULL
}

/// How many requests of this size run at once.
pub fn at_once(bytes: usize) -> usize {
    all_permits() / permits(bytes, LEAST)
}

impl Limit {
    pub fn new() -> Self {
        Limit { permits: Semaphore::new(all_permits()), least: LEAST }
    }

    /// So many at once, however large they are.
    pub fn of(count: usize) -> Self {
        Limit { permits: Semaphore::new(count * FULL), least: FULL }
    }

    pub async fn acquire(&self, bytes: usize) -> SemaphorePermit<'_> {
        self.permits.acquire_many(permits(bytes, self.least) as u32).await.expect("it's never closed")
    }
}

/// How long something usually takes, to notice when it takes unusually long.
pub struct Usual {
    /// A moving average, in microseconds.
    average: AtomicU64,
    /// Less than this is never unusual.
    least: Duration,
    times: AtomicUsize,
    unusual: AtomicUsize,
}

impl Usual {
    /// It starts with a guess, which soon doesn't matter anymore.
    pub fn new(guess: Duration, least: Duration) -> Self {
        Usual { average: AtomicU64::new(guess.as_micros() as u64), least, times: Default::default(), unusual: Default::default() }
    }

    pub fn record(&self, time: Duration) {
        self.times.fetch_add(1, Relaxed);
        let average = self.average.load(Relaxed);
        self.average.store((average * 15 + time.as_micros() as u64) / 16, Relaxed);
    }

    pub fn count_unusual(&self) {
        self.unusual.fetch_add(1, Relaxed);
    }

    /// From when on a time is unusual. If that already happened often, there's no limit, so that a slow
    /// server or network doesn't get even more to do.
    pub fn limit(&self) -> Option<Duration> {
        let few = self.unusual.load(Relaxed) < 5 + self.times.load(Relaxed) / 20;
        few.then(|| Duration::from_micros(self.average.load(Relaxed) * 4).max(self.least))
    }

    /// Runs something, and once more if it takes unusually long. Returns what's done first.
    pub async fn race<T, F: Future<Output = io::Result<T>>>(&self, run: impl Fn() -> F) -> io::Result<T> {
        let (started, limit) = (Instant::now(), self.limit());
        let mut first = Box::pin(run());
        let result = tokio::select! {
            result = &mut first => result,
            () = sleep(limit.unwrap_or_default()), if limit.is_some() => {
                self.count_unusual();
                select_ok([first, Box::pin(run())]).await.map(|(result, _)| result)
            }
        };
        self.record(started.elapsed());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_faster_one_wins() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let usual = Usual::new(Duration::from_millis(1), Duration::from_millis(2));
            let started = AtomicUsize::new(0);
            // Only the first one of every pair hangs.
            let run = || {
                let number = started.fetch_add(1, Relaxed);
                async move {
                    if number.is_multiple_of(2) {
                        sleep(Duration::from_secs(5)).await;
                    }
                    Ok(number)
                }
            };
            for i in 0..5 {
                assert_eq!(usual.race(run).await.unwrap(), 2 * i + 1);
            }
            // Now that's not unusual anymore, until there are enough others.
            assert_eq!(usual.limit(), None);
            (0..20).for_each(|_| usual.record(Duration::from_millis(3)));
            let limit = usual.limit().unwrap();
            assert!((Duration::from_millis(8)..Duration::from_millis(50)).contains(&limit), "{limit:?}");
        });
    }
}
