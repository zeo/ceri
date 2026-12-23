// messages to cocoa objects through the objective-c runtime, and the main thread appkit needs

use std::ffi::{CStr, CString, c_char, c_void};

pub(crate) type Id = *mut c_void;
pub(crate) type Sel = *const c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Point {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Size {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Rect {
    pub(crate) origin: Point,
    pub(crate) size: Size,
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(class: Id, name: Sel, imp: *const c_void, types: *const c_char) -> i8;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    pub(crate) fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_sync_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn pthread_main_np() -> i32;
}

// sends a message whose argument and return types are spelled out, as the runtime casts
// objc_msgSend to them; a returned struct would need another entry point on x86_64
macro_rules! msg {
    ($receiver:expr, $selector:literal $(, $argument:expr => $kind:ty)* ; $returned:ty) => {{
        let send: unsafe extern "C" fn(
            $crate::objc::Id,
            $crate::objc::Sel
            $(, $kind)*
        ) -> $returned = std::mem::transmute($crate::objc::objc_msgSend as *const ());
        send($receiver, $crate::objc::selector($selector) $(, $argument)*)
    }};
}
pub(crate) use msg;

pub(crate) fn class(name: &CStr) -> Id {
    // SAFETY: the name is terminated
    unsafe { objc_getClass(name.as_ptr()) }
}

pub(crate) fn selector(name: &CStr) -> Sel {
    // SAFETY: the name is terminated
    unsafe { sel_registerName(name.as_ptr()) }
}

// a subclass of NSObject with methods given as selector, implementation and type encoding
// SAFETY: each implementation takes and returns what its encoding says
pub(crate) unsafe fn define_class(
    name: &CStr,
    methods: &[(&CStr, *const c_void, &CStr)],
) -> Result<Id, String> {
    // SAFETY: the names are terminated, and the class is registered after its methods are added
    unsafe {
        let class = objc_allocateClassPair(class(c"NSObject"), name.as_ptr(), 0);
        if class.is_null() {
            return Err(format!("the {} class exists", name.to_string_lossy()));
        }
        for (name, implementation, types) in methods {
            class_addMethod(class, selector(name), *implementation, types.as_ptr());
        }
        objc_registerClassPair(class);
        Ok(class)
    }
}

// an autoreleased NSString; one cut at a nul byte keeps what comes before it
pub(crate) fn string(text: &str) -> Id {
    let text = CString::new(text.split('\0').next().unwrap_or_default()).unwrap_or_default();
    // SAFETY: the text is terminated utf-8 and is copied
    unsafe {
        msg!(class(c"NSString"), c"stringWithUTF8String:", text.as_ptr() => *const c_char; Id)
    }
}

// SAFETY: the string is nil or a live NSString
pub(crate) unsafe fn text(string: Id) -> Option<String> {
    if string.is_null() {
        return None;
    }
    // SAFETY: the bytes live as long as the autorelease pool, past the copy
    unsafe {
        let bytes = msg!(string, c"UTF8String"; *const c_char);
        (!bytes.is_null()).then(|| CStr::from_ptr(bytes).to_string_lossy().into_owned())
    }
}

pub(crate) fn array(items: &[Id]) -> Id {
    // SAFETY: the array copies the pointers and retains the objects, none of which is nil
    unsafe {
        msg!(
            class(c"NSArray"),
            c"arrayWithObjects:count:",
            items.as_ptr() => *const Id,
            items.len() => usize;
            Id
        )
    }
}

pub(crate) fn application() -> Id {
    // SAFETY: the class method takes no arguments
    unsafe { msg!(class(c"NSApplication"), c"sharedApplication"; Id) }
}

pub(crate) fn pool<T>(work: impl FnOnce() -> T) -> T {
    struct Pool(*mut c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            // SAFETY: the pool was pushed on this thread
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }
    // SAFETY: the guard pops the pool as the call ends
    let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
    work()
}

pub(crate) fn is_main_thread() -> bool {
    // SAFETY: the call takes nothing and only reports
    unsafe { pthread_main_np() != 0 }
}

// runs on the main thread and waits; off it the app's loop has to be running
pub(crate) fn on_main<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    struct Job<F, T> {
        work: Option<F>,
        result: Option<T>,
    }
    extern "C" fn run<F: FnOnce() -> T, T>(context: *mut c_void) {
        // SAFETY: the job lives on the stack of the thread that waits for this call
        let job = unsafe { &mut *context.cast::<Job<F, T>>() };
        job.result = job.work.take().map(pool);
    }
    fn send<F: FnOnce() -> T, T>(work: F) -> T {
        let mut job = Job {
            work: Some(work),
            result: None,
        };
        // SAFETY: the call returns after the job has run
        unsafe {
            dispatch_sync_f(
                &raw const _dispatch_main_q,
                (&raw mut job).cast(),
                run::<F, T>,
            );
        }
        job.result.expect("the job ran")
    }
    if is_main_thread() {
        pool(work)
    } else {
        send(work)
    }
}

// runs on the main thread on a later turn of the app's loop
pub(crate) fn later_on_main(work: impl FnOnce() + Send + 'static) {
    extern "C" fn run<F: FnOnce()>(context: *mut c_void) {
        // SAFETY: the box was leaked for this one call
        pool(*unsafe { Box::from_raw(context.cast::<F>()) });
    }
    fn send<F: FnOnce()>(work: F) {
        // SAFETY: the queue runs the work once, which takes the box back
        unsafe {
            dispatch_async_f(
                &raw const _dispatch_main_q,
                Box::into_raw(Box::new(work)).cast(),
                run::<F>,
            );
        }
    }
    send(work);
}
