//! Settings for the whole process.

/// Makes the system's allocator take memory in large regions, and keep what's freed.
/// This is for programs to call when they start, because it affects everything in the process.
///
/// Linux needs a lot of time to provide fresh memory, and by default, its allocator asks for every larger
/// buffer separately and gives it back right after. Large regions can also use large pages. Queries with
/// many groups take about half as long this way. If the free memory is in many small pieces, Linux first
/// has to make large pages, which can take longer than the whole query, so none of them are given back.
/// On macOS it isn't needed. See `docs/research/20261223-graviton-results.md`.
pub fn use_large_regions() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // The second one is from which size on buffers are separate. The last one is how much can be free at
    // the end of the first thread's memory before that's given back, and -1 means that it never is.
    for (setting, value) in [(libc::M_TOP_PAD, 64 << 20), (libc::M_MMAP_THRESHOLD, i32::MAX), (libc::M_TRIM_THRESHOLD, -1)] {
        assert_eq!(unsafe { libc::mallopt(setting, value) }, 1);
    }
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
/// for programs to call when they start.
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
}
