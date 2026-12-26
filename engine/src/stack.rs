// how much of the current thread's stack is left, for code that goes one call deeper for each
// level of what a page nests

// whether less than one part in `parts` is left, or none where the system does not tell
pub(crate) fn below(parts: usize) -> Option<bool> {
    let marker = 0u8;
    let here = std::hint::black_box(&marker) as *const u8 as usize;
    bounds().map(|(low, high)| here.saturating_sub(low) < (high - low) / parts)
}

// whether a walk down the page has to stop where it is, with what is below left out
pub(crate) fn is_low() -> bool {
    below(16) == Some(true)
}

#[cfg(windows)]
fn bounds() -> Option<(usize, usize)> {
    let mut low = 0usize;
    let mut high = 0usize;
    // safety: reads the current thread's stack bounds from the TEB
    unsafe {
        windows::Win32::System::Threading::GetCurrentThreadStackLimits(&mut low, &mut high);
    }
    (low > 0).then_some((low, high))
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn bounds() -> Option<(usize, usize)> {
    use std::ffi::c_void;
    unsafe extern "C" {
        fn pthread_self() -> usize;
        fn pthread_getattr_np(thread: usize, attributes: *mut c_void) -> i32;
        fn pthread_attr_getstack(
            attributes: *const c_void,
            low: *mut *mut c_void,
            size: *mut usize,
        ) -> i32;
        fn pthread_attr_destroy(attributes: *mut c_void) -> i32;
    }
    thread_local! {
        // kept because the lookup reads /proc/self/maps on the main thread
        static BOUNDS: Option<(usize, usize)> = {
            // larger than the 56 to 64 bytes of a pthread_attr_t
            let mut attributes = [0u64; 16];
            let attributes = attributes.as_mut_ptr().cast::<c_void>();
            let mut low = std::ptr::null_mut();
            let mut size = 0usize;
            // safety: the attributes are filled in before they are read, and only then freed
            unsafe {
                if pthread_getattr_np(pthread_self(), attributes) != 0 {
                    None
                } else {
                    let found = pthread_attr_getstack(attributes, &mut low, &mut size) == 0;
                    pthread_attr_destroy(attributes);
                    (found && !low.is_null()).then_some((low as usize, low as usize + size))
                }
            }
        };
    }
    BOUNDS.with(|bounds| *bounds)
}

#[cfg(target_os = "macos")]
fn bounds() -> Option<(usize, usize)> {
    unsafe extern "C" {
        fn pthread_self() -> usize;
        fn pthread_get_stackaddr_np(thread: usize) -> usize;
        fn pthread_get_stacksize_np(thread: usize) -> usize;
    }
    // safety: both only read the current thread's own record
    unsafe {
        let thread = pthread_self();
        let high = pthread_get_stackaddr_np(thread);
        Some((high.checked_sub(pthread_get_stacksize_np(thread))?, high))
    }
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
fn bounds() -> Option<(usize, usize)> {
    None
}
