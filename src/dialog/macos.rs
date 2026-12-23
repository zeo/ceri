use super::{FileDialog, InputDialog, MessageButtons, MessageDialog, MessageLevel, Pick};
use crate::objc::{Id, Point, Rect, Size, application, array, class, msg, on_main, string, text};
use std::path::PathBuf;

#[link(name = "UniformTypeIdentifiers", kind = "framework")]
unsafe extern "C" {}

const MODAL_OK: isize = 1;
const FIRST_BUTTON: isize = 1000;

// SAFETY: runs on the main thread, as every caller's on_main makes sure
unsafe fn activate() {
    // SAFETY: as the caller's
    unsafe { msg!(application(), c"activateIgnoringOtherApps:", 1 => i8; ()) }
}

pub(super) fn pick(dialog: &FileDialog, pick: Pick) -> Result<Option<Vec<PathBuf>>, String> {
    let (folder, name) = dialog.start();
    let extensions = dialog.filters.iter().flat_map(|filter| &filter.extensions);
    let any = extensions.clone().any(|extension| extension == "*");
    // SAFETY: appkit objects are made, asked and dropped on the main thread
    on_main(|| unsafe {
        let panel = match pick {
            Pick::Save => msg!(class(c"NSSavePanel"), c"savePanel"; Id),
            Pick::Files | Pick::Folders => {
                let panel = msg!(class(c"NSOpenPanel"), c"openPanel"; Id);
                let folders = pick == Pick::Folders;
                msg!(panel, c"setCanChooseDirectories:", i8::from(folders) => i8; ());
                msg!(panel, c"setCanChooseFiles:", i8::from(!folders) => i8; ());
                msg!(panel, c"setAllowsMultipleSelection:", i8::from(dialog.multiple) => i8; ());
                panel
            }
        };
        if panel.is_null() {
            return Err("the file panel could not be opened".to_string());
        }
        msg!(panel, c"setCanCreateDirectories:", 1 => i8; ());
        if let Some(title) = &dialog.title {
            // an open panel has no title bar, and the message shows in both
            msg!(panel, c"setMessage:", string(title) => Id; ());
        }
        if let Some(folder) = folder {
            let folder = msg!(
                class(c"NSURL"),
                c"fileURLWithPath:isDirectory:",
                string(&folder.to_string_lossy()) => Id,
                1 => i8;
                Id
            );
            msg!(panel, c"setDirectoryURL:", folder => Id; ());
        }
        if let Some(name) = name.filter(|_| pick == Pick::Save) {
            msg!(panel, c"setNameFieldStringValue:", string(&name) => Id; ());
        }
        let types: Vec<Id> = extensions
            .filter(|extension| *extension != "*")
            .map(|extension| {
                msg!(
                    class(c"UTType"),
                    c"typeWithFilenameExtension:",
                    string(extension) => Id;
                    Id
                )
            })
            .filter(|kind| !kind.is_null())
            .collect();
        if !types.is_empty() && pick != Pick::Folders && (!any || pick == Pick::Save) {
            msg!(panel, c"setAllowedContentTypes:", array(&types) => Id; ());
            msg!(panel, c"setAllowsOtherFileTypes:", i8::from(any) => i8; ());
        }
        activate();
        if msg!(panel, c"runModal"; isize) != MODAL_OK {
            return Ok(None);
        }
        let path = |url: Id| text(msg!(url, c"path"; Id)).map(PathBuf::from);
        if pick == Pick::Save {
            return Ok(path(msg!(panel, c"URL"; Id)).map(|path| vec![path]));
        }
        let urls = msg!(panel, c"URLs"; Id);
        let count = msg!(urls, c"count"; usize);
        Ok(Some(
            (0..count)
                .filter_map(|index| path(msg!(urls, c"objectAtIndex:", index => usize; Id)))
                .collect(),
        ))
    })
}

// SAFETY: runs on the main thread
unsafe fn alert(title: &str, body: &str, accept: &str, refuse: Option<&str>) -> Id {
    // SAFETY: as the caller's
    unsafe {
        let alert = msg!(msg!(class(c"NSAlert"), c"new"; Id), c"autorelease"; Id);
        let (message, detail) = match title.is_empty() {
            true => (body, ""),
            false => (title, body),
        };
        msg!(alert, c"setMessageText:", string(message) => Id; ());
        msg!(alert, c"setInformativeText:", string(detail) => Id; ());
        msg!(alert, c"addButtonWithTitle:", string(accept) => Id; Id);
        if let Some(refuse) = refuse {
            let button = msg!(alert, c"addButtonWithTitle:", string(refuse) => Id; Id);
            msg!(button, c"setKeyEquivalent:", string("\u{1b}") => Id; ());
        }
        alert
    }
}

pub(super) fn message(dialog: &MessageDialog) -> Result<bool, String> {
    let (accept, refuse) = match dialog.buttons {
        MessageButtons::Ok => ("OK", None),
        MessageButtons::OkCancel => ("OK", Some("Cancel")),
        MessageButtons::YesNo => ("Yes", Some("No")),
    };
    let accept = dialog.ok_label.as_deref().unwrap_or(accept);
    let refuse = refuse.map(|refuse| dialog.cancel_label.as_deref().unwrap_or(refuse));
    let style: usize = match dialog.level {
        MessageLevel::Warning => 0,
        MessageLevel::Info => 1,
        MessageLevel::Error => 2,
    };
    // SAFETY: the alert is made, shown and dropped on the main thread
    Ok(on_main(|| unsafe {
        let alert = alert(&dialog.title, &dialog.text, accept, refuse);
        msg!(alert, c"setAlertStyle:", style => usize; ());
        activate();
        msg!(alert, c"runModal"; isize) == FIRST_BUTTON
    }))
}

pub(super) fn input(dialog: &InputDialog) -> Result<Option<String>, String> {
    // SAFETY: the alert and its field are made, shown and dropped on the main thread
    Ok(on_main(|| unsafe {
        let alert = alert(&dialog.title, &dialog.text, "OK", Some("Cancel"));
        let frame = Rect {
            origin: Point::default(),
            size: Size {
                width: 260.0,
                height: 24.0,
            },
        };
        let field = msg!(class(c"NSTextField"), c"alloc"; Id);
        let field = msg!(field, c"initWithFrame:", frame => Rect; Id);
        let field = msg!(field, c"autorelease"; Id);
        msg!(field, c"setStringValue:", string(&dialog.default) => Id; ());
        msg!(alert, c"setAccessoryView:", field => Id; ());
        msg!(msg!(alert, c"window"; Id), c"setInitialFirstResponder:", field => Id; ());
        activate();
        match msg!(alert, c"runModal"; isize) == FIRST_BUTTON {
            true => text(msg!(field, c"stringValue"; Id)),
            false => None,
        }
    }))
}
