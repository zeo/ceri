use super::{FileDialog, InputDialog, MessageButtons, MessageDialog, MessageLevel, Pick};
use crate::dbus::{Bus, Message, SIGNAL, Value, unescape};
use ceri_engine::NativeHandle;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const MISSING: &str = "no dialog is available: install xdg-desktop-portal, zenity or kdialog";

static REQUESTS: AtomicU32 = AtomicU32::new(0);

pub(super) fn pick(dialog: &FileDialog, pick: Pick) -> Result<Option<Vec<PathBuf>>, String> {
    // a portal that is missing or too old leaves the choice to a helper program
    match portal(dialog, pick) {
        Ok(chosen) => Ok(chosen),
        Err(_) => helper(dialog, pick),
    }
}

fn bus_call(member: &str, body: Vec<Value>) -> Message {
    Message::call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        member,
        body,
    )
}

fn parent(owner: Option<NativeHandle>) -> String {
    match owner {
        Some(NativeHandle::Xlib { window }) => format!("x11:{window:x}"),
        Some(NativeHandle::Xcb { window }) => format!("x11:{window:x}"),
        _ => String::new(),
    }
}

// portal globs match case-sensitively, so each letter takes both cases
fn glob_opt(extension: &str) -> Option<String> {
    let trimmed = extension.trim().trim_start_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "*" {
        return Some("*".to_string());
    }
    let letters: String = trimmed
        .chars()
        .map(|letter| match letter.is_alphabetic() {
            true => format!(
                "[{}{}]",
                letter.to_lowercase().collect::<String>(),
                letter.to_uppercase().collect::<String>()
            ),
            false => letter.to_string(),
        })
        .collect();
    Some(format!("*.{letters}"))
}

#[cfg(test)]
fn glob(extension: &str) -> String {
    glob_opt(extension).unwrap_or_else(|| "*".to_string())
}

fn options(dialog: &FileDialog, pick: Pick, token: &str) -> Vec<(&'static str, Value)> {
    let (folder, name) = dialog.start();
    let mut options = vec![
        ("handle_token", Value::str(token)),
        ("modal", Value::Bool(true)),
    ];
    match pick {
        Pick::Files => options.push(("multiple", Value::Bool(dialog.multiple))),
        Pick::Folders => {
            options.push(("multiple", Value::Bool(dialog.multiple)));
            options.push(("directory", Value::Bool(true)));
        }
        Pick::Save => {
            if let Some(name) = name {
                options.push(("current_name", Value::str(name)));
            }
        }
    }
    if pick != Pick::Folders && !dialog.filters.is_empty() {
        let filters: Vec<Value> = dialog
            .filters
            .iter()
            .filter_map(|filter| {
                let globs: Vec<Value> = filter
                    .extensions
                    .iter()
                    .filter_map(|extension| {
                        glob_opt(extension).map(|pattern| {
                            Value::Struct(vec![Value::Uint32(0), Value::str(pattern)])
                        })
                    })
                    .collect();
                (!globs.is_empty()).then(|| {
                    Value::Struct(vec![
                        Value::str(&filter.name),
                        Value::Array("(us)".into(), globs),
                    ])
                })
            })
            .collect();
        if !filters.is_empty() {
            options.push(("filters", Value::Array("(sa(us))".into(), filters)));
        }
    }
    if let Some(folder) = folder {
        let mut bytes = folder.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        options.push(("current_folder", Value::Bytes(bytes)));
    }
    options
}

fn portal(dialog: &FileDialog, pick: Pick) -> Result<Option<Vec<PathBuf>>, String> {
    let address = crate::dbus::session_address()?;
    portal_at(&address, dialog, pick)
}

fn portal_at(
    address: &str,
    dialog: &FileDialog,
    pick: Pick,
) -> Result<Option<Vec<PathBuf>>, String> {
    let (signals, received) = mpsc::channel();
    let bus = Bus::at(address, move |_, message| {
        if message.kind == SIGNAL {
            let _ = signals.send(message);
        }
    })?;
    let chosen = ask_portal(&bus, &received, dialog, pick);
    bus.close();
    chosen
}

fn ask_portal(
    bus: &Bus,
    received: &mpsc::Receiver<Message>,
    dialog: &FileDialog,
    pick: Pick,
) -> Result<Option<Vec<PathBuf>>, String> {
    let version = bus
        .call(Message::call(
            PORTAL,
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            vec![Value::str(CHOOSER), Value::str("version")],
        ))?
        .first()
        .and_then(Value::as_i64)
        .unwrap_or_default();
    // folders came in version 3
    if pick == Pick::Folders && version < 3 {
        return Err(format!("the portal file chooser is version {version}"));
    }
    for rule in [
        "type='signal',interface='org.freedesktop.portal.Request',member='Response'".to_string(),
        format!("type='signal',member='NameOwnerChanged',arg0='{PORTAL}'"),
    ] {
        bus.call(bus_call("AddMatch", vec![Value::Str(rule)]))?;
    }
    let token = format!(
        "ceri_{}_{}",
        std::process::id(),
        REQUESTS.fetch_add(1, Ordering::Relaxed)
    );
    let method = match pick {
        Pick::Save => "SaveFile",
        _ => "OpenFile",
    };
    let title = dialog.title.clone().unwrap_or_default();
    let reply = bus.call(Message::call(
        PORTAL,
        PORTAL_PATH,
        CHOOSER,
        method,
        vec![
            Value::str(parent(dialog.owner)),
            Value::str(title),
            Value::dict(options(dialog, pick, &token)),
        ],
    ))?;
    let request = reply
        .first()
        .and_then(Value::as_str)
        .ok_or("the portal answered without a request")?
        .to_string();
    // responses to other requests, and ones that came before the reply, pass by
    loop {
        let signal = match received.recv_timeout(Duration::from_secs(30)) {
            Ok(signal) => signal,
            // a quiet bus is asked whether it is still there
            Err(RecvTimeoutError::Timeout) => {
                bus.call(bus_call("GetId", Vec::new()))?;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("the session bus closed with the dialog open".to_string());
            }
        };
        match signal.member.as_deref() {
            Some("Response") if signal.path.as_deref() == Some(request.as_str()) => {
                let response = signal.body.first().and_then(Value::as_i64);
                let uris = signal.body.get(1).and_then(|results| results.get("uris"));
                return Ok(match (response, uris) {
                    (Some(0), Some(uris)) => decode_portal_uris(uris),
                    _ => None,
                });
            }
            Some("NameOwnerChanged")
                if signal
                    .body
                    .get(2)
                    .and_then(Value::as_str)
                    .is_some_and(str::is_empty) =>
            {
                return Err("the portal went away with the dialog open".to_string());
            }
            _ => {}
        }
    }
}

fn file_path(uri: &Value) -> Option<PathBuf> {
    let raw = uri.as_str()?;
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let path = &rest[rest.find('/')?..];
    // strip optional query or fragment suffix before percent-decoding
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = unescape(path);
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

fn decode_portal_uris(uris: &Value) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for item in uris.items() {
        let Some(path) = file_path(item) else {
            continue;
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn helper(dialog: &FileDialog, pick: Pick) -> Result<Option<Vec<PathBuf>>, String> {
    let (folder, name) = dialog.start();
    let start = match (folder, name) {
        (Some(folder), Some(name)) => folder.join(name).into_os_string(),
        // a trailing slash tells zenity the start is a folder
        (Some(folder), None) => {
            let mut folder = folder.into_os_string();
            folder.push("/");
            folder
        }
        (None, Some(name)) => name.into(),
        (None, None) => OsString::new(),
    };
    let mut zenity: Vec<OsString> = vec!["--file-selection".into()];
    // kdialog takes its options first, then the action and that action's own arguments
    let mut kdialog: Vec<OsString> = Vec::new();
    let mut action: Vec<OsString> = Vec::new();
    match pick {
        Pick::Files => action.push("--getopenfilename".into()),
        Pick::Folders => {
            zenity.push("--directory".into());
            action.push("--getexistingdirectory".into());
        }
        Pick::Save => {
            zenity.push("--save".into());
            action.push("--getsavefilename".into());
        }
    }
    action.push(start.clone());
    if !start.is_empty() {
        let mut filename = OsString::from("--filename=");
        filename.push(&start);
        zenity.push(filename);
    }
    if pick != Pick::Folders && !dialog.filters.is_empty() {
        let mut qt = Vec::new();
        for filter in &dialog.filters {
            let globs: Vec<_> = filter
                .extensions
                .iter()
                .filter_map(|e| glob_opt(e))
                .collect();
            if globs.is_empty() {
                continue;
            }
            zenity.push(format!("--file-filter={} | {}", filter.name, globs.join(" ")).into());
            let patterns: Vec<_> = filter
                .extensions
                .iter()
                .filter_map(|extension| {
                    let trimmed = extension.trim().trim_start_matches('.');
                    if trimmed.is_empty() {
                        None
                    } else if trimmed == "*" {
                        Some("*".to_string())
                    } else {
                        Some(format!("*.{trimmed}"))
                    }
                })
                .collect();
            if !patterns.is_empty() {
                qt.push(format!("{} ({})", filter.name, patterns.join(" ")));
            }
        }
        if !qt.is_empty() {
            action.push(qt.join("\n").into());
        }
    }
    if dialog.multiple && pick != Pick::Save {
        zenity.extend(["--multiple".into(), "--separator=\n".into()]);
        kdialog.extend(["--multiple".into(), "--separate-output".into()]);
    }
    if let Some(title) = &dialog.title {
        zenity.push(format!("--title={title}").into());
        kdialog.extend(["--title".into(), title.into()]);
    }
    kdialog.extend(action);
    let output = run(vec![("zenity", zenity), ("kdialog", kdialog)])?;
    Ok(output.map(|stdout| {
        stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| PathBuf::from(OsString::from_vec(line.to_vec())))
            .collect()
    }))
}

// the first helper that is installed; none for a cancel, which both report with status 1
fn run(candidates: Vec<(&str, Vec<OsString>)>) -> Result<Option<Vec<u8>>, String> {
    for (program, arguments) in candidates {
        let output = match Command::new(program)
            .args(&arguments)
            .stdin(Stdio::null())
            .output()
        {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("could not run {program}: {error}")),
            Ok(output) => output,
        };
        return match output.status.code() {
            Some(0) => Ok(Some(output.stdout)),
            Some(1) => Ok(None),
            _ => Err(format!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        };
    }
    Err(MISSING.to_string())
}

pub(super) fn input(dialog: &InputDialog) -> Result<Option<String>, String> {
    let zenity: Vec<OsString> = vec![
        "--entry".into(),
        format!("--title={}", dialog.title).into(),
        format!("--text={}", dialog.text).into(),
        format!("--entry-text={}", dialog.default).into(),
    ];
    let kdialog: Vec<OsString> = vec![
        "--title".into(),
        (&dialog.title).into(),
        "--inputbox".into(),
        (&dialog.text).into(),
        (&dialog.default).into(),
    ];
    Ok(
        run(vec![("zenity", zenity), ("kdialog", kdialog)])?.map(|stdout| {
            let text = String::from_utf8_lossy(&stdout);
            text.strip_suffix('\n').unwrap_or(&text).to_string()
        }),
    )
}

pub(super) fn message(dialog: &MessageDialog) -> Result<bool, String> {
    let (zenity_kind, kdialog_kind) = match (dialog.buttons, dialog.level) {
        (MessageButtons::Ok, MessageLevel::Info) => ("--info", "--msgbox"),
        (MessageButtons::Ok, MessageLevel::Warning) => ("--warning", "--sorry"),
        (MessageButtons::Ok, MessageLevel::Error) => ("--error", "--error"),
        (_, MessageLevel::Info) => ("--question", "--yesno"),
        (_, _) => ("--question", "--warningyesno"),
    };
    let mut zenity: Vec<OsString> = vec![
        zenity_kind.into(),
        "--no-markup".into(),
        format!("--title={}", dialog.title).into(),
        format!("--text={}", dialog.text).into(),
    ];
    let mut kdialog: Vec<OsString> = vec!["--title".into(), (&dialog.title).into()];
    let (yes, no) = match dialog.buttons {
        MessageButtons::YesNo => ("Yes", "No"),
        _ => ("OK", "Cancel"),
    };
    let accept = dialog.ok_label.as_deref().unwrap_or(yes);
    let refuse = dialog.cancel_label.as_deref().unwrap_or(no);
    let custom = dialog.ok_label.is_some() || dialog.cancel_label.is_some();
    if dialog.buttons == MessageButtons::OkCancel
        || (custom && dialog.buttons != MessageButtons::Ok)
    {
        zenity.extend([
            format!("--ok-label={accept}").into(),
            format!("--cancel-label={refuse}").into(),
        ]);
        kdialog.extend([
            "--yes-label".into(),
            accept.into(),
            "--no-label".into(),
            refuse.into(),
        ]);
    } else if custom {
        zenity.push(format!("--ok-label={accept}").into());
    }
    kdialog.extend([kdialog_kind.into(), (&dialog.text).into()]);
    Ok(run(vec![("zenity", zenity), ("kdialog", kdialog)])?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::FileFilter;

    #[test]
    fn portal_options_and_answers_follow_the_file_chooser_interface() {
        assert_eq!(glob("Mp4"), "*.[mM][pP]4");
        assert_eq!(glob("*"), "*");
        let dialog = FileDialog {
            default_path: Some(PathBuf::from("/")),
            filters: vec![FileFilter {
                name: "Video".into(),
                extensions: vec!["mp4".into()],
            }],
            multiple: true,
            ..FileDialog::default()
        };
        let folders = Value::dict(options(&dialog, Pick::Folders, "t"));
        assert_eq!(folders.get("directory"), Some(&Value::Bool(true)));
        assert_eq!(folders.get("filters"), None);
        assert_eq!(
            folders.get("current_folder"),
            Some(&Value::Bytes(b"/\0".to_vec()))
        );
        let files = Value::dict(options(&dialog, Pick::Files, "t"));
        assert_eq!(files.get("filters").unwrap().signature(), "a(sa(us))");
        assert_eq!(
            file_path(&Value::str("file:///home/me/clip%201.mp4")),
            Some(PathBuf::from("/home/me/clip 1.mp4"))
        );
        assert_eq!(
            file_path(&Value::str("file://host/srv/a")),
            Some(PathBuf::from("/srv/a"))
        );
        assert_eq!(file_path(&Value::str("https://example.com/a")), None);
        assert_eq!(parent(Some(NativeHandle::Xlib { window: 0x2a })), "x11:2a");

        // leading dots, empty extensions, uppercase file schemes, query/fragment, nul rejection, dedup
        assert_eq!(glob_opt(".png"), Some("*.[pP][nN][gG]".into()));
        assert_eq!(glob_opt("..Mp4"), Some("*.[mM][pP]4".into()));
        assert_eq!(glob_opt(""), None);
        assert_eq!(glob_opt("..."), None);
        let empty_filter_dialog = FileDialog {
            filters: vec![FileFilter {
                name: "Blank".into(),
                extensions: vec!["".into(), "...".into()],
            }],
            ..FileDialog::default()
        };
        let empty_opts = Value::dict(options(&empty_filter_dialog, Pick::Files, "t2"));
        assert_eq!(empty_opts.get("filters"), None);

        assert_eq!(
            file_path(&Value::str("FILE:///tmp/doc%201.pdf?v=1#top")),
            Some(PathBuf::from("/tmp/doc 1.pdf"))
        );
        assert_eq!(file_path(&Value::str("file:///tmp/bad%00name.txt")), None);
        let dup_uris = Value::Array(
            "s".into(),
            vec![
                Value::str("file:///tmp/a.png"),
                Value::str("https://ignored.example/x"),
                Value::str("file:///tmp/b%201.png#frag"),
                Value::str("file:///tmp/a.png?dup=1"),
                Value::str("file:///tmp/nul%00.png"),
            ],
        );
        assert_eq!(
            decode_portal_uris(&dup_uris),
            Some(vec![
                PathBuf::from("/tmp/a.png"),
                PathBuf::from("/tmp/b 1.png"),
            ])
        );
        assert_eq!(
            decode_portal_uris(&Value::Array("s".into(), vec![Value::str("https://bad")])),
            None
        );
    }

    #[test]
    fn live_dbus_portal_file_chooser_open_save_cancel_and_owner_loss() {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::Arc;
        use std::sync::atomic::AtomicU8;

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

        // 0 = accept, 1 = cancel, 2 = version 2 (reject folders), 3 = drop portal name mid-dialog
        let mode = Arc::new(AtomicU8::new(0));
        let server_mode = mode.clone();
        let portal_bus = Bus::at(&address, move |bus, msg| {
            if msg.kind != crate::dbus::METHOD_CALL {
                return;
            }
            let cur = server_mode.load(Ordering::Relaxed);
            match msg.member.as_deref() {
                Some("Get") => {
                    let version = if cur == 2 { 2u32 } else { 3u32 };
                    let _ = bus.send(&msg.reply(vec![Value::variant(Value::Uint32(version))]));
                }
                Some("OpenFile" | "SaveFile") => {
                    let token = msg
                        .body
                        .get(2)
                        .and_then(|opts| opts.get("handle_token"))
                        .and_then(Value::as_str)
                        .unwrap_or("tok");
                    let req = format!("/org/freedesktop/portal/desktop/request/{token}");
                    let _ = bus.send(&msg.reply(vec![Value::Path(req.clone())]));
                    if cur == 3 {
                        // drop well-known name so owner-changed fires with empty new owner
                        let _ = bus.send(&bus_call("ReleaseName", vec![Value::str(PORTAL)]));
                        return;
                    }
                    let (code, uris) = if cur == 1 {
                        (1u32, Vec::new())
                    } else if msg.member.as_deref() == Some("SaveFile") {
                        let name = msg
                            .body
                            .get(2)
                            .and_then(|opts| opts.get("current_name"))
                            .and_then(Value::as_str)
                            .unwrap_or("out.bin");
                        (0u32, vec![Value::str(format!("file:///tmp/{name}"))])
                    } else {
                        (0u32, vec![Value::str("file:///tmp/my%20clip.mp4")])
                    };
                    let _ = bus.send(&Message::signal(
                        &req,
                        "org.freedesktop.portal.Request",
                        "Response",
                        vec![
                            Value::Uint32(code),
                            Value::dict([("uris", Value::Array("s".into(), uris))]),
                        ],
                    ));
                }
                _ => {}
            }
        })
        .expect("portal connects");
        portal_bus
            .call(bus_call(
                "RequestName",
                vec![Value::str(PORTAL), Value::Uint32(4)],
            ))
            .expect("portal claims name");

        let opened = portal_at(&address, &FileDialog::default(), Pick::Files).expect("open ok");
        assert_eq!(opened, Some(vec![PathBuf::from("/tmp/my clip.mp4")]));

        let save_dialog = FileDialog {
            default_path: Some(PathBuf::from("/tmp/report.pdf")),
            ..FileDialog::default()
        };
        let saved = portal_at(&address, &save_dialog, Pick::Save).expect("save ok");
        assert_eq!(saved, Some(vec![PathBuf::from("/tmp/report.pdf")]));

        mode.store(1, Ordering::Relaxed);
        assert_eq!(
            portal_at(&address, &FileDialog::default(), Pick::Files).expect("cancel ok"),
            None
        );

        // folder pick on portal v2 returns error so helper fallback can run
        mode.store(2, Ordering::Relaxed);
        assert!(portal_at(&address, &FileDialog::default(), Pick::Folders).is_err());

        // portal losing its bus name aborts wait with error
        mode.store(3, Ordering::Relaxed);
        let gone = portal_at(&address, &FileDialog::default(), Pick::Files)
            .expect_err("lost portal must error");
        assert!(gone.contains("portal went away"), "{gone}");

        portal_bus.close();
    }
}
