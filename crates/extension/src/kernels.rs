//! Turns functions into kernels, and keeps the ones that all queries and threads share.

use crate::{Error, counted, fail, in_ms};
use backend::{Function, Kernel, Pool};
use std::{
    fmt,
    cell::Cell,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// How many kernels were generated, and how long that took, added up over all threads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Compiled {
    pub kernels: usize,
    pub time: Duration,
}

static KERNELS: AtomicUsize = AtomicUsize::new(0);
static NANOSECONDS: AtomicU64 = AtomicU64::new(0);

impl fmt::Display for Compiled {
    /// The time is that of all threads together, so it can be longer than the statement.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "compile {} CPU ({})", in_ms(self.time), counted(self.kernels, "kernel"))
    }
}

impl Compiled {
    /// Since the process started.
    pub fn so_far() -> Self {
        Compiled { kernels: KERNELS.load(Relaxed), time: Duration::from_nanos(NANOSECONDS.load(Relaxed)) }
    }

    pub fn since(self, before: Self) -> Self {
        Compiled { kernels: self.kernels - before.kernels, time: self.time - before.time }
    }
}

/// Compiles a function. If its code would get too large, the query [fails](fail).
pub fn compile(generate: impl FnOnce() -> Function) -> Kernel {
    let (start, start_of_thread) = (Instant::now(), time_of_thread());
    let kernel = generate().try_allocate(Pool::ALL).and_then(|function| Kernel::try_new(&function));
    // Nothing else can tell before that how much code there will be. It takes thousands of columns or conditions.
    let kernel = kernel.unwrap_or_else(|| fail(Error::Unsupported("so many columns, conditions or calculations at once. The code for them would get too large".into())));
    let time = start.elapsed();
    KERNELS.fetch_add(1, Relaxed);
    NANOSECONDS.fetch_add(time.as_nanos() as u64, Relaxed);
    COMPILED_HERE.set(COMPILED_HERE.get() + time_of_thread() - start_of_thread);
    kernel
}

thread_local! {
    static COMPILED_HERE: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// How long this thread has been running so far. That doesn't include the time when it was interrupted, because there are more threads or other programs than cores. Asking for it takes
/// 0.2 µs, ten times as long as asking a clock.
pub fn time_of_thread() -> Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// The same without generating code. For measuring how long something takes that happens many times.
pub fn working_time() -> Duration {
    time_of_thread() - COMPILED_HERE.get()
}

/// Kernels that all threads and queries share, by what they are for. They are never dropped, so there shouldn't be too many different ones.
///
/// ```
/// use backend::{Builder, Function, X};
/// use extension::SharedKernels;
///
/// /// A function that returns this number.
/// fn generate(number: u64) -> Function {
///     let mut f = Builder::new();
///     let result = f.constant::<X>(number);
///     f.ret(result);
///     f.finish()
/// }
///
/// static KERNELS: SharedKernels<u64> = SharedKernels::new();
/// let kernel: unsafe extern "C" fn() -> u64 = unsafe { KERNELS.get(5, generate) };
/// assert_eq!(unsafe { kernel() }, 5);
/// ```
// Threads look them up for each batch. So that mustn't write anything that others read: with 32 cores, even a lock that all of them only took for reading needed far more time than the
// query. Here, each entry is only written once, when it's added at the end of a list.
pub struct SharedKernels<K: 'static> {
    lists: [Place<K>; LISTS],
}

type Place<K> = OnceLock<Box<Entry<K>>>;

/// There are rarely more than a few dozen kernels of a kind, so nearly all lists have one entry at most.
const LISTS: usize = 64;

struct Entry<K: 'static> {
    key: K,
    kernel: Kernel,
    next: Place<K>,
}

impl<K: Clone + Eq + Hash> SharedKernels<K> {
    pub const fn new() -> Self {
        SharedKernels { lists: [const { OnceLock::new() }; LISTS] }
    }

    /// The first caller generates the kernel, and others who need the same one wait for that. `F` is the type of the function: `unsafe extern "C" fn(...) -> ...`.
    ///
    /// # Safety
    /// See [`Kernel::function`].
    pub unsafe fn get<F: Copy>(&self, key: K, generate: fn(K) -> Function) -> F {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let mut place = &self.lists[hasher.finish() as usize % LISTS];
        loop {
            let entry = place.get_or_init(|| Box::new(Entry { key: key.clone(), kernel: compile(|| generate(key.clone())), next: OnceLock::new() }));
            if entry.key == key {
                return unsafe { entry.kernel.function() };
            }
            place = &entry.next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::{Builder, X};

    /// A function that returns a number.
    fn number(number: u64) -> Function {
        let mut f = Builder::new();
        let result = f.constant::<X>(number);
        f.ret(result);
        f.finish()
    }

    /// With far more keys than lists, from several threads that start in different places.
    #[test]
    fn shared_kernels() {
        static KERNELS: SharedKernels<u64> = SharedKernels::new();
        std::thread::scope(|scope| {
            for thread in 0..4 {
                scope.spawn(move || {
                    for i in 0..1000 {
                        let key = (i + thread * 77) % 500;
                        let kernel: unsafe extern "C" fn() -> u64 = unsafe { KERNELS.get(key, number) };
                        assert_eq!(unsafe { kernel() }, key);
                    }
                });
            }
        });
        let entries = |list: &Place<u64>| std::iter::successors(list.get(), |entry| entry.next.get()).count();
        assert_eq!(KERNELS.lists.iter().map(entries).sum::<usize>(), 500);
    }
}
