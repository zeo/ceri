// the menu bar at the top of the screen follows the window with the keyboard, after the app menu

use super::{Chosen, chosen_id};
use crate::objc::{
    Id, Point, Sel, application, class, define_class, is_main_thread, later_on_main, msg, selector,
    string,
};
use crate::tray::MenuItem;
use ceri_engine::{NativeHandle, WindowControl};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

const CHECKED: isize = 1;

type RowChosen = Rc<dyn Fn(usize)>;

thread_local! {
    // what each target does with the row chosen, on the main thread alone
    static TARGETS: RefCell<HashMap<usize, RowChosen>> = RefCell::default();
    // the bar of each window that has one, by its NSWindow
    static BARS: RefCell<HashMap<usize, Bar>> = RefCell::default();
}

struct Bar {
    items: Vec<MenuItem>,
    target: Target,
}

// the object a menu's items report to
pub(crate) struct Target(Id);

impl Target {
    pub(crate) fn new(chosen: impl Fn(usize) + 'static) -> Result<Self, String> {
        static CLASS: OnceLock<Result<usize, String>> = OnceLock::new();
        let class = CLASS
            .get_or_init(|| {
                // SAFETY: both methods take one object and return nothing, as v@:@ says
                unsafe {
                    define_class(
                        c"CeriMenuTarget",
                        &[
                            (c"choose:", choose as *const _, c"v@:@"),
                            (c"becameKey:", became_key as *const _, c"v@:@"),
                            (c"willClose:", will_close as *const _, c"v@:@"),
                        ],
                    )
                }
                .map(|class| class as usize)
            })
            .clone()?;
        // SAFETY: the class is registered, and the target is released once in drop
        let target = unsafe { msg!(class as Id, c"new"; Id) };
        TARGETS.with_borrow_mut(|targets| targets.insert(target as usize, Rc::new(chosen)));
        Ok(Self(target))
    }

    pub(crate) fn id(&self) -> Id {
        self.0
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let _ = TARGETS.try_with(|targets| targets.borrow_mut().remove(&(self.0 as usize)));
        // SAFETY: the target was made with new and nothing else owns it
        unsafe { msg!(self.0, c"release"; ()) };
    }
}

extern "C" fn choose(target: Id, _: Sel, sender: Id) {
    let chosen = TARGETS.with_borrow(|targets| targets.get(&(target as usize)).cloned());
    if let Some(chosen) = chosen {
        // SAFETY: menu items, buttons and their cells all carry a tag
        chosen(unsafe { msg!(sender, c"tag"; isize) }.max(0) as usize);
    }
}

extern "C" fn became_key(_: Id, _: Sel, notification: Id) {
    // SAFETY: the notification is live and its object is the window
    show(unsafe { msg!(notification, c"object"; Id) } as usize);
}

extern "C" fn will_close(_: Id, _: Sel, notification: Id) {
    // SAFETY: the notification is live and its object is the window
    let window = unsafe { msg!(notification, c"object"; Id) } as usize;
    if BARS.with_borrow_mut(|bars| bars.remove(&window)).is_some() {
        show(0);
    }
}

// SAFETY: runs on the main thread
unsafe fn empty_menu(title: &str) -> Id {
    // SAFETY: as the caller's
    unsafe {
        let menu = msg!(class(c"NSMenu"), c"alloc"; Id);
        let menu = msg!(menu, c"initWithTitle:", string(title) => Id; Id);
        // the items say for themselves whether they are enabled
        msg!(menu, c"setAutoenablesItems:", 0 => i8; ());
        msg!(menu, c"autorelease"; Id)
    }
}

// SAFETY: runs on the main thread
unsafe fn empty_item(title: &str) -> Id {
    // SAFETY: as the caller's
    unsafe {
        let item = msg!(msg!(class(c"NSMenuItem"), c"new"; Id), c"autorelease"; Id);
        msg!(item, c"setTitle:", string(title) => Id; ());
        item
    }
}

// an entry numbered by its row, and those of its submenu after it
// SAFETY: runs on the main thread, and the target outlives the item
unsafe fn entry(item: &MenuItem, row: &mut usize, target: &Target) -> Id {
    *row += 1;
    // SAFETY: as the caller's
    unsafe {
        match item {
            MenuItem::Separator => msg!(class(c"NSMenuItem"), c"separatorItem"; Id),
            MenuItem::Item {
                text,
                enabled,
                checked,
                ..
            } => {
                let entry = empty_item(text);
                msg!(entry, c"setTag:", *row as isize => isize; ());
                msg!(entry, c"setTarget:", target.id() => Id; ());
                msg!(entry, c"setAction:", selector(c"choose:") => Sel; ());
                msg!(entry, c"setEnabled:", i8::from(*enabled) => i8; ());
                if *checked == Some(true) {
                    msg!(entry, c"setState:", CHECKED => isize; ());
                }
                entry
            }
            MenuItem::Submenu {
                text,
                enabled,
                items,
            } => {
                let entry = empty_item(text);
                msg!(entry, c"setEnabled:", i8::from(*enabled) => i8; ());
                msg!(entry, c"setSubmenu:", build(text, items, row, target) => Id; ());
                entry
            }
        }
    }
}

// SAFETY: runs on the main thread, and the target outlives the menu
pub(crate) unsafe fn build(
    title: &str,
    items: &[MenuItem],
    row: &mut usize,
    target: &Target,
) -> Id {
    // SAFETY: as the caller's
    unsafe {
        let menu = empty_menu(title);
        for item in items {
            msg!(menu, c"addItem:", entry(item, row, target) => Id; ());
        }
        menu
    }
}

// the screen's menu bar with a window's menus in place of the ones before
fn show(window: usize) {
    BARS.with_borrow(|bars| {
        // SAFETY: the main thread owns the menus, and each bar's target lives beside its items
        unsafe {
            let main = msg!(application(), c"mainMenu"; Id);
            if main.is_null() {
                return;
            }
            // the first is the app menu, with quit in it
            while msg!(main, c"numberOfItems"; isize) > 1 {
                msg!(main, c"removeItemAtIndex:", 1 => isize; ());
            }
            let Some(bar) = bars.get(&window) else {
                return;
            };
            let mut row = 0;
            for item in &bar.items {
                // the bar itself holds only menus, so a lone item goes in one of its own
                let top = match item {
                    MenuItem::Submenu { .. } => entry(item, &mut row, &bar.target),
                    MenuItem::Separator => {
                        row += 1;
                        continue;
                    }
                    MenuItem::Item { text, .. } => {
                        let top = empty_item(text);
                        let menu = build(text, std::slice::from_ref(item), &mut row, &bar.target);
                        msg!(top, c"setSubmenu:", menu => Id; ());
                        top
                    }
                };
                msg!(main, c"addItem:", top => Id; ());
            }
        }
    });
}

// hears of windows taking the keyboard and closing for the life of the app
fn observe() -> Result<(), String> {
    thread_local! {
        static OBSERVER: Result<Target, String> = Target::new(|_| {}).inspect(|observer| {
            for (method, name) in [
                (c"becameKey:", "NSWindowDidBecomeKeyNotification"),
                (c"willClose:", "NSWindowWillCloseNotification"),
            ] {
                // SAFETY: the observer lives as long as the main thread
                unsafe {
                    let center = msg!(class(c"NSNotificationCenter"), c"defaultCenter"; Id);
                    msg!(
                        center,
                        c"addObserver:selector:name:object:",
                        observer.id() => Id,
                        selector(method) => Sel,
                        string(name) => Id,
                        std::ptr::null_mut() => Id;
                        ()
                    );
                }
            }
        });
    }
    OBSERVER.with(|observer| observer.as_ref().map(drop).map_err(Clone::clone))
}

fn view(control: &WindowControl, window: &str) -> Result<usize, String> {
    match control.state(window).and_then(|state| state.handle) {
        Some(NativeHandle::AppKit { view }) => Ok(view),
        _ => Err(format!("there is no window {window}")),
    }
}

fn target(items: &[MenuItem], chosen: Chosen) -> Result<Target, String> {
    let items = items.to_vec();
    Target::new(move |row| {
        if let Some(id) = chosen_id(&items, row) {
            chosen(id);
        }
    })
}

// looked up among the app's own windows, as it may have closed by the time a job runs
fn window_of(view: usize) -> Option<Id> {
    // SAFETY: the windows are live while the main thread looks through them
    unsafe {
        let windows = msg!(application(), c"windows"; Id);
        (0..msg!(windows, c"count"; usize))
            .map(|index| msg!(windows, c"objectAtIndex:", index => usize; Id))
            .find(|window| msg!(*window, c"contentView"; Id) as usize == view)
    }
}

pub(crate) fn popup(
    control: &WindowControl,
    window: &str,
    items: Vec<MenuItem>,
    chosen: Chosen,
) -> Result<(), String> {
    view(control, window)?;
    // the menu runs a loop of its own until it closes, so the caller goes on without it
    later_on_main(move || {
        let target = match target(&items, chosen) {
            Ok(target) => target,
            Err(error) => return eprintln!("ceri: could not open a menu: {error}"),
        };
        // SAFETY: the target outlives the menu's own loop, which reports the choice as it ends
        unsafe {
            let menu = build("", &items, &mut 0, &target);
            let pointer = msg!(class(c"NSEvent"), c"mouseLocation"; Point);
            msg!(
                menu,
                c"popUpMenuPositioningItem:atLocation:inView:",
                std::ptr::null_mut() => Id,
                pointer => Point,
                std::ptr::null_mut() => Id;
                i8
            );
        }
    });
    Ok(())
}

pub(crate) fn bar(
    control: &WindowControl,
    window: &str,
    items: Vec<MenuItem>,
    chosen: Chosen,
) -> Result<(), String> {
    let view = view(control, window)?;
    let attach = move || {
        if let Err(error) = attach(view, items, chosen) {
            eprintln!("ceri: could not set the menu bar: {error}");
        }
    };
    if is_main_thread() {
        crate::objc::pool(attach);
    } else {
        later_on_main(attach);
    }
    Ok(())
}

fn attach(view: usize, items: Vec<MenuItem>, chosen: Chosen) -> Result<(), String> {
    observe()?;
    let Some(window) = window_of(view) else {
        return Ok(());
    };
    if items.is_empty() {
        BARS.with_borrow_mut(|bars| bars.remove(&(window as usize)));
    } else {
        let target = target(&items, chosen)?;
        BARS.with_borrow_mut(|bars| bars.insert(window as usize, Bar { items, target }));
    }
    // SAFETY: the window is live on the main thread
    if unsafe { msg!(window, c"isKeyWindow"; i8) } != 0 {
        show(window as usize);
    }
    Ok(())
}
