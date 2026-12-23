//! Settings of the system's memory allocator.

/// Makes the system's allocator take memory in large regions, and as a result, also keep what's freed.
/// This is for programs to call when they start, because it affects everything in the process.
///
/// Linux needs a lot of time to provide fresh memory, and by default, its allocator asks for every larger
/// buffer separately and gives it back right after. Large regions can also use large pages. Queries with
/// many groups take about half as long this way. On macOS it isn't needed. See
/// `research/20261223-graviton-results.md`.
pub fn use_large_regions() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // The second one is from which size on buffers are separate.
    for (setting, value) in [(libc::M_TOP_PAD, 64 << 20), (libc::M_MMAP_THRESHOLD, i32::MAX)] {
        assert_eq!(unsafe { libc::mallopt(setting, value) }, 1);
    }
}
