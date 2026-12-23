use ceri_engine::ScreenWake;
use std::any::Any;

#[cfg(not(target_os = "macos"))]
const REASON: &str = "the app keeps the screen on";

pub struct DesktopScreen;

impl ScreenWake for DesktopScreen {
    fn keep_awake(&self) -> Result<Box<dyn Any>, String> {
        platform::keep_awake()
            .map(|awake| Box::new(awake) as Box<dyn Any>)
            .map_err(|error| format!("the screen could not be kept on: {error}"))
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    };
    use windows::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };
    use windows::core::PWSTR;

    // closing the handle ends the request
    pub(super) fn keep_awake() -> Result<OwnedHandle, String> {
        let mut reason: Vec<u16> = super::REASON.encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
            ..Default::default()
        };
        unsafe {
            let request = PowerCreateRequest(&context).map_err(|error| error.message())?;
            let owned = OwnedHandle::from_raw_handle(request.0);
            PowerSetRequest(request, PowerRequestDisplayRequired)
                .map_err(|error| error.message())?;
            Ok(owned)
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::{Child, Command};

    pub(super) struct Awake(Child);

    impl Drop for Awake {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // it ends with the app too, however the app ends
    pub(super) fn keep_awake() -> Result<Awake, String> {
        Command::new("/usr/bin/caffeinate")
            .args(["-d", "-w", &std::process::id().to_string()])
            .spawn()
            .map(Awake)
            .map_err(|error| error.to_string())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use crate::dbus::{Bus, Message, Value};
    use std::sync::Arc;

    pub(super) struct Awake(Arc<Bus>);

    // the screen saver forgets what a closed connection asked of it
    impl Drop for Awake {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    pub(super) fn keep_awake() -> Result<Awake, String> {
        let app = std::env::current_exe()
            .ok()
            .and_then(|path| Some(path.file_stem()?.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let awake = Awake(Bus::session(|_, _| {})?);
        awake.0.call(Message::call(
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "Inhibit",
            vec![Value::str(app), Value::str(super::REASON)],
        ))?;
        Ok(awake)
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_windows_grants_a_display_request() {
        assert!(DesktopScreen.keep_awake().is_ok());
    }
}
