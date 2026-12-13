/// Returns unused glibc heap pages to the operating system.
pub fn trim_c_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim(0)` is thread-safe in glibc and releases free top-of-heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Purges free pages from the calling thread's mimalloc heap and shared arenas.
pub fn collect_thread_heap() {
    // SAFETY: `mi_collect` is safe to call from any thread at any time.
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
}

/// Releases idle pages from both the calling thread's mimalloc heap and glibc arenas.
pub fn reclaim() {
    collect_thread_heap();
    trim_c_heap();
}
