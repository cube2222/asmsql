//! Settings for the whole process.

use crate::{attach::finish_all, copy::remove_unfinished, s3::cancel_unfinished};
use std::{mem::zeroed, ptr::{null, null_mut}, sync::atomic::{AtomicBool, Ordering::Relaxed}};

/// Makes Ctrl-C and other signals that end the process first remove files that `COPY` hasn't finished, also on S3, and let sources finish that were attached. This is for programs to call when they
/// start, before there are other threads. `goes_on` gets each signal first, and if it returns true, nothing else happens.
pub fn clean_up_at_signals(goes_on: impl Fn(i32) -> bool + Send + 'static) {
    unsafe {
        let mut signals = zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut action: libc::sigaction = zeroed();
            libc::sigaction(signal, null(), &mut action);
            // For example with `nohup`.
            if action.sa_sigaction != libc::SIG_IGN {
                libc::sigaddset(&mut signals, signal);
            }
        }
        // Threads that start later do the same, so only this one gets them.
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, null_mut());
        std::thread::spawn(move || {
            let mut signal = 0;
            loop {
                libc::sigwait(&signals, &mut signal);
                if !goes_on(signal) {
                    break;
                }
            }
            // After that, no `COPY` that reads from a source is running anymore.
            finish_all();
            remove_unfinished();
            cancel_unfinished();
            // From here on, it's as if nobody had waited for it.
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, null_mut());
            libc::raise(signal);
        });
    }
}

/// Makes the system's allocator take memory in large regions, and keep what's freed.
/// This is for programs to call when they start, because it affects everything in the process.
///
/// Linux needs a lot of time to provide fresh memory, and by default, its allocator asks for every larger
/// buffer separately and gives it back right after. Large regions can also use large pages. Queries with
/// many groups take about half as long this way. If the free memory is in many small pieces, Linux first
/// has to make large pages, which can take longer than the whole query, so none of them are given back.
/// On macOS it isn't needed. See `docs/research/20261228-graviton.md`.
pub fn use_large_regions() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // The second one is from which size on buffers are separate. The last one is how much can be free at
    // the end of the first thread's memory before that's given back, and -1 means that it never is.
    for (setting, value) in [(libc::M_TOP_PAD, 64 << 20), (libc::M_MMAP_THRESHOLD, i32::MAX), (libc::M_TRIM_THRESHOLD, -1)] {
        assert_eq!(unsafe { libc::mallopt(setting, value) }, 1);
    }
    KEEPS_MEMORY.store(true, Relaxed);
}

static KEEPS_MEMORY: AtomicBool = AtomicBool::new(false);

/// Gives free memory back if the process keeps more than this. The allocator has separate memory for each thread, and what one of them has freed is of no use for the
/// others. With every query, other threads can be the ones that need much, so without a limit, a process that repeats the same query can end up with several times of
/// what it needs.
pub(crate) fn keep_at_most(most: usize) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if KEEPS_MEMORY.load(Relaxed) && taken() > most && unsafe { libc::mallinfo2() }.fordblks > most {
        give_memory_back();
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let _ = most;
}

/// How much memory of the system the process has at the moment, with everything that's in it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn taken() -> usize {
    let pages = std::fs::read_to_string("/proc/self/statm").ok().and_then(|numbers| numbers.split(' ').nth(1)?.parse::<usize>().ok());
    pages.unwrap_or(0) * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize
}

/// Gives all memory that's free back to the system. With [`use_large_regions`], the process keeps it otherwise, and what it keeps grows with every query that's
/// different from the ones before. On macOS, this does nothing.
pub fn give_memory_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Allows this process to have as many open files and connections as the system lets it. By default,
/// that's often only 256 or 1024, which is too few for tables that consist of many files. This is also
/// for programs to call when they start, before they have other threads.
pub fn allow_many_files() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    // macOS says that there's no upper limit, but may not accept that. It always allows 10240.
    for files in [limit.rlim_max, limit.rlim_max.min(10240)] {
        let more = libc::rlimit { rlim_cur: files, ..limit };
        if files > limit.rlim_cur && unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &more) } == 0 {
            break;
        }
    }
    // Linux makes room for 64 files at first, and doubles that whenever it's not enough. With several threads, each time takes several milliseconds, because it waits for all cores.
    unsafe {
        let last = libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, USUAL_FILES - 1);
        if last >= 0 {
            libc::close(last);
        }
    }
}

/// Room for so many files takes 128 KB, and a few microseconds.
const USUAL_FILES: i32 = 1 << 14;
