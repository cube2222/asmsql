//! An allocator that finds accesses outside of buffers, also those of generated code: larger buffers are right before or right after memory
//! that can't be accessed, and so is everything that was freed. New memory is full of a pattern.
//!
//! It does nothing until [`protect`] is called, or [`protect_here`] for a single thread.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    ptr::null_mut,
    slice::from_raw_parts,
    sync::{
        OnceLock,
        atomic::{
            AtomicU8, AtomicUsize,
            Ordering::{Relaxed, SeqCst},
        },
    },
};

/// Where the memory is that can't be accessed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Before = 1,
    After = 2,
}

/// Buffers from this size on are protected. Others are only filled with the pattern, because protecting them takes some microseconds.
const SMALLEST: usize = 512;

/// Address space for all protected buffers, one after the other. None of it is used twice.
const SPACE: usize = 1 << 42;

/// The process ends if all buffers together have more than this.
const MOST: usize = 3 << 30;

/// The code that the process ends with then.
pub const TOO_MUCH_MEMORY: i32 = 77;

/// Filling more than this at both ends of a buffer would only take time.
const FILLED: usize = 4 << 20;

pub struct Guard;

static SIDE: AtomicU8 = AtomicU8::new(0);
static PATTERN: AtomicU8 = AtomicU8::new(0);
thread_local! {
    /// The same as `SIDE`, for one thread.
    static OWN_SIDE: Cell<u8> = const { Cell::new(0) };
}
static START: OnceLock<usize> = OnceLock::new();
/// How much of the address space was used so far, and how much memory is in use.
static USED: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Protects all buffers from now on, on one side, and fills new ones with this byte.
pub fn protect(side: Side, pattern: u8) {
    prepare(pattern);
    SIDE.store(side as u8, SeqCst);
}

/// The same for what this thread allocates while a function runs.
pub fn protect_here<T>(side: Side, pattern: u8, run: impl FnOnce() -> T) -> T {
    /// Also after a panic.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OWN_SIDE.set(0);
        }
    }
    prepare(pattern);
    let _reset = Reset;
    OWN_SIDE.set(side as u8);
    run()
}

fn prepare(pattern: u8) {
    START.get_or_init(|| {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE;
        let start = unsafe { libc::mmap(null_mut(), SPACE, libc::PROT_NONE, flags, -1, 0) };
        assert_ne!(start, libc::MAP_FAILED);
        start as usize
    });
    PATTERN.store(pattern, Relaxed);
}

fn side() -> u8 {
    SIDE.load(Relaxed) | OWN_SIDE.get()
}

pub fn stop_protecting() {
    SIDE.store(0, SeqCst);
}

/// Whether an address is in memory that was protected at some time.
pub fn is_protected(address: usize) -> bool {
    START.get().is_some_and(|start| (*start..start + SPACE).contains(&address))
}

fn page_size() -> usize {
    static SIZE: AtomicUsize = AtomicUsize::new(0);
    if SIZE.load(Relaxed) == 0 {
        SIZE.store(unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize, Relaxed);
    }
    SIZE.load(Relaxed)
}

/// How many seconds a process may wait for something, see [`limit_time`].
const MOST_WAITING: u32 = 300;

/// From now on, the process may use this many seconds of CPU time. Waiting doesn't count, because it depends on what else the machine does. In one long
/// run, nothing got anywhere for half a minute. But a process that waits for very long ends as well. 0 takes both limits away.
pub fn limit_time(seconds: u32) {
    let none = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let limit = libc::itimerval { it_interval: none, it_value: libc::timeval { tv_sec: seconds as _, tv_usec: 0 } };
    assert_eq!(unsafe { libc::setitimer(libc::ITIMER_PROF, &limit, null_mut()) }, 0);
    unsafe { libc::alarm(if seconds > 0 { MOST_WAITING } else { 0 }) };
}

/// What's wrong if this signal has ended a process with such a limit.
pub fn without_end(signal: i32) -> Option<&'static str> {
    match signal {
        libc::SIGPROF => Some("it doesn't end"),
        libc::SIGALRM => Some("it waits forever"),
        _ => None,
    }
}

/// Ends the process, because something is wrong with the test itself.
pub fn end(reason: &str) -> ! {
    stop_protecting();
    eprintln!("{reason}");
    std::process::exit(1)
}

/// Nothing here may allocate memory or panic.
fn stop(reason: &str, code: i32) -> ! {
    unsafe {
        libc::write(2, reason.as_ptr().cast(), reason.len());
        libc::_exit(code)
    }
}

unsafe fn fill(at: *mut u8, len: usize) {
    let pattern = PATTERN.load(Relaxed);
    unsafe {
        at.write_bytes(pattern, len.min(FILLED));
        if len > FILLED {
            let last = (len - FILLED).min(FILLED);
            at.add(len - last).write_bytes(pattern, last);
        }
    }
}

/// `None` if this one doesn't have to be protected.
unsafe fn protected(layout: Layout) -> Option<*mut u8> {
    let side = side();
    if side == 0 || layout.size() < SMALLEST {
        return None;
    }
    let page = page_size();
    let size = layout.size().next_multiple_of(page);
    if size > MOST || LIVE.fetch_add(size, Relaxed) + size > MOST {
        stop("@ too much memory\n", TOO_MUCH_MEMORY);
    }
    let from = USED.fetch_add(size + page, Relaxed);
    if from + size + 2 * page > SPACE {
        stop("no more address space\n", 1);
    }
    let start = (START.get().unwrap() + page + from) as *mut u8;
    if unsafe { libc::mprotect(start.cast(), size, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
        stop("can't get more memory\n", 1);
    }
    let unused = if side == Side::After as u8 { (size - layout.size()) & !(layout.align() - 1) } else { 0 };
    // What's between a buffer and the next page.
    unsafe { fill(start, unused) };
    Some(start.wrapping_add(unused))
}

unsafe impl GlobalAlloc for Guard {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let at = protected(layout).unwrap_or_else(|| System.alloc(layout));
            if side() != 0 && !at.is_null() {
                fill(at, layout.size());
            }
            at
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // Fresh pages are full of zeros.
        unsafe { protected(layout).unwrap_or_else(|| System.alloc_zeroed(layout)) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if !is_protected(at as usize) {
            return unsafe {
                if side() != 0 {
                    fill(at, layout.size());
                }
                System.dealloc(at, layout)
            };
        }
        let page = page_size();
        let (start, size) = (at as usize / page * page, layout.size().next_multiple_of(page));
        LIVE.fetch_sub(size, Relaxed);
        // This also gives the memory back.
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED;
        if unsafe { libc::mmap(start as *mut _, size, libc::PROT_NONE, flags, -1, 0) } == libc::MAP_FAILED {
            stop("can't give memory back\n", 1);
        }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        unsafe {
            if side() == 0 && !is_protected(at as usize) {
                return System.realloc(at, layout, size);
            }
            let new = self.alloc(Layout::from_size_align_unchecked(size, layout.align()));
            if !new.is_null() {
                new.copy_from_nonoverlapping(at, layout.size().min(size));
                self.dealloc(at, layout);
            }
            new
        }
    }
}

/// Memory between two pages that can't be accessed.
pub struct Guarded {
    start: *mut u8,
    mapped: usize,
    page: usize,
}

impl Guarded {
    pub fn new(len: usize) -> Self {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mapped = len.next_multiple_of(page) + 2 * page;
        unsafe {
            let start = libc::mmap(null_mut(), mapped, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0);
            assert_ne!(start, libc::MAP_FAILED);
            assert_eq!(libc::mprotect(start.byte_add(page), mapped - 2 * page, libc::PROT_READ | libc::PROT_WRITE), 0);
            Guarded { start: start.cast(), mapped, page }
        }
    }

    /// The first byte after the first guard.
    pub fn start(&self) -> *mut u8 {
        self.start.wrapping_add(self.page)
    }

    /// A copy of the bytes that ends `padding` bytes before the second guard.
    pub fn at_end(bytes: &[u8], padding: usize) -> (Self, &'static [u8]) {
        let guarded = Guarded::new(bytes.len() + padding);
        unsafe {
            let start = guarded.start.add(guarded.mapped - guarded.page - padding - bytes.len());
            start.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            (guarded, from_raw_parts(start, bytes.len()))
        }
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start.cast(), self.mapped) };
    }
}
