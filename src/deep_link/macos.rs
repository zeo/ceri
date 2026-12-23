// launch services opens links and files in the running copy through apple events, and an app
// that is already open hears of a second launch the same way

use crate::objc::{Id, Sel, class, define_class, msg, pool, selector, string, text};
use std::ffi::{OsString, c_void};
use std::path::Path;
use std::sync::OnceLock;

type OsStatus = i32;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn LSRegisterURL(bundle: *const c_void, update: u8) -> OsStatus;
    fn LSSetDefaultHandlerForURLScheme(scheme: *const c_void, bundle: *const c_void) -> OsStatus;
}

const INTERNET: u32 = u32::from_be_bytes(*b"GURL");
const CORE: u32 = u32::from_be_bytes(*b"aevt");
const REOPEN: u32 = u32::from_be_bytes(*b"rapp");
const OPEN_DOCUMENTS: u32 = u32::from_be_bytes(*b"odoc");
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const FILE_URL: u32 = u32::from_be_bytes(*b"furl");

type Handler = Box<dyn Fn(Vec<OsString>) + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();

// calls back with the links and files the app is asked to open, none for a second launch;
// launches are taken only by an app with one running copy, as they are appkit's otherwise
pub(crate) fn listen(launches: bool, handler: Handler) -> Result<(), String> {
    if HANDLER.set(handler).is_err() {
        return Err("the app is listening already".to_string());
    }
    // SAFETY: the method takes two objects and returns nothing, as v@:@@ says, and the listener
    // lives as long as the app
    pool(|| unsafe {
        let class = define_class(
            c"CeriAppleEvents",
            &[(c"handle:reply:", handle as *const _, c"v@:@@")],
        )?;
        let listener = msg!(class, c"new"; Id);
        let manager = manager();
        let mut events = vec![(INTERNET, INTERNET)];
        if launches {
            events.extend([(CORE, REOPEN), (CORE, OPEN_DOCUMENTS)]);
        }
        for (kind, id) in events {
            msg!(
                manager,
                c"setEventHandler:andSelector:forEventClass:andEventID:",
                listener => Id,
                selector(c"handle:reply:") => Sel,
                kind => u32,
                id => u32;
                ()
            );
        }
        Ok(())
    })
}

// SAFETY: the class method takes no arguments
unsafe fn manager() -> Id {
    // SAFETY: as the caller's
    unsafe { msg!(class(c"NSAppleEventManager"), c"sharedAppleEventManager"; Id) }
}

extern "C" fn handle(_: Id, _: Sel, event: Id, _reply: Id) {
    // SAFETY: the event is live for the call, and a missing part of it reads as nil
    let opened = unsafe {
        let direct = msg!(event, c"paramDescriptorForKeyword:", DIRECT_OBJECT => u32; Id);
        if msg!(event, c"eventID"; u32) == OPEN_DOCUMENTS {
            // a list counts from 1
            (1..=msg!(direct, c"numberOfItems"; isize))
                .filter_map(|index| {
                    let item = msg!(direct, c"descriptorAtIndex:", index => isize; Id);
                    let item = msg!(item, c"coerceToDescriptorType:", FILE_URL => u32; Id);
                    text(msg!(msg!(item, c"fileURLValue"; Id), c"path"; Id))
                })
                .collect()
        } else {
            Vec::from_iter(text(msg!(direct, c"stringValue"; Id)))
        }
    };
    if let Some(handler) = HANDLER.get() {
        handler(opened.into_iter().map(OsString::from).collect());
    }
}

// the bundle an executable is in: launch services knows apps by their bundle alone
fn bundle_of(program: &Path) -> Option<&Path> {
    let contents = program.parent()?.parent()?;
    let bundle = contents.parent()?;
    (contents.file_name()? == "Contents" && bundle.extension()? == "app").then_some(bundle)
}

pub(super) fn register(
    identifier: &str,
    _name: &str,
    schemes: &[String],
    program: &Path,
) -> Result<(), String> {
    let bundle = bundle_of(program)
        .ok_or("macOS opens links only in an app bundle, which ceri_bundle builds")?;
    let checked = |status: OsStatus, what: &str| match status {
        0 => Ok(()),
        status => Err(format!("could not register {what}: status {status}")),
    };
    // SAFETY: NSString and NSURL are toll-free bridged to the types the calls take
    pool(|| unsafe {
        let url = msg!(
            class(c"NSURL"),
            c"fileURLWithPath:",
            string(&bundle.to_string_lossy()) => Id;
            Id
        );
        checked(LSRegisterURL(url, 1), "the app")?;
        // the app's own bundle id, which a build may have set apart from the identifier
        let main = msg!(class(c"NSBundle"), c"mainBundle"; Id);
        let id =
            text(msg!(main, c"bundleIdentifier"; Id)).unwrap_or_else(|| identifier.to_string());
        for scheme in schemes {
            checked(
                LSSetDefaultHandlerForURLScheme(string(scheme), string(&id)),
                scheme,
            )?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_executable_inside_an_app_bundle_has_one() {
        assert_eq!(
            bundle_of(Path::new("/Applications/Clip.app/Contents/MacOS/clip")),
            Some(Path::new("/Applications/Clip.app"))
        );
        for program in [
            "/usr/local/bin/clip",
            "/clip",
            "/a/Clip.app/clip",
            "/a/b/Contents/MacOS/c",
        ] {
            assert_eq!(bundle_of(Path::new(program)), None, "{program}");
        }
    }
}
