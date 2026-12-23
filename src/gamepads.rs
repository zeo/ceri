use ceri_engine::{GamepadReading, Gamepads};

#[derive(Default)]
pub struct DesktopGamepads(platform::Devices);

impl Gamepads for DesktopGamepads {
    fn read(&self) -> Vec<Option<GamepadReading>> {
        self.0.read()
    }

    fn vibrate(&self, place: usize, strong: f64, weak: f64) {
        self.0.vibrate(place, strong, weak);
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::GamepadReading;
    use std::cell::Cell;
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{PCSTR, s, w};

    // asking after an empty place is slow, so it is done this rarely
    const SEARCH: Duration = Duration::from_secs(2);
    const PLACES: usize = 4;

    // XINPUT_STATE, with the padding XInputGetStateEx writes to
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct State {
        pub(super) packet: u32,
        pub(super) buttons: u16,
        pub(super) triggers: [u8; 2],
        pub(super) sticks: [i16; 4],
        pub(super) padding: u32,
    }

    #[repr(C)]
    struct Vibration {
        left: u16,
        right: u16,
    }

    struct XInput {
        read: unsafe extern "system" fn(u32, *mut State) -> u32,
        vibrate: unsafe extern "system" fn(u32, *const Vibration) -> u32,
    }

    // loaded on first use, as Windows Server can lack it
    static XINPUT: LazyLock<Option<XInput>> = LazyLock::new(|| unsafe {
        let library =
            LoadLibraryExW(w!("xinput1_4.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        // the unnamed export 100 also reports the guide button
        let read = GetProcAddress(library, PCSTR(100 as *const u8))
            .or_else(|| GetProcAddress(library, s!("XInputGetState")))?;
        let vibrate = GetProcAddress(library, s!("XInputSetState"))?;
        Some(XInput {
            read: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(u32, *mut State) -> u32,
            >(read),
            vibrate: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(u32, *const Vibration) -> u32,
            >(vibrate),
        })
    });

    #[derive(Default)]
    pub(super) struct Devices {
        // when each empty place was last asked after
        empty: [Cell<Option<Instant>>; PLACES],
    }

    impl Devices {
        pub(super) fn read(&self) -> Vec<Option<GamepadReading>> {
            let Some(xinput) = &*XINPUT else {
                return Vec::new();
            };
            (0u32..)
                .zip(&self.empty)
                .map(|(place, empty)| {
                    if empty.get().is_some_and(|at| at.elapsed() < SEARCH) {
                        return None;
                    }
                    let mut state = State::default();
                    let found = unsafe { (xinput.read)(place, &mut state) } == 0;
                    empty.set((!found).then(Instant::now));
                    found.then(|| reading(&state))
                })
                .collect()
        }

        pub(super) fn vibrate(&self, place: usize, strong: f64, weak: f64) {
            let speed = |magnitude: f64| (magnitude * f64::from(u16::MAX)) as u16;
            let vibration = Vibration {
                left: speed(strong),
                right: speed(weak),
            };
            if let (Some(xinput), true) = (&*XINPUT, place < PLACES) {
                unsafe { (xinput.vibrate)(place as u32, &vibration) };
            }
        }
    }

    pub(super) fn reading(state: &State) -> GamepadReading {
        let button = |bit: u16| f64::from(u8::from(state.buttons & bit != 0));
        let trigger = |index: usize| f64::from(state.triggers[index]) / 255.0;
        let axis = |index: usize| (f64::from(state.sticks[index]) + 32768.0) * 2.0 / 65535.0 - 1.0;
        GamepadReading {
            id: "Xbox 360 Controller (XInput STANDARD GAMEPAD)".to_string(),
            standard: true,
            axes: vec![axis(0), -axis(1), axis(2), -axis(3)],
            buttons: vec![
                button(0x1000),
                button(0x2000),
                button(0x4000),
                button(0x8000),
                button(0x0100),
                button(0x0200),
                trigger(0),
                trigger(1),
                button(0x0020),
                button(0x0010),
                button(0x0040),
                button(0x0080),
                button(0x0001),
                button(0x0002),
                button(0x0004),
                button(0x0008),
                button(0x0400),
            ],
            vibrates: true,
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::GamepadReading;
    use std::cell::{Cell, RefCell};
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    const SEARCH: Duration = Duration::from_secs(2);
    const PLACES: usize = 8;
    const O_NONBLOCK: i32 = 0o4000;
    const BUTTON: u8 = 1;
    const AXIS: u8 = 2;

    // a joystick device, which reports its whole state as events when it is opened
    pub(super) struct Joystick<R> {
        pub(super) device: R,
        pub(super) id: String,
        // laid out as the kernel's xpad driver does
        pub(super) xpad: bool,
        pub(super) axes: Vec<f64>,
        pub(super) buttons: Vec<f64>,
    }

    impl<R: Read> Joystick<R> {
        // false once the device is gone
        pub(super) fn update(&mut self) -> bool {
            let mut event = [0; 8];
            loop {
                match self.device.read(&mut event) {
                    Ok(8) => {}
                    Ok(_) => return false,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => return error.kind() == ErrorKind::WouldBlock,
                }
                let value = f64::from(i16::from_ne_bytes([event[4], event[5]]));
                let number = usize::from(event[7]);
                // the top bit marks the state at opening
                let (values, value) = match event[6] & 0x7f {
                    BUTTON => (&mut self.buttons, value),
                    AXIS => (&mut self.axes, (value / 32767.0).max(-1.0)),
                    _ => continue,
                };
                if values.len() <= number {
                    values.resize(number + 1, 0.0);
                }
                values[number] = value;
            }
        }

        pub(super) fn reading(&self) -> GamepadReading {
            let standard = self.xpad && self.axes.len() == 8 && self.buttons.len() >= 11;
            let (axes, buttons) = if standard {
                let button = |index: usize| self.buttons[index];
                let trigger = |index: usize| (self.axes[index] + 1.0) / 2.0;
                let pad =
                    |index: usize, side: f64| f64::from(u8::from(self.axes[index] * side > 0.5));
                (
                    [0, 1, 3, 4].map(|index| self.axes[index]).to_vec(),
                    vec![
                        button(0),
                        button(1),
                        button(2),
                        button(3),
                        button(4),
                        button(5),
                        trigger(2),
                        trigger(5),
                        button(6),
                        button(7),
                        button(9),
                        button(10),
                        pad(7, -1.0),
                        pad(7, 1.0),
                        pad(6, -1.0),
                        pad(6, 1.0),
                        button(8),
                    ],
                )
            } else {
                (self.axes.clone(), self.buttons.clone())
            };
            GamepadReading {
                id: self.id.clone(),
                standard,
                axes,
                buttons,
                vibrates: false,
            }
        }
    }

    #[derive(Default)]
    pub(super) struct Devices {
        open: RefCell<[Option<Joystick<File>>; PLACES]>,
        searched: Cell<Option<Instant>>,
    }

    impl Devices {
        pub(super) fn read(&self) -> Vec<Option<GamepadReading>> {
            let search = self.searched.get().is_none_or(|at| at.elapsed() >= SEARCH);
            if search {
                self.searched.set(Some(Instant::now()));
            }
            self.open
                .borrow_mut()
                .iter_mut()
                .enumerate()
                .map(|(place, joystick)| {
                    if joystick.is_none() && search {
                        *joystick = open(place);
                    }
                    if !joystick.as_mut()?.update() {
                        *joystick = None;
                    }
                    joystick.as_ref().map(Joystick::reading)
                })
                .collect()
        }

        pub(super) fn vibrate(&self, _place: usize, _strong: f64, _weak: f64) {}
    }

    fn open(place: usize) -> Option<Joystick<File>> {
        let device = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(format!("/dev/input/js{place}"))
            .ok()?;
        let about = |file: &str| {
            std::fs::read_to_string(format!("/sys/class/input/js{place}/device/{file}"))
                .map(|text| text.trim().to_string())
                .unwrap_or_default()
        };
        let vendor = about("id/vendor");
        Some(Joystick {
            device,
            id: format!(
                "{} (Vendor: {vendor} Product: {})",
                about("name"),
                about("id/product")
            ),
            xpad: vendor == "045e",
            axes: Vec::new(),
            buttons: Vec::new(),
        })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::GamepadReading;

    #[derive(Default)]
    pub(super) struct Devices;

    impl Devices {
        pub(super) fn read(&self) -> Vec<Option<GamepadReading>> {
            Vec::new()
        }

        pub(super) fn vibrate(&self, _place: usize, _strong: f64, _weak: f64) {}
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "windows")]
    #[test]
    fn desktop_windows_reads_an_xinput_state_in_the_standard_order() {
        use super::platform::{Devices, State, reading};
        assert!(Devices::default().read().len() <= 4);
        let read = reading(&State {
            buttons: 0x1000 | 0x0400 | 0x0001,
            triggers: [0, 255],
            sticks: [32767, 32767, -32768, -32768],
            ..State::default()
        });
        assert_eq!(read.axes, [1.0, -1.0, -1.0, 1.0]);
        let held: Vec<_> = (0..read.buttons.len())
            .filter(|index| read.buttons[*index] == 1.0)
            .collect();
        assert_eq!(held, [0, 7, 12, 16]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn desktop_linux_reads_a_joystick_in_the_standard_order() {
        use super::platform::Joystick;
        let mut events = Vec::new();
        let mut send = |kind: u8, number: u8, value: i16| {
            events.extend([0; 4]);
            events.extend(value.to_ne_bytes());
            events.extend([kind, number]);
        };
        for button in 0..11 {
            send(0x81, button, 0);
        }
        for axis in 0..8 {
            send(0x82, axis, if matches!(axis, 2 | 5) { -32767 } else { 0 });
        }
        send(1, 8, 1);
        send(2, 5, 32767);
        send(2, 7, -32767);
        send(2, 4, 32767);
        let mut joystick = Joystick {
            device: events.as_slice(),
            id: "pad".to_string(),
            xpad: true,
            axes: Vec::new(),
            buttons: Vec::new(),
        };
        assert!(!joystick.update(), "the events end");
        let read = joystick.reading();
        assert!(read.standard);
        assert_eq!(read.axes, [0.0, 0.0, 0.0, 1.0]);
        let held: Vec<_> = (0..read.buttons.len())
            .filter(|index| read.buttons[*index] == 1.0)
            .collect();
        assert_eq!(held, [7, 12, 16]);
    }
}
