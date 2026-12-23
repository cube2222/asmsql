//! Settings of the system's memory allocator.

/// Makes the system's allocator keep freed memory, and take new memory in large regions. This is for
/// programs to call when they start, because it affects everything in the process.
///
/// Linux needs a lot of time to provide fresh memory, and by default, its allocator asks for every larger
/// buffer separately and gives it back right after. Queries with many groups take about half as long
/// without that. On macOS it isn't needed. See `research/20261223-graviton-results.md`.
pub fn keep_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    for (setting, value) in [
        (libc::M_TOP_PAD, 64 << 20),
        // From which size on buffers are separate, and how much may be free. Both as large as possible.
        (libc::M_MMAP_THRESHOLD, i32::MAX),
        (libc::M_TRIM_THRESHOLD, i32::MAX),
    ] {
        assert_eq!(unsafe { libc::mallopt(setting, value) }, 1);
    }
}
