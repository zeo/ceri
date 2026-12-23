// the user notification center knows apps by their bundle, so an executable run on its own goes
// through the script editor's notifications

use super::Notifier;
use crate::objc::{Id, Sel, class, define_class, msg, pool, string, text};
use std::ffi::c_void;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    static _NSConcreteGlobalBlock: c_void;
}

const GLOBAL_BLOCK: i32 = 1 << 28;
const BADGE: usize = 1;
const ALERT: usize = 1 << 2;
const SOUND: usize = 1 << 1;
const LIST: usize = 1 << 3;
const BANNER: usize = 1 << 4;

#[repr(C)]
struct Descriptor {
    reserved: usize,
    size: usize,
}

// a block that captures nothing, as the compiler lays one out
#[repr(C)]
struct Block {
    class: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const Descriptor,
}

static DESCRIPTOR: Descriptor = Descriptor {
    reserved: 0,
    size: size_of::<Block>(),
};

fn block(invoke: *const c_void) -> *const Block {
    Box::leak(Box::new(Block {
        class: &raw const _NSConcreteGlobalBlock,
        flags: GLOBAL_BLOCK,
        reserved: 0,
        invoke,
        descriptor: &DESCRIPTOR,
    }))
}

// what waits for the user to answer whether the app may notify
static WAITING: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

pub(super) fn show(
    _notifier: &Notifier,
    _icon: Option<&Path>,
    title: &str,
    body: &str,
) -> Result<(), String> {
    let bundled = pool(|| {
        // SAFETY: the main bundle lives as long as the app, and an unbundled one has no identifier
        unsafe {
            let main = msg!(class(c"NSBundle"), c"mainBundle"; Id);
            text(msg!(main, c"bundleIdentifier"; Id)).is_some()
        }
    });
    if !bundled {
        return script(title, body);
    }
    static PERMISSION: OnceLock<Result<usize, String>> = OnceLock::new();
    let asked = PERMISSION
        .get_or_init(|| delegate().map(|()| block(answered as *const _) as usize))
        .clone()?;
    WAITING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((title.to_string(), body.to_string()));
    // the dock hides the badge of an app that asks for notifications without it; only the first
    // request asks the user, and the ones after it are answered at once
    // SAFETY: the block is never freed
    pool(|| unsafe {
        msg!(
            center(),
            c"requestAuthorizationWithOptions:completionHandler:",
            BADGE | ALERT | SOUND => usize,
            asked as *const Block => *const Block;
            ()
        );
    });
    Ok(())
}

// SAFETY: the app has a bundle, without which the center throws
unsafe fn center() -> Id {
    // SAFETY: as the caller's
    unsafe { msg!(class(c"UNUserNotificationCenter"), c"currentNotificationCenter"; Id) }
}

// an app in front shows its own notifications only if its delegate says so
fn delegate() -> Result<(), String> {
    // SAFETY: the method takes three objects and returns nothing, and the delegate, which the
    // center holds weakly, is never released
    pool(|| unsafe {
        let class = define_class(
            c"CeriNotificationDelegate",
            &[(
                c"userNotificationCenter:willPresentNotification:withCompletionHandler:",
                present as *const _,
                c"v@:@@@?",
            )],
        )?;
        let delegate = msg!(class, c"new"; Id);
        msg!(center(), c"setDelegate:", delegate => Id; ());
        Ok(())
    })
}

extern "C" fn present(_: Id, _: Sel, _center: Id, _notification: Id, completion: *const Block) {
    // SAFETY: the handler is a live block that takes the presentation options
    unsafe {
        let invoke: extern "C" fn(*const Block, usize) = std::mem::transmute((*completion).invoke);
        invoke(completion, LIST | BANNER | SOUND);
    }
}

extern "C" fn answered(_: *const Block, granted: i8, error: Id) {
    let waiting = std::mem::take(&mut *WAITING.lock().unwrap_or_else(PoisonError::into_inner));
    if granted == 0 {
        // SAFETY: the error is nil or live for the call
        let reason = unsafe { text(msg!(error, c"localizedDescription"; Id)) };
        eprintln!(
            "ceri: could not show the notification: {}",
            reason.as_deref().unwrap_or("the user turned them off")
        );
        return;
    }
    // SAFETY: the center takes requests from any thread, and copies what they hold
    pool(|| unsafe {
        for (title, body) in waiting {
            let content = msg!(class(c"UNMutableNotificationContent"), c"new"; Id);
            let content = msg!(content, c"autorelease"; Id);
            msg!(content, c"setTitle:", string(&title) => Id; ());
            msg!(content, c"setBody:", string(&body) => Id; ());
            // a name used again would replace the notification before
            let name = format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let request = msg!(
                class(c"UNNotificationRequest"),
                c"requestWithIdentifier:content:trigger:",
                string(&name) => Id,
                content => Id,
                std::ptr::null_mut() => Id;
                Id
            );
            msg!(
                center(),
                c"addNotificationRequest:withCompletionHandler:",
                request => Id,
                std::ptr::null() => *const Block;
                ()
            );
        }
    });
}

fn script(title: &str, body: &str) -> Result<(), String> {
    // the words go as arguments, so none of them is read as script
    let mut child = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            "--",
            title,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not show the notification: {error}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}
