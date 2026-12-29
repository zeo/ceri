use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activity {
    Locked,
    IdleFor(Duration),
}

#[derive(Default)]
pub struct ActivityMonitor {
    #[cfg(not(any(windows, target_os = "macos")))]
    display: Option<(x11rb::rust_connection::RustConnection, u32)>,
    #[cfg(not(any(windows, target_os = "macos")))]
    bus: Option<std::sync::Arc<crate::dbus::Bus>>,
}

#[cfg(windows)]
impl ActivityMonitor {
    pub fn sample(&mut self) -> Option<Activity> {
        use windows::Win32::System::SystemInformation::GetTickCount;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETSCREENSAVERRUNNING, SystemParametersInfoW,
        };
        use windows::core::BOOL;

        if session_locked()? {
            return Some(Activity::Locked);
        }
        let mut saver = BOOL::default();
        let mut input = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            ..Default::default()
        };
        // both calls write to local storage of the size required by user32
        unsafe {
            SystemParametersInfoW(
                SPI_GETSCREENSAVERRUNNING,
                0,
                Some((&raw mut saver).cast()),
                Default::default(),
            )
            .ok()?;
            if saver.as_bool() {
                return Some(Activity::Locked);
            }
            if !GetLastInputInfo(&mut input).as_bool() {
                return None;
            }
            let elapsed = GetTickCount().wrapping_sub(input.dwTime);
            Some(Activity::IdleFor(Duration::from_millis(elapsed.into())))
        }
    }
}

#[cfg(windows)]
fn session_locked() -> Option<bool> {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
        WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    let mut buffer = windows::core::PWSTR::null();
    let mut len = 0;
    // the level selects the union member and the system owns the returned buffer
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut len,
        )
        .ok()?;
        if buffer.is_null() {
            return None;
        }
        let info = buffer.0.cast::<WTSINFOEXW>();
        let locked = if len as usize >= size_of::<WTSINFOEXW>() && (*info).Level == 1 {
            match (*info).Data.WTSInfoExLevel1.SessionFlags as u32 {
                WTS_SESSIONSTATE_LOCK => Some(true),
                WTS_SESSIONSTATE_UNLOCK => Some(false),
                _ => None,
            }
        } else {
            None
        };
        WTSFreeMemory(buffer.0.cast());
        locked
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr::null;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Id = *mut c_void;
    type Callback = extern "C" fn(Id, Id, Id, Id, Id);
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFNotificationCenterGetDistributedCenter() -> Id;
        fn CFNotificationCenterAddObserver(
            center: Id,
            observer: *const c_void,
            callback: Callback,
            name: Id,
            object: *const c_void,
            behavior: isize,
        );
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            s: *const c_char,
            encoding: u32,
        ) -> Id;
        fn CFRelease(value: Id);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
    }

    static LOCKED: AtomicBool = AtomicBool::new(false);
    static SAVER: AtomicBool = AtomicBool::new(false);

    struct Change(&'static AtomicBool, bool);

    extern "C" fn update(_: Id, observer: Id, _: Id, _: Id, _: Id) {
        // the four observers are static and outlive notification delivery on the main run loop
        let change = unsafe { &*observer.cast::<Change>() };
        change.0.store(change.1, Ordering::Release);
    }

    fn observe() -> bool {
        static EVENTS: [(&CStr, Change); 4] = [
            (c"com.apple.screenIsLocked", Change(&LOCKED, true)),
            (c"com.apple.screenIsUnlocked", Change(&LOCKED, false)),
            (c"com.apple.screensaver.didstart", Change(&SAVER, true)),
            (c"com.apple.screensaver.didstop", Change(&SAVER, false)),
        ];
        // the center retains the notification names and uses the observer as an opaque token
        unsafe {
            let center = CFNotificationCenterGetDistributedCenter();
            if center.is_null() {
                return false;
            }
            for (event, change) in &EVENTS {
                let name = CFStringCreateWithCString(null(), event.as_ptr(), 0x0800_0100);
                if name.is_null() {
                    return false;
                }
                CFNotificationCenterAddObserver(
                    center,
                    std::ptr::from_ref(change).cast(),
                    update,
                    name,
                    null(),
                    4,
                );
                CFRelease(name);
            }
        }
        true
    }

    impl ActivityMonitor {
        pub fn sample(&mut self) -> Option<Activity> {
            static OBSERVING: OnceLock<bool> = OnceLock::new();
            if !*OBSERVING.get_or_init(observe) {
                return None;
            }
            if LOCKED.load(Ordering::Acquire) || SAVER.load(Ordering::Acquire) {
                return Some(Activity::Locked);
            }
            // combined session state, all input event types
            let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) };
            Duration::try_from_secs_f64(seconds)
                .ok()
                .map(Activity::IdleFor)
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod unix {
    use super::*;
    use crate::dbus::{Bus, Message, Value};
    use x11rb::connection::Connection;
    use x11rb::protocol::screensaver::{ConnectionExt, State};

    fn property(bus: &Bus, service: &str, path: &str, name: &str) -> Option<Value> {
        let mut call = Message::call(service, path, service, name, vec![]);
        // never start a desktop component to poll it
        call.flags |= 2;
        bus.call(call).ok()?.into_iter().next()
    }

    fn from_session(bus: &Bus) -> Option<Activity> {
        let (service, path) = ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver");
        let (other, alternate) = (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
        );
        let active = property(bus, service, path, "GetActive")
            .or_else(|| property(bus, other, alternate, "GetActive"))?;
        if active.as_bool()? {
            return Some(Activity::Locked);
        }
        let time = property(
            bus,
            "org.gnome.Mutter.IdleMonitor",
            "/org/gnome/Mutter/IdleMonitor/Core",
            "GetIdletime",
        )
        .or_else(|| property(bus, other, alternate, "GetSessionIdleTime"))?;
        let millis = match time {
            Value::Uint64(ms) => ms,
            Value::Uint32(ms) => ms.into(),
            _ => return None,
        };
        Some(Activity::IdleFor(Duration::from_millis(millis)))
    }

    impl ActivityMonitor {
        pub fn sample(&mut self) -> Option<Activity> {
            if self.bus.is_none() {
                self.bus = Bus::session(|_, _| {}).ok();
            }
            if let Some(activity) = self.bus.as_deref().and_then(from_session) {
                return Some(activity);
            }
            // xwayland misses input directed at native wayland windows
            if std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland")
            {
                return None;
            }
            let activity = self.sample_x11();
            if activity.is_none() {
                self.display = None;
            }
            activity
        }

        fn sample_x11(&mut self) -> Option<Activity> {
            if self.display.is_none() {
                let (display, screen) = x11rb::connect(None).ok()?;
                let window = display.setup().roots.get(screen)?.root;
                display.screensaver_query_version(1, 1).ok()?.reply().ok()?;
                self.display = Some((display, window));
            }
            let (display, root) = self.display.as_ref()?;
            let info = display.screensaver_query_info(*root).ok()?.reply().ok()?;
            Some(if info.state == u8::from(State::ON) {
                Activity::Locked
            } else {
                Activity::IdleFor(Duration::from_millis(info.ms_since_user_input.into()))
            })
        }
    }

    impl Drop for ActivityMonitor {
        fn drop(&mut self) {
            if let Some(bus) = self.bus.take() {
                bus.close();
            }
        }
    }
}
