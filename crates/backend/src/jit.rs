//! Memory for generated code.

use crate::allocate::Allocated;
use std::{ffi::c_void, ptr::null_mut};

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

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
        let words = function.code.encode();
        let len = size_of_val(&words[..]);
        unsafe {
            let access = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
            let start = libc::mmap(null_mut(), len, access, libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT, -1, 0);
            assert_ne!(start, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
            // This only makes it writable for the current thread, so others can keep running code.
            libc::pthread_jit_write_protect_np(0);
            words.as_ptr().copy_to_nonoverlapping(start.cast(), words.len());
            libc::pthread_jit_write_protect_np(1);
            sys_icache_invalidate(start, len);
            Kernel { start, len }
        }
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
