// desktop notifications under the app's own name: a toast on Windows, registered for the app id
// in the current user's classes, the notification center on macOS, and the freedesktop notification service elsewhere

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) struct Notifier {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    identifier: String,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    name: String,
    icon_source: Mutex<Option<Arc<[u8]>>>,
    profile: PathBuf,
    // the icon file, written and the app id registered on the first notification
    icon: OnceLock<Option<PathBuf>>,
}

impl Notifier {
    pub(crate) fn new(
        identifier: &str,
        name: &str,
        icon_source: Option<Arc<[u8]>>,
        profile: &Path,
    ) -> Self {
        Self {
            identifier: identifier.to_string(),
            name: name.to_string(),
            icon_source: Mutex::new(icon_source),
            profile: profile.to_path_buf(),
            icon: OnceLock::new(),
        }
    }

    pub(crate) fn show(&self, title: &str, body: &str) -> Result<(), String> {
        let icon = self.icon.get_or_init(|| {
            let icon = self.write_icon();
            #[cfg(target_os = "windows")]
            if let Err(error) = platform::register(&self.identifier, &self.name, icon.as_deref()) {
                eprintln!(
                    "ceri: could not register {} for notifications: {error}",
                    self.identifier
                );
            }
            icon
        });
        platform::show(self, icon.as_deref(), title, body)
    }

    fn write_icon(&self) -> Option<PathBuf> {
        let source = self
            .icon_source
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()?;
        let png = ceri_engine::icon_png(&source, 256)?;
        let path = self.profile.join("notification-icon.png");
        let written = fs::create_dir_all(&self.profile).and_then(|()| fs::write(&path, png));
        match written {
            Ok(()) => Some(path),
            Err(error) => {
                eprintln!(
                    "ceri: notifications go without an icon, {}: {error}",
                    path.display()
                );
                None
            }
        }
    }
}

// the five characters xml and the notification servers' markup give meaning to
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{Notifier, escape};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
    use windows::core::{HSTRING, PCWSTR, w};

    pub(super) fn key(identifier: &str) -> HSTRING {
        HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{identifier}"))
    }

    // an unpackaged app's toasts show only for an app id the shell knows; this key is what the
    // windows app sdk writes for one, and it needs no shortcut
    pub(super) fn register(
        identifier: &str,
        name: &str,
        icon: Option<&Path>,
    ) -> Result<(), String> {
        let key = key(identifier);
        set(&key, w!("DisplayName"), name.as_ref())?;
        if let Some(icon) = icon {
            set(&key, w!("IconUri"), icon.as_os_str())?;
        }
        Ok(())
    }

    fn set(key: &HSTRING, name: PCWSTR, value: &OsStr) -> Result<(), String> {
        let wide: Vec<u16> = value.encode_wide().chain([0]).collect();
        // SAFETY: the value is a terminated wide string and the size counts its bytes
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                (wide.len() * 2) as u32,
            )
        }
        .ok()
        .map_err(|error| error.message())
    }

    pub(super) fn show(
        notifier: &Notifier,
        _icon: Option<&Path>,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        let mut texts = format!("<text>{}</text>", escape(title));
        if !body.is_empty() {
            texts.push_str(&format!("<text>{}</text>", escape(body)));
        }
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\">{texts}</binding></visual></toast>"
        );
        let shown = || -> windows::core::Result<()> {
            let document = XmlDocument::new()?;
            document.LoadXml(&HSTRING::from(xml))?;
            let toast = ToastNotification::CreateToastNotification(&document)?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
                notifier.identifier.as_str(),
            ))?
            .Show(&toast)
        };
        shown().map_err(|error| format!("could not show the notification: {}", error.message()))
    }
}

#[cfg(target_os = "macos")]
#[path = "notification/macos.rs"]
mod platform;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::{Notifier, escape};
    use crate::dbus::{Bus, Message, Value};
    use std::path::Path;

    fn call(member: &str, body: Vec<Value>) -> Message {
        Message::call(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            member,
            body,
        )
    }

    pub(super) fn show(
        notifier: &Notifier,
        icon: Option<&Path>,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        let address = crate::dbus::session_address()
            .map_err(|error| format!("could not show the notification: {error}"))?;
        show_at(&address, notifier, icon, title, body)
    }

    pub(super) fn show_at(
        address: &str,
        notifier: &Notifier,
        icon: Option<&Path>,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        let bus = Bus::at(address, |_, _| {})
            .map_err(|error| format!("could not show the notification: {error}"))?;
        // servers with markup drop a bare < and what follows, minimal daemons omit capabilities
        let markup = bus
            .call(call("GetCapabilities", Vec::new()))
            .ok()
            .and_then(|capabilities| capabilities.into_iter().next())
            .is_some_and(|list| {
                list.items()
                    .iter()
                    .any(|item| item.as_str() == Some("body-markup"))
            });
        let body = match markup {
            true => escape(body),
            false => body.to_string(),
        };
        let icon_str = icon
            .map(|icon| icon.to_string_lossy().into_owned())
            .unwrap_or_default();
        // the desktop file named for the app id, plus image-path per freedesktop spec 1.2
        let mut hints = vec![("desktop-entry", Value::str(notifier.identifier.as_str()))];
        if let Some(icon) = icon {
            hints.push(("image-path", Value::str(crate::opener::file_uri(icon))));
        }
        let shown = bus.call(call(
            "Notify",
            vec![
                Value::str(notifier.name.as_str()),
                Value::Uint32(0),
                Value::str(icon_str),
                Value::str(title),
                Value::str(body),
                Value::Array("s".to_string(), Vec::new()),
                Value::dict(hints),
                Value::Int32(-1),
            ],
        ));
        bus.close();
        shown
            .map(drop)
            .map_err(|error| format!("could not show the notification: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_characters_are_escaped() {
        assert_eq!(
            escape(r#"5 < 6 & "clips" > 'none'"#),
            "5 &lt; 6 &amp; &quot;clips&quot; &gt; &apos;none&apos;"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn an_app_id_is_registered_under_its_name_and_icon() {
        use windows::Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW,
        };
        use windows::core::w;
        let identifier = format!("dev.ceri.notification-test-{}", std::process::id());
        let icon = std::env::temp_dir().join("ceri notification.png");
        platform::register(&identifier, "Ceri Test", Some(&icon)).expect("registers");
        let key = platform::key(&identifier);
        let read = |name| {
            let mut buffer = [0_u16; 260];
            let mut size = (buffer.len() * 2) as u32;
            // SAFETY: the buffer and its byte size describe the same memory
            unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &key,
                    name,
                    RRF_RT_REG_SZ,
                    None,
                    Some(buffer.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            }
            .ok()
            .expect("the value is there");
            String::from_utf16_lossy(&buffer[..size as usize / 2 - 1])
        };
        let name = read(w!("DisplayName"));
        let icon_uri = read(w!("IconUri"));
        // SAFETY: removes only the key this test wrote
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) }
            .ok()
            .expect("the test key goes");
        assert_eq!(name, "Ceri Test");
        assert_eq!(icon_uri, icon.to_string_lossy());
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    #[test]
    fn live_dbus_notifications_handle_markup_hints_and_missing_capabilities() {
        use crate::dbus::{Bus, METHOD_CALL, Message, Value};
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::{AtomicU8, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        struct Daemon(Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let Ok(mut child) = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut address = String::new();
        BufReader::new(child.stdout.take().expect("daemon stdout"))
            .read_line(&mut address)
            .expect("daemon prints address");
        let _daemon = Daemon(child);
        let address = address.trim().to_string();

        // 0 = body-markup, 1 = no markup, 2 = capabilities returns dbus error
        let mode = Arc::new(AtomicU8::new(0));
        let server_mode = mode.clone();
        let (seen_tx, seen_rx) = mpsc::channel::<Vec<Value>>();
        let server = Bus::at(&address, move |bus, msg| {
            if msg.kind != METHOD_CALL {
                return;
            }
            match msg.member.as_deref() {
                Some("GetCapabilities") => match server_mode.load(Ordering::Relaxed) {
                    0 => {
                        let _ = bus.send(&msg.reply(vec![Value::Array(
                            "s".into(),
                            vec![Value::str("body"), Value::str("body-markup")],
                        )]));
                    }
                    1 => {
                        let _ = bus.send(&msg.reply(vec![Value::Array("s".into(), Vec::new())]));
                    }
                    _ => {
                        let _ = bus.send(&msg.error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            "no capabilities",
                        ));
                    }
                },
                Some("Notify") => {
                    let _ = seen_tx.send(msg.body.clone());
                    let _ = bus.send(&msg.reply(vec![Value::Uint32(42)]));
                }
                _ => {}
            }
        })
        .expect("server connects");
        server
            .call(Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                vec![
                    Value::str("org.freedesktop.Notifications"),
                    Value::Uint32(4),
                ],
            ))
            .expect("server claims Notifications");

        let notifier = Notifier::new(
            "dev.ceri.notify-test",
            "Ceri Notify",
            None,
            Path::new("/tmp"),
        );
        let icon = Path::new("/tmp/my icon.png");

        // with body-markup and icon: body xml-escaped, desktop-entry and image-path hints present
        platform::show_at(&address, &notifier, Some(icon), "Alert", "5 < 6 & ok")
            .expect("notify with markup");
        let call1 = seen_rx.recv_timeout(Duration::from_secs(5)).expect("call1");
        assert_eq!(call1[0], Value::str("Ceri Notify"));
        assert_eq!(call1[2], Value::str("/tmp/my icon.png"));
        assert_eq!(call1[3], Value::str("Alert"));
        assert_eq!(call1[4], Value::str("5 &lt; 6 &amp; ok"));
        assert_eq!(
            call1[6].get("desktop-entry"),
            Some(&Value::str("dev.ceri.notify-test"))
        );
        assert_eq!(
            call1[6].get("image-path"),
            Some(&Value::str("file:///tmp/my%20icon.png"))
        );

        // without body-markup: plain body preserved
        mode.store(1, Ordering::Relaxed);
        platform::show_at(&address, &notifier, None, "Plain", "a < b").expect("notify plain");
        let call2 = seen_rx.recv_timeout(Duration::from_secs(5)).expect("call2");
        assert_eq!(call2[4], Value::str("a < b"));
        assert_eq!(call2[6].get("image-path"), None);

        // capabilities error falls back to plain body instead of failing
        mode.store(2, Ordering::Relaxed);
        platform::show_at(&address, &notifier, None, "Fallback", "x & y")
            .expect("notify when GetCapabilities errors");
        let call3 = seen_rx.recv_timeout(Duration::from_secs(5)).expect("call3");
        assert_eq!(call3[4], Value::str("x & y"));

        server.close();
    }
}
