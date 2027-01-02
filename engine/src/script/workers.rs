// Worker: a script on a thread of its own with its own runtime and event loop, tied to the page
// by a pair of channels and to the page's resource provider by calls the page's thread answers

use super::debugger::Place;
use super::messaging::{Message, PortEnd};
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::realm::{Builder, Native};
use super::service_worker::HostLine;
use super::shared_workers::{Joined, Listed, Membership, Sharers, Terms, Wanted};
use super::*;
use crate::bridge::Waker;
use crate::navigation::{
    ExternalReport, ExternalRequest, SocketConnector, is_javascript_type, runs_as_classic,
};
use crate::{Capabilities, CommandRouter, Grant};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel, sync_channel};
use std::time::{Duration, Instant};

// typescript's language worker alone runs to 7 MB
pub(super) const MAX_WORKER_SOURCE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const WORKER_SOURCE_LIMIT: &str = "the 32 MiB limit";
// how often a worker holding a waitAsync promise looks for another thread's notify, which
// sends no message
const ASYNC_WAIT_POLL: u64 = 2;
const FRAME_INTERVAL: u64 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerMember {
    PostMessage,
    Terminate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkerScriptType {
    Classic,
    Module,
}

#[derive(Clone)]
pub(super) struct ExtensionScripts(Rc<BTreeMap<String, String>>);

impl ExtensionScripts {
    fn source(&self, path: &str) -> Result<&str, ScriptError> {
        let source = self
            .0
            .get(path)
            .ok_or_else(|| runtime_error(format!("missing extension script {path}")))?;
        if source.len() > MAX_WORKER_SOURCE_BYTES {
            return Err(runtime_error(format!(
                "extension script {path} exceeds {WORKER_SOURCE_LIMIT}"
            )));
        }
        Ok(source.strip_prefix('\u{feff}').unwrap_or(source))
    }

    fn resolve(&self, base: &AppUrl, reference: &str) -> Result<(AppUrl, &str), ScriptError> {
        let invalid = || runtime_error("extension workers may only import packaged scripts");
        let base_url = crate::weburl::Url::parse(&base.to_string(), None).ok_or_else(invalid)?;
        let url = crate::weburl::Url::parse(reference, Some(&base_url)).ok_or_else(invalid)?;
        if url.scheme() != "chrome-extension"
            || url.hostname() != base.host()
            || !url.username().is_empty()
            || !url.password().is_empty()
            || url.port().is_some()
        {
            return Err(invalid());
        }
        let path = url.pathname();
        let path = path.strip_prefix('/').ok_or_else(invalid)?;
        let path = String::from_utf8(crate::weburl::percent_decode(path)).map_err(|_| invalid())?;
        let script = AppUrl::extension_script(base.host(), &path).ok_or_else(invalid)?;
        let hash = url.hash();
        let script = script.with_query_fragment(
            url.query().unwrap_or_default(),
            hash.strip_prefix('#').unwrap_or_default(),
        );
        Ok((script, self.source(&path)?))
    }
}

impl ModuleSourceLoader for ExtensionScripts {
    fn load_module(
        &mut self,
        referrer: &AppUrl,
        reference: &str,
    ) -> Result<(AppUrl, String), ScriptError> {
        if !reference.starts_with('/')
            && !reference.starts_with("./")
            && !reference.starts_with("../")
            && !reference.starts_with("chrome-extension://")
        {
            return Err(runtime_error("expected a packaged module URL"));
        }
        let (url, source) = self.resolve(referrer, reference)?;
        Ok((url, source.to_string()))
    }

    fn load_module_bytes(
        &mut self,
        referrer: &AppUrl,
        reference: &str,
        kind: &ast::ImportKind,
    ) -> Result<(AppUrl, Vec<u8>), ScriptError> {
        if *kind != ast::ImportKind::Script {
            return Err(runtime_error(
                "extension workers may only import JavaScript",
            ));
        }
        let (url, source) = self.load_module(referrer, reference)?;
        Ok((url, source.into_bytes()))
    }
}

pub(super) const EXTENSION_STEPS: u64 = 5_000_000;
pub(super) const EXTENSION_MICROTASKS: usize = 10_000;

pub(super) fn extension_startup_steps(bytes: usize) -> u64 {
    // large entries can unpack megabytes of bundled data before registering listeners
    (bytes as u64)
        .saturating_mul(10)
        .clamp(EXTENSION_STEPS, 5 * EXTENSION_STEPS)
}

pub struct ExtensionWorker {
    runtime: ScriptRuntime,
    events: Receiver<WorkerEvent>,
}

impl ExtensionWorker {
    pub fn new(
        id: &str,
        manifest: &serde_json::Value,
        entry: &str,
        module: bool,
        sources: BTreeMap<String, String>,
        router: Rc<dyn CommandRouter>,
    ) -> Result<Self, ScriptError> {
        Self::new_with_messages(
            id,
            manifest,
            &BTreeMap::new(),
            entry,
            module,
            sources,
            router,
        )
    }

    pub fn new_with_messages(
        id: &str,
        manifest: &serde_json::Value,
        messages: &BTreeMap<String, String>,
        entry: &str,
        module: bool,
        sources: BTreeMap<String, String>,
        router: Rc<dyn CommandRouter>,
    ) -> Result<Self, ScriptError> {
        let url = AppUrl::extension_script(id, entry)
            .ok_or_else(|| runtime_error("invalid extension worker URL"))?;
        let scripts = ExtensionScripts(Rc::new(sources));
        let source = scripts.source(entry)?;
        let mut document = Document::parse("").map_err(|error| runtime_error(error.to_string()))?;
        let mut policies = crate::csp::Policies::default();
        policies.set_self_origin(url.origin());
        policies.add_extension(manifest, false);
        document.set_content_security_policy(Rc::new(policies));
        let mut runtime = ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            None,
            None,
            Some(url.clone()),
            None,
            None,
            None,
        );
        let _heap = heap::enter(runtime.heap_id);
        let (sender, events) = channel();
        runtime.worker_sender = Some(ParentLink::new(sender));
        runtime.extension_scripts = Some(scripts.clone());
        runtime.worker_script_type = Some(if module {
            WorkerScriptType::Module
        } else {
            WorkerScriptType::Classic
        });
        runtime.set_web_policy(crate::navigation::isolation::PagePolicy::default(), true);
        runtime.follow_real_time();
        runtime.enter_worker_globals(String::new());
        runtime.set_step_limit(Some(extension_startup_steps(source.len())));
        runtime.microtask_limit = EXTENSION_MICROTASKS;

        let storage = manifest["permissions"]
            .as_array()
            .is_some_and(|permissions| permissions.iter().any(|name| name == "storage"));
        let mut commands = if storage {
            super::content::storage_commands()
        } else {
            Vec::new()
        };
        commands.extend(super::content::extension_commands(manifest));
        commands.extend(super::content::PORT_COMMANDS.map(String::from));
        commands.push("commands.getAll".to_string());
        commands.push("sendMessage".to_string());
        let origin = url.origin().to_string();
        let capabilities = Capabilities::default().grant(Grant {
            windows: vec![id.to_string()],
            origins: vec![origin.clone()],
            commands,
        });
        runtime.set_host_bridge(HostBridge::new(router, capabilities, id), origin, None);
        runtime.install_extension_runtime(id, manifest, messages)?;
        if storage {
            runtime.install_extension_api(include_str!("content_storage.js"), true)?;
        }
        runtime.install_privileged_api(None)?;
        runtime.install_extension_api(include_str!("message_listener.js"), true)?;
        runtime.install_extension_api(include_str!("content_messaging.js"), true)?;
        runtime.install_extension_api(include_str!("ports.js"), true)?;
        runtime.install_browser_namespace()?;
        if module {
            runtime.execute_module_graph(source, url, None, &mut scripts.clone())?;
        } else {
            runtime.set_script_origin(url.to_string(), 0, 0);
            runtime.execute(source)?;
        }
        runtime.clear_script_origin();
        let worker = Self { runtime, events };
        worker.check_errors()?;
        Ok(worker)
    }

    pub fn dispatch(&mut self, name: &str, payload: &str) -> Result<(), ScriptError> {
        if !matches!(
            name,
            "message"
                | super::broadcast::EXTENSION_EVENT
                | "extension.database"
                | "port"
                | "changed"
                | "installed"
                | "startup"
                | "updateAvailable"
                | "suspend"
                | "suspendCanceled"
                | "command"
                | "action"
                | "action.settings"
                | "contextMenu"
                | "tabs"
                | "webNavigation"
                | "webRequest"
                | "windows"
                | "permissions.added"
                | "permissions.removed"
                | "alarm"
                | "idle"
        ) {
            return Err(runtime_error("unknown extension worker event"));
        }
        self.runtime.set_step_limit(Some(EXTENSION_STEPS));
        self.runtime.dispatch_host_event(name, payload)?;
        self.check_errors()
    }

    pub fn pump(&mut self) -> Result<(), ScriptError> {
        self.runtime.set_step_limit(Some(EXTENSION_STEPS));
        self.runtime.advance_tick(0)?;
        self.runtime.pump()?;
        self.check_errors()
    }

    pub fn next_delay(&self) -> Option<Duration> {
        self.runtime.worker_wait().map(|delay| {
            delay.saturating_sub(Duration::from_millis(self.runtime.page_time.gone() as u64))
        })
    }

    fn check_errors(&self) -> Result<(), ScriptError> {
        if self.runtime.interrupted {
            return Err(runtime_error(
                "extension worker exceeded its instruction limit",
            ));
        }
        if let Ok(WorkerEvent::Error { message, .. }) = self.events.try_recv() {
            return Err(runtime_error(message));
        }
        Ok(())
    }
}

pub(super) enum WorkerCommand {
    Message(Message),
    // a document has come to a shared worker, with this port for it
    Connect(PortEnd),
    Terminate,
    // something the worker waits on is ready
    Wake,
}

pub(super) enum WorkerEvent {
    Message(Message),
    Error { message: String, place: Place },
    // the script never ran
    Unavailable(String),
}

// a worker's line to the page or worker that started it
#[derive(Clone)]
pub(super) struct ParentLink {
    sender: Sender<WorkerEvent>,
    waker: Option<Waker>,
}

impl ParentLink {
    pub(super) fn new(sender: Sender<WorkerEvent>) -> Self {
        Self {
            sender,
            waker: None,
        }
    }

    pub(super) fn send(&self, event: WorkerEvent) {
        // a parent that is gone hears nothing more
        if self.sender.send(event).is_ok() {
            self.wake();
        }
    }

    pub(super) fn wake(&self) {
        if let Some(wake) = &self.waker {
            wake();
        }
    }
}

// ends the worker when it is let go of
pub(super) struct WorkerHold {
    commands: Sender<WorkerCommand>,
    stop: Arc<AtomicBool>,
}

impl WorkerHold {
    pub(super) fn tell(&self, command: WorkerCommand) {
        // a worker that ended hears nothing
        let _ = self.commands.send(command);
    }
}

impl Drop for WorkerHold {
    // a worker asleep in Atomics.wait or in a long loop hears nothing but its flag
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tell(WorkerCommand::Terminate);
    }
}

pub(super) struct WorkerState {
    // what ends a worker of the document's own, and its place among those of a shared one. one
    // that was refused has neither
    hold: Option<WorkerHold>,
    membership: Option<Membership>,
    events: Receiver<WorkerEvent>,
    // that of the document, which it does not outlast
    realm: u16,
}

pub(super) type ProviderCall = Box<dyn FnOnce(&dyn ResourceProvider, &dyn ResourceProvider) + Send>;

struct WorkerOptions {
    name: String,
    same_site_cookies: &'static str,
    terms: Terms,
}

// what this runtime's workers ask of its resource provider, which stays on this thread
pub(super) struct ProviderCalls {
    sender: Sender<ProviderCall>,
    receiver: Receiver<ProviderCall>,
}

enum Asked {
    // the thread of the page that started it
    Page(Sender<ProviderCall>, Option<Waker>),
    // the thread of any page that shares it
    Sharers(Sharers),
    // the page's provider and the one under it, where other threads may use them
    Own([Arc<dyn ResourceProvider + Send + Sync>; 2]),
}

struct WorkerResourceProvider {
    loading_entry: bool,
    asked: Asked,
}

impl WorkerResourceProvider {
    fn ask<T: Send + 'static>(
        &self,
        question: impl FnOnce(&dyn ResourceProvider) -> T + Send + 'static,
    ) -> Result<T, NavigationError> {
        let gone = || {
            NavigationError::ResourceProvider("worker resource bridge is unavailable".to_string())
        };
        let (reply, answer) = sync_channel(1);
        let entry = self.loading_entry;
        let call: ProviderCall = Box::new(move |creator, inner| {
            let _ = reply.send(question(if entry { creator } else { inner }));
        });
        match &self.asked {
            Asked::Page(calls, waker) => {
                calls.send(call).map_err(|_| gone())?;
                if let Some(wake) = waker {
                    wake();
                }
            }
            Asked::Sharers(sharers) => {
                sharers.ask(call).then_some(()).ok_or_else(gone)?;
            }
            Asked::Own([creator, inner]) => call(&**creator, &**inner),
        }
        answer.recv().map_err(|_| gone())
    }
}

impl ResourceProvider for WorkerResourceProvider {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        let url = url.clone();
        self.ask(move |provider| provider.provide(&url))?
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let request = request.clone();
        self.ask(move |provider| provider.provide_external(&request))?
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        let request = request.clone();
        self.ask(move |provider| provider.spawn_external(&request, report))
            .unwrap_or(false)
    }

    fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
        if let Asked::Own([creator, inner]) = &self.asked {
            return Some(if self.loading_entry { creator } else { inner }.clone());
        }
        self.ask(|provider| provider.shared()).ok().flatten()
    }

    fn service_worker_line(
        &self,
        client: &str,
        news: crate::navigation::PacketSink,
    ) -> Option<crate::navigation::ServiceWorkerLine> {
        let client = client.to_string();
        self.ask(move |provider| provider.service_worker_line(&client, news))
            .ok()
            .flatten()
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        let request = request.clone();
        self.ask(move |provider| provider.provide_request(&request))?
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let request = request.clone();
        self.ask(move |provider| provider.provide_response(&request))?
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        let url = url.to_string();
        self.ask(move |provider| provider.connect_socket(&url))
            .ok()
            .flatten()
    }
}

pub(super) type Prototypes = BTreeMap<&'static str, ObjectHandle>;

pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Prototypes {
    let mut prototypes = Prototypes::new();
    for interface in ["Worker", "SharedWorker"] {
        let prototype = new_object(JsObject::with_prototype(
            Some(event_target.clone()),
            ObjectClass::Ordinary,
        ));
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property::hidden(Value::String(interface.into())),
        );
        let native = Native::WorkerConstructor(interface);
        let constructor = build.constructor(native, interface, 1, &prototype);
        globals.push((interface, Value::Object(constructor)));
        prototypes.insert(interface, prototype);
    }
    for (name, member, length) in [
        ("postMessage", WorkerMember::PostMessage, 1),
        ("terminate", WorkerMember::Terminate, 0),
    ] {
        let method = build.function(Native::Worker(member), name, length);
        prototypes["Worker"].borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(method))
            },
        );
    }
    let port = build.function(Native::KeptGetter("port"), "get port", 0);
    prototypes["SharedWorker"].borrow_mut().define(
        "port".to_string(),
        Property {
            slot: Slot::accessor(Some(Value::Object(port)), None),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    prototypes
}

// the event handlers every worker's global object has
fn is_common_handler(name: &str) -> bool {
    matches!(
        name,
        "onerror" | "onlanguagechange" | "onrejectionhandled" | "onunhandledrejection"
    )
}

// the interfaces only a window has, along with all of HTML* and SVG*
const WINDOW_INTERFACES: &str = "\
    BarProp TimeRanges Gamepad GamepadButton GamepadEvent GamepadHapticActuator MediaMetadata MediaSession WakeLock WakeLockSentinel \
    PictureInPictureEvent PictureInPictureWindow \
    AbstractRange AnalyserNode Animation AnimationEffect AnimationEvent AnimationPlaybackEvent \
    AnimationTimeline Attr Audio AudioBuffer AudioBufferSourceNode AudioContext \
    AudioDestinationNode AudioListener AudioNode AudioParam AudioParamMap \
    AudioScheduledSourceNode AudioProcessingEvent AudioSinkInfo AudioWorklet AudioWorkletNode ScriptProcessorNode BaseAudioContext \
    BeforeUnloadEvent BiquadFilterNode \
    BlobEvent CDATASection CookieChangeEvent CookieStore CSS CSSCharsetRule CSSConditionRule CSSContainerRule \
    CSSFontFaceRule CSSGroupingRule CSSImageValue CSSImportRule CSSKeyframeRule \
    CSSKeyframesRule CSSNestedDeclarations CSSRuleList MediaList \
    CSSLayerBlockRule CSSLayerStatementRule CSSMatrixComponent CSSMediaRule CSSNamespaceRule \
    CSSPageRule CSSPerspective CSSRotate CSSRule CSSScale CSSScopeRule CSSSkew \
    CSSStartingStyleRule CSSStyleDeclaration CSSStyleRule CSSStyleSheet CSSSupportsRule \
    CSSTransformComponent CSSTransformValue CSSTranslate CSSVariableReferenceValue \
    CanvasRenderingContext2D CaretPosition ChannelMergerNode ChannelSplitterNode CharacterData \
    Clipboard ClipboardEvent ClipboardItem CloseWatcher CommandEvent Comment CompositionEvent \
    CSSAnimation CSSTransition ConstantSourceNode ConvolverNode CustomElementRegistry CustomStateSet DOMImplementation DOMParser DOMRectList \
    DOMStringMap DOMTokenList DataTransfer DataTransferItem DataTransferItemList DelayNode Document DocumentFragment \
    DocumentTimeline DocumentType DragEvent DynamicsCompressorNode Element ElementInternals \
    FocusEvent FormDataEvent GainNode Geolocation GeolocationCoordinates GeolocationPosition \
    GeolocationPositionError HashChangeEvent Highlight HighlightRegistry History \
    IIRFilterNode IdleDeadline Image InputEvent IntersectionObserver IntersectionObserverEntry \
    KeyboardEvent KeyframeEffect Location MediaDevices MediaElementAudioSourceNode MediaError \
    MediaQueryList MediaQueryListEvent MediaRecorder MediaStream MimeTypeArray PluginArray \
    InputDeviceInfo MediaDeviceInfo MediaStreamAudioSourceNode OverconstrainedError \
    MediaStreamAudioDestinationNode MediaStreamTrack MouseEvent MutationObserver \
    MutationRecord NamedNodeMap NavigateEvent Navigation NavigationActivation \
    NavigationCurrentEntryChangeEvent NavigationDestination NavigationHistoryEntry \
    NavigationTransition Navigator Node NodeFilter NodeIterator NodeList \
    OfflineAudioCompletionEvent OfflineAudioContext Option OscillatorNode PageTransitionEvent \
    PannerNode PerformanceNavigation PerformanceNavigationTiming PerformancePaintTiming PerformanceTiming \
    PeriodicWave PointerEvent PopStateEvent ProcessingInstruction RadioNodeList Range \
    ResizeObserver ResizeObserverEntry ResizeObserverSize VideoPlaybackQuality Screen ScreenOrientation Selection \
    ServiceWorkerContainer ShadowRoot StaticRange StereoPannerNode Storage StorageEvent \
    StylePropertyMap StylePropertyMapReadOnly StyleSheet StyleSheetList SubmitEvent Text \
    DeviceMotionEvent DeviceMotionEventAcceleration DeviceMotionEventRotationRate \
    DeviceOrientationEvent MediaStreamTrackEvent TextEvent Touch TouchEvent TouchList TrackEvent \
    TextTrack TextTrackCue TextTrackCueList TextTrackList ToggleEvent TransitionEvent \
    TreeWalker UIEvent UserActivation VTTCue ValidityState ViewTransition VisualViewport WaveShaperNode \
    HTMLAllCollection MathMLElement WebKitCSSMatrix WebKitMutationObserver webkitMediaStream \
    WheelEvent Window XMLDocument XMLSerializer XPathEvaluator XPathExpression XPathResult";

// what a window answers by name and a worker does not have
fn is_window_member(name: &str) -> bool {
    matches!(
        name,
        "document"
            | "window"
            | "frames"
            | "screen"
            | "history"
            | "navigation"
            | "visualViewport"
            | "cookieStore"
            | "locationbar"
            | "menubar"
            | "personalbar"
            | "scrollbars"
            | "statusbar"
            | "toolbar"
            | "customElements"
            | "getComputedStyle"
            | "matchMedia"
            | "getSelection"
            | "requestIdleCallback"
            | "cancelIdleCallback"
            | "webkitRequestAnimationFrame"
            | "webkitCancelAnimationFrame"
            | "webkitURL"
            | "originAgentCluster"
            | "devicePixelRatio"
            | "innerWidth"
            | "innerHeight"
            | "outerWidth"
            | "outerHeight"
            | "screenX"
            | "screenY"
            | "screenLeft"
            | "screenTop"
            | "scrollX"
            | "scrollY"
            | "pageXOffset"
            | "pageYOffset"
            | "scroll"
            | "scrollTo"
            | "scrollBy"
            | "localStorage"
            | "sessionStorage"
            | "print"
            | "SharedWorker"
    )
}

// the members of a worker's global that nothing can be written to
pub(super) fn is_read_only_member(name: &str) -> bool {
    matches!(
        name,
        "self"
            | "location"
            | "navigator"
            | "isSecureContext"
            | "crossOriginIsolated"
            | "crypto"
            | "indexedDB"
            | "fonts"
            | "trustedTypes"
            | "caches"
    )
}

// what a dedicated worker has and a shared one does not
fn is_dedicated_member(name: &str) -> bool {
    matches!(
        name,
        "Worker" | "cancelAnimationFrame" | "postMessage" | "requestAnimationFrame"
    )
}

fn hidden_in_extension(name: &str) -> bool {
    filesystem::is_picker(name)
        || matches!(
            name,
            "caches"
                | "Worker"
                | "FileReaderSync"
                | "XMLHttpRequest"
                | "XMLHttpRequestEventTarget"
                | "XMLHttpRequestUpload"
                | "WebSocket"
                | "EventSource"
                | "requestAnimationFrame"
                | "cancelAnimationFrame"
                | "postMessage"
                | "close"
        )
}

// what a worker's navigator answers
const NAVIGATOR_MEMBERS: &[&str] = &[
    "language",
    "languages",
    "globalPrivacyControl",
    "userAgent",
    "appVersion",
    "appName",
    "appCodeName",
    "product",
    "platform",
    "onLine",
    "hardwareConcurrency",
    "permissions",
    "storage",
    "locks",
    "mediaCapabilities",
    "connection",
    #[cfg(feature = "webgpu")]
    "gpu",
];

pub(super) fn is_navigator_member(name: &str) -> bool {
    NAVIGATOR_MEMBERS.contains(&name)
}

// the prototypes of the objects a worker's global scope is made of
pub(super) struct WorkerScope {
    pub(super) global: ObjectHandle,
    pub(super) navigator: ObjectHandle,
    pub(super) location: ObjectHandle,
    pub(super) sync_reader: ObjectHandle,
}

impl WorkerScope {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for prototype in [
            &self.global,
            &self.navigator,
            &self.location,
            &self.sync_reader,
        ] {
            tracer.mark_object(prototype.clone());
        }
    }
}

// what a new thread needs to become a worker
struct WorkerStart {
    user_agent: Arc<str>,
    time_zone: Option<Box<dyn dates::TimeZone + Send>>,
    locale: String,
    languages: Vec<String>,
    privacy_signal: bool,
    url: AppUrl,
    // the script when the page already held it, in a blob: or data: URL, or none where it did not
    // after all
    body: Option<Option<Vec<u8>>>,
    // the script's own address, for errors
    address: String,
    name: String,
    script_type: WorkerScriptType,
    credentials: &'static str,
    page: Option<String>,
    referral: crate::navigation::Referral,
    web_mode: bool,
    secure_context: bool,
    policy: PagePolicy,
    // those of the page for a script it held, and else what the answer brings
    policies: Policies,
    guard: Option<crate::csp::Guard>,
    // the service worker of the page hears of the worker's requests too
    client: Option<Arc<str>>,
    // how it talks to the others of the origin, and where those have databases
    line: Option<HostLine>,
    databases: Option<PathBuf>,
    resources: ResourceBundle,
    provider: Option<WorkerResourceProvider>,
    files: filesystem::FileAccess,
    caches: Arc<caches::CacheStore>,
    object_urls: Arc<urls::ObjectUrls>,
    media: media::Codecs,
    // the page or worker that started it, or the documents of a shared one
    parent: Option<ParentLink>,
    sharers: Option<Sharers>,
    stop: Arc<AtomicBool>,
    waker: Waker,
}

impl WorkerStart {
    fn load(
        &mut self,
        provider: Option<&dyn ResourceProvider>,
    ) -> Result<(AppUrl, Vec<u8>), ScriptError> {
        let request = ResourceRequest::get(self.url.clone())
            .with_destination(ResourceDestination::Script)
            .meant_for(match self.sharers {
                Some(_) => "sharedworker",
                None => "worker",
            })
            .referred_by(self.referral.clone())
            .guarded(self.guard.take());
        let mut route = Route::new(self.page.as_deref());
        let missing = || runtime_error(format!("worker script {} was not found", self.url.path()));
        let (url, resource) = if let Some(page) = &self.page {
            let mut web = cors::WebFetch::new(
                page.clone(),
                &cors::RequestPolicy {
                    mode: "same-origin",
                    credentials: self.credentials,
                    ..Default::default()
                },
                cors::Preflights::default(),
            );
            let reply = resolve_runtime_response_with_redirects(
                &self.resources,
                provider,
                &request,
                FetchRedirectMode::Follow,
                Some(&mut web),
                Manner::Plain,
                &mut route,
            )?
            .filter(|reply| (200..300).contains(&reply.response.status()))
            .ok_or_else(missing)?;
            let embedder =
                crate::navigation::isolation::Embedder::from_headers(reply.response.headers());
            if self.sharers.is_none()
                && self.policy.embedder != Default::default()
                && embedder == Default::default()
            {
                return Err(runtime_error(
                    "worker response needs a cross-origin embedder policy",
                ));
            }
            self.policy.embedder = embedder;
            self.policies = self.policies.emptied();
            self.policies.set_self_origin(reply.url.origin());
            if let Some(policy) = reply.response.headers().get("content-security-policy") {
                self.policies.add(policy);
            }
            (reply.url, Resource::from(reply.response))
        } else {
            self.policies = self.policies.emptied();
            resolve_runtime_request(&self.resources, provider, &request, None, &mut route)?
                .ok_or_else(missing)?
        };
        let runs = match self.script_type {
            WorkerScriptType::Classic => runs_as_classic(&resource),
            WorkerScriptType::Module => is_javascript(&resource),
        };
        if !runs {
            return Err(runtime_error(format!(
                "worker script {} has unsupported MIME type {}",
                url.path(),
                resource.mime_type()
            )));
        }
        Ok((url, resource.body().to_vec()))
    }

    fn run(mut self, commands: &Receiver<WorkerCommand>) -> Result<(), ScriptError> {
        // a worker may sleep in Atomics.wait, and terminate() has to end that sleep
        crate::shared_bytes::allow_blocking(self.stop.clone());
        let provider = self.provider.take();
        let key =
            matches!(self.script_type, WorkerScriptType::Module).then(|| self.address.clone());
        let body = match self.body.take() {
            Some(body) => body.ok_or_else(|| {
                runtime_error(format!("worker script {} was not found", self.address))
            })?,
            None => {
                let (url, body) =
                    self.load(provider.as_ref().map(|p| p as &dyn ResourceProvider))?;
                self.address = url.to_string();
                self.url = url;
                body
            }
        };
        let provider = provider.map(|mut provider| {
            provider.loading_entry = false;
            Rc::new(provider) as Rc<dyn ResourceProvider>
        });
        let source = worker_source(body, &self.address)?;
        let mut document = Document::parse("<html><body></body></html>")
            .map_err(|error| runtime_error(error.to_string()))?;
        document.set_content_security_policy(Rc::new(self.policies));
        let mut storage = StorageData::new();
        if let Some(directory) = self.databases.filter(|_| self.line.is_some()) {
            storage.databases.keep_in(&directory);
        }
        let mut runtime = ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            Some(self.resources),
            provider,
            Some(self.url.clone()),
            Some(Rc::new(RefCell::new(storage))),
            None,
            None,
        );
        let (sender, errors) = channel();
        let parent = self.parent.unwrap_or_else(|| ParentLink::new(sender));
        runtime.worker_sender = Some(parent);
        runtime.worker_script_type = Some(self.script_type);
        runtime.sharers = self.sharers;
        *runtime.service_worker.client.borrow_mut() = self.client;
        runtime.user_agent = self.user_agent;
        if let Some(zone) = self.time_zone {
            let zone: Box<dyn dates::TimeZone> = zone;
            runtime.set_time_zone(Rc::from(zone));
        }
        runtime.set_locale(self.locale);
        runtime.set_languages(&self.languages);
        runtime.set_privacy_signal(self.privacy_signal);
        if self.web_mode {
            runtime.set_web_policy(self.policy, self.secure_context);
        } else {
            runtime.install_policy(self.policy);
        }
        if runtime.secure_context && !runtime.has_opaque_origin() {
            runtime.enter_worker_files(self.files);
            runtime.expose_caches(self.caches);
        }
        runtime.object_urls = self.object_urls;
        runtime.set_audio(None, Some(self.waker.clone()));
        let (decoder, encoder) = self.media;
        runtime.set_media_decoder(decoder, Some(self.waker.clone()));
        runtime.set_media_encoder(encoder);
        runtime.set_socket_waker(Some(self.waker));
        if let Some(line) = self.line {
            runtime.take_line(line);
        }
        runtime.follow_real_time();
        runtime.enter_worker_globals(self.name);
        let last = Instant::now();
        let started = match self.script_type {
            WorkerScriptType::Classic => {
                runtime.set_script_origin(self.address, 0, 0);
                if let Err(error) = compiler::compile_script_cached(&source) {
                    runtime.note_unparsed(&source, error.offset);
                    return Err(runtime.never_ran(error));
                }
                runtime.execute_reporting(&source)
            }
            WorkerScriptType::Module => {
                let resources = runtime.resources.clone().unwrap_or_default();
                let provider = runtime.resource_provider.clone();
                let policies = runtime.content_security_policy();
                let mut loader = ModuleLoader {
                    resources: &resources,
                    provider: provider.as_deref(),
                    policies: &policies,
                    // what the script imports to begin with is fetched in the name of the page
                    page: self.page,
                    failed: false,
                };
                let graph = {
                    let _heap = heap::enter(runtime.heap_id);
                    runtime.load_and_start_module_graph(&source, self.url, key, &mut loader, false)
                };
                match graph {
                    Ok(graph) => runtime.finish_module_reporting(graph),
                    Err(error) => return Err(runtime.never_ran(error)),
                }
            }
        };
        if let Err(error) = started {
            runtime.report_exception(error);
        }
        // the documents of a shared worker hear of the errors up to here and of no later one
        for event in errors.try_iter() {
            if let (Some(sharers), WorkerEvent::Error { message, place }) =
                (&runtime.sharers, event)
            {
                for link in sharers.links() {
                    let (message, place) = (message.clone(), place.clone());
                    link.send(WorkerEvent::Error { message, place });
                }
            }
        }
        drop(errors);
        runtime.run_worker_loop(commands, &self.stop, last);
        runtime.object_urls.forget_thread();
        Ok(())
    }
}

pub(super) fn worker_source(body: Vec<u8>, address: &str) -> Result<String, ScriptError> {
    if body.len() > MAX_WORKER_SOURCE_BYTES {
        return Err(runtime_error(format!(
            "worker script {address} exceeds {WORKER_SOURCE_LIMIT}"
        )));
    }
    Ok(crate::encoding::utf8_text(body))
}

impl ScriptRuntime {
    // why a worker's script did not run at all, for the one who asked for it
    fn never_ran(&mut self, error: ScriptError) -> ScriptError {
        let _heap = heap::enter(self.heap_id);
        let value = self.take_thrown(error);
        let text = self.inspect(&value, 0, &mut Vec::new());
        let place = match self.thrown_place(&[]) {
            Place { url, line: 0, .. } => url,
            Place { url, line, column } => format!("{url}:{line}:{column}"),
        };
        runtime_error(format!("Uncaught {text} ({place})"))
    }

    pub(super) fn construct_worker(
        &mut self,
        interface: &'static str,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        if self.extension_page || self.extension_scripts.is_some() {
            return Err(self.type_error("Extension scripts cannot create workers"));
        }
        let Some(reference) = arguments.first() else {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': 1 argument required, but only 0 present."
            )));
        };
        let reference = self.coerce_string(reference.clone())?;
        let options = self.worker_options(interface, arguments.get(1))?;
        // the address is read in the encoding of the document
        let base_url = (match self.script_frame() {
            Some(owner) => self.frame_base(owner),
            None => self.document_base(),
        })
        .unwrap_or_else(|| self.location.borrow().clone());
        let page = self.cors_page();
        let outside = |url: &dyn std::fmt::Display, page: &str| {
            format!("Script at '{url}' cannot be accessed from origin '{page}'.")
        };
        // a blob or data URL holds the script itself, and the worker of an app goes by the address
        // of the page then
        let module = matches!(options.terms.script_type, WorkerScriptType::Module);
        let body = self.held_script(&reference, module);
        let parsed = {
            let base = crate::weburl::Url::parse(&base_url.to_string(), None);
            crate::weburl::Url::parse(&reference, base.as_ref())
        };
        let (url, address) = match (&body, parsed) {
            (Some(_), _) if page.is_none() => (base_url, reference),
            (Some(_), Some(parsed)) if let Some(url) = AppUrl::held(parsed.clone()) => {
                let address = url.to_string();
                (url, address)
            }
            (_, parsed) => match (base_url.resolve(&reference), parsed, &page) {
                (Ok(url), ..) => {
                    let address = url.to_string();
                    (url, address)
                }
                (Err(_), Some(parsed), Some(page)) => {
                    return Err(self.worker_refusal(interface, outside(&parsed, page)));
                }
                _ => {
                    return Err(self.throw_value(dom_exception(
                        "SyntaxError",
                        &format!(
                            "Failed to construct '{interface}': '{reference}' is not a valid URL."
                        ),
                    )));
                }
            },
        };
        // a worker runs with the page's own powers, so only the app's scripts may start one
        if url.is_files() {
            return Err(self.worker_refusal(
                interface,
                format!("a worker script must come from the app origin, not {url}"),
            ));
        }
        // with another origin's address the worker would read that origin as its own. one from a
        // data URL has none that anything else is of
        let opaque = url.scheme() == "data";
        if let Some(page) = page
            .as_ref()
            .filter(|page| !opaque && url.origin() != **page)
        {
            return Err(self.worker_refusal(interface, outside(&url, page)));
        }
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.workers[interface].clone(),
        };
        let (commands, command_receiver) = channel();
        let (sender, events) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let hold = WorkerHold {
            commands: commands.clone(),
            stop: stop.clone(),
        };
        let parent = ParentLink {
            sender,
            waker: self.socket_waker(),
        };
        let calls = self.resource_provider.is_some().then(|| {
            let calls = self.worker_calls.get_or_insert_with(|| {
                let (sender, receiver) = channel();
                ProviderCalls { sender, receiver }
            });
            calls.sender.clone()
        });
        let mut state = WorkerState {
            hold: None,
            membership: None,
            events,
            realm: self.active_realm,
        };
        let (near, far) = (interface == "SharedWorker")
            .then(PortEnd::pair)
            .map_or((None, None), |[near, far]| (Some(near), Some(far)));
        let policies = self.content_security_policy();
        let allowed = policies.url(Directive::Worker, &address, Initiator::default());
        // what the worker is started with, unless it was refused or is there already
        let started = if let Err(refusal) = allowed {
            parent.send(WorkerEvent::Unavailable(refusal));
            None
        } else if let Some(far) = far {
            let wanted = Wanted {
                address: address.clone(),
                name: options.name.clone(),
                same_site_cookies: options.same_site_cookies,
                terms: options.terms,
            };
            let workers = self.storage_handles.0.borrow().shared_workers.clone();
            match workers.join(wanted, parent.clone(), calls.clone(), far, hold) {
                Joined::Started(membership) => {
                    let sharers = membership.sharers();
                    state.membership = Some(membership);
                    let own =
                        |provider: &Option<Rc<dyn ResourceProvider>>| provider.as_ref()?.shared();
                    let asked = match own(&self.resource_provider).zip(own(&self.worker_provider)) {
                        Some((creator, inner)) => Some(Asked::Own([creator, inner])),
                        None => calls.map(|_| Asked::Sharers(sharers.clone())),
                    };
                    Some((asked, None, Some(sharers)))
                }
                Joined::Found(membership) => {
                    state.membership = Some(membership);
                    None
                }
                Joined::Refused(differs) => {
                    parent.send(WorkerEvent::Unavailable(format!(
                        "Failed to connect an existing shared worker because the {differs} given \
                         on the SharedWorker constructor doesn't match the existing shared \
                         worker's {differs}."
                    )));
                    None
                }
            }
        } else {
            state.hold = Some(hold);
            let asked = calls.map(|calls| Asked::Page(calls, parent.waker.clone()));
            Some((asked, Some(parent), None))
        };
        if let Some((asked, parent, sharers)) = started {
            let waker: Waker = Arc::new(move || {
                let _ = commands.send(WorkerCommand::Wake);
            });
            let ask = self.service_worker.next_ask();
            let name = self.service_worker.name.as_ref().filter(|_| !opaque);
            let line = name.and_then(|page| {
                let provider = self.resource_provider.as_deref()?;
                HostLine::open(provider, &format!("{page}/{ask}"), Some(waker.clone()))
            });
            let mut policy = self.worker_policy();
            if sharers.is_some() {
                // it shares no memory with any of its documents
                policy.cluster = Arc::default();
            }
            let start = WorkerStart {
                user_agent: self.user_agent.clone(),
                time_zone: self.time_zone.worker_copy(),
                locale: self.locale.clone(),
                languages: self.spoken.clone(),
                privacy_signal: self.privacy_signal,
                url,
                body,
                address,
                name: options.name,
                script_type: options.terms.script_type,
                // only a module script is fetched with the credentials mode it was given
                credentials: match options.terms.script_type {
                    WorkerScriptType::Classic => "same-origin",
                    WorkerScriptType::Module => options.terms.credentials,
                },
                page,
                referral: self.fetch_referral(&cors::RequestPolicy::default()),
                web_mode: self.web_mode,
                secure_context: self.secure_context,
                policy,
                guard: policies.guard(Directive::Worker, Initiator::default()),
                policies: Rc::unwrap_or_clone(policies),
                client: self.service_worker.client.borrow().clone(),
                line,
                databases: (self.storage_handles.0.borrow().databases.directory())
                    .map(Path::to_path_buf),
                resources: self
                    .resources
                    .clone()
                    .map(crate::navigation::ResourceBundle::with_new_loads)
                    .unwrap_or_default(),
                provider: asked.map(|asked| WorkerResourceProvider {
                    loading_entry: true,
                    asked,
                }),
                files: self.files.clone(),
                caches: self.caches.clone(),
                object_urls: self.object_urls.clone(),
                media: self.media_codecs(),
                parent: parent.clone(),
                sharers: sharers.clone(),
                stop,
                waker,
            };
            thread::spawn(move || {
                let listed = sharers.map(Listed);
                if let Err(error) = start.run(&command_receiver) {
                    let heard = listed.map_or_else(Vec::new, |listed| listed.0.end());
                    for link in parent.into_iter().chain(heard) {
                        link.send(WorkerEvent::Unavailable(error.message.clone()));
                    }
                }
            });
        }
        let object = self.new_event_target(prototype);
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            unreachable!("a new event target has its own class");
        };
        if let Some(near) = near {
            let port = Value::Object(self.adopt_port(near));
            object
                .borrow_mut()
                .define(records::kept_key("port"), Property::hidden(port));
        }
        self.held_targets.insert(id, object.clone());
        self.workers.insert(id, state);
        Ok(Value::Object(object))
    }

    fn worker_refusal(&mut self, interface: &str, reason: String) -> ScriptError {
        self.throw_value(dom_exception(
            "SecurityError",
            &format!("Failed to construct '{interface}': {reason}"),
        ))
    }

    fn worker_options(
        &mut self,
        interface: &'static str,
        options: Option<&Value>,
    ) -> Result<WorkerOptions, ScriptError> {
        let options = options.map(Value::resolve).unwrap_or(Value::Undefined);
        let shared = interface == "SharedWorker";
        let mut read = WorkerOptions {
            name: String::new(),
            same_site_cookies: "all",
            terms: Terms {
                script_type: WorkerScriptType::Classic,
                credentials: "same-origin",
                extended: false,
            },
        };
        if matches!(options, Value::Undefined | Value::Null) {
            return Ok(read);
        }
        if operations::is_primitive(&options) {
            if !shared {
                return Err(self.type_error(
                    "Failed to construct 'Worker': The provided value is not of type 'WorkerOptions'.",
                ));
            }
            read.name = self.coerce_string(options)?;
            return Ok(read);
        }
        let choose = |runtime: &mut Self,
                      (dictionary, key, kind): (&str, &str, &str),
                      values: &[&'static str]|
         -> Result<Option<&'static str>, ScriptError> {
            let value = match runtime.get_property(&options, key)? {
                Value::Undefined => return Ok(None),
                value => runtime.coerce_string(value)?,
            };
            match values.iter().find(|known| **known == value) {
                Some(known) => Ok(Some(known)),
                None => Err(runtime.type_error(format!(
                    "Failed to construct '{interface}': Failed to read the '{key}' property from '{dictionary}': The provided value '{value}' is not a valid enum value of type {kind}."
                ))),
            }
        };
        let credentials = ("WorkerOptions", "credentials", "RequestCredentials");
        let chosen = choose(self, credentials, &["same-origin", "omit", "include"])?;
        read.terms.credentials = chosen.unwrap_or("same-origin");
        match self.get_property(&options, "name")? {
            Value::Undefined => {}
            name => read.name = self.coerce_string(name)?,
        }
        let script_type = ("WorkerOptions", "type", "WorkerType");
        if choose(self, script_type, &["classic", "module"])? == Some("module") {
            read.terms.script_type = WorkerScriptType::Module;
        }
        if shared {
            let extended = self.get_property(&options, "extendedLifetime")?;
            read.terms.extended = extended.truthy();
            let kind = "SharedWorkerSameSiteCookies";
            let cookies = ("SharedWorkerOptions", "sameSiteCookies", kind);
            read.same_site_cookies = choose(self, cookies, &["all", "none"])?.unwrap_or("all");
        }
        Ok(read)
    }

    pub(super) fn call_worker(
        &mut self,
        member: WorkerMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Value::Object(object) = &this else {
            return Err(self.type_error("Illegal invocation"));
        };
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            return Err(self.type_error("Illegal invocation"));
        };
        if !self.implements(&this, "Worker") {
            return Err(self.type_error("Illegal invocation"));
        }
        match member {
            WorkerMember::PostMessage => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'postMessage' on 'Worker': 1 argument required, but only 0 present.",
                    ));
                }
                let message = self.outgoing_message(
                    arguments.first(),
                    arguments.get(1),
                    super::messaging::Posting::Other,
                )?;
                if let Some(hold) = self.workers.get(&id).and_then(|it| it.hold.as_ref()) {
                    hold.tell(WorkerCommand::Message(message));
                }
            }
            WorkerMember::Terminate => self.forget_worker(id),
        }
        Ok(Value::Undefined)
    }

    fn forget_worker(&mut self, id: u32) {
        self.workers.remove(&id);
        self.held_targets.remove(&id);
    }

    // ends what the document of a realm started, and leaves what it shares to the others
    pub(super) fn forget_workers_of(&mut self, realm: u16) {
        let of_it = |(&id, worker): (&u32, &WorkerState)| (worker.realm == realm).then_some(id);
        for id in self.workers.iter().filter_map(of_it).collect::<Vec<_>>() {
            self.forget_worker(id);
        }
    }

    pub(super) fn post_to_parent(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        if arguments.is_empty() {
            return Err(self.type_error(
                "Failed to execute 'postMessage' on 'DedicatedWorkerGlobalScope': 1 argument required, but only 0 present.",
            ));
        }
        let message = self.outgoing_message(
            arguments.first(),
            arguments.get(1),
            super::messaging::Posting::Other,
        )?;
        if let Some(parent) = &self.worker_sender {
            parent.send(WorkerEvent::Message(message));
        }
        Ok(Value::Undefined)
    }

    pub(super) fn import_scripts(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        const FAILED: &str = "Failed to execute 'importScripts' on 'WorkerGlobalScope'";
        if self.worker_script_type != Some(WorkerScriptType::Classic) {
            return Err(self.type_error(format!(
                "{FAILED}: Module scripts don't support importScripts()."
            )));
        }
        let base_url = self
            .base_url
            .clone()
            .unwrap_or_else(|| self.location.borrow().clone());
        let mut references = Vec::new();
        for argument in arguments {
            references.push(self.coerce_string(argument.clone())?);
        }
        if let Some(scripts) = self.extension_scripts.clone() {
            for reference in references {
                let (url, source) = scripts.resolve(&base_url, &reference)?;
                self.run_imported(source, &url.to_string(), FAILED)?;
            }
            return Ok(Value::Undefined);
        }
        // no script is sent for where one of the addresses makes no sense
        let base = crate::weburl::Url::parse(&base_url.to_string(), None);
        for reference in &references {
            if crate::weburl::Url::parse(reference, base.as_ref()).is_none() {
                return Err(self.throw_value(dom_exception(
                    "SyntaxError",
                    &format!("{FAILED}: The URL '{reference}' is invalid."),
                )));
            }
        }
        for reference in references {
            let (address, found) = match self.held_script(&reference, false) {
                Some(body) => {
                    let check = self.permits_import(&reference);
                    let missing = || runtime_error(format!("there is no script at {reference}"));
                    let body = check.and_then(|()| body.ok_or_else(missing));
                    (reference, body.map(|body| (body, false)))
                }
                None => match base_url.resolve(&reference) {
                    Ok(url) => (url.to_string(), self.fetch_import(&url)),
                    Err(error) => (reference, Err(runtime_error(error.to_string()))),
                },
            };
            let unavailable = format!("{FAILED}: The script at '{address}' failed to load.");
            let (body, foreign) = match found {
                Ok(found) => found,
                Err(error) => {
                    self.report(error.message);
                    return Err(self.throw_value(dom_exception("NetworkError", &unavailable)));
                }
            };
            let source = worker_source(body, &address)?;
            if let Err(error) = self.run_imported(&source, &address, FAILED) {
                if !foreign || self.interrupted {
                    return Err(error);
                }
                // what goes wrong in another origin's script is not for this one to know
                self.take_thrown(error);
                self.note_caught();
                return Err(self.throw_value(dom_exception("NetworkError", &unavailable)));
            }
        }
        Ok(Value::Undefined)
    }

    fn permits_import(&self, address: &str) -> Result<(), ScriptError> {
        (self.content_security_policy())
            .url(Directive::ScriptElem, address, Initiator::default())
            .map_err(runtime_error)
    }

    // a script and whether it is of another origin
    fn fetch_import(&self, url: &AppUrl) -> Result<(Vec<u8>, bool), ScriptError> {
        self.permits_import(&url.to_string())?;
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.resource_provider.clone();
        let started = Instant::now();
        let policies = self.content_security_policy();
        let request = ResourceRequest::get(url.clone())
            .with_destination(ResourceDestination::Script)
            .guarded(policies.guard(Directive::ScriptElem, Initiator::default()));
        let mut route = Route::new(self.cors_page().as_deref());
        let found =
            resolve_runtime_request(&resources, provider.as_deref(), &request, None, &mut route)
                .map(|found| found.map(|(_, resource)| resource));
        let seen = found.as_ref().map(Option::as_ref);
        resources.note_found(started, (&route, false), url, "script", seen);
        let resource = found?.ok_or_else(|| {
            runtime_error(format!(
                "imported worker script {} was not found",
                url.path()
            ))
        })?;
        if !is_javascript(&resource) {
            return Err(runtime_error(format!(
                "imported worker script {} has unsupported MIME type {}",
                url.path(),
                resource.mime_type()
            )));
        }
        Ok((resource.body().to_vec(), route.crossed()))
    }

    // runs a script in the middle of the one that asked for it, so that microtasks still wait
    fn run_imported(
        &mut self,
        source: &str,
        address: &str,
        failed: &str,
    ) -> Result<(), ScriptError> {
        self.set_script_origin(address.to_string(), 0, 0);
        let outcome = match compiler::compile_script_cached(source) {
            Ok(code) => {
                self.register_script(&code, "", false);
                self.run_script_code(code).map(drop)
            }
            Err(error) => {
                let message = format!("{failed}: {}", error.message);
                let thrown = self.make_error("SyntaxError", &message);
                self.note_unparsed_import(source, error.offset, &thrown);
                Err(self.throw_value(thrown))
            }
        };
        self.clear_script_origin();
        outcome
    }

    // the script a blob or data URL holds, or none where the URL holds nothing. only a module
    // has to come with the type of one
    fn held_script(&self, reference: &str, module: bool) -> Option<Option<Vec<u8>>> {
        let scheme = reference.split(':').next().unwrap_or_default();
        let held = if scheme.eq_ignore_ascii_case("blob") {
            self.object_url(reference.split('#').next().unwrap_or_default())
        } else if scheme.eq_ignore_ascii_case("data") {
            crate::image::decode_data_url(reference.trim())
        } else {
            return None;
        };
        let fits = |(mime_type, _): &(String, _)| !module || is_javascript_type(mime_type);
        Some(held.filter(fits).map(|(_, body)| body))
    }

    // whether nothing else is of the same origin, as for a worker from a data URL
    pub(super) fn has_opaque_origin(&self) -> bool {
        self.worker_sender.is_some() && self.location.borrow().origin() == "null"
    }

    // whether a worker's global has this as an event handler
    pub(super) fn is_worker_handler(&self, name: &str) -> bool {
        self.worker_sender.is_some()
            && (is_common_handler(name)
                || match &self.service_worker.scope {
                    Some(_) => super::service_worker_scope::is_handler(name),
                    None if self.sharers.is_some() => name == "onconnect",
                    None => matches!(name, "onmessage" | "onmessageerror"),
                })
    }

    // whether a worker's global goes without something that a page or another worker has
    pub(super) fn is_missing_in_worker(&self, name: &str) -> bool {
        is_window_member(name)
            || self.extension_scripts.is_some() && hidden_in_extension(name)
            || self.sharers.is_some() && is_dedicated_member(name)
    }

    pub(super) fn enter_worker_globals(&mut self, name: String) {
        let interfaces = self.create_worker_scope();
        let fonts = self.font_set();
        (self.intrinsics.xhr.request.borrow_mut()).remove("responseXML");
        let mut global = self.global.borrow_mut();
        let global = &mut *global;
        let values = &mut global.values;
        values.retain(|name, _| {
            !self.is_missing_in_worker(name)
                && !name.starts_with("HTML")
                && !name.starts_with("SVG")
        });
        for name in WINDOW_INTERFACES.split_ascii_whitespace() {
            values.remove(name);
        }
        for (name, constructor) in interfaces {
            values.insert(name.to_string(), constructor);
            global.hidden.insert(name.to_string());
        }
        values.insert("fonts".to_string(), fonts);
        for name in ["self", "globalThis"] {
            values.insert(name.to_string(), Value::Window);
        }
        if self.extension_scripts.is_some() {
            values.retain(|name, _| self.exposes_global(name) && !hidden_in_extension(name));
        } else {
            values.insert("name".to_string(), Value::String(name.into()));
            let close = Value::builtin(Builtin::WorkerGlobalClose);
            values.insert("close".to_string(), close);
            if self.sharers.is_none() {
                let post = Value::builtin(Builtin::WorkerGlobalPostMessage);
                values.insert("postMessage".to_string(), post);
            }
        }
        values.insert(
            "importScripts".to_string(),
            Value::builtin(Builtin::WorkerGlobalImportScripts),
        );
    }

    // the interfaces of the worker's own global objects, which no page needs
    fn create_worker_scope(&mut self) -> Vec<(&'static str, Value)> {
        let build = self.builder();
        let mut constructors = Vec::new();
        let mut interface = |name: &'static str, parent: ObjectHandle, native: Native| {
            let prototype = new_object(JsObject::with_prototype(
                Some(parent),
                ObjectClass::Ordinary,
            ));
            build.value(
                &prototype,
                symbol_key!(toStringTag),
                Value::String(name.into()),
            );
            let constructor = build.constructor(native, name, 0, &prototype);
            constructors.push((name, Value::Object(constructor)));
            prototype
        };
        let object = self.intrinsics.object_prototype.clone();
        let event_target = self.intrinsics.dom.prototype("EventTarget");
        let base = interface(
            "WorkerGlobalScope",
            event_target,
            Native::IllegalConstructor,
        );
        let scope = if self.extension_scripts.is_some() || self.service_worker.scope.is_some() {
            "ServiceWorkerGlobalScope"
        } else if self.sharers.is_some() {
            "SharedWorkerGlobalScope"
        } else {
            "DedicatedWorkerGlobalScope"
        };
        let global = interface(scope, base, Native::IllegalConstructor);
        let navigator = interface(
            "WorkerNavigator",
            object.clone(),
            Native::IllegalConstructor,
        );
        let location = interface("WorkerLocation", object.clone(), Native::IllegalConstructor);
        let sync_reader = interface("FileReaderSync", object, Native::SyncReaderConstructor);
        for &name in NAVIGATOR_MEMBERS {
            if !self.exposes_navigator_member(name)
                || self.extension_scripts.is_some() && name == "storage"
            {
                continue;
            }
            build.getter(&navigator, name, Native::NavigatorGetter(name), None);
        }
        super::filereader::define_sync_reads(&build, &sync_reader);
        self.worker_scope = Some(WorkerScope {
            global,
            navigator,
            location,
            sync_reader,
        });
        constructors
    }

    // how long the worker may sleep, none when only a command can bring it work
    pub(super) fn worker_wait(&self) -> Option<Duration> {
        let polled = (!self.async_waits.is_empty()).then_some(ASYNC_WAIT_POLL);
        // what has loaded is listed by the next tick, and observers may wait for that
        let unlisted = (self.resources.as_ref()).is_some_and(|it| !it.loads().is_empty());
        [
            self.next_task_delay(),
            self.media_wake(FRAME_INTERVAL),
            polled,
            unlisted.then_some(0),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(Duration::from_millis)
    }

    fn run_worker_loop(
        &mut self,
        commands: &Receiver<WorkerCommand>,
        stop: &AtomicBool,
        mut last: Instant,
    ) {
        // work was done since the clock last moved, so what it left due is looked at first
        let mut worked = true;
        while !stop.load(Ordering::Acquire) && !self.worker_closing {
            let wait = match worked {
                true => Some(Duration::ZERO),
                false => self
                    .worker_wait()
                    .map(|wait| wait.saturating_sub(last.elapsed())),
            };
            let command = match wait {
                Some(wait) => commands.recv_timeout(wait),
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let heard = match command {
                Ok(WorkerCommand::Terminate) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(WorkerCommand::Message(message)) => Some(self.receive_parent_message(message)),
                Ok(WorkerCommand::Connect(port)) => Some(self.receive_document(port)),
                Ok(WorkerCommand::Wake) | Err(RecvTimeoutError::Timeout) => None,
            };
            worked = heard.is_some();
            if let Some(outcome) = heard {
                if let Err(error) = outcome {
                    self.report_exception(error);
                }
                // a run of short messages shares one tick
                if last.elapsed() < Duration::from_millis(1) {
                    continue;
                }
            }
            let elapsed = last.elapsed().as_millis() as u64;
            last += Duration::from_millis(elapsed);
            if let Err(error) = self.advance_tick(elapsed).and_then(|_| self.pump()) {
                self.report_exception(error);
            }
            // the page may be idle and so not write what its worker cached
            if let Err(error) = self.caches.persist() {
                self.report(format!("the caches could not be written: {error}"));
            }
            let written = self.storage_handles.0.borrow().databases.persist();
            if let Err(error) = written {
                self.report(format!("the databases could not be written: {error}"));
            }
        }
    }

    fn receive_parent_message(&mut self, message: Message) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        self.receive_message(ListenerTarget::Window, message, None, None)?;
        self.drain_microtasks()
    }

    fn receive_document(&mut self, port: PortEnd) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let port = Value::Object(self.adopt_port(port));
        let fields = HostEventFields {
            value: Some(Value::Null),
            ports: vec![port.clone()],
            source: Some(port),
            ..HostEventFields::default()
        };
        self.fire(ListenerTarget::Window, "connect", fields)?;
        self.drain_microtasks()
    }

    pub(super) fn answer_worker_calls(&mut self) {
        let (Some(calls), Some(creator), Some(inner)) = (
            &self.worker_calls,
            &self.resource_provider,
            &self.worker_provider,
        ) else {
            return;
        };
        while let Ok(call) = calls.receiver.try_recv() {
            call(&**creator, &**inner);
        }
    }

    pub(super) fn pump_workers(&mut self) -> Result<usize, ScriptError> {
        self.answer_worker_calls();
        let mut processed = 0;
        let mut ids: Vec<u32> = self.workers.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let mut received = 0;
            // a listener may terminate the worker, and nothing it had sent arrives after that
            while let Some(worker) = self.workers.get(&id) {
                if received == MAX_TASKS_PER_ADVANCE {
                    if let Some(wake) = self.socket_waker() {
                        wake();
                    }
                    break;
                }
                let event = match worker.events.try_recv() {
                    Ok(event) => event,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.forget_worker(id);
                        break;
                    }
                };
                received += 1;
                self.fire_worker_event(id, event)?;
            }
            processed += received;
        }
        self.answer_worker_calls();
        Ok(processed)
    }

    fn fire_worker_event(&mut self, id: u32, event: WorkerEvent) -> Result<(), ScriptError> {
        let target = ListenerTarget::Object(id);
        match event {
            WorkerEvent::Message(message) => {
                self.receive_message(target, message, None, None)?;
            }
            WorkerEvent::Error { message, place } => {
                let shared = (self.workers.get(&id)).is_some_and(|it| it.membership.is_some());
                let fields = HostEventFields {
                    message: Some(message.clone()),
                    error: Some(Value::Null),
                    place: Some(place.clone()),
                    ..HostEventFields::default()
                };
                // chromium tells a shared worker's syntax errors at run time as it does one of
                // the script itself
                let prevented = match shared && message.contains("SyntaxError") {
                    true => self.fire_plain_error(target)?,
                    false => self.fire(target, "error", fields)?.default_prevented,
                };
                // no window hears of what goes wrong in a shared worker
                if prevented
                    || !shared
                        && self.report_error_event(message.clone(), Value::Null, place.clone())
                {
                    return Ok(());
                }
                self.push_console_entry("error", message.clone());
                self.push_log(message.clone());
                if let Some(parent) = &self.worker_sender {
                    parent.send(WorkerEvent::Error { message, place });
                }
            }
            WorkerEvent::Unavailable(reason) => {
                self.push_console_entry("error", reason.clone());
                self.push_log(reason);
                self.fire_plain_error(target)?;
            }
        }
        self.drain_microtasks()
    }

    // whether it was called off
    fn fire_plain_error(&mut self, target: ListenerTarget) -> Result<bool, ScriptError> {
        let event = self.new_event("Event", "error".to_string(), false, true, false, true);
        self.dispatch(&event, target)?;
        Ok(event.canceled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // runs a page with workers in real time until it logged as many lines as asked for
    #[test]
    fn large_extension_pages_leave_timer_callbacks_on_the_regular_budget() {
        let doc = crate::dom::Document::parse("<p>Options</p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(doc)));
        runtime.enter_extension_page();
        let source = format!(
            "{}setTimeout(() => console.log('ready'), 0);",
            " ".repeat(1 << 20)
        );
        let initial = runtime.steps;
        runtime.execute(&source).unwrap();
        assert_eq!(
            runtime.step_limit,
            Some(initial + extension_startup_steps(source.len()))
        );
        let before = runtime.steps;
        assert_eq!(runtime.advance_time(1).unwrap(), 1);
        assert_eq!(runtime.logs(), ["ready"]);
        assert_eq!(runtime.step_limit, Some(before + EXTENSION_STEPS));
    }

    #[test]
    fn large_extension_entries_get_extra_work_only_during_startup() {
        assert_eq!(extension_startup_steps(64), EXTENSION_STEPS);
        assert_eq!(extension_startup_steps(usize::MAX), 5 * EXTENSION_STEPS);

        struct NoCommands;
        impl CommandRouter for NoCommands {
            fn invoke(&self, call: crate::CommandCall, _: crate::CommandReply) {
                panic!("unexpected command {}", call.command);
            }
        }
        let manifest = serde_json::json!({
            "manifest_version":3,"name":"Schedule","version":"1",
            "background":{"service_worker":"worker.js"}
        });
        let source = " ".repeat(1 << 20);
        let budget = extension_startup_steps(source.len());
        assert!(budget > EXTENSION_STEPS);
        let mut worker = ExtensionWorker::new(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &manifest,
            "worker.js",
            false,
            BTreeMap::from([("worker.js".to_string(), source)]),
            Rc::new(NoCommands),
        )
        .unwrap();
        assert!(worker.runtime.step_limit.unwrap() >= budget);
        let before = worker.runtime.steps;
        worker.dispatch("startup", "null").unwrap();
        assert_eq!(worker.runtime.step_limit, Some(before + EXTENSION_STEPS));
        let before = worker.runtime.steps;
        worker.pump().unwrap();
        assert_eq!(worker.runtime.step_limit, Some(before + EXTENSION_STEPS));
    }

    fn run(page: &str, workers: &[(&str, &str)], lines: usize) -> (ScriptRuntime, Vec<String>) {
        let mut resources = ResourceBundle::default();
        for (path, source) in workers {
            resources
                .insert(path, "text/javascript", source.as_bytes().to_vec())
                .expect("worker script");
        }
        let base = AppUrl::parse("https://app.ceri.invalid/").expect("base");
        let document = Document::parse("<p></p>").expect("document");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::with_resources(document, resources, base);
        runtime.follow_real_time();
        runtime.execute(page).expect("page script");
        step(&mut runtime, |runtime| runtime.logs().len() >= lines);
        let logs = runtime.logs().to_vec();
        (runtime, logs)
    }

    #[test]
    fn workers_use_the_callers_portable_clock_and_language() {
        struct Zone;
        impl dates::TimeZone for Zone {
            fn offset_minutes(&self, t: f64) -> i32 {
                if t < 1_777_000_000_000.0 { 120 } else { 180 }
            }
            fn worker_copy(&self) -> Option<Box<dyn dates::TimeZone + Send>> {
                Some(Box::new(Self))
            }
        }
        for local in [true, false] {
            let mut resources = ResourceBundle::default();
            resources.insert("/clock.js","text/javascript",b"postMessage([new Date(1768998852000).getTimezoneOffset(),new Date(1784637252000).getTimezoneOffset(),navigator.language].join(','))".to_vec()).unwrap();
            let document = Rc::new(RefCell::new(Document::parse("<p></p>").unwrap()));
            let mut runtime = ScriptRuntime::with_resources(
                document,
                resources,
                AppUrl::parse("https://app.ceri.invalid/").unwrap(),
            );
            runtime.set_locale("en-GB".to_string());
            if local {
                runtime.set_time_zone(Rc::new(Zone));
            }
            runtime.follow_real_time();
            runtime.execute("const clock = new Worker('/clock.js'); clock.onmessage = e => console.log(e.data)").unwrap();
            step(&mut runtime, |rt| !rt.logs().is_empty());
            assert_eq!(
                runtime.logs(),
                [if local {
                    "-120,-180,en-GB"
                } else {
                    "0,0,en-GB"
                }]
            );
        }
    }

    #[test]
    fn a_worker_shares_the_caches_of_its_page() {
        let (_, logs) = run(
            r#"
            caches.open("a").then(cache => cache.put("/p", new Response("page"))).then(() => {
                const worker = new Worker("/w.js");
                worker.onmessage = async (event) =>
                    console.log(event.data, await (await caches.match("/w")).text());
            });
            "#,
            &[(
                "/w.js",
                r#"
                (async () => {
                    const cache = await caches.open("a");
                    await cache.put("/w", new Response("worker"));
                    postMessage(await (await cache.match("/p")).text());
                })();
                "#,
            )],
            1,
        );
        assert_eq!(logs, ["page worker"]);
    }

    fn step(runtime: &mut ScriptRuntime, done: impl Fn(&ScriptRuntime) -> bool) {
        let start = Instant::now();
        while !done(runtime) && start.elapsed() < Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(1));
            runtime.advance_tick(1).expect("tick");
            runtime.pump().expect("pump");
        }
    }

    const LISTEN: &str = r#"
        const worker = new Worker("/w.js", { name: "bob" });
        worker.onmessage = (event) => console.log(event.data);
        worker.onerror = (event) => {
            event.preventDefault();
            console.log([event, event.message, event.filename, event.lineno, event.colno, event.error].join("|"));
        };
    "#;

    #[test]
    fn a_worker_draws_and_resizes_the_pages_canvas() {
        let page = r##"
            document.body.innerHTML = '<canvas id="c" width="20" height="10"></canvas><canvas id="g" width="4" height="4"></canvas>';
            const worker = new Worker("/w.js");
            const c = document.getElementById("c").transferControlToOffscreen();
            const g = document.getElementById("g").transferControlToOffscreen();
            worker.onmessage = (event) => console.log(event.data);
            worker.postMessage({ c, g }, [c, g]);
        "##;
        let source = r##"
            onmessage = ({ data, ports }) => {
                const pen = data.c.getContext("2d");
                const gl = data.g.getContext("webgl");
                gl.clearColor(0, 1, 0, 1);
                gl.clear(gl.COLOR_BUFFER_BIT);
                let frames = 0;
                const draw = (now) => {
                    frames += 1;
                    if (frames === 3) data.c.width = 16;
                    pen.fillStyle = `rgb(${frames}, 0, 0)`;
                    pen.fillRect(0, 0, 20, 10);
                    if (frames < 5) requestAnimationFrame(draw);
                    else postMessage([ports.length, typeof now].join());
                };
                requestAnimationFrame(draw);
            };
        "##;
        let (mut runtime, logs) = run(page, &[("/w.js", source)], 1);
        assert_eq!(logs, ["0,number"]);
        let shown = |runtime: &ScriptRuntime| {
            let mut pictures: Vec<_> = runtime
                .canvas_layers()
                .iter()
                .map(|layer| {
                    let first = layer.image.pixels[0];
                    (layer.image.width, first.red, first.green)
                })
                .collect();
            pictures.sort_unstable();
            pictures
        };
        let last = [(4, 0, 255), (16, 5, 0)];
        step(&mut runtime, |runtime| shown(runtime) == last);
        assert_eq!(shown(&runtime), last);
        runtime
            .execute(
                r#"worker.terminate(); const shownCanvas = document.getElementById("c"); console.log(shownCanvas.width, shownCanvas.height);"#,
            )
            .expect("terminate");
        runtime.pump().expect("pump");
        assert_eq!(shown(&runtime), last);
        assert_eq!(runtime.logs()[1], "16 10");
    }

    #[test]
    fn a_worker_has_its_own_global_scope() {
        let source = r#"
            const tag = (value) => Object.prototype.toString.call(value);
            const probe = (read) => { try { return String(read()); } catch (error) { return error.name; } };
            postMessage([
                tag(self), tag(navigator), tag(location),
                self instanceof DedicatedWorkerGlobalScope && self instanceof WorkerGlobalScope && self instanceof EventTarget,
                navigator.constructor.name, location.constructor.name,
                Object.getPrototypeOf(DedicatedWorkerGlobalScope) === WorkerGlobalScope,
            ].join("|"));
            postMessage([
                typeof document, typeof window, typeof HTMLElement, typeof SVGElement, typeof Node, typeof AudioContext,
                typeof localStorage, typeof innerWidth, typeof getComputedStyle, typeof alert,
                "document" in self, probe(() => document),
                ["clipboard", "mediaDevices", "cookieEnabled", "sendBeacon", "missing"].filter((name) => name in navigator),
                typeof navigator.userAgent, typeof navigator.storage, typeof location.assign,
                typeof fetch, typeof OffscreenCanvas, typeof fonts.add, fonts.status,
            ].join());
            const reader = new FileReaderSync();
            const blob = new Blob(["h\u00e9"], { type: "text/x" });
            postMessage([
                reader.readAsText(blob), reader.readAsText(blob, "latin1"), reader.readAsDataURL(blob),
                reader.readAsBinaryString(blob), reader.readAsArrayBuffer(blob).byteLength,
                probe(() => reader.readAsText(1)), probe(() => FileReaderSync()), probe(() => new WorkerNavigator()),
                probe(() => FileReaderSync.prototype.readAsText.call({}, blob)),
            ].join("|"));
            const before = location.href;
            location.href = "/elsewhere";
            location = "/elsewhere";
            self.window = self;
            postMessage([location.href === before, window === self, typeof window.document,
                probe(() => { "use strict"; location = 1; }), probe(() => { "use strict"; self = 1; }),
            ].join());
        "#;
        let page = format!(
            "{LISTEN}
            console.log(typeof DedicatedWorkerGlobalScope, typeof FileReaderSync, navigator.constructor.name, 'missing' in navigator, navigator.toString());"
        );
        let (_, logs) = run(&page, &[("/w.js", source)], 5);
        assert_eq!(
            logs,
            [
                "undefined undefined Navigator false [object Navigator]",
                "[object DedicatedWorkerGlobalScope]|[object WorkerNavigator]|[object WorkerLocation]|true|WorkerNavigator|WorkerLocation|true",
                "undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,false,ReferenceError,,string,object,undefined,function,function,function,loaded",
                "h\u{e9}|h\u{c3}\u{a9}|data:text/x;base64,aMOp|h\u{c3}\u{a9}|3|TypeError|TypeError|TypeError|TypeError",
                "true,true,undefined,TypeError,TypeError",
            ]
        );
    }

    #[test]
    fn a_worker_runs_its_own_tasks() {
        let source = r#"
            (async () => {
                await new Promise((done) => setTimeout(done, 5));
                postMessage("timeout");
                let ticks = 0;
                await new Promise((done) => {
                    const id = setInterval(() => { if (++ticks === 3) { clearInterval(id); done(); } }, 1);
                });
                postMessage("interval " + ticks);
                const channel = new MessageChannel();
                const heard = new Promise((done) => { channel.port2.onmessage = (e) => done(e.data); });
                channel.port1.postMessage("port");
                postMessage(await heard);
                const xhr = new XMLHttpRequest();
                xhr.open("GET", "/inner.js");
                await new Promise((done) => { xhr.onload = done; xhr.send(); });
                postMessage("xhr " + xhr.status);
                const open = indexedDB.open("d");
                open.onupgradeneeded = () => open.result.createObjectStore("s").put(5, 1);
                await new Promise((done) => { open.onsuccess = done; });
                const get = open.result.transaction("s").objectStore("s").get(1);
                await new Promise((done) => { get.onsuccess = done; });
                postMessage("stored " + get.result);
                const inner = new Worker("/inner.js");
                inner.onmessage = (event) => { postMessage("inner " + event.data); };
                inner.postMessage(4);
            })();
        "#;
        let inner = "onmessage = (event) => postMessage(event.data * 2);";
        let (_, logs) = run(LISTEN, &[("/w.js", source), ("/inner.js", inner)], 6);
        assert_eq!(
            logs,
            [
                "timeout",
                "interval 3",
                "port",
                "xhr 200",
                "stored 5",
                "inner 8"
            ]
        );
    }

    #[test]
    fn an_uncaught_error_names_its_place_and_leaves_the_worker_running() {
        let source = "onmessage = (event) => postMessage(name + ' ' + event.data);\n  missing;";
        let page = format!("{LISTEN} worker.postMessage('alive');");
        let (_, logs) = run(&page, &[("/w.js", source)], 2);
        assert_eq!(
            logs,
            [
                "[object ErrorEvent]|Uncaught ReferenceError: missing is not defined|https://app.ceri.invalid/w.js|2|3|",
                "bob alive"
            ]
        );
        let source = "if (name)\n    throw 5;";
        let (_, logs) = run(LISTEN, &[("/w.js", source)], 1);
        assert_eq!(
            logs,
            ["[object ErrorEvent]|Uncaught 5|https://app.ceri.invalid/w.js|2|5|"]
        );
        // one that does not parse never runs, and only the console hears why
        let (_, logs) = run(LISTEN, &[("/w.js", "postMessage(1);\nlet 5;")], 2);
        assert!(logs[0].contains("Uncaught SyntaxError: "), "{logs:?}");
        assert!(logs[0].contains("/w.js:2:5"), "{logs:?}");
        assert_eq!(logs[1], "[object Event]|||||");
    }

    #[test]
    fn an_imported_script_throws_at_the_one_that_asked_for_it() {
        let source = r#"
            const seen = [];
            const attempt = (...urls) => {
                try { importScripts(...urls); seen.push("ran"); }
                catch (e) { seen.push(e === self.thrown ? "its own" : [Object.prototype.toString.call(e), e.name, e.message].join(" ")); }
            };
            const broken = { toString() { throw new RangeError("no address"); } };
            Promise.resolve().then(() => seen.push("microtask"));
            attempt("/missing.js");
            attempt("/fine.js", "http://[");
            attempt("/fine.js", broken);
            attempt("/fine.js", "/throws.js", "/fine.js");
            setTimeout(() => {
                seen.push(fine);
                seen.forEach((line) => postMessage(line));
                importScripts("/broken.js");
            });
        "#;
        let scripts = [
            ("/w.js", source),
            ("/fine.js", "var fine = (self.fine ?? 0) + 1;"),
            ("/throws.js", "throw self.thrown = {};"),
            ("/broken.js", "fine;\nlet 5;"),
        ];
        let (_, logs) = run(LISTEN, &scripts, 7);
        assert_eq!(
            logs,
            [
                "[object DOMException] NetworkError Failed to execute 'importScripts' on 'WorkerGlobalScope': The script at 'https://app.ceri.invalid/missing.js' failed to load.",
                "[object DOMException] SyntaxError Failed to execute 'importScripts' on 'WorkerGlobalScope': The URL 'http://[' is invalid.",
                "[object Error] RangeError no address",
                "its own",
                "microtask",
                "1",
                "[object ErrorEvent]|Uncaught SyntaxError: Failed to execute 'importScripts' on 'WorkerGlobalScope': expected ; but found 5|https://app.ceri.invalid/broken.js|2|5|",
            ]
        );
    }

    #[test]
    fn on_the_web_a_worker_goes_by_the_blob_or_data_address_it_came_from() {
        let document = Rc::new(RefCell::new(Document::parse("<p></p>").unwrap()));
        let url = AppUrl::parse_web("https://site.test/page.html").unwrap();
        let mut runtime = ScriptRuntime::with_resources(document, ResourceBundle::default(), url);
        runtime.set_web_policy(PagePolicy::default(), true);
        runtime.follow_real_time();
        runtime
            .execute(
                r#"
                const source = `
                    const attempt = (run) => { try { return String(run()); } catch (e) { return e.name; } };
                    postMessage([location.protocol, location.host, location.origin, origin, isSecureContext,
                        attempt(() => new Request("x.js").url), attempt(() => importScripts("x.js")),
                        attempt(() => new Worker("x.js")), attempt(() => indexedDB.open("x")),
                        URL.createObjectURL(new Blob([])).slice(0, 10), location.href].join("|"));
                    if (origin === "null") {
                        const inner = ["postMessage([location.protocol, origin, isSecureContext].join('|'))"];
                        const worker = new Worker(URL.createObjectURL(new Blob(inner)));
                        worker.onmessage = ({ data }) => postMessage(data + "|" + location.href);
                    }`;
                const start = (address, next) => {
                    const worker = new Worker(address);
                    worker.onmessage = ({ data }) => {
                        console.log(data.endsWith(address), data.slice(0, data.lastIndexOf("|")));
                        next?.();
                    };
                };
                const blob = URL.createObjectURL(new Blob([source]));
                start(blob, () => start("data:text/javascript;base64," + btoa(source)));
                for (const address of ["blob:null/x", "blob:https://other.test/x", "https://other.test/w.js", "about:blank"])
                    try { new Worker(address); } catch (e) { console.log(e.name + " " + e.message); }
                "#,
            )
            .unwrap();
        step(&mut runtime, |runtime| runtime.logs().len() >= 7);
        let outside = |address: &str| {
            format!(
                "SecurityError Failed to construct 'Worker': Script at '{address}' cannot be accessed from origin 'https://site.test'."
            )
        };
        assert_eq!(
            runtime.logs(),
            [
                outside("blob:null/x"),
                outside("blob:https://other.test/x"),
                outside("https://other.test/w.js"),
                outside("about:blank"),
                "true blob:||https://site.test|https://site.test|true|TypeError|SyntaxError|SyntaxError|[object IDBOpenDBRequest]|blob:https".into(),
                "true data:||null|null|true|TypeError|SyntaxError|SyntaxError|SecurityError|blob:null/".into(),
                "true blob:|null|false".into(),
            ]
        );
    }

    #[test]
    fn an_error_nobody_handled_reaches_the_window() {
        let page = r#"
            addEventListener("error", (event) => {
                event.preventDefault();
                console.log(event.message, event.lineno);
            });
            new Worker("/w.js");
        "#;
        let (_, logs) = run(page, &[("/w.js", "\nthrow new TypeError('boom');")], 1);
        assert_eq!(logs, ["Uncaught TypeError: boom 2"]);
    }

    #[test]
    fn close_lets_the_running_task_finish_and_starts_no_other() {
        let source = r#"
            setTimeout(() => postMessage("timer"), 0);
            close();
            Promise.resolve().then(() => postMessage("microtask"));
            postMessage("after");
        "#;
        let (mut runtime, _) = run(LISTEN, &[("/w.js", source)], 2);
        step(&mut runtime, |runtime| runtime.workers.is_empty());
        assert_eq!(runtime.logs(), ["after", "microtask"]);
        assert!(runtime.held_targets.is_empty());
    }

    #[test]
    fn terminate_ends_a_loop_and_drops_what_was_sent() {
        let source = "for (let i = 0; i < 1000; i++) postMessage(i); for (;;) {}";
        let page = r#"
            const worker = new Worker("/w.js");
            let heard = 0;
            worker.onmessage = () => {
                if (++heard === 700) { worker.terminate(); console.log("ended"); }
                if (heard > 700) console.log("late");
            };
        "#;
        let (mut runtime, _) = run(page, &[("/w.js", source)], 1);
        let stopped = runtime.workers.is_empty();
        runtime.pump().expect("pump");
        assert!(stopped);
        assert_eq!(runtime.logs(), ["ended"]);
    }

    #[test]
    fn a_stopped_thread_leaves_an_endless_loop() {
        let stop = Arc::new(AtomicBool::new(false));
        let raised = stop.clone();
        let (sender, ended) = channel();
        thread::spawn(move || {
            crate::shared_bytes::allow_blocking(raised);
            let document = Document::parse("<p></p>").expect("document");
            let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
            let _ = sender.send(runtime.execute("for (;;) {}").is_err());
        });
        thread::sleep(Duration::from_millis(20));
        assert!(ended.try_recv().is_err());
        stop.store(true, Ordering::Release);
        assert_eq!(ended.recv_timeout(Duration::from_secs(20)), Ok(true));
    }

    #[test]
    fn a_channel_joins_a_page_and_its_workers() {
        let page = r#"
            const first = new Worker("/a.js"), second = new Worker("/b.js");
            const own = new MessageChannel(), between = new MessageChannel();
            own.port1.postMessage("early");
            own.port1.onmessage = (event) => {
                console.log("page", event.data);
                if (event.data === "echo early") own.port1.postMessage("later");
                if (event.data === "echo later") between.go();
            };
            between.go = () => {
                second.onmessage = (event) => console.log("second", event.data);
                second.postMessage({ port: between.port2 }, [between.port2]);
                first.postMessage({ peer: between.port1 }, { transfer: [between.port1] });
            };
            first.postMessage({ port: own.port2 }, [own.port2]);
        "#;
        let first = r#"
            onmessage = ({ data, ports }) => {
                if (data.port) {
                    data.port.onmessage = (event) => ports[0].postMessage("echo " + event.data);
                } else {
                    data.peer.postMessage("hello from the first");
                }
            };
        "#;
        let second = r#"
            onmessage = ({ data }) => {
                data.port.onmessage = (event) => postMessage("heard " + event.data);
            };
        "#;
        let (_, logs) = run(page, &[("/a.js", first), ("/b.js", second)], 3);
        assert_eq!(
            logs,
            [
                "page echo early",
                "page echo later",
                "second heard hello from the first"
            ]
        );
    }

    #[test]
    fn a_port_a_worker_made_ends_with_the_worker() {
        let page = r#"
            const worker = new Worker("/w.js");
            worker.onmessage = ({ ports: [port] }) => {
                port.onmessage = (event) => {
                    console.log(event.data);
                    worker.terminate();
                };
                port.postMessage("ping");
            };
        "#;
        let worker = r#"
            const { port1, port2 } = new MessageChannel();
            port1.onmessage = (event) => port1.postMessage("got " + event.data);
            postMessage(null, [port2]);
        "#;
        let (mut runtime, logs) = run(page, &[("/w.js", worker)], 1);
        assert_eq!(logs, ["got ping"]);
        // the page's end was held for the worker's sake
        step(&mut runtime, |runtime| runtime.held_targets.is_empty());
        assert!(runtime.held_targets.is_empty());
    }

    #[test]
    fn a_worker_is_an_event_target_with_browser_errors() {
        let page = r#"
            const worker = new Worker("/w.js");
            console.log(String(worker), worker instanceof EventTarget, Object.keys(worker).length, worker.name);
            const fails = (run) => { try { run(); console.log("ran"); } catch (e) { console.log(e.name + " " + e.message); } };
            fails(() => new Worker());
            fails(() => Worker("/w.js"));
            fails(() => new Worker("http://["));
            fails(() => new Worker("/w.js", { credentials: "x" }));
            fails(() => worker.postMessage());
            fails(() => worker.postMessage.call({}, 1));
        "#;
        let (_, logs) = run(page, &[("/w.js", "")], 7);
        assert_eq!(
            logs,
            [
                "[object Worker] true 0 undefined",
                "TypeError Failed to construct 'Worker': 1 argument required, but only 0 present.",
                "TypeError Failed to construct 'Worker': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
                "SyntaxError Failed to construct 'Worker': 'http://[' is not a valid URL.",
                "TypeError Failed to construct 'Worker': Failed to read the 'credentials' property from 'WorkerOptions': The provided value 'x' is not a valid enum value of type RequestCredentials.",
                "TypeError Failed to execute 'postMessage' on 'Worker': 1 argument required, but only 0 present.",
                "TypeError Illegal invocation",
            ]
        );
    }

    #[test]
    fn a_worker_and_its_page_read_each_others_blob_addresses() {
        let page = r#"
            const held = (source) => URL.createObjectURL(new Blob([source]));
            const inner = held("postMessage('nested')");
            const part = held("self.part = 'imported'");
            const source = `
                const attempt = (url) => { try { importScripts({ toString: () => url }); return self.part; } catch (e) { return e.name; } };
                const seen = [attempt("${part}"), attempt("data:text/javascript,self.part='data'"), attempt("blob:null/none")];
                new Worker("${inner}").onmessage = ({ data }) =>
                    postMessage([...seen, data, URL.createObjectURL(new Blob(["made"]))]);
            `;
            const worker = new Worker(held(source));
            worker.onmessage = async ({ data }) => {
                const made = data.pop();
                console.log(data.join(), await (await fetch(made)).text());
                worker.terminate();
            };
        "#;
        let (runtime, logs) = run(page, &[], 1);
        assert_eq!(logs, ["imported,data,NetworkError,nested made"]);
        // the worker's own address goes when its thread does, the page's three stay
        let start = Instant::now();
        while runtime.object_urls.len() > 3 && start.elapsed() < Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(runtime.object_urls.len(), 3);
    }
}
