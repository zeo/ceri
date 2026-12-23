// a window's menu bar and the menu that opens at the pointer, both native on Windows and macOS

use crate::tray::MenuItem;
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
use ceri_engine::WindowControl;
use std::sync::Arc;

pub(crate) type Chosen = Arc<dyn Fn(&str) + Send + Sync>;

// the id of the enabled item at a row, rows counting from 1 in the order the menu reads
#[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
fn chosen_id(items: &[MenuItem], row: usize) -> Option<&str> {
    match crate::tray::rows(items).get(row.checked_sub(1)?)?.1 {
        MenuItem::Item {
            id, enabled: true, ..
        } => Some(id),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
pub(crate) use platform::{bar, build, popup};

#[cfg(target_os = "macos")]
#[path = "menu/macos.rs"]
mod platform;
#[cfg(target_os = "macos")]
pub(crate) use platform::{Target, bar, build, popup};

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(crate) fn popup(
    _control: &WindowControl,
    _window: &str,
    _items: Vec<MenuItem>,
    _chosen: Chosen,
) -> Result<(), String> {
    Err("native menus are only on Windows and macOS so far".to_string())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(crate) fn bar(
    _control: &WindowControl,
    _window: &str,
    _items: Vec<MenuItem>,
    _chosen: Chosen,
) -> Result<(), String> {
    Err("native menus are only on Windows and macOS so far".to_string())
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{Chosen, chosen_id};
    use crate::tray::MenuItem;
    use ceri_engine::{NativeHandle, WindowControl};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CallWindowProcW, CreateMenu, CreatePopupMenu, DefWindowProcW, DestroyMenu,
        DrawMenuBar, GWLP_WNDPROC, GetCursorPos, GetMenu, GetPropW, GetWindowLongPtrW, HMENU,
        MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW, RemovePropW,
        SetForegroundWindow, SetMenu, SetPropW, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, WM_COMMAND, WM_NCDESTROY, WM_NULL, WNDPROC,
    };
    use windows::core::{PCWSTR, w};

    // the window property a bar's state hangs from
    const STATE: PCWSTR = w!("ceri-menu-bar");

    struct Bar {
        items: Vec<MenuItem>,
        chosen: Chosen,
        // the window procedure that ran before the bar listened in
        earlier: isize,
    }

    fn handle(control: &WindowControl, window: &str) -> Result<isize, String> {
        match control.state(window).and_then(|state| state.handle) {
            Some(NativeHandle::Win32 { hwnd }) => Ok(hwnd),
            _ => Err(format!("there is no window {window}")),
        }
    }

    // each entry is numbered by its row, and a submenu is built before it is attached; a bar
    // lies across the top of a window where a popup drops down
    // SAFETY: a menu lives until its parent is destroyed, and the strings until each append
    pub(crate) unsafe fn build(items: &[MenuItem], row: &mut usize, bar: bool) -> Option<HMENU> {
        // SAFETY: as the caller's
        unsafe {
            let menu = if bar {
                CreateMenu().ok()?
            } else {
                CreatePopupMenu().ok()?
            };
            for item in items {
                *row += 1;
                // an ampersand would underline the next letter
                let label = |text: &str| -> Vec<u16> {
                    text.replace('&', "&&")
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect()
                };
                let _ = match item {
                    MenuItem::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, None),
                    MenuItem::Item {
                        text,
                        enabled,
                        checked,
                        ..
                    } => {
                        let mut flags = MF_STRING;
                        if *checked == Some(true) {
                            flags |= MF_CHECKED;
                        }
                        if !enabled {
                            flags |= MF_GRAYED;
                        }
                        let label = label(text);
                        AppendMenuW(menu, flags, *row, PCWSTR(label.as_ptr()))
                    }
                    MenuItem::Submenu {
                        text,
                        enabled,
                        items,
                    } => {
                        let mut flags = MF_STRING | MF_POPUP;
                        if !enabled {
                            flags |= MF_GRAYED;
                        }
                        let child = build(items, row, false)?;
                        let label = label(text);
                        AppendMenuW(menu, flags, child.0 as usize, PCWSTR(label.as_ptr()))
                    }
                };
            }
            Some(menu)
        }
    }

    // opens the menu at the pointer over a window and reports the item chosen, if one is
    pub(crate) fn popup(
        control: &WindowControl,
        window: &str,
        items: Vec<MenuItem>,
        chosen: Chosen,
    ) -> Result<(), String> {
        let hwnd = handle(control, window)?;
        // the loop's thread owns the window, and the menu runs its own loop there
        control.run_on_loop(move || {
            let window = HWND(hwnd as *mut _);
            // SAFETY: the menu lives until DestroyMenu, which takes its submenus with it
            let row = unsafe {
                let Some(menu) = build(&items, &mut 0, false) else {
                    return;
                };
                let mut at = POINT::default();
                let _ = GetCursorPos(&mut at);
                // without the foreground the menu stays open when the user clicks elsewhere
                let _ = SetForegroundWindow(window);
                let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
                let row = TrackPopupMenu(menu, flags, at.x, at.y, None, window, None).0;
                let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
                let _ = DestroyMenu(menu);
                row
            };
            if let Some(id) = usize::try_from(row)
                .ok()
                .and_then(|row| chosen_id(&items, row))
            {
                chosen(id);
            }
        });
        Ok(())
    }

    // gives a window a menu bar, replaces the one it has, or with no items takes it away
    pub(crate) fn bar(
        control: &WindowControl,
        window: &str,
        items: Vec<MenuItem>,
        chosen: Chosen,
    ) -> Result<(), String> {
        let hwnd = handle(control, window)?;
        control.run_on_loop(move || attach(HWND(hwnd as *mut _), items, chosen));
        Ok(())
    }

    // on the thread that owns the window
    fn attach(window: HWND, items: Vec<MenuItem>, chosen: Chosen) {
        // SAFETY: the window is live on its own thread, the bar it held is destroyed once
        // detached, and the state a bar holds is freed where it is replaced or removed
        unsafe {
            let earlier = GetMenu(window);
            let menu = match items.is_empty() {
                true => None,
                false => build(&items, &mut 0, true),
            };
            let _ = SetMenu(window, menu);
            if !earlier.is_invalid() {
                let _ = DestroyMenu(earlier);
            }
            let _ = DrawMenuBar(window);
            detach(window);
            if menu.is_some() {
                let earlier = GetWindowLongPtrW(window, GWLP_WNDPROC);
                let state = Box::into_raw(Box::new(Bar {
                    items,
                    chosen,
                    earlier,
                }));
                let _ = SetPropW(window, STATE, Some(HANDLE(state.cast())));
                SetWindowLongPtrW(window, GWLP_WNDPROC, choose as *const () as isize);
            }
        }
    }

    // puts back the procedure a bar listened in on and frees its state
    // SAFETY: on the window's thread, with a property only attach sets
    unsafe fn detach(window: HWND) -> Option<isize> {
        // SAFETY: as the caller's
        unsafe {
            let state = RemovePropW(window, STATE).ok()?;
            let bar = Box::from_raw(state.0.cast::<Bar>());
            if GetWindowLongPtrW(window, GWLP_WNDPROC) == choose as *const () as isize {
                SetWindowLongPtrW(window, GWLP_WNDPROC, bar.earlier);
            }
            Some(bar.earlier)
        }
    }

    // SAFETY: called by the system on the window's thread
    unsafe extern "system" fn choose(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: the property is the box attach leaked, alive until detach
        unsafe {
            let state = GetPropW(window, STATE).0.cast::<Bar>();
            // still called through another listener after the bar came off
            if state.is_null() {
                return DefWindowProcW(window, message, wparam, lparam);
            }
            // a menu command has no control behind it and a zero high word
            if message == WM_COMMAND
                && lparam.0 == 0
                && wparam.0 >> 16 == 0
                && let Some(id) = chosen_id(&(*state).items, wparam.0 & 0xffff)
            {
                ((*state).chosen)(id);
                return LRESULT(0);
            }
            let earlier = match message {
                WM_NCDESTROY => detach(window).unwrap_or_default(),
                _ => (*state).earlier,
            };
            let earlier = std::mem::transmute::<isize, WNDPROC>(earlier);
            CallWindowProcW(earlier, window, message, wparam, lparam)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{attach, build};
        use crate::tray::MenuItem;
        use std::sync::{Arc, Mutex};
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyMenu, DestroyWindow, GetMenu, GetMenuItemCount, GetMenuItemID,
            GetSubMenu, HWND_MESSAGE, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND,
        };
        use windows::core::w;

        fn menu() -> Vec<MenuItem> {
            vec![
                MenuItem::submenu(
                    "File",
                    vec![
                        MenuItem::new("open", "Open"),
                        MenuItem::Separator,
                        MenuItem::new("locked", "Locked").disabled(),
                    ],
                ),
                MenuItem::check("wrap", "Wrap", true),
            ]
        }

        #[test]
        fn a_menu_numbers_its_entries_by_row() {
            // SAFETY: the menu is destroyed before the test ends
            unsafe {
                let bar = build(&menu(), &mut 0, true).expect("the menu should build");
                assert_eq!(GetMenuItemCount(Some(bar)), 2);
                let file = GetSubMenu(bar, 0);
                assert_eq!(GetMenuItemCount(Some(file)), 3);
                assert_eq!(GetMenuItemID(file, 0), 2);
                assert_eq!(GetMenuItemID(file, 2), 4);
                assert_eq!(GetMenuItemID(bar, 1), 5);
                DestroyMenu(bar).expect("the menu should go");
            }
        }

        #[test]
        fn a_bar_reports_the_enabled_item_chosen_and_comes_off_again() {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let heard = seen.clone();
            // SAFETY: a message-only window is never shown, and it is destroyed below
            unsafe {
                let window = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    None,
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
                .expect("a message window");
                attach(
                    window,
                    menu(),
                    Arc::new(move |id| heard.lock().expect("seen").push(id.to_string())),
                );
                let choose = |row: usize| {
                    SendMessageW(window, WM_COMMAND, Some(WPARAM(row)), Some(LPARAM(0)))
                };
                // open, the separator, the disabled item, the check item, and a row past the end
                for row in [2, 3, 4, 5, 9] {
                    choose(row);
                }
                assert!(!GetMenu(window).is_invalid());
                assert_eq!(*seen.lock().expect("seen"), ["open", "wrap"]);
                attach(window, Vec::new(), Arc::new(|_| {}));
                assert!(GetMenu(window).is_invalid());
                choose(2);
                assert_eq!(seen.lock().expect("seen").len(), 2);
                DestroyWindow(window).expect("the window should go");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::chosen_id;
    use crate::tray::MenuItem;

    #[test]
    fn a_row_names_an_enabled_item_only() {
        let items = vec![
            MenuItem::submenu("Edit", vec![MenuItem::new("copy", "Copy")]),
            MenuItem::Separator,
            MenuItem::new("off", "Off").disabled(),
        ];
        assert_eq!(chosen_id(&items, 2), Some("copy"));
        for row in [0, 1, 3, 4, 5] {
            assert_eq!(chosen_id(&items, row), None, "{row}");
        }
    }
}
