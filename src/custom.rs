use crate::assets::{AssetOrigin, AssetRoute, EmbeddedAssets, RequestTarget};
#[cfg(feature = "media")]
use crate::audio::DesktopAudio;
use crate::autostart::Autostart;
use crate::commands::{CommandRoutes, Commands};
use crate::deep_link;
use crate::desktop::{
    DesktopClipboard, DesktopDialogs, DesktopFilePicker, DesktopLinks, DesktopTimeZone, user_locale,
};
use crate::dev::DevServer;
use crate::files::FileScope;
use crate::fonts::SystemFonts;
use crate::instance;
use crate::launch::{self, ASSETS_SWITCH, ENTRY_SWITCH};
use crate::notification::Notifier;
use crate::shortcut::{GlobalShortcuts, ShortcutState};
use crate::taskbar::{Progress, Taskbar};
use crate::tray::{MenuItem, Tray, TrayConfig, TrayEvent};
#[cfg(feature = "media")]
use crate::video::DesktopVideo;
use ceri_engine::{
    APP_ORIGIN, AppUrl, Browser, Capabilities, CommandCall, CommandError, EngineHost,
    ExternalReport, ExternalRequest, FontSet, Grant, HostBridge, HostRuntimeInfo, Lifecycle,
    MediaBytes, MediaSource, NavigationError, Resource, ResourceBundle, ResourceProvider,
    ResourceResponse, Size, SocketConnector, WindowConfig, WindowControl, mime_type_for,
    run_window_with,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

type OpenLinks = Arc<dyn Fn(&AppHandle, &[OsString]) + Send + Sync>;

const SCREENSHOT_SWITCH: &str = "ceri-screenshot";
const PRINT_PDF_SWITCH: &str = "ceri-print-pdf";
const PRINT_LANDSCAPE_SWITCH: &str = "--ceri-print-landscape";
const PRINT_DPI_SWITCH: &str = "ceri-print-dpi";
const SCALE_SWITCH: &str = "ceri-scale";
// a capture painted over nothing, as a transparent window shows its page
const TRANSPARENT_SWITCH: &str = "--ceri-transparent";
const ALLOW_ORIGIN_SWITCH: &str = "ceri-allow-origin";
// chromium's switch, so tools that launch a browser with it can attach
const DEVTOOLS_SWITCH: &str = "remote-debugging-port";

// reaches the running app's windows from commands, hooks and threads; quiet until the loop runs
#[derive(Clone, Default)]
pub struct AppHandle {
    control: Arc<OnceLock<WindowControl>>,
    files: FileScope,
    tray: Arc<OnceLock<Tray>>,
    notifier: Arc<OnceLock<Notifier>>,
    taskbar: Arc<OnceLock<Taskbar>>,
    shortcuts: GlobalShortcuts,
    opened_urls: Arc<Mutex<Vec<String>>>,
}

impl AppHandle {
    fn attach(&self, control: &WindowControl) {
        let _ = self.control.set(control.clone());
    }

    // opens, acts on, reads and closes windows once the loop runs
    pub fn windows(&self) -> Option<&WindowControl> {
        self.control.get()
    }

    // the folders pages may load files from, allowed and revoked at any time
    pub fn files(&self) -> &FileScope {
        &self.files
    }

    // the notification area icon the app asked for, there from before the loop runs
    pub fn tray(&self) -> Option<&Tray> {
        self.tray.get()
    }

    // shortcuts that reach the app from anywhere on the desktop, reported to
    // App::on_global_shortcut and as the global-shortcut event
    pub fn global_shortcuts(&self) -> &GlobalShortcuts {
        &self.shortcuts
    }

    // opens a menu at the pointer over a window, as for a right click the page passed on with
    // a command, and calls back on the loop's thread with the id of the item chosen
    pub fn popup_menu(
        &self,
        window: &str,
        items: Vec<MenuItem>,
        chosen: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<(), String> {
        let control = self.windows().ok_or("the app is not running yet")?;
        crate::menu::popup(control, window, items, Arc::new(chosen))
    }

    // gives a window a menu bar under its title bar, replacing the one it has, or takes it
    // away when there are no items; the callback runs on the loop's thread
    pub fn set_menu(
        &self,
        window: &str,
        items: Vec<MenuItem>,
        chosen: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<(), String> {
        let control = self.windows().ok_or("the app is not running yet")?;
        crate::menu::bar(control, window, items, Arc::new(chosen))
    }

    // the links in the app's schemes it was last opened with, at launch or by a later launch
    pub fn opened_urls(&self) -> Vec<String> {
        self.opened_urls
            .lock()
            .expect("opened urls poisoned")
            .clone()
    }

    // an event for every window's listeners
    pub fn emit(&self, event: &str, payload: impl Serialize) {
        self.send(None, event, payload);
    }

    pub fn emit_to(&self, window: &str, event: &str, payload: impl Serialize) {
        self.send(Some(window), event, payload);
    }

    // a desktop notification under the app's name and icon, once the app runs
    pub fn notify(&self, title: &str, body: &str) -> Result<(), String> {
        match self.notifier.get() {
            Some(notifier) => notifier.show(title, body),
            None => Err("notifications start with the app".to_string()),
        }
    }

    // a window's progress on its taskbar button; the linux launcher and the dock show one for the
    // whole app
    pub fn set_progress(&self, window: &str, progress: Progress) -> Result<(), String> {
        let (control, taskbar) = self.taskbar()?;
        taskbar.set_progress(control, window, progress)
    }

    // a count over the app's icon, which none or zero takes away
    pub fn set_badge_count(&self, count: Option<u64>) -> Result<(), String> {
        let (control, taskbar) = self.taskbar()?;
        taskbar.set_badge_count(control, count.filter(|count| *count > 0))
    }

    fn taskbar(&self) -> Result<(&WindowControl, &Taskbar), String> {
        self.windows()
            .zip(self.taskbar.get())
            .ok_or_else(|| "the taskbar starts with the app".to_string())
    }

    // closes every window without asking and ends the loop, once it runs
    pub fn exit(&self) {
        if let Some(control) = self.windows() {
            control.exit();
        }
    }

    fn send(&self, target: Option<&str>, event: &str, payload: impl Serialize) {
        let Some(control) = self.windows() else {
            return;
        };
        match serde_json::to_string(&payload) {
            Ok(payload) => control.emit(target, event, &payload),
            Err(error) => eprintln!("ceri: the {event} event is not JSON: {error}"),
        }
    }
}

// an app: its windows, its commands and the capabilities that say which pages may invoke them
#[derive(Default)]
pub struct App {
    commands: Commands,
    capabilities: Capabilities,
    windows: Vec<WindowConfig>,
    identifier: Option<String>,
    name: Option<String>,
    autostart_arguments: Vec<OsString>,
    version: Option<String>,
    lifecycle: Lifecycle,
    handle: AppHandle,
    tray: Option<TrayRequest>,
    single_instance: Option<Box<LaunchHook>>,
    global_shortcut: Option<ShortcutHook>,
    deep_link_schemes: Vec<String>,
    open_url: Option<OpenUrlHook>,
    assets: Option<EmbeddedAssets>,
    icon: Option<Vec<u8>>,
    content_security_policy: Option<String>,
    local_storage_import: Option<(PathBuf, String)>,
    dev_url: Option<String>,
    devtools: bool,
    protocols: Protocols,
}

// answers the requests pages make to a protocol's origin, by protocol name
type Protocols = BTreeMap<String, Arc<ProtocolHandler>>;

type ProtocolHandler = dyn Fn(&ExternalRequest) -> Result<ResourceResponse, String> + Send + Sync;

type LaunchHook = dyn Fn(&AppHandle, Vec<OsString>, PathBuf) + Send + Sync;

type ShortcutHook = Box<dyn Fn(&AppHandle, &str, ShortcutState) + Send + Sync>;

type OpenUrlHook = Arc<dyn Fn(&AppHandle, &[String]) + Send + Sync>;

type TrayRequest = (TrayConfig, Box<dyn Fn(&AppHandle, TrayEvent) + Send + Sync>);

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handle(&self) -> AppHandle {
        self.handle.clone()
    }

    // a window to open at launch; an app that names none opens one main window, and a start
    // URL that is a path is a path under the app origin
    pub fn window(mut self, config: WindowConfig) -> Self {
        self.windows.push(config);
        self
    }

    // names the app's own profile folder, as a reverse domain such as com.example.notes
    pub fn identifier(mut self, identifier: impl Into<String>) -> Self {
        self.identifier = Some(identifier.into());
        self
    }

    // the name people see the app by, on notifications; the first window's title otherwise
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    // what the app starts with when a page turns on starting at login
    pub fn autostart_arguments(
        mut self,
        arguments: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        self.autostart_arguments = arguments.into_iter().map(Into::into).collect();
        self
    }

    // a PNG or SVG for every window and the tray, in place of the pages' favicon
    pub fn icon(mut self, image: impl Into<Vec<u8>>) -> Self {
        self.icon = Some(image.into());
        self
    }

    // the content security policy every page of the app enforces, as a response header would
    // carry it; the inline scripts and styles the app ships count as its own code
    pub fn content_security_policy(mut self, policy: impl Into<String>) -> Self {
        self.content_security_policy = Some(policy.into());
        self
    }

    // the localStorage an Electron or WebView2 build of the app kept for origin, read from that
    // profile's `Local Storage/leveldb` folder on the first run that has no storage of its own
    pub fn import_local_storage(
        mut self,
        directory: impl Into<PathBuf>,
        origin: impl Into<String>,
    ) -> Self {
        self.local_storage_import = Some((directory.into(), origin.into()));
        self
    }

    // a debug build serves the app origin from this dev server, such as vite's
    // http://localhost:5173, instead of the packaged pages; a release build ignores it
    pub fn dev_url(mut self, url: impl Into<String>) -> Self {
        self.dev_url = Some(url.into());
        self
    }

    // lets --remote-debugging-port=<port> serve the devtools protocol from a release build;
    // a debug build always does
    pub fn devtools(mut self, enabled: bool) -> Self {
        self.devtools = enabled;
        self
    }

    // what app:version answers pages with
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    // an icon in the notification area with a native menu; events arrive on the loop's thread
    // on Windows and on a tray thread elsewhere
    pub fn tray(
        mut self,
        config: TrayConfig,
        on_event: impl Fn(&AppHandle, TrayEvent) + Send + Sync + 'static,
    ) -> Self {
        self.tray = Some((config, Box::new(on_event)));
        self
    }

    // a later launch hands its arguments and working directory to this copy and exits; they
    // arrive on their own thread, perhaps before the windows open; macOS keeps one copy itself, and
    // a click on the dock icon or a file opened with the app counts as a launch there
    pub fn single_instance(
        mut self,
        on_launch: impl Fn(&AppHandle, Vec<OsString>, PathBuf) + Send + Sync + 'static,
    ) -> Self {
        self.single_instance = Some(Box::new(on_launch));
        self
    }

    // each press and release of a registered global shortcut, by its canonical name
    pub fn on_global_shortcut(
        mut self,
        hook: impl Fn(&AppHandle, &str, ShortcutState) + Send + Sync + 'static,
    ) -> Self {
        self.global_shortcut = Some(Box::new(hook));
        self
    }

    // a url scheme such as clip that starts the app, pointed at this executable when the app
    // runs, which macOS takes only from an app bundle whose ceri.json lists it in urlSchemes; with single_instance a link reaches the running copy instead of a new one
    pub fn deep_link_scheme(mut self, scheme: impl Into<String>) -> Self {
        self.deep_link_schemes.push(scheme.into());
        self
    }

    // answers what pages request from https://<name>.ceri.invalid in the app itself, for data
    // that is made on demand or too large to pass through a command; the handler runs on the
    // engine thread, and an error reaches the page as a failed request
    pub fn protocol(
        mut self,
        name: impl Into<String>,
        handler: impl Fn(&ExternalRequest) -> Result<ResourceResponse, String> + Send + Sync + 'static,
    ) -> Self {
        self.protocols.insert(name.into(), Arc::new(handler));
        self
    }

    // the links the app was started with, once the loop runs, and each a later launch hands over
    // under single_instance; pages hear the later ones as the deep-link event
    pub fn on_open_url(
        mut self,
        hook: impl Fn(&AppHandle, &[String]) + Send + Sync + 'static,
    ) -> Self {
        self.open_url = Some(Arc::new(hook));
        self
    }

    // stays running with every window closed, until the app exits
    pub fn keep_running(mut self) -> Self {
        self.lifecycle.keep_running = true;
        self
    }

    // runs on the loop's thread once the launch windows are open
    pub fn on_start(mut self, hook: impl FnOnce(&AppHandle) + 'static) -> Self {
        let handle = self.handle.clone();
        self.lifecycle.started = Some(Box::new(move |_| hook(&handle)));
        self
    }

    // answers whether a window may close when its user or the app asks
    pub fn on_close_requested(
        mut self,
        mut hook: impl FnMut(&AppHandle, &str) -> bool + 'static,
    ) -> Self {
        let handle = self.handle.clone();
        self.lifecycle.close_requested = Some(Box::new(move |_, label| hook(&handle, label)));
        self
    }

    // the files let go over a window, by its label, before its page hears of them through
    // onFileDrop; an app that takes paths from the page can check them against these
    pub fn on_file_drop(
        mut self,
        mut hook: impl FnMut(&AppHandle, &str, &[PathBuf]) + 'static,
    ) -> Self {
        let handle = self.handle.clone();
        self.lifecycle.dropped = Some(Box::new(move |_, label, paths| hook(&handle, label, paths)));
        self
    }

    // a window has opened, the launch windows included; its state and native handle are
    // there to read by its label
    pub fn on_window_opened(mut self, mut hook: impl FnMut(&AppHandle, &str) + 'static) -> Self {
        let handle = self.handle.clone();
        // the launch windows open before the app's start hook runs
        self.lifecycle.opened = Some(Box::new(move |control, label| {
            handle.attach(control);
            hook(&handle, label);
        }));
        self
    }

    pub fn on_closed(mut self, mut hook: impl FnMut(&AppHandle, &str) + 'static) -> Self {
        let handle = self.handle.clone();
        self.lifecycle.closed = Some(Box::new(move |_, label| hook(&handle, label)));
        self
    }

    // after the last window has gone, before run returns
    pub fn on_exit(mut self, hook: impl FnOnce() + 'static) -> Self {
        self.lifecycle.exiting = Some(Box::new(hook));
        self
    }

    // a command quick enough to answer on the engine thread, its arguments and result in
    // their serde shapes
    pub fn command<A, R, F>(self, name: impl Into<String>, handler: F) -> Self
    where
        A: DeserializeOwned + 'static,
        R: Serialize + 'static,
        F: Fn(A) -> Result<R, CommandError> + Send + Sync + 'static,
    {
        self.json_command(name, typed(handler))
    }

    // a command that may block, answered from a thread of its own
    pub fn blocking_command<A, R, F>(self, name: impl Into<String>, handler: F) -> Self
    where
        A: DeserializeOwned + 'static,
        R: Serialize + 'static,
        F: Fn(A) -> Result<R, CommandError> + Send + Sync + 'static,
    {
        self.blocking_json_command(name, typed(handler))
    }

    // a command that reads the call itself and answers with JSON text
    pub fn json_command<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&CommandCall) -> Result<String, CommandError> + Send + Sync + 'static,
    {
        self.commands.add(name, handler);
        self
    }

    pub fn blocking_json_command<F>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&CommandCall) -> Result<String, CommandError> + Send + Sync + 'static,
    {
        self.commands.add_blocking(name, handler);
        self
    }

    // the pages the app serves, compiled in with ceri::embedded_assets!() rather than read
    // from an assets folder beside the executable
    pub fn assets(mut self, files: EmbeddedAssets) -> Self {
        self.assets = Some(files);
        self
    }

    // the app origin may always drive its own window and read the app version; dialogs, the
    // opener, notifications, autostart and deep links need a grant naming them
    pub fn capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn run(mut self) -> Result<(), String> {
        if crate::renderer::maybe_run_worker()? {
            return Ok(());
        }
        let identifier = self.identifier.take().unwrap_or_else(|| "Ceri".to_string());
        check_identifier(&identifier)?;
        crate::crash::record(&identifier, self.version.as_deref());
        for name in self.protocols.keys() {
            check_protocol_name(name)?;
        }
        if let Some((directory, origin)) = self.local_storage_import.take() {
            let storage = launch::profile_path(&identifier)?.join("storage");
            let seeded = ceri_engine::seed_local_storage(&storage, || {
                crate::chromium::local_storage(&directory, &origin)
            });
            if let Err(error) = seeded {
                eprintln!(
                    "ceri: could not bring over the localStorage in {}: {error}",
                    directory.display()
                );
            }
        }
        let dev = match self.dev_url.take().filter(|_| cfg!(debug_assertions)) {
            Some(url) => Some(DevServer::parse(&url)?),
            None => None,
        };
        let capabilities = self.capabilities.grant(Grant {
            windows: vec!["*".to_string()],
            origins: vec![APP_ORIGIN.to_string()],
            commands: vec!["window:*".to_string(), "app:*".to_string()],
        });
        let name = self
            .name
            .or_else(|| self.windows.first().map(|window| window.title.clone()))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| identifier.clone());
        let events = self.handle.clone();
        let hook = self.global_shortcut.take();
        self.handle.shortcuts.listen(
            &identifier,
            &name,
            Box::new(move |shortcut, state| {
                if let Some(hook) = &hook {
                    hook(&events, shortcut, state);
                }
                events.emit(
                    "global-shortcut",
                    serde_json::json!({ "shortcut": shortcut, "state": state }),
                );
            }),
        );
        let schemes = self
            .deep_link_schemes
            .iter()
            .map(|scheme| deep_link::check_scheme(scheme))
            .collect::<Result<Vec<_>, _>>()?;
        let launched = deep_link::urls(&schemes, &std::env::args_os().skip(1).collect::<Vec<_>>());
        self.handle
            .opened_urls
            .lock()
            .expect("opened urls poisoned")
            .clone_from(&launched);
        let on_open_url = self.open_url.take();
        let open_links: OpenLinks = {
            let schemes = schemes.clone();
            let on_open_url = on_open_url.clone();
            Arc::new(move |handle, arguments| {
                let urls = deep_link::urls(&schemes, arguments);
                if urls.is_empty() {
                    return;
                }
                handle
                    .opened_urls
                    .lock()
                    .expect("opened urls poisoned")
                    .clone_from(&urls);
                if let Some(hook) = &on_open_url {
                    hook(handle, &urls);
                }
                handle.emit("deep-link", serde_json::json!({ "urls": urls }));
            })
        };
        let on_launch: Option<Arc<LaunchHook>> = self.single_instance.take().map(|on_launch| {
            let open_links = open_links.clone();
            Arc::new(
                move |handle: &AppHandle, arguments: Vec<OsString>, directory| {
                    open_links(handle, &arguments);
                    on_launch(handle, arguments, directory);
                },
            ) as Arc<LaunchHook>
        });
        #[cfg(target_os = "macos")]
        if on_launch.is_some() || !schemes.is_empty() {
            let handle = self.handle.clone();
            let on_launch = on_launch.clone();
            deep_link::listen(
                on_launch.is_some(),
                Box::new(move |opened| {
                    let (handle, on_launch) = (handle.clone(), on_launch.clone());
                    let open_links = open_links.clone();
                    // the link that starts the app comes before its windows, so it waits for them
                    std::thread::spawn(move || {
                        handle.control.wait();
                        match on_launch {
                            Some(on_launch) => {
                                on_launch(
                                    &handle,
                                    opened,
                                    std::env::current_dir().unwrap_or_default(),
                                );
                            }
                            None => open_links(&handle, &opened),
                        }
                    });
                }),
            )?;
        }
        let handle = self.handle.clone();
        let started = self.lifecycle.started.take();
        let (registrant, display_name) = (identifier.clone(), name.clone());
        self.lifecycle.started = Some(Box::new(move |control| {
            handle.attach(control);
            if !schemes.is_empty() {
                // the shell and the desktop's files take a moment, not the first frame's
                std::thread::spawn(move || {
                    if let Err(error) = deep_link::register(&registrant, &display_name, &schemes) {
                        eprintln!("ceri: links will not open the app: {error}");
                    }
                });
            }
            if let Some(started) = started {
                started(control);
            }
            if let (Some(hook), false) = (&on_open_url, launched.is_empty()) {
                hook(&handle, &launched);
            }
        }));
        let autostart = Autostart::new(&identifier, &name).arguments(self.autostart_arguments);
        run_app(
            Bridge {
                commands: Arc::new(self.commands),
                capabilities,
                autostart,
                shortcuts: self.handle.shortcuts.clone(),
                opened_urls: self.handle.opened_urls.clone(),
                name,
                version: self.version,
                files: self.handle.files.clone(),
                notifier: self.handle.notifier.clone(),
                taskbar: self.handle.taskbar.clone(),
                embedded: self.assets,
                icon: self.icon,
                content_security_policy: self.content_security_policy,
                dev,
                devtools: cfg!(debug_assertions) || self.devtools,
                protocols: Arc::new(self.protocols),
            },
            &identifier,
            self.windows,
            self.lifecycle,
            self.handle,
            self.tray,
            on_launch,
        )
    }
}

// the identifier becomes a folder name, so it keeps to characters every file system takes
fn check_identifier(identifier: &str) -> Result<(), String> {
    let usable = !identifier.is_empty()
        && identifier.len() <= 128
        && !identifier.starts_with('.')
        && !identifier.ends_with('.')
        && !crate::assets::is_windows_device_name(identifier)
        && identifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    match usable {
        true => Ok(()),
        false => Err(format!(
            "the app identifier {identifier:?} must be letters, digits, dots, hyphens and underscores"
        )),
    }
}

// a handler over serde types as one over the call's JSON text
fn typed<A, R, F>(handler: F) -> impl Fn(&CommandCall) -> Result<String, CommandError>
where
    A: DeserializeOwned,
    R: Serialize,
    F: Fn(A) -> Result<R, CommandError>,
{
    move |call| {
        let arguments = serde_json::from_str(&call.payload)
            .map_err(|error| CommandError::new("invalid-payload", error.to_string()))?;
        let result = handler(arguments)?;
        serde_json::to_string(&result).map_err(|error| CommandError::failed(error.to_string()))
    }
}

// what each browser the app builds hands its pages
#[derive(Clone)]
struct Bridge {
    commands: Arc<Commands>,
    capabilities: Capabilities,
    name: String,
    version: Option<String>,
    files: FileScope,
    notifier: Arc<OnceLock<Notifier>>,
    taskbar: Arc<OnceLock<Taskbar>>,
    autostart: Autostart,
    shortcuts: GlobalShortcuts,
    opened_urls: Arc<Mutex<Vec<String>>>,
    // the pages compiled into the app, served unless a folder is named at launch
    embedded: Option<EmbeddedAssets>,
    icon: Option<Vec<u8>>,
    content_security_policy: Option<String>,
    dev: Option<DevServer>,
    devtools: bool,
    protocols: Arc<Protocols>,
}

impl Bridge {
    fn host_bridge(&self, window: &str, control: Option<&WindowControl>) -> HostBridge {
        HostBridge::new(
            Rc::new(CommandRoutes {
                commands: self.commands.clone(),
                control: control.cloned(),
                version: self.version.clone(),
                notifier: self.notifier.clone(),
                taskbar: self.taskbar.clone(),
                autostart: self.autostart.clone(),
                shortcuts: self.shortcuts.clone(),
                opened_urls: self.opened_urls.clone(),
            }),
            self.capabilities.clone(),
            window,
        )
    }
}

pub fn run() -> Result<(), String> {
    App::new().version(env!("CARGO_PKG_VERSION")).run()
}

fn run_app(
    mut bridge: Bridge,
    identifier: &str,
    windows: Vec<WindowConfig>,
    mut lifecycle: Lifecycle,
    handle: AppHandle,
    tray: Option<TrayRequest>,
    single_instance: Option<Arc<LaunchHook>>,
) -> Result<(), String> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let launch = launch::resolve(
        launch::switch_value(arguments.clone(), ASSETS_SWITCH).map(PathBuf::from),
        bridge.embedded,
        launch::switch_value(arguments.clone(), ENTRY_SWITCH),
    )?;
    let profile = launch::profile_path(identifier)?;
    let storage = profile.join("storage");
    let allowed = allowed_origins(&arguments)?;
    let assets = launch.assets.clone();
    // share one icon byte buffer across tray, notifications and window creation
    let icon_source: Option<Arc<[u8]>> = bridge
        .icon
        .take()
        .or_else(|| app_icon_source(launch.assets.as_ref()))
        .map(compact_icon);
    let _ = bridge.taskbar.set(Taskbar::new(identifier));
    let _ = bridge.notifier.set(Notifier::new(
        identifier,
        &bridge.name,
        icon_source.clone(),
        &profile,
    ));
    let windows = match windows.is_empty() && !lifecycle.keep_running {
        true => vec![WindowConfig {
            title: "Ceri".to_string(),
            start_url: launch.initial_url.clone(),
            geometry_path: Some(profile.join("window")),
            ..WindowConfig::default()
        }],
        false => windows,
    };
    let app_id = identifier.to_string();
    // defer 64x64 window icon rasterization until a window opens so tray-only runs skip it
    let window_icon = std::cell::OnceCell::new();
    let window_icon_source = std::cell::RefCell::new(icon_source.clone());
    let prepare = move |config: WindowConfig| {
        let icon = config.icon.or_else(|| {
            window_icon
                .get_or_init(|| {
                    let source = window_icon_source.borrow_mut().take();
                    source
                        .as_deref()
                        .and_then(|source| ceri_engine::rasterize_icon(source, 64))
                })
                .clone()
        });
        WindowConfig {
            start_url: app_url(&config.start_url),
            icon,
            app_id: config.app_id.or_else(|| Some(app_id.clone())),
            ..config
        }
    };
    if let Some(path) = launch::switch_value(arguments.clone(), PRINT_PDF_SWITCH) {
        let config = prepare(windows.first().cloned().unwrap_or_else(|| WindowConfig {
            start_url: launch.initial_url.clone(),
            ..WindowConfig::default()
        }));
        let mut options = ceri_engine::PrintOptions::default();
        if arguments
            .iter()
            .any(|argument| argument.to_str() == Some(PRINT_LANDSCAPE_SWITCH))
        {
            options.landscape = true;
        }
        if let Some(value) = launch::switch_value(arguments.clone(), PRINT_DPI_SWITCH) {
            options.dpi = value
                .parse::<f32>()
                .ok()
                .filter(|dpi| dpi.is_finite() && (36.0..=600.0).contains(dpi))
                .ok_or_else(|| {
                    format!("--{PRINT_DPI_SWITCH} needs a number in 36..=600, not {value}")
                })?;
        } else if let Some(value) = launch::switch_value(arguments.clone(), SCALE_SWITCH) {
            let scale = value
                .parse::<f32>()
                .ok()
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .ok_or_else(|| format!("--{SCALE_SWITCH} needs a positive number, not {value}"))?;
            options.dpi = (96.0 * scale).clamp(36.0, 600.0);
        }
        return std::thread::Builder::new()
            .name("ceri-print-pdf".to_string())
            .stack_size(ceri_engine::ENGINE_STACK)
            .spawn(move || {
                let _allocator = ceri_engine::enter_engine_allocator();
                print_pdf_capture(
                    &config,
                    options,
                    PathBuf::from(path),
                    assets,
                    storage,
                    allowed,
                    bridge,
                )
            })
            .map_err(|error| format!("could not start pdf print: {error}"))?
            .join()
            .map_err(|_| "pdf print stopped with a panic".to_string())?;
    }
    if let Some(path) = launch::switch_value(arguments.clone(), SCREENSHOT_SWITCH) {
        let mut config = prepare(windows.first().cloned().unwrap_or_else(|| WindowConfig {
            start_url: launch.initial_url.clone(),
            ..WindowConfig::default()
        }));
        config.transparent |= arguments
            .iter()
            .any(|argument| argument.to_str() == Some(TRANSPARENT_SWITCH));
        let scale = match launch::switch_value(arguments.clone(), SCALE_SWITCH) {
            Some(value) => value
                .parse::<f32>()
                .ok()
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .ok_or_else(|| format!("--{SCALE_SWITCH} needs a positive number, not {value}"))?,
            None => 1.0,
        };
        let sandboxed_flag = format!("--{}", crate::renderer::SANDBOXED_RENDERER_SWITCH);
        if arguments
            .iter()
            .any(|argument| argument.to_str() == Some(sandboxed_flag.as_str()))
        {
            return capture_sandboxed(&config, scale, PathBuf::from(path), assets, bridge);
        }
        // the engine needs a worker's stack, more than the main thread has on windows
        return std::thread::Builder::new()
            .name("ceri-engine".to_string())
            .spawn(move || {
                let _allocator = ceri_engine::enter_engine_allocator();
                capture(
                    &config,
                    scale,
                    PathBuf::from(path),
                    assets,
                    storage,
                    allowed,
                    bridge,
                )
            })
            .map_err(|error| format!("could not start the capture: {error}"))?
            .join()
            .map_err(|_| "the capture stopped with a panic".to_string())?;
    }
    let _instance = match single_instance {
        Some(on_launch) => {
            let launches = handle.clone();
            // a launch that lands before the loop runs waits for it, so the app can reach its
            // windows
            let on_launch: instance::LaunchHandler = Box::new(move |arguments, directory| {
                launches.control.wait();
                on_launch(&launches, arguments, directory)
            });
            match instance::claim(&profile, identifier, &arguments, on_launch)? {
                Some(instance) => Some(instance),
                None => return Ok(()),
            }
        }
        None => None,
    };
    if let Some(port) =
        launch::switch_value(arguments.clone(), DEVTOOLS_SWITCH).filter(|_| bridge.devtools)
    {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("--{DEVTOOLS_SWITCH} needs a port number, not {port}"))?;
        let address = ceri_engine::serve_devtools(port)
            .map_err(|error| format!("could not serve devtools on port {port}: {error}"))?;
        eprintln!("DevTools listening on http://{address}/json/list");
    }
    if let Some((config, on_event)) = tray {
        let events = handle.clone();
        let tray = Tray::create(
            identifier,
            config,
            icon_source,
            Box::new(move |event| on_event(&events, event)),
        );
        let _ = handle.tray.set(tray);
    }
    lifecycle.prepare = Some(Box::new(prepare));
    #[cfg(target_os = "linux")]
    {
        let atspi_name = bridge.name.clone();
        let atspi_adapter: Arc<OnceLock<Option<Arc<crate::atspi::AtSpiAdapter>>>> =
            Arc::new(OnceLock::new());
        lifecycle.accessibility = Some(Box::new(move |label, title, _handle, shared| {
            let adapter = atspi_adapter
                .get_or_init(|| crate::atspi::AtSpiAdapter::connect_if_enabled(atspi_name.clone()))
                .as_ref()?;
            Some(Box::new(adapter.attach_window(label, title, shared)))
        }));
    }
    #[cfg(target_os = "macos")]
    {
        lifecycle.accessibility = Some(Box::new(|label, title, handle, shared| {
            Some(crate::nsaccessibility::attach_window(
                label, title, handle, shared,
            ))
        }));
    }
    let tray = handle.tray.clone();
    let result = run_window_with(
        windows,
        move |window| {
            handle.attach(&window.control);
            // only a window a person sees asks them anything; captures answer as headless Chrome
            build_browser(
                assets.clone(),
                storage.clone(),
                allowed.clone(),
                bridge.protocols.clone(),
                bridge.files.clone(),
                bridge.host_bridge(&window.label, Some(&window.control)),
                bridge.content_security_policy.clone(),
                bridge.dev.clone(),
            )
            .map(|browser| {
                #[cfg(windows)]
                let browser = browser
                    .with_media_controls(Rc::new(crate::media_controls::DesktopMediaControls));
                browser
                    .with_script_dialogs(Rc::new(DesktopDialogs))
                    .with_link_opener(Rc::new(DesktopLinks))
                    .with_screen_wake(Rc::new(crate::awake::DesktopScreen))
                    .with_gamepads(Rc::new(crate::gamepads::DesktopGamepads::default()))
            })
        },
        lifecycle,
    );
    if let Some(tray) = tray.get() {
        tray.remove();
    }
    result
}

// a start URL that is a path means one under the app origin
fn app_url(url: &str) -> String {
    match url.starts_with('/') {
        true => format!("{APP_ORIGIN}{url}"),
        false => url.to_string(),
    }
}

// prints the initial page headlessly to a multi-page pdf 1.4 file without opening a window
fn print_pdf_capture(
    config: &WindowConfig,
    options: ceri_engine::PrintOptions,
    output: PathBuf,
    assets: Arc<AssetOrigin>,
    storage: PathBuf,
    allowed: Vec<String>,
    bridge: Bridge,
) -> Result<(), String> {
    let mut host = EngineHost::new(
        build_browser(
            assets,
            storage,
            allowed,
            bridge.protocols.clone(),
            bridge.files.clone(),
            bridge.host_bridge(&config.label, None),
            bridge.content_security_policy.clone(),
            bridge.dev.clone(),
        )?,
        Size {
            width: config.width as f32,
            height: config.height as f32,
        },
    );
    let status = host
        .navigate(&config.start_url)
        .map_err(|error| error.to_string())?;
    host.browser_mut()
        .advance_time(1000)
        .map_err(|error| error.to_string())?;
    let document = host.render_print_pages(options)?;
    let accessibility = host.accessibility_snapshot();
    let pages = document.pages.len();
    let written = crate::print::write_tagged_pdf(
        &document,
        accessibility.as_ref(),
        &crate::print::PdfUaOptions::default(),
        &output,
    )?;
    println!(
        "{} {status}, printed {pages} page(s) ({written} bytes) to {}",
        config.start_url,
        output.display()
    );
    Ok(())
}

// renders one frame without opening a window, for smoke checks and release shots
fn capture(
    config: &WindowConfig,
    scale: f32,
    output: PathBuf,
    assets: Arc<AssetOrigin>,
    storage: PathBuf,
    allowed: Vec<String>,
    bridge: Bridge,
) -> Result<(), String> {
    let mut host = EngineHost::with_scale(
        build_browser(
            assets,
            storage,
            allowed,
            bridge.protocols.clone(),
            bridge.files.clone(),
            bridge.host_bridge(&config.label, None),
            bridge.content_security_policy.clone(),
            bridge.dev.clone(),
        )?,
        Size {
            width: config.width as f32,
            height: config.height as f32,
        },
        scale,
    );
    host.browser_mut().set_see_through(config.transparent);
    let status = host
        .navigate(&config.start_url)
        .map_err(|error| error.to_string())?;
    // a second of page time lets timers and animation frames settle the first view
    host.browser_mut()
        .advance_time(1000)
        .map_err(|error| error.to_string())?;
    let frame = host
        .render()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the engine produced no frame".to_string())?;
    frame
        .canvas
        .write_png(&output)
        .map_err(|error| format!("could not write {}: {error}", output.display()))?;
    println!(
        "{} {status}, painted {}x{} to {}",
        config.start_url,
        frame.canvas.width(),
        frame.canvas.height(),
        output.display()
    );
    for log in host.browser_mut().console_logs() {
        println!("console: {log}");
    }
    Ok(())
}

// renders one headless frame inside an out-of-process sandboxed renderer worker
fn capture_sandboxed(
    config: &WindowConfig,
    scale: f32,
    output: PathBuf,
    assets: Arc<AssetOrigin>,
    bridge: Bridge,
) -> Result<(), String> {
    let mut worker_config = crate::renderer::RendererConfig::for_current_exe(Size {
        width: config.width as f32,
        height: config.height as f32,
    })?;
    worker_config.scale = scale;
    worker_config.see_through = config.transparent;
    worker_config.content_security_policy = bridge.content_security_policy;
    worker_config.locale = user_locale();
    worker_config.window_label = config.label.clone();
    let broker = Arc::new(crate::renderer::AssetBroker::new(assets));
    let command_bridge = Arc::new(crate::renderer::CommandBridge::new(
        Arc::new(CommandRoutes {
            commands: bridge.commands,
            control: None,
            version: bridge.version,
            notifier: bridge.notifier,
            taskbar: bridge.taskbar,
            autostart: bridge.autostart,
            shortcuts: bridge.shortcuts,
            opened_urls: bridge.opened_urls,
        }),
        bridge.capabilities,
    ));
    let mut renderer = crate::renderer::SandboxedRenderer::spawn_or_recover_with_bridge(
        worker_config,
        broker,
        command_bridge,
    );
    let nav = renderer.navigate(&config.start_url)?;
    let _ = renderer.input(crate::renderer::WireInputEvent::AdvanceTime(1000))?;
    let frame = renderer
        .render()?
        .ok_or_else(|| "the sandboxed renderer produced no frame".to_string())?;
    frame
        .write_png(&output)
        .map_err(|error| format!("could not write {}: {error}", output.display()))?;
    println!(
        "{} {} (sandboxed), painted {}x{} to {}",
        config.start_url,
        nav.status_text,
        frame.width,
        frame.height,
        output.display()
    );
    Ok(())
}

// split builder chains across outlined stages so debug frames stay under 16 kib
#[cfg_attr(debug_assertions, inline(never))]
fn create_packaged_browser(
    assets: Arc<AssetOrigin>,
    allowed_origins: Vec<String>,
    protocols: Arc<Protocols>,
    files: FileScope,
    dev: Option<DevServer>,
) -> Box<Browser> {
    Box::new(Browser::with_resource_provider(
        ResourceBundle::default(),
        Rc::new(PackagedAssets {
            assets,
            allowed_origins,
            protocols,
            files,
            dev,
        }),
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_storage(browser: Box<Browser>, storage: &Path) -> Result<Box<Browser>, String> {
    (*browser)
        .with_storage_directory(storage)
        .map(Box::new)
        .map_err(|error| {
            format!(
                "could not open the app storage bucket {}: {error}",
                storage.display()
            )
        })
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_runtime(browser: Box<Browser>, bridge: HostBridge) -> Box<Browser> {
    let browser = (*browser)
        .with_host_runtime_info(runtime_info())
        .with_host_bridge(bridge)
        .with_fonts(Rc::new(system_font_set()));
    Box::new(browser)
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_devices(browser: Box<Browser>) -> Box<Browser> {
    let browser = (*browser).with_clipboard_provider(Rc::new(DesktopClipboard::default()));
    #[cfg(feature = "media")]
    let browser = with_desktop_media(browser);
    Box::new(browser)
}

#[cfg(feature = "media")]
pub fn with_desktop_media(browser: Browser) -> Browser {
    #[cfg(windows)]
    let browser = browser
        .with_microphones(Arc::new(crate::microphones::DesktopMicrophones))
        .with_cameras(Arc::new(crate::cameras::DesktopCameras));
    browser
        .with_audio_device(Rc::new(DesktopAudio))
        .with_media_decoder(Arc::new(DesktopVideo))
        .with_media_encoder(Arc::new(DesktopVideo))
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_policy(browser: Box<Browser>) -> Box<Browser> {
    Box::new(
        (*browser)
            .with_time_zone(Rc::new(DesktopTimeZone))
            .with_file_picker(Rc::new(DesktopFilePicker)),
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_csp(
    browser: Box<Browser>,
    content_security_policy: Option<String>,
) -> Box<Browser> {
    match content_security_policy {
        Some(policy) => Box::new((*browser).with_content_security_policy(policy)),
        None => browser,
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn attach_browser_locale(browser: Box<Browser>) -> Box<Browser> {
    match user_locale() {
        Some(locale) => Box::new((*browser).with_locale(locale)),
        None => browser,
    }
}

#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
fn build_browser(
    assets: Arc<AssetOrigin>,
    storage: PathBuf,
    allowed_origins: Vec<String>,
    protocols: Arc<Protocols>,
    files: FileScope,
    bridge: HostBridge,
    content_security_policy: Option<String>,
    dev: Option<DevServer>,
) -> Result<Browser, String> {
    fs::create_dir_all(&storage)
        .map_err(|error| format!("could not create {}: {error}", storage.display()))?;
    let browser = create_packaged_browser(assets, allowed_origins, protocols, files, dev);
    let browser = attach_browser_storage(browser, &storage)?;
    let browser = attach_browser_runtime(browser, bridge);
    let browser = attach_browser_devices(browser);
    let browser = attach_browser_policy(browser);
    let browser = attach_browser_csp(browser, content_security_policy);
    let browser = attach_browser_locale(browser);
    Ok(*browser)
}

fn compact_icon(bytes: Vec<u8>) -> Arc<[u8]> {
    // shrink oversized source icons to the largest size tray, window, or notification icons use
    if bytes.len() > 64 * 1024
        && let Some(compact) = ceri_engine::icon_png(&bytes, 256)
        && compact.len() < bytes.len()
    {
        return Arc::from(compact);
    }
    Arc::from(bytes)
}

// the bytes of the first packaged favicon that decodes, for the window, taskbar and tray icons
fn app_icon_source(assets: &AssetOrigin) -> Option<Vec<u8>> {
    for candidate in [
        "/web/favicon.svg",
        "/web/favicon.png",
        "/favicon.svg",
        "/favicon.png",
    ] {
        // a candidate that is missing or unreadable gives way to the next
        let Ok(AssetRoute::File(asset)) = assets.route(
            &format!("{}{candidate}", ceri_engine::APP_ORIGIN),
            RequestTarget::Subresource,
        ) else {
            continue;
        };
        let Ok(source) = asset.read() else {
            continue;
        };
        if ceri_engine::rasterize_icon(&source, 16).is_some() {
            return Some(source);
        }
    }
    None
}

// whether a family of this name is installed
pub fn has_font(family: &str) -> bool {
    let family = family.to_lowercase();
    ceri_engine::FontSource::face(
        &SystemFonts::lazy(),
        &family,
        ceri_engine::FontStyle::NORMAL,
    )
    .is_some()
}

pub fn system_font_set() -> FontSet {
    FontSet::from_source(Rc::new(SystemFonts::lazy()))
}

fn runtime_info() -> HostRuntimeInfo {
    HostRuntimeInfo::new(
        format!("Ceri {}", env!("CARGO_PKG_VERSION")),
        "ready",
        session_id(),
    )
}

fn session_id() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    format!("{seconds:x}-{:x}", std::process::id())
}

// the app may only reach origins the operator listed on the command line
fn allowed_origins(arguments: &[std::ffi::OsString]) -> Result<Vec<String>, String> {
    let mut origins = Vec::new();
    let mut remaining: Vec<std::ffi::OsString> = arguments.to_vec();
    while let Some(value) = launch::switch_value(remaining.clone(), ALLOW_ORIGIN_SWITCH) {
        let origin = ceri_engine::external_url(&value)
            .map_err(|error| format!("--{ALLOW_ORIGIN_SWITCH} {value} is not usable: {error}"))?;
        let origin = origin.trim_end_matches('/').to_string();
        // require a bare origin without path, query, fragment, credentials, or backslashes
        let authority = origin.strip_prefix("https://").unwrap_or_default();
        if authority.is_empty() || authority.contains(['/', '?', '#', '@', '\\']) {
            return Err(format!(
                "--{ALLOW_ORIGIN_SWITCH} {value} must name an https origin without path or query"
            ));
        }
        if !origins.contains(&origin) {
            origins.push(origin);
        }
        let flag = format!("--{ALLOW_ORIGIN_SWITCH}");
        let inline = format!("{flag}={value}");
        let position = remaining.iter().position(|argument| {
            let argument = argument.to_string_lossy();
            argument == inline || argument == flag
        });
        match position {
            Some(index) => {
                let inline_form = remaining[index].to_string_lossy().contains('=');
                remaining.remove(index);
                if !inline_form && index < remaining.len() {
                    remaining.remove(index);
                }
            }
            None => break,
        }
    }
    Ok(origins)
}

// a protocol's name is one dns label, and not one of the origins every app already has
fn check_protocol_name(name: &str) -> Result<(), String> {
    let label = !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !label {
        return Err(format!(
            "the protocol name {name:?} must be lowercase letters, digits and inner hyphens"
        ));
    }
    if ["app", "files"].contains(&name) {
        return Err(format!(
            "the protocol name {name:?} is an origin ceri serves"
        ));
    }
    Ok(())
}

// serves the packaged app through the asset origin policy
struct PackagedAssets {
    assets: Arc<AssetOrigin>,
    allowed_origins: Vec<String>,
    protocols: Arc<Protocols>,
    files: FileScope,
    dev: Option<DevServer>,
}

impl PackagedAssets {
    // the handler for a request to https://<name>.ceri.invalid
    fn protocol(&self, request: &ExternalRequest) -> Option<&ProtocolHandler> {
        let name = request
            .origin()
            .strip_prefix("https://")?
            .strip_suffix(".ceri.invalid")?;
        self.protocols.get(name).map(Arc::as_ref)
    }
}

impl ResourceProvider for PackagedAssets {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        if url.is_files() {
            let Some(path) = self.files.resolve(url.path()) else {
                return Ok(None);
            };
            return read_resource(&path).map(Some);
        }
        if let Some(dev) = &self.dev {
            return dev.get(url);
        }
        let request = url.to_string();
        let target = if is_document_path(url.path()) {
            RequestTarget::TopLevelNavigation
        } else {
            RequestTarget::Subresource
        };
        let route = self
            .assets
            .route(&request, target)
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        let asset = match route {
            AssetRoute::File(asset) | AssetRoute::AppShell(asset) => asset,
            AssetRoute::NotFound => return Ok(None),
            AssetRoute::Rejected(reason) => {
                return Err(NavigationError::ResourceProvider(format!(
                    "{} was rejected: {reason:?}",
                    url.path()
                )));
            }
        };
        let body = asset.read().map_err(|error| {
            NavigationError::ResourceProvider(format!("could not read {}: {error}", url.path()))
        })?;
        Ok(Some(Resource::new(mime_type_for(&asset.path), body)))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        if let Some(handler) = self.protocol(request) {
            return handler(request)
                .map(Some)
                .map_err(NavigationError::ResourceProvider);
        }
        if !self
            .allowed_origins
            .iter()
            .any(|origin| origin.eq_ignore_ascii_case(request.origin()))
        {
            return Ok(None);
        }
        crate::http::request(request).map(Some)
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        // a protocol is answered in place, by provide_external
        if self.protocol(request).is_some() {
            return false;
        }
        if !self
            .allowed_origins
            .iter()
            .any(|origin| origin.eq_ignore_ascii_case(request.origin()))
        {
            return false;
        }
        crate::http::spawn(request.clone(), report);
        true
    }

    // packaged media is read where it is, on disk or in the program, so a long video is never
    // copied whole
    fn media(&self, url: &AppUrl) -> Option<MediaSource> {
        if url.is_files() {
            return self.files.resolve(url.path()).map(MediaSource::File);
        }
        if self.dev.is_some() {
            return None;
        }
        match self
            .assets
            .route(&url.to_string(), RequestTarget::Subresource)
            .ok()?
        {
            AssetRoute::File(asset) => Some(match asset.embedded {
                Some(body) => MediaSource::Bytes {
                    body: MediaBytes::Static(body),
                    mime_type: mime_type_for(&asset.path).to_string(),
                },
                None => MediaSource::File(asset.path),
            }),
            _ => None,
        }
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        if url
            .bytes()
            .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
        {
            return None;
        }
        let rest = url
            .strip_prefix("wss://")
            .or_else(|| url.strip_prefix("ws://"))?;
        let host = rest.split(['/', '?', '#']).next()?;
        if host.contains('@') {
            return None;
        }
        let app = APP_ORIGIN.strip_prefix("https://")?;
        self.dev
            .as_ref()
            .filter(|_| host.eq_ignore_ascii_case(app))
            .map(DevServer::socket)
    }
}

fn read_resource(path: &Path) -> Result<Resource, NavigationError> {
    let body = fs::read(path).map_err(|error| {
        NavigationError::ResourceProvider(format!("could not read {}: {error}", path.display()))
    })?;
    Ok(Resource::new(mime_type_for(path), body))
}

fn is_document_path(path: &str) -> bool {
    let last = path.rsplit('/').next().unwrap_or_default();
    !last.contains('.') || last.ends_with(".html") || last.ends_with(".htm")
}

#[cfg(test)]
mod tests {
    use super::{
        CommandCall, MediaBytes, MediaSource, PackagedAssets, allowed_origins, check_identifier,
        is_document_path, typed,
    };
    use crate::assets::AssetOrigin;
    use ceri_engine::{AppUrl, ExternalRequest, ResourceProvider};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    #[test]
    fn document_paths_use_the_navigation_route() {
        assert!(is_document_path("/"));
        assert!(is_document_path("/settings"));
        assert!(is_document_path("/index.html"));
        assert!(!is_document_path("/main.js"));
        assert!(!is_document_path("/styles.css"));
    }

    fn files_url(path: &std::path::Path) -> AppUrl {
        let path = path.to_str().expect("a unicode path").replace('\\', "/");
        let path = path.replacen(':', "", 1);
        AppUrl::parse(&format!(
            "https://files.ceri.invalid/{}",
            path.trim_start_matches('/')
        ))
        .expect("url")
    }

    #[test]
    fn serves_packaged_files_and_reports_missing_ones() {
        let root = std::env::current_dir()
            .expect("working directory should resolve")
            .join("web");
        let provider = PackagedAssets {
            assets: Arc::new(AssetOrigin::new(&root).expect("web root should exist")),
            allowed_origins: Vec::new(),
            protocols: Default::default(),
            files: Default::default(),
            dev: None,
        };

        let index = provider
            .provide(&AppUrl::parse("https://app.ceri.invalid/index.html").expect("url"))
            .expect("index should resolve")
            .expect("index should exist");
        assert_eq!(index.mime_type(), "text/html");
        assert!(!index.body().is_empty());

        assert!(
            provider
                .provide(&AppUrl::parse("https://app.ceri.invalid/missing.js").expect("url"))
                .expect("missing subresources should not fail")
                .is_none()
        );
        let media = |url: &str| provider.media(&AppUrl::parse(url).expect("url"));
        assert!(matches!(
            media("https://app.ceri.invalid/main.js"),
            Some(MediaSource::File(path)) if path.ends_with("main.js") && path.is_file()
        ));
        assert!(media("https://app.ceri.invalid/missing.mp4").is_none());
        static FILES: crate::assets::EmbeddedAssets = &[("clip.mp4", b"mp4")];
        let embedded = PackagedAssets {
            assets: Arc::new(AssetOrigin::embedded(FILES)),
            allowed_origins: Vec::new(),
            protocols: Default::default(),
            files: Default::default(),
            dev: None,
        };
        let clip = AppUrl::parse("https://app.ceri.invalid/clip.mp4").expect("url");
        assert!(matches!(
            embedded.media(&clip),
            Some(MediaSource::Bytes { body: MediaBytes::Static(body), mime_type })
                if body.as_ptr() == FILES[0].1.as_ptr() && mime_type == "video/mp4"
        ));

        let granted = std::env::temp_dir().join(format!("ceri-provider-{}", std::process::id()));
        std::fs::create_dir_all(&granted).expect("grant folder");
        std::fs::write(granted.join("frame.png"), b"png").expect("granted file");
        provider.files.allow(&granted).expect("allow");
        let shot = provider
            .provide(&files_url(&granted.join("frame.png")))
            .expect("a granted file should resolve")
            .expect("a granted file should exist");
        assert_eq!(shot.mime_type(), "image/png");
        assert_eq!(shot.body(), b"png");
        assert!(
            provider
                .provide(&files_url(&granted.join("none.png")))
                .expect("a missing granted file should not fail")
                .is_none()
        );
        std::fs::remove_dir_all(&granted).expect("cleanup");
    }

    #[test]
    fn external_fetches_need_an_allowed_origin() {
        let root = std::env::current_dir()
            .expect("working directory should resolve")
            .join("web");
        let provider = PackagedAssets {
            assets: Arc::new(AssetOrigin::new(&root).expect("web root should exist")),
            allowed_origins: vec!["https://api.example.test".to_string()],
            protocols: Default::default(),
            files: Default::default(),
            dev: None,
        };
        let refused = ExternalRequest::new(
            "https://other.example.test/data",
            "GET",
            BTreeMap::new(),
            Vec::new(),
        )
        .expect("request should build");
        assert!(
            provider
                .provide_external(&refused)
                .expect("a refusal is not an error")
                .is_none()
        );
        let allowed = ExternalRequest::new(
            "https://api.example.test/data",
            "GET",
            BTreeMap::new(),
            Vec::new(),
        )
        .expect("request should build");
        assert_eq!(allowed.origin(), "https://api.example.test");
    }

    #[test]
    fn a_protocol_answers_its_own_origin_and_nothing_else() {
        let root = std::env::current_dir()
            .expect("working directory should resolve")
            .join("web");
        let mut protocols = super::Protocols::new();
        protocols.insert(
            "notes".to_string(),
            Arc::new(|request: &ExternalRequest| {
                let path = request
                    .url()
                    .trim_start_matches("https://notes.ceri.invalid");
                if path == "/broken" {
                    return Err("the note is gone".to_string());
                }
                ceri_engine::ResourceResponse::new(
                    200,
                    "text/plain",
                    BTreeMap::new(),
                    format!("{} {path}", request.method()),
                )
                .map_err(|error| error.to_string())
            }),
        );
        let protocols = Arc::new(protocols);
        let provider = PackagedAssets {
            assets: Arc::new(AssetOrigin::new(&root).expect("web root should exist")),
            allowed_origins: Vec::new(),
            protocols: protocols.clone(),
            files: Default::default(),
            dev: None,
        };
        let request = |url: &str| {
            ExternalRequest::new(url, "GET", BTreeMap::new(), Vec::new())
                .expect("request should build")
        };
        let answer = provider
            .provide_external(&request("https://notes.ceri.invalid/today?full=1"))
            .expect("the handler should answer")
            .expect("the protocol should be found");
        assert_eq!(answer.body(), b"GET /today?full=1");
        // a handler's error is a failed request, and it is never sent out to the network
        assert!(
            provider
                .provide_external(&request("https://notes.ceri.invalid/broken"))
                .is_err()
        );
        assert!(!provider.spawn_external(
            &request("https://notes.ceri.invalid/today"),
            Box::new(|_| {})
        ));
        for other in [
            "https://other.ceri.invalid/today",
            "https://notes.ceri.invalid.example.test/today",
            "https://sub.notes.ceri.invalid/today",
        ] {
            assert!(
                provider
                    .provide_external(&request(other))
                    .expect("a refusal is not an error")
                    .is_none(),
                "{other}"
            );
        }

        let mut browser = *super::create_packaged_browser(
            Arc::new(AssetOrigin::new(&root).expect("web root should exist")),
            Vec::new(),
            protocols,
            Default::default(),
            None,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("the app page should load");
        let read = browser
            .evaluate_script(
                r#"const request = new XMLHttpRequest();
                request.open("GET", "https://notes.ceri.invalid/from-the-page", false);
                request.send();
                request.status + " " + request.responseText"#,
            )
            .expect("the script should run");
        assert_eq!(read, "200 GET /from-the-page");

        for name in ["notes", "a-1", "x"] {
            assert!(super::check_protocol_name(name).is_ok(), "{name}");
        }
        for name in ["", "app", "files", "Notes", "a.b", "-a", "a-", "a/b", "a b"] {
            assert!(super::check_protocol_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn reads_repeated_allow_origin_switches() {
        let arguments: Vec<OsString> = [
            "--ceri-allow-origin=https://api.example.test",
            "--ceri-allow-origin",
            "https://cdn.example.test",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(
            allowed_origins(&arguments).expect("origins should parse"),
            vec![
                "https://api.example.test".to_string(),
                "https://cdn.example.test".to_string()
            ]
        );
        assert!(
            allowed_origins(&[OsString::from("--ceri-allow-origin=http://insecure.test")]).is_err()
        );
        for bad in [
            "--ceri-allow-origin=https://api.example.test/subpath",
            "--ceri-allow-origin=https://api.example.test?x=1",
            "--ceri-allow-origin=https://user@api.example.test",
            "--ceri-allow-origin=https://api.example.test\\@evil.test",
        ] {
            assert!(
                allowed_origins(&[OsString::from(bad)]).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn identifiers_are_folder_names() {
        for identifier in ["Ceri", "lt.rot.clip-recorder", "com.example.notes_2"] {
            assert!(check_identifier(identifier).is_ok(), "{identifier}");
        }
        for identifier in [
            "",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "a:b",
            "notes.",
            "caf\u{e9}",
            "CON",
            "nul",
            "COM1.app",
            "LPT9",
        ] {
            assert!(check_identifier(identifier).is_err(), "{identifier}");
        }
    }

    #[derive(serde::Deserialize)]
    struct Greeting {
        name: String,
    }

    #[test]
    fn typed_commands_read_and_write_serde_shapes() {
        let handler = typed(|greeting: Greeting| Ok(vec![format!("hello {}", greeting.name)]));
        let call = |payload: &str| CommandCall {
            window: "main".to_string(),
            origin: ceri_engine::APP_ORIGIN.to_string(),
            command: "greet".to_string(),
            payload: payload.to_string(),
            ..Default::default()
        };
        assert_eq!(
            handler(&call("{\"name\":\"ceri\"}")),
            Ok("[\"hello ceri\"]".to_string())
        );
        assert_eq!(
            handler(&call("{}")).map_err(|error| error.code),
            Err("invalid-payload".to_string())
        );
    }

    #[test]
    fn print_pdf_capture_honors_at_page_first_media_print_and_break_before() {
        use super::{
            APP_ORIGIN, Autostart, Bridge, Capabilities, Commands, FileScope, GlobalShortcuts,
            WindowConfig, print_pdf_capture,
        };
        use std::fs;
        use std::sync::{Mutex, OnceLock};

        let dir = std::env::temp_dir().join(format!("ceri-print-capture-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp asset dir");
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><html><head><title>CLI Paged</title><style>
                * { margin: 0; padding: 0; box-sizing: border-box; }
                @page { size: 320px 240px; margin: 16px; background: #ffffff; }
                @page :first { margin-top: 48px; }
                .only-screen { height: 150px; background: #dd2222; }
                .lead { display: none; }
                @media print {
                    .only-screen { display: none; }
                    .lead { display: block; height: 90px; background: #18a048; }
                    .next { break-before: page; height: 90px; background: #2244dd; }
                }
            </style></head><body>
                <div class="only-screen"></div>
                <div class="lead"><h1 style="font-size:8px;line-height:8px">CLI Heading</h1><p style="font-size:8px;line-height:8px">CLI body</p></div>
                <div class="next"><h2 style="font-size:8px;line-height:8px">Second Section</h2></div>
            </body></html>"#,
        )
        .expect("write index.html");
        let pdf_path = dir.join("out.pdf");
        let storage = dir.join("storage");
        let assets = Arc::new(AssetOrigin::new(&dir).expect("asset origin"));
        let config = WindowConfig {
            start_url: format!("{APP_ORIGIN}/index.html"),
            ..WindowConfig::default()
        };
        let bridge = Bridge {
            commands: Arc::new(Commands::default()),
            capabilities: Capabilities::default(),
            name: "CeriTest".to_string(),
            version: Some("0.0.0".to_string()),
            files: FileScope::default(),
            notifier: Arc::new(OnceLock::new()),
            taskbar: Arc::new(OnceLock::new()),
            autostart: Autostart::new("CeriTest", "CeriTest"),
            shortcuts: GlobalShortcuts::default(),
            opened_urls: Arc::new(Mutex::new(Vec::new())),
            embedded: None,
            icon: None,
            content_security_policy: None,
            dev: None,
            devtools: false,
            protocols: Default::default(),
        };
        print_pdf_capture(
            &config,
            ceri_engine::PrintOptions {
                dpi: 96.0,
                ..ceri_engine::PrintOptions::a4()
            },
            pdf_path.clone(),
            assets,
            storage,
            Vec::new(),
            bridge,
        )
        .expect("print_pdf_capture should succeed");
        let bytes = fs::read(&pdf_path).expect("read output pdf");
        let _ = fs::remove_dir_all(&dir);
        let summary = crate::print::validate_pdf_structure(&bytes).expect("valid cli pdf");
        assert_eq!(summary.page_count, 2);
        // 320x240 css px -> 240x180 pt
        assert!((summary.media_boxes[0][2] - 240.0).abs() < 0.05);
        assert!((summary.media_boxes[0][3] - 180.0).abs() < 0.05);
        assert_eq!(summary.image_sizes, vec![(320, 240), (320, 240)]);
        let px = |page: usize, x: u32, y: u32| -> [u8; 3] {
            let (w, _) = summary.image_sizes[page];
            let at = (y as usize * w as usize + x as usize) * 3;
            let buf = &summary.decompressed_images[page];
            [buf[at], buf[at + 1], buf[at + 2]]
        };
        assert_eq!(px(0, 80, 24), [255, 255, 255]);
        assert!(px(0, 80, 72)[1] >= 140);
        assert_eq!(px(1, 80, 8), [255, 255, 255]);
        assert!(px(1, 80, 40)[2] >= 200);
        let raw = String::from_utf8_lossy(&bytes);
        assert!(raw.contains("/MarkInfo << /Marked true >>"));
        assert!(raw.contains("/StructTreeRoot "));
        assert!(raw.contains("/Type /Outlines"));
        assert!(raw.contains("/Title (CLI Heading)"));
    }
}
