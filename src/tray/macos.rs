use super::{Change, Shared, TrayEvent, TrayHandler, lock};
use crate::menu::{Target, build};
use crate::objc::{Id, Sel, Size, class, later_on_main, msg, selector, string};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Arc;

// points in the menu bar, drawn from twice as many pixels
const SIDE: u32 = 18;
const VARIABLE_LENGTH: f64 = -1.0;

struct Item {
    status: Id,
    target: Target,
}

thread_local! {
    static ITEM: RefCell<Option<Item>> = const { RefCell::new(None) };
}

pub(crate) struct Backend {
    state: Shared,
}

impl Backend {
    // the status bar is appkit's, so the item appears as the app's loop starts
    pub(crate) fn create(
        _identifier: &str,
        state: Shared,
        handler: TrayHandler,
    ) -> Result<Self, String> {
        let shared = state.clone();
        later_on_main(move || {
            if let Err(error) = show(&shared, handler) {
                eprintln!("ceri: the tray icon is unavailable: {error}");
            }
        });
        Ok(Self { state })
    }

    pub(crate) fn refresh(&self, change: Change) {
        let state = self.state.clone();
        later_on_main(move || update(&state, &change));
    }

    pub(crate) fn remove(&self) {
        let removed = ITEM.take();
        if let Some(item) = removed {
            // SAFETY: the item is live until its release here, on the main thread
            unsafe {
                let bar = msg!(class(c"NSStatusBar"), c"systemStatusBar"; Id);
                msg!(bar, c"removeStatusItem:", item.status => Id; ());
                msg!(item.status, c"release"; ());
            }
        }
    }
}

fn show(state: &Shared, handler: TrayHandler) -> Result<(), String> {
    let chosen = state.clone();
    let target = Target::new(move |row| {
        // a click on the icon itself comes from its button, whose tag is 0
        let event = match row.checked_sub(1) {
            None => Some(TrayEvent::Click),
            Some(row) => {
                let id = lock(&chosen).choose(row);
                update(&chosen, &Change::Menu);
                id.map(TrayEvent::Menu)
            }
        };
        if let Some(event) = event {
            handler(event);
        }
    })?;
    // SAFETY: the item is retained until remove, and its button lives as long
    unsafe {
        let bar = msg!(class(c"NSStatusBar"), c"systemStatusBar"; Id);
        let status = msg!(bar, c"statusItemWithLength:", VARIABLE_LENGTH => f64; Id);
        if status.is_null() {
            return Err("the menu bar has no room for it".to_string());
        }
        msg!(status, c"retain"; Id);
        let button = msg!(status, c"button"; Id);
        msg!(button, c"setTarget:", target.id() => Id; ());
        msg!(button, c"setAction:", selector(c"choose:") => Sel; ());
        ITEM.set(Some(Item { status, target }));
    }
    for change in [Change::Icon, Change::Tooltip, Change::Menu] {
        update(state, &change);
    }
    Ok(())
}

fn update(state: &Shared, change: &Change) {
    ITEM.with_borrow(|item| {
        let Some(item) = item else {
            return;
        };
        // SAFETY: the item is live while the main thread borrows it
        unsafe {
            let button = msg!(item.status, c"button"; Id);
            match change {
                Change::Icon => {
                    let source = lock(state).icon.clone();
                    msg!(button, c"setImage:", image(source) => Id; ());
                }
                Change::Tooltip => {
                    let tooltip = lock(state).tooltip.clone();
                    msg!(button, c"setToolTip:", string(&tooltip) => Id; ());
                }
                Change::Menu => {
                    let items = lock(state).menu.clone();
                    // without a menu a click reaches the button's own action
                    let menu = match items.is_empty() {
                        true => std::ptr::null_mut(),
                        false => build("", &items, &mut 0, &item.target),
                    };
                    msg!(item.status, c"setMenu:", menu => Id; ());
                }
            }
        }
    });
}

// SAFETY: runs on the main thread
unsafe fn image(source: Option<Arc<[u8]>>) -> Id {
    let png = source.and_then(|source| ceri_engine::icon_png(&source, SIDE * 2));
    // SAFETY: the bytes are copied, and the named image is appkit's own
    unsafe {
        let image = match png {
            Some(png) => {
                let data = msg!(
                    class(c"NSData"),
                    c"dataWithBytes:length:",
                    png.as_ptr().cast() => *const c_void,
                    png.len() => usize;
                    Id
                );
                let image = msg!(class(c"NSImage"), c"alloc"; Id);
                let image = msg!(image, c"initWithData:", data => Id; Id);
                msg!(image, c"autorelease"; Id)
            }
            None => {
                let shared =
                    msg!(class(c"NSImage"), c"imageNamed:", string("NSApplicationIcon") => Id; Id);
                msg!(msg!(shared, c"copy"; Id), c"autorelease"; Id)
            }
        };
        let side = f64::from(SIDE);
        msg!(image, c"setSize:", Size { width: side, height: side } => Size; ());
        image
    }
}
