//! Memory for generated code.

use crate::allocate::Allocated;
use std::{ffi::c_void, ptr::null_mut};

/// A function in executable memory, which is freed on drop.
pub struct Kernel {
    start: *mut c_void,
    len: usize,
}

// The code never changes after it was written.
unsafe impl Send for Kernel {}
unsafe impl Sync for Kernel {}

impl Kernel {
    pub fn new(function: &Allocated) -> Self {
        Kernel::try_new(function).expect("the function isn't too long")
    }

    /// `None` if the function is so long that branches don't reach all of it.
    pub fn try_new(function: &Allocated) -> Option<Self> {
        let words = function.code.encode()?;
        Some(Kernel { start: unsafe { executable(&words) }, len: size_of_val(&words[..]) })
    }

    /// The code as a function pointer.
    ///
    /// # Safety
    /// `F` has to be an `extern "C"` function with the right parameters, returning a `u64`. It must
    /// not be called after the kernel is dropped.
    pub unsafe fn function<F: Copy>(&self) -> F {
        const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
        unsafe { std::mem::transmute_copy(&self.start) }
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start, self.len) };
    }
}

unsafe fn map(len: usize, access: i32, flags: i32) -> *mut c_void {
    let start = unsafe { libc::mmap(null_mut(), len, access, libc::MAP_PRIVATE | libc::MAP_ANON | flags, -1, 0) };
    assert_ne!(start, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
    start
}

/// Copies code to new executable memory.
#[cfg(target_os = "macos")]
unsafe fn executable(words: &[u32]) -> *mut c_void {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }
    let len = size_of_val(words);
    unsafe {
        let start = map(len, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC, libc::MAP_JIT);
        // This only makes it writable for the current thread, so others can keep running code.
        libc::pthread_jit_write_protect_np(0);
        words.as_ptr().copy_to_nonoverlapping(start.cast(), words.len());
        libc::pthread_jit_write_protect_np(1);
        sys_icache_invalidate(start, len);
        start
    }
}

/// Copies code to new executable memory.
#[cfg(target_os = "linux")]
unsafe fn executable(words: &[u32]) -> *mut c_void {
    unsafe extern "C" {
        fn __clear_cache(start: *mut c_void, end: *mut c_void);
    }
    let len = size_of_val(words);
    unsafe {
        let start = map(len, libc::PROT_READ | libc::PROT_WRITE, 0);
        words.as_ptr().copy_to_nonoverlapping(start.cast(), words.len());
        __clear_cache(start, start.byte_add(len));
        let result = libc::mprotect(start, len, libc::PROT_READ | libc::PROT_EXEC);
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        start
    }
}
