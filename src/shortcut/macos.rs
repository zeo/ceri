use super::{ALT, ALT_GR, CONTROL, Events, Key, SHIFT, SUPER, Shortcut, ShortcutState};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HotKeyId {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct EventType {
    class: u32,
    kind: u32,
}

type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetEventDispatcherTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: Handler,
        count: usize,
        types: *const EventType,
        data: *mut c_void,
        installed: *mut *mut c_void,
    ) -> i32;
    fn RegisterEventHotKey(
        code: u32,
        modifiers: u32,
        id: HotKeyId,
        target: *mut c_void,
        options: u32,
        hot_key: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key: *mut c_void) -> i32;
    fn GetEventKind(event: *mut c_void) -> u32;
    fn GetEventParameter(
        event: *mut c_void,
        name: u32,
        kind: u32,
        actual_kind: *mut u32,
        size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> i32;
}

const SIGNATURE: u32 = u32::from_be_bytes(*b"ceri");
const KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const PRESSED: u32 = 5;
const RELEASED: u32 = 6;
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const NOT_HANDLED: i32 = -9874;
const ALREADY_EXISTS: i32 = -9878;

struct Held {
    id: u32,
    owner: u32,
    // the EventHotKeyRef, as an address so that threads can share it
    hot_key: usize,
    shortcut: Shortcut,
    events: Events,
}

static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

pub(super) struct Backend {
    owner: u32,
    events: Events,
}

impl Backend {
    pub(super) fn start(events: Events, _app: Option<&(String, String)>) -> Result<Self, String> {
        static INSTALLED: OnceLock<i32> = OnceLock::new();
        let status = *INSTALLED.get_or_init(|| {
            let types = [PRESSED, RELEASED].map(|kind| EventType {
                class: KEYBOARD,
                kind,
            });
            // SAFETY: the types outlive the call and the handler lives as long as the program
            unsafe {
                InstallEventHandler(
                    GetEventDispatcherTarget(),
                    on_hot_key,
                    types.len(),
                    types.as_ptr(),
                    null_mut(),
                    null_mut(),
                )
            }
        });
        match status {
            0 => Ok(Self {
                owner: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                events,
            }),
            status => Err(format!("could not listen for shortcuts: status {status}")),
        }
    }

    pub(super) fn register(&self, shortcut: Shortcut) -> Result<(), String> {
        let code = key_code(shortcut.key)
            .filter(|_| shortcut.modifiers & ALT_GR == 0)
            .ok_or_else(|| {
                format!("could not register {shortcut}: macOS has no such shortcut key")
            })?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        let mut hot_key = null_mut();
        // SAFETY: the handle is written before the call returns
        let status = unsafe {
            RegisterEventHotKey(
                code,
                modifier_mask(shortcut.modifiers),
                HotKeyId {
                    signature: SIGNATURE,
                    id,
                },
                GetEventDispatcherTarget(),
                0,
                &mut hot_key,
            )
        };
        match status {
            0 => held.push(Held {
                id,
                owner: self.owner,
                hot_key: hot_key as usize,
                shortcut,
                events: self.events.clone(),
            }),
            ALREADY_EXISTS => return Err(format!("{shortcut} is taken by another app")),
            status => {
                return Err(format!("could not register {shortcut}: status {status}"));
            }
        }
        Ok(())
    }

    pub(super) fn unregister(&self, shortcut: Shortcut) {
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|held| {
                let gone = held.shortcut == shortcut && held.owner == self.owner;
                if gone {
                    // SAFETY: the handle came from RegisterEventHotKey and is dropped here
                    unsafe { UnregisterEventHotKey(held.hot_key as *mut c_void) };
                }
                !gone
            });
    }
}

extern "C" fn on_hot_key(_next: *mut c_void, event: *mut c_void, _data: *mut c_void) -> i32 {
    let mut pressed = HotKeyId::default();
    // SAFETY: the event is live for the call and the parameter has the size asked for
    let read = unsafe {
        GetEventParameter(
            event,
            DIRECT_OBJECT,
            HOT_KEY_ID,
            null_mut(),
            size_of::<HotKeyId>(),
            null_mut(),
            (&raw mut pressed).cast(),
        )
    };
    if read != 0 || pressed.signature != SIGNATURE {
        return NOT_HANDLED;
    }
    // SAFETY: the event is live for the call
    let state = match unsafe { GetEventKind(event) } {
        PRESSED => ShortcutState::Pressed,
        _ => ShortcutState::Released,
    };
    let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(held) = held.iter().find(|held| held.id == pressed.id) {
        let _ = held.events.send((held.shortcut, state));
    }
    0
}

fn modifier_mask(modifiers: u8) -> u32 {
    [
        (SUPER, 0x0100),
        (SHIFT, 0x0200),
        (ALT, 0x0800),
        (CONTROL, 0x1000),
    ]
    .into_iter()
    .filter(|(bit, _)| modifiers & bit != 0)
    .fold(0, |mask, (_, flag)| mask | flag)
}

const LETTERS: [u32; 26] = [
    0x00, 0x0b, 0x08, 0x02, 0x0e, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2e, 0x2d, 0x1f, 0x23,
    0x0c, 0x0f, 0x01, 0x11, 0x20, 0x09, 0x0d, 0x07, 0x10, 0x06,
];
const DIGITS: [u32; 10] = [0x1d, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1a, 0x1c, 0x19];
const FUNCTIONS: [u32; 20] = [
    0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b, 0x71, 0x6a,
    0x40, 0x4f, 0x50, 0x5a,
];
const NUMPAD: [u32; 10] = [0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5b, 0x5c];

// the virtual key codes of HIToolbox's Events.h, which name places on the keyboard
fn key_code(key: Key) -> Option<u32> {
    let named = match key {
        Key::Letter(letter) => return LETTERS.get(usize::from(letter - b'A')).copied(),
        Key::Digit(digit) => return DIGITS.get(usize::from(digit)).copied(),
        Key::Function(number) => return FUNCTIONS.get(usize::from(number) - 1).copied(),
        Key::Numpad(digit) => return NUMPAD.get(usize::from(digit)).copied(),
        Key::Named(named) => named.name,
    };
    Some(match named {
        "Backquote" => 0x32,
        "Backslash" => 0x2a,
        "BracketLeft" => 0x21,
        "BracketRight" => 0x1e,
        "Comma" => 0x2b,
        "Equal" => 0x18,
        "Minus" => 0x1b,
        "Period" => 0x2f,
        "Quote" => 0x27,
        "Semicolon" => 0x29,
        "Slash" => 0x2c,
        "Space" => 0x31,
        "Tab" => 0x30,
        "CapsLock" => 0x39,
        "Backspace" => 0x33,
        "Delete" => 0x75,
        "Insert" => 0x72,
        "Enter" => 0x24,
        "ArrowUp" => 0x7e,
        "ArrowDown" => 0x7d,
        "ArrowLeft" => 0x7b,
        "ArrowRight" => 0x7c,
        "Home" => 0x73,
        "End" => 0x77,
        "PageUp" => 0x74,
        "PageDown" => 0x79,
        "Escape" => 0x35,
        "AudioVolumeUp" => 0x48,
        "AudioVolumeDown" => 0x49,
        "AudioVolumeMute" => 0x4a,
        "NumLock" => 0x47,
        "NumpadAdd" => 0x45,
        "NumpadSubtract" => 0x4e,
        "NumpadMultiply" => 0x43,
        "NumpadDivide" => 0x4b,
        "NumpadDecimal" => 0x41,
        _ => return None,
    })
}
