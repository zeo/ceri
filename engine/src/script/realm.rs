// the intrinsic objects every script sees (Object, Function, Symbol, the Error family,
// Boolean, Number, String, Array and the iterator and generator prototypes) and the native
// functions behind their methods

use super::ast::{EvalContext, FunctionKind};
use super::compiler::{BindingKind, CallerScope, Code, Compiler, EvalCode, ScopeRole};
use super::object::{
    ATTR_CONFIGURABLE, ArrayIteration, ArrayIterationKind, JsObject, ObjectClass, ObjectHandle,
    ObjectTemplate, Property, SYMBOL_PREFIX, Shape, Slot, array_index, is_private_key,
    is_symbol_key, new_object,
};
use super::operations::{
    is_callable, is_primitive, number_to_string, same_value, symbol_description,
};
use super::vm::{AsyncResumeHandle, ResumeMode, Scope, ScopeRef};
use super::*;

#[derive(Clone)]
pub(super) enum Native {
    ObjectConstructor,
    ObjectCreate,
    // the element, and whether the user had just acted when the page asked
    LockPointer(NodeId, bool),
    UnlockPointer,
    ObjectDefineProperty,
    ObjectDefineProperties,
    ObjectGetPrototypeOf,
    ObjectSetPrototypeOf,
    ObjectGetOwnPropertyNames,
    ObjectGetOwnPropertySymbols,
    ObjectGetOwnPropertyDescriptor,
    ObjectGetOwnPropertyDescriptors,
    ObjectKeys,
    ObjectValues,
    ObjectEntries,
    ObjectAssign,
    ObjectFromEntries,
    ObjectIs,
    ObjectFreeze,
    ObjectIsFrozen,
    ObjectSeal,
    ObjectIsSealed,
    ObjectPreventExtensions,
    ObjectIsExtensible,
    ObjectHasOwn,
    ObjectHasOwnProperty,
    ObjectIsPrototypeOf,
    ObjectPropertyIsEnumerable,
    ObjectToString,
    ObjectToLocaleString,
    ObjectValueOf,
    ObjectProtoGetter,
    ObjectProtoSetter,
    // the legacy accessor helpers, from the annex that adds them to the prototype
    ObjectDefineGetter,
    ObjectDefineSetter,
    ObjectLookupGetter,
    ObjectLookupSetter,
    FunctionConstructor,
    AsyncFunctionConstructor,
    GeneratorFunctionConstructor,
    AsyncGeneratorFunctionConstructor,
    FunctionPrototype,
    FunctionCall,
    FunctionApply,
    FunctionBind,
    FunctionToString,
    FunctionHasInstance,
    ThrowTypeError,
    SymbolConstructor,
    SymbolFor,
    SymbolKeyFor,
    SymbolToString,
    SymbolValueOf,
    SymbolToPrimitive,
    SymbolDescription,
    ErrorConstructor(&'static str),
    ErrorToString,
    ErrorCaptureStackTrace,
    CapturedStackGet,
    CapturedStackSet,
    ErrorIsError,
    ErrorStackGet,
    ErrorStackSet,
    RegExpEscape,
    BooleanConstructor,
    BooleanToString,
    BooleanValueOf,
    NumberConstructor,
    NumberToString,
    NumberValueOf,
    NumberIsInteger,
    NumberIsSafeInteger,
    NumberIsNaN,
    NumberIsFinite,
    StringConstructor,
    StringToString,
    StringFromCharCode,
    ArrayConstructor,
    ArrayIsArray,
    ArrayFrom,
    ArrayOf,
    ArrayValues,
    ArrayIteratorNext,
    ArrayKeys,
    ArrayEntries,
    IteratorSelf,
    GeneratorNext,
    GeneratorReturn,
    GeneratorThrow,
    AsyncGeneratorNext,
    AsyncGeneratorReturn,
    AsyncGeneratorThrow,
    AsyncResume(AsyncResumeHandle, bool),
    IterResultWrap(bool),
    Array(super::arrays::ArrayMethod),
    String(super::strings::StringMethod),
    Math(super::numbers::MathFunction),
    NumberFormat(super::numbers::NumberFormat),
    RegExp(super::regexp::RegExpMethod),
    Console(super::console::ConsoleMethod),
    Promise(Rc<super::promises::PromiseFunction>),
    ParseInt,
    ParseFloat,
    Eval,
    // true for the component forms
    EncodeUri(bool),
    CssEscape,
    CssSupports,
    CssRegisterProperty,
    DecodeUri(bool),
    // annex B escape, or unescape for false
    Escape(bool),
    GlobalIsNaN,
    GlobalIsFinite,
    StringRaw,
    StringFromCodePoint,
    JsonParse,
    JsonRawJson,
    JsonIsRawJson,
    JsonStringify,
    Reflect(super::reflect::ReflectMethod),
    ProxyRevoke(Rc<super::reflect::ProxyData>),
    Collection(super::collections::CollectionMethod),
    Date(super::dates::DateMethod),
    Typed(super::typed::TypedMethod),
    // ascending numeric order, the default sort of typed arrays
    NumericCompare,
    Codec(super::encoding::CodecMethod),
    BigIntCall,
    BigIntAsN(bool),
    BigIntToString,
    BigIntToLocaleString,
    BigIntValueOf,
    Intl(Rc<super::intl::IntlMethod>),
    Dom(super::interfaces::DomMember),
    DomConstructor(&'static str),
    Event(super::events::EventMember),
    EventConstructor(&'static str),
    Range(super::ranges::RangeMember),
    Highlight(super::highlights::HighlightMember),
    Transfer(super::transfer::TransferMember),
    FileSystem(super::filesystem::FileMember),
    RangeConstructor(&'static str),
    Window(super::geometry::WindowMethod),
    // a function of the window that a builtin carries out
    Global(Rc<Builtin>),
    Frame(super::frames::FrameMethod),
    // reaches a window of another origin
    Remote(super::remote::RemoteMethod),
    Observer(super::observers::ObserverMethod),
    ObserverConstructor(super::observers::ObserverKind),
    Xhr(super::xhr::XhrMember),
    XhrConstructor,
    Socket(super::sockets::SocketMember),
    SocketConstructor,
    Source(super::eventsource::SourceMember),
    SourceConstructor,
    Worker(super::workers::WorkerMember),
    WorkerConstructor,
    // an event source that lost its connection tries again
    SourceReconnect(u32),
    Notice(super::notifications::NoticeMember),
    NoticeConstructor,
    Channel(super::broadcast::ChannelMember),
    ChannelConstructor,
    Watcher(super::close_watchers::WatcherMember),
    Navigation(super::navigation_api::NavigationMember),
    WatcherConstructor,
    // the messages posted on broadcast channels since the last task go out
    ChannelDeliver,
    Reader(super::filereader::ReaderMember),
    ReaderConstructor,
    SyncReaderConstructor,
    SyncRead(super::filereader::Format),
    // a reader's read of the given generation completes
    ReaderDeliver(u32, u64),
    Port(super::messaging::PortMember),
    Walk(super::traversal::WalkMember),
    Helper(super::iterator_helpers::HelperMember),
    Markup(super::markup::MarkupMember),
    Attribute(super::attributes::AttributeMember),
    Path(super::path2d::PathMember),
    Matrix(super::matrices::MatrixMember),
    Svg(super::svg_dom::SvgMember),
    Segmenter(super::segmenter::SegmenterMember),
    Disposable(super::disposables::DisposableMember, bool),
    Atomics(super::atomics::AtomicsOp),
    ViewTransition(
        Rc<super::viewtransitions::ViewTransition>,
        super::viewtransitions::TransitionStep,
    ),
    Cssom(super::cssom::CssomMember),
    AdoptedSheets(NodeId, super::reflect::ReflectMethod),
    Font(super::fontfaces::FontMember),
    // DOMMatrixReadOnly when true, DOMMatrix otherwise
    MatrixConstructor(bool),
    Stream(Rc<super::streams::StreamFunction>),
    Nav(Rc<super::navigator_apis::NavFunction>),
    Anim(super::animations::AnimMember),
    AnimEffect(super::animations::EffectMember),
    AnimConstructor,
    EffectConstructor,
    ClipboardItemConstructor,
    DomExceptionConstructor,
    // reports a value as an uncaught exception would be, without throwing
    ReportError,
    // the signal of the outside fetch with this id was aborted
    FetchAbort(u32),
    // an animation whose clock is of the given generation has something to do
    AnimUpdate(u32, u64),
    AnimFinish(u32),
    // an animation's event and the bits of the current time it reports
    AnimEvent(u32, &'static str, Option<u64>),
    Shape(super::geometry_values::ShapeMember),
    // DOMRect or DOMRectReadOnly, and DOMPoint or DOMPointReadOnly, by whether read only
    RectConstructor(bool),
    PointConstructor(bool),
    PortConstructor,
    // an interface whose objects only the engine makes
    IllegalConstructor,
    // an interface whose objects are values of their own, such as Blob
    HostConstructor(&'static str),
    // reads one property of navigator, for the accessor Navigator.prototype has for it
    HtmlCollectionLength,
    NavigatorGetter(&'static str),
    // reads one property the window answers without storing it
    WindowGetter(Rc<str>),
    WindowSetter(Rc<str>),
    // reads one property of an object of the named host interface, for the accessor that
    // interface's prototype has for it
    HostGetter(&'static str, &'static str),
    RecordGetter(&'static str, &'static str),
    KeptGetter(&'static str),
    Trusted(super::trusted_types::TrustedMember),
    TouchListItem,
    HostSetter(&'static str, &'static str),
    // read and write one on* handler attribute of the named interface
    HandlerGetter(&'static str, &'static str),
    HandlerSetter(&'static str, &'static str),
    // calls the named method of an object of the named host interface on that object
    HostMethod(&'static str, &'static str),
    // CaretPosition.getClientRect, the caret's rect kept on the position
    CaretRect,
    QuadConstructor,
    Locale(super::locale::LocaleMember),
    DisplayNames(super::displaynames::DisplayMember),
    DurationFormat(super::durationformat::DurationMember),
    Offscreen(super::offscreen::OffscreenMember),
    Canvas(super::canvas::CanvasMember),
    Internals(super::internals::InternalsMember),
    States(super::internals::StatesMember),
    UrlPattern(super::urlpattern::PatternMember),
    MediaMetadata,
    OverconstrainedError,
    XPath(super::xpath::XPathMember),
    StyleOm(super::typed_om::StyleMember),
    WebGl(super::webgl::GlMember),
    Temporal(super::temporal::TemporalMember),
    PerfObserver(super::perf_observers::ObserverMember),
    PerfDeliver(Rc<super::perf_observers::PerfObserver>),
    PerfField(super::perf_entries::EntryInterface, &'static str),
    PerfJson(super::perf_entries::EntryInterface),
    PerfMark,
    PerfBufferFull,
    DataTransferConstructor,
    MessageChannelConstructor,
    // the messages posted to ports and the window since the last task arrive
    PortDeliver,
    Url(super::urls::UrlMember),
    UrlConstructor,
    UrlSearchParams(super::urls::ParamsMember),
    UrlSearchParamsConstructor,
    // an asynchronous XMLHttpRequest reporting its answer
    XhrDeliver(u32, u64),
    // an img reporting the outcome of the request it started in this generation
    ImageDeliver(crate::dom::NodeId, u64),
    // ends the page's loading once what was already under way when its scripts were done
    // has been delivered
    PageLoad,
    // an inserted script element's load and run, as a task
    ScriptElement(crate::dom::NodeId),
    AsyncScript(Rc<crate::navigation::AsyncScript>),
    ScriptSupports,
    // an inserted or updated stylesheet link's fetch and load/error event, as a task
    LinkElement(crate::dom::NodeId, u64),
    ParsedLink(NodeId, bool),
    Headers(super::HeadersMember),
    // a dialog reporting that it closed
    DialogClose(crate::dom::NodeId),
    // a popover's or details element's queued toggle event
    Toggle(crate::dom::NodeId),
    FieldSelected(crate::dom::NodeId),
    RejectionHandled,
    SmilFrame,
    // the old and new urls of a fragment navigation, for its hashchange event
    HashChange(Box<(String, String)>),
    // a media element's source selection and its events, for one run of its load algorithm
    MediaLoad(crate::dom::NodeId, u64),
    // a track element's fetch of its webvtt file
    TrackLoad(crate::dom::NodeId),
    MediaCue(Box<(crate::dom::NodeId, u64, super::media::Cue)>),
    #[cfg(feature = "media")]
    MediaSource(Box<super::media::mse::Member>),
    TextTrack(super::media::TextTrackMember),
    VttCueConstructor,
    CustomElements(super::custom::RegistryMethod),
    Audio(super::audio::AudioMember),
    AudioConstructor(super::audio::AudioClass),
    // an audio context announcing a new state or output device
    AudioEvent(u32, &'static str),
    AudioWorkletPortPost,
    Wasm(super::wasm_api::WasmMember),
    WebGpu(super::webgpu::WebGpuMember),
    WebCodecs(super::webcodecs::WebCodecsMember),
    IndexedDb(&'static str, &'static str),
    Caches(&'static str, &'static str),
    CacheStep(Rc<super::caches::Step>),
    MediaRecorder(super::mediarecorder::MediaRecorderMember),
    ImageBitmapWidth,
    ImageBitmapHeight,
    ImageBitmapClose,
    BitmapRendererCanvas,
    BitmapRendererTransfer,
    HostCreateRealm,
    HostEvalScript(u16),
    HostDetachArrayBuffer,
    HostGc,
}

impl Native {
    // the object a scheduled event is still to reach, which nothing else may hold by then
    pub(super) fn awaited_target(&self) -> Option<u32> {
        match self {
            Native::AudioEvent(id, _) => Some(*id),
            #[cfg(feature = "media")]
            Native::MediaSource(member) => match **member {
                super::media::mse::Member::Event(id, _)
                | super::media::mse::Member::Process(id, _) => Some(id),
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn is_constructor(&self) -> bool {
        #[cfg(feature = "media")]
        if let Native::MediaSource(member) = self {
            return matches!(**member, super::media::mse::Member::Constructor);
        }
        matches!(
            self,
            Native::ObjectConstructor
                | Native::FunctionConstructor
                | Native::AsyncFunctionConstructor
                | Native::GeneratorFunctionConstructor
                | Native::AsyncGeneratorFunctionConstructor
                | Native::SymbolConstructor
                | Native::BigIntCall
                | Native::ErrorConstructor(_)
                | Native::BooleanConstructor
                | Native::NumberConstructor
                | Native::StringConstructor
                | Native::ArrayConstructor
                | Native::RegExp(super::regexp::RegExpMethod::Constructor)
                | Native::Reflect(super::reflect::ReflectMethod::ProxyConstructor)
                | Native::Collection(super::collections::CollectionMethod::Constructor(_))
                | Native::Collection(super::collections::CollectionMethod::WeakRefConstructor)
                | Native::Collection(super::collections::CollectionMethod::RegistryConstructor)
                | Native::Date(super::dates::DateMethod::Constructor)
                | Native::Typed(super::typed::TypedMethod::Constructor(_))
                | Native::Typed(super::typed::TypedMethod::AbstractConstructor)
                | Native::Typed(super::typed::TypedMethod::BufferConstructor)
                | Native::Typed(super::typed::TypedMethod::SharedBufferConstructor)
                | Native::Typed(super::typed::TypedMethod::ViewConstructor)
                | Native::Codec(super::encoding::CodecMethod::EncoderConstructor)
                | Native::Codec(super::encoding::CodecMethod::DecoderConstructor)
                | Native::DomConstructor(_)
                | Native::EventConstructor(_)
                | Native::RangeConstructor(_)
                | Native::ObserverConstructor(_)
                | Native::XhrConstructor
                | Native::SocketConstructor
                | Native::SourceConstructor
                | Native::WorkerConstructor
                | Native::NoticeConstructor
                | Native::ChannelConstructor
                | Native::WatcherConstructor
                | Native::ReaderConstructor
                | Native::SyncReaderConstructor
                | Native::AnimConstructor
                | Native::EffectConstructor
                | Native::ClipboardItemConstructor
                | Native::DomExceptionConstructor
                | Native::Path(super::path2d::PathMember::Constructor)
                | Native::MatrixConstructor(_)
                | Native::Segmenter(super::segmenter::SegmenterMember::Constructor)
                | Native::Disposable(super::disposables::DisposableMember::Constructor, _)
                | Native::Cssom(super::cssom::CssomMember::SheetConstructor)
                | Native::Cssom(super::cssom::CssomMember::RuleConstructor)
                | Native::Font(super::fontfaces::FontMember::FaceConstructor)
                | Native::Font(super::fontfaces::FontMember::SetConstructor)
                | Native::Helper(super::iterator_helpers::HelperMember::Constructor)
                | Native::Markup(
                    super::markup::MarkupMember::Parser | super::markup::MarkupMember::Serializer
                )
                | Native::RectConstructor(_)
                | Native::PointConstructor(_)
                | Native::PortConstructor
                | Native::HostConstructor(_)
                | Native::IllegalConstructor
                | Native::QuadConstructor
                | Native::Locale(super::locale::LocaleMember::Constructor)
                | Native::DisplayNames(super::displaynames::DisplayMember::Constructor)
                | Native::DurationFormat(super::durationformat::DurationMember::Constructor)
                | Native::Offscreen(super::offscreen::OffscreenMember::Constructor)
                | Native::UrlPattern(super::urlpattern::PatternMember::Constructor)
                | Native::MediaMetadata
                | Native::OverconstrainedError
                | Native::XPath(super::xpath::XPathMember::Constructor)
                | Native::StyleOm(super::typed_om::StyleMember::Construct(_))
                | Native::Temporal(super::temporal::TemporalMember::Construct(_))
                | Native::PerfObserver(
                    super::perf_observers::ObserverMember::Constructor
                        | super::perf_observers::ObserverMember::ReportingConstructor
                )
                | Native::PerfMark
                | Native::DataTransferConstructor
                | Native::MessageChannelConstructor
                | Native::UrlConstructor
                | Native::UrlSearchParamsConstructor
                | Native::AudioConstructor(_)
                | Native::VttCueConstructor
        ) || matches!(self, Native::Intl(method) if matches!(**method,
            super::intl::IntlMethod::NumberFormatConstructor
                | super::intl::IntlMethod::DateTimeFormatConstructor
                | super::intl::IntlMethod::CollatorConstructor
                | super::intl::IntlMethod::PluralRulesConstructor
                | super::intl::IntlMethod::RelativeTimeFormatConstructor
                | super::intl::IntlMethod::ListFormatConstructor))
            || matches!(self, Native::Promise(function)
                if matches!(**function, super::promises::PromiseFunction::Constructor))
            || matches!(self, Native::Stream(function) if function.is_constructor())
            || matches!(self, Native::Wasm(member) if member.is_constructor())
            || matches!(self, Native::WebCodecs(member) if member.is_constructor())
            || matches!(self, Native::MediaRecorder(member) if member.is_constructor())
    }
}

impl fmt::Debug for Native {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Native")
    }
}

// what navigator always answers, which pages also reach through a descriptor of its prototype
const NAVIGATOR_GETTERS: &[&str] = &[
    "language",
    "languages",
    "userAgent",
    "appVersion",
    "appName",
    "appCodeName",
    "product",
    "productSub",
    "vendor",
    "vendorSub",
    "platform",
    "onLine",
    "cookieEnabled",
    "webdriver",
    "pdfViewerEnabled",
    "maxTouchPoints",
    "hardwareConcurrency",
    "doNotTrack",
    "clipboard",
    "connection",
    #[cfg(feature = "webgpu")]
    "gpu",
    "geolocation",
    "locks",
    "mediaCapabilities",
    "mediaDevices",
    "mediaSession",
    "mimeTypes",
    "permissions",
    "plugins",
    "serviceWorker",
    "storage",
    "userActivation",
    "wakeLock",
];

// properties pages reach through a descriptor of the prototype of the interface they are on
const HOST_GETTERS: &[(&str, &[&str])] = &[
    (
        "Request",
        &[
            "url",
            "destination",
            "referrer",
            "referrerPolicy",
            "mode",
            "credentials",
            "integrity",
            "keepalive",
            "isHistoryNavigation",
            "isReloadNavigation",
            "duplex",
            "method",
            "headers",
            "body",
            "bodyUsed",
            "cache",
            "redirect",
            "signal",
        ],
    ),
    (
        "Response",
        &[
            "type",
            "url",
            "status",
            "ok",
            "redirected",
            "statusText",
            "headers",
            "body",
            "bodyUsed",
        ],
    ),
    (
        "ValidityState",
        &[
            "badInput",
            "customError",
            "patternMismatch",
            "rangeOverflow",
            "rangeUnderflow",
            "stepMismatch",
            "tooLong",
            "tooShort",
            "typeMismatch",
            "valid",
            "valueMissing",
        ],
    ),
    ("NodeList", &["length"]),
    ("FileList", &["length"]),
    ("DOMTokenList", &["length", "value"]),
    ("DOMException", &["code", "name", "message"]),
    ("History", &["length", "state"]),
    ("Blob", &["size", "type"]),
    ("File", &["name", "lastModified", "webkitRelativePath"]),
    ("AbortController", &["signal"]),
    ("Storage", &["length"]),
    ("Crypto", &["subtle"]),
    (
        "IntersectionObserverEntry",
        &[
            "time",
            "rootBounds",
            "boundingClientRect",
            "intersectionRect",
            "isIntersecting",
            "intersectionRatio",
            "target",
        ],
    ),
    (
        "ResizeObserverEntry",
        &[
            "target",
            "contentRect",
            "borderBoxSize",
            "contentBoxSize",
            "devicePixelContentBoxSize",
        ],
    ),
    ("CaretPosition", &["offsetNode", "offset"]),
    (
        "MutationRecord",
        &[
            "type",
            "target",
            "addedNodes",
            "removedNodes",
            "previousSibling",
            "nextSibling",
            "attributeName",
            "attributeNamespace",
            "oldValue",
        ],
    ),
];

// interfaces that are no more than their attributes
const RECORDS: &[(&str, &[&str])] = &[
    (
        "TextMetrics",
        &[
            "width",
            "actualBoundingBoxLeft",
            "actualBoundingBoxRight",
            "fontBoundingBoxAscent",
            "fontBoundingBoxDescent",
            "actualBoundingBoxAscent",
            "actualBoundingBoxDescent",
            "emHeightAscent",
            "emHeightDescent",
            "hangingBaseline",
            "alphabeticBaseline",
            "ideographicBaseline",
        ],
    ),
    ("IdleDeadline", &["didTimeout"]),
    ("Lock", &["name", "mode"]),
    ("ResizeObserverSize", &["inlineSize", "blockSize"]),
    (
        "VideoPlaybackQuality",
        &[
            "creationTime",
            "totalVideoFrames",
            "droppedVideoFrames",
            "corruptedVideoFrames",
        ],
    ),
];

// interfaces whose objects answer their methods themselves, each with the interface it
// inherits from
const HOST_CLASSES: &[(&str, Option<&str>)] = &[
    ("Headers", None),
    ("Request", None),
    ("Response", None),
    ("FormData", None),
    ("Blob", None),
    ("File", Some("Blob")),
    ("AbortController", None),
    ("TaskController", Some("AbortController")),
];

// what the language itself defines, whose members no loop over an object sees
const LANGUAGE_GLOBALS: &[&str] = &[
    "AggregateError",
    "Array",
    "ArrayBuffer",
    "AsyncDisposableStack",
    "AsyncIterator",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Boolean",
    "DataView",
    "Date",
    "DisposableStack",
    "Error",
    "EvalError",
    "FinalizationRegistry",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "Function",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "Iterator",
    "Map",
    "Number",
    "Object",
    "Promise",
    "RangeError",
    "ReferenceError",
    "RegExp",
    "Set",
    "SharedArrayBuffer",
    "String",
    "SuppressedError",
    "Symbol",
    "SyntaxError",
    "TypeError",
    "URIError",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "WeakMap",
    "WeakRef",
    "WeakSet",
];

fn host_constructor_length(interface: &str) -> u32 {
    match interface {
        "File" => 2,
        "Request" => 1,
        _ => 0,
    }
}

// the methods a prototype hands out for calls through it, which go to the object itself
const HOST_METHODS: &[(&str, &[(&str, u32)])] = &[
    ("Crypto", &[("getRandomValues", 1), ("randomUUID", 0)]),
    (
        "SubtleCrypto",
        &[
            ("digest", 2),
            ("importKey", 5),
            ("exportKey", 2),
            ("generateKey", 3),
            ("sign", 3),
            ("verify", 4),
            ("encrypt", 3),
            ("decrypt", 3),
            ("deriveBits", 2),
            ("deriveKey", 5),
            ("wrapKey", 4),
            ("unwrapKey", 7),
        ],
    ),
    (
        "FormData",
        &[
            ("append", 2),
            ("delete", 1),
            ("get", 1),
            ("getAll", 1),
            ("has", 1),
            ("set", 2),
            ("keys", 0),
            ("values", 0),
            ("forEach", 1),
            ("entries", 0),
        ],
    ),
    (
        "Blob",
        &[
            ("slice", 0),
            ("text", 0),
            ("arrayBuffer", 0),
            ("bytes", 0),
            ("stream", 0),
        ],
    ),
    ("AbortController", &[("abort", 0)]),
    ("TaskController", &[("setPriority", 1)]),
    (
        "Request",
        &[
            ("clone", 0),
            ("text", 0),
            ("json", 0),
            ("arrayBuffer", 0),
            ("bytes", 0),
            ("blob", 0),
            ("formData", 0),
        ],
    ),
    (
        "Response",
        &[
            ("clone", 0),
            ("text", 0),
            ("json", 0),
            ("arrayBuffer", 0),
            ("bytes", 0),
            ("blob", 0),
            ("formData", 0),
        ],
    ),
    (
        "History",
        &[
            ("back", 0),
            ("forward", 0),
            ("go", 0),
            ("pushState", 2),
            ("replaceState", 2),
        ],
    ),
    (
        "DOMTokenList",
        &[
            ("add", 0),
            ("remove", 0),
            ("toggle", 1),
            ("contains", 1),
            ("replace", 2),
            ("item", 1),
            ("forEach", 1),
            ("keys", 0),
            ("values", 0),
            ("entries", 0),
            ("supports", 1),
        ],
    ),
    (
        "NodeList",
        &[
            ("item", 1),
            ("forEach", 1),
            ("keys", 0),
            ("values", 0),
            ("entries", 0),
        ],
    ),
    ("FileList", &[("item", 1)]),
    ("HTMLCollection", &[("item", 1), ("namedItem", 1)]),
    ("HTMLAllCollection", &[("item", 0), ("namedItem", 1)]),
    ("HTMLFormControlsCollection", &[("namedItem", 1)]),
    ("HTMLOptionsCollection", &[("add", 1), ("remove", 1)]),
    (
        "Storage",
        &[
            ("getItem", 1),
            ("setItem", 2),
            ("removeItem", 1),
            ("clear", 0),
            ("key", 1),
        ],
    ),
    (
        "CSSStyleDeclaration",
        &[
            ("getPropertyValue", 1),
            ("getPropertyPriority", 1),
            ("setProperty", 2),
            ("removeProperty", 1),
            ("item", 1),
        ],
    ),
    (
        "Navigator",
        &[
            ("getGamepads", 0),
            ("javaEnabled", 0),
            ("requestMediaKeySystemAccess", 2),
            ("sendBeacon", 1),
        ],
    ),
    ("DOMTokenList", &[("toString", 0)]),
];

// a location's own members, which no page can take away from it
const LOCATION_MEMBERS: &[&str] = &[
    "href", "origin", "protocol", "host", "hostname", "port", "pathname", "search", "hash",
    "assign", "reload", "replace", "toString",
];

// what a window answers without storing it, bar its event handlers
pub(super) const WINDOW_MEMBERS: &[&str] = &[
    "window",
    "self",
    "document",
    "name",
    "location",
    "customElements",
    "history",
    "navigation",
    "status",
    "closed",
    "frames",
    "length",
    "top",
    "opener",
    "parent",
    "frameElement",
    "navigator",
    "origin",
    "screen",
    "innerWidth",
    "innerHeight",
    "scrollX",
    "pageXOffset",
    "scrollY",
    "pageYOffset",
    "visualViewport",
    "cookieStore",
    "screenX",
    "screenY",
    "outerWidth",
    "outerHeight",
    "devicePixelRatio",
    "event",
    "clientInformation",
    "screenLeft",
    "screenTop",
    "isSecureContext",
    "crossOriginIsolated",
    "originAgentCluster",
    "performance",
    "crypto",
    "indexedDB",
    "caches",
    "alert",
    "atob",
    "blur",
    "btoa",
    "cancelAnimationFrame",
    "cancelIdleCallback",
    "captureEvents",
    "clearInterval",
    "clearTimeout",
    "close",
    "confirm",
    "createImageBitmap",
    "fetch",
    "focus",
    "getComputedStyle",
    "getSelection",
    "matchMedia",
    "moveBy",
    "moveTo",
    "open",
    "postMessage",
    "print",
    "prompt",
    "queueMicrotask",
    "releaseEvents",
    "requestAnimationFrame",
    "requestIdleCallback",
    "scheduler",
    "resizeBy",
    "resizeTo",
    "scroll",
    "scrollBy",
    "scrollTo",
    "setInterval",
    "setTimeout",
    "stop",
    "structuredClone",
    "webkitCancelAnimationFrame",
    "webkitRequestAnimationFrame",
];

// the members of a window that nothing can be written to; a write to any other it does not act on
// puts the value in the member's place
pub(super) fn is_read_only_window_member(name: &str) -> bool {
    matches!(
        name,
        "window"
            | "document"
            | "customElements"
            | "history"
            | "closed"
            | "top"
            | "frameElement"
            | "navigator"
            | "isSecureContext"
            | "crossOriginIsolated"
            | "crypto"
            | "indexedDB"
            | "localStorage"
            | "sessionStorage"
            | "cookieStore"
            | "caches"
            | "originAgentCluster"
            | "trustedTypes"
    )
}

// members that hold text, whatever is written to them
pub(super) fn is_window_text(name: &str) -> bool {
    matches!(name, "name" | "status")
}

// lists that hand out what an array's values does when they are walked
const LISTS: &[&str] = &[
    "DOMRectList",
    "DOMTokenList",
    "FileList",
    "HTMLAllCollection",
    "HTMLCollection",
    "HTMLFormControlsCollection",
    "HTMLFormElement",
    "HTMLOptionsCollection",
    "HTMLSelectElement",
    "NodeList",
    "RadioNodeList",
    "SourceBufferList",
];

// interfaces whose objects the engine hands out, so instanceof and their toString tags answer
// as in browsers
const HOST_INTERFACES: &[&str] = &[
    "Crypto",
    "SubtleCrypto",
    "ValidityState",
    "Attr",
    "History",
    "Navigator",
    "Performance",
    "PerformanceTiming",
    "PerformanceNavigation",
    "Storage",
    "DOMImplementation",
    "NamedNodeMap",
    "DOMTokenList",
    "NodeList",
    "RadioNodeList",
    "HTMLCollection",
    "HTMLAllCollection",
    "HTMLFormControlsCollection",
    "HTMLOptionsCollection",
    "DOMRectList",
    "DOMStringMap",
    "SVGAnimatedString",
    "CSSStyleDeclaration",
    "MediaQueryList",
    "FileList",
    "DataTransferItem",
    "DataTransferItemList",
    "TextMetrics",
    "IdleDeadline",
    "Lock",
    "ResizeObserverSize",
    "VideoPlaybackQuality",
    "CanvasRenderingContext2D",
    "OffscreenCanvasRenderingContext2D",
    "ElementInternals",
    "CustomStateSet",
    "CanvasGradient",
    "CanvasPattern",
    "ImageBitmap",
    "ImageBitmapRenderingContext",
    "VisualViewport",
    "ViewTransition",
    "IntersectionObserverEntry",
    "ResizeObserverEntry",
    "MutationRecord",
    "Location",
    "Screen",
    "ScreenOrientation",
    "CaretPosition",
];

pub(super) type BufferObjectMap =
    HashMap<usize, (std::rc::Weak<RefCell<ByteBuffer>>, ObjectHandle)>;
pub(super) type BufferFlagMap = HashMap<usize, (std::rc::Weak<RefCell<ByteBuffer>>, u8)>;

pub(super) const BUFFER_FLAG_IMMUTABLE: u8 = 2;

pub(super) struct Intrinsics {
    pub(super) object_prototype: ObjectHandle,
    pub(super) object_proto_shape: u32,
    pub(super) array_proto_shape: u32,
    pub(super) string_proto_shape: u32,
    pub(super) string_split_slot: usize,
    pub(super) string_split_fn: super::object::ObjectWeak,
    pub(super) regexp_split_slot: usize,
    pub(super) regexp_split_fn: super::object::ObjectWeak,
    pub(super) array_pop_slot: usize,
    pub(super) array_pop_fn: super::object::ObjectWeak,
    pub(super) data_descriptor_shape: Rc<super::object::Shape>,
    pub(super) accessor_descriptor_shape: Rc<super::object::Shape>,
    pub(super) regexp_template: super::object::ObjectTemplate,
    pub(super) ctor_proto_template: super::object::ObjectTemplate,
    pub(super) function_prototype: ObjectHandle,
    pub(super) async_function_prototype: ObjectHandle,
    pub(super) generator_function_prototype: ObjectHandle,
    pub(super) async_generator_function_prototype: ObjectHandle,
    pub(super) generator_prototype: ObjectHandle,
    pub(super) async_generator_prototype: ObjectHandle,
    pub(super) array_prototype: ObjectHandle,
    pub(super) array_constructor: ObjectHandle,
    pub(super) eval_function: ObjectHandle,
    pub(super) string_prototype: ObjectHandle,
    pub(super) number_prototype: ObjectHandle,
    pub(super) boolean_prototype: ObjectHandle,
    pub(super) symbol_prototype: ObjectHandle,
    pub(super) throw_type_error: Value,
    pub(super) error_prototype: ObjectHandle,
    pub(super) type_error_prototype: ObjectHandle,
    pub(super) range_error_prototype: ObjectHandle,
    pub(super) syntax_error_prototype: ObjectHandle,
    pub(super) reference_error_prototype: ObjectHandle,
    pub(super) eval_error_prototype: ObjectHandle,
    pub(super) uri_error_prototype: ObjectHandle,
    pub(super) aggregate_error_prototype: ObjectHandle,
    pub(super) suppressed_error_prototype: ObjectHandle,
    pub(super) dom_exception_prototype: ObjectHandle,
    pub(super) promise_prototype: ObjectHandle,
    pub(super) promise_constructor: ObjectHandle,
    pub(super) regexp_prototype: ObjectHandle,
    pub(super) regexp_constructor: ObjectHandle,
    pub(super) regexp_proto_shape: u32,
    pub(super) regexp_ctor_shape: u32,
    pub(super) last_match: super::regexp::LastMatch,
    pub(super) regexp_string_iterator_prototype: ObjectHandle,
    pub(super) array_values: Value,
    pub(super) iterator_prototype: ObjectHandle,
    pub(super) array_iterator_prototype: ObjectHandle,
    pub(super) map_prototype: ObjectHandle,
    pub(super) set_prototype: ObjectHandle,
    pub(super) weak_map_prototype: ObjectHandle,
    pub(super) weak_set_prototype: ObjectHandle,
    pub(super) weak_ref_prototype: ObjectHandle,
    pub(super) registry_prototype: ObjectHandle,
    pub(super) collection_iterator_prototype: ObjectHandle,
    pub(super) set_iterator_prototype: ObjectHandle,
    pub(super) string_iterator_prototype: ObjectHandle,
    pub(super) date_prototype: ObjectHandle,
    pub(super) typed_prototypes: Vec<ObjectHandle>,
    pub(super) typed_constructors: Vec<ObjectHandle>,
    pub(super) array_buffer_prototype: ObjectHandle,
    pub(super) array_buffer_constructor: ObjectHandle,
    pub(super) shared_array_buffer_prototype: ObjectHandle,
    pub(super) shared_array_buffer_constructor: ObjectHandle,
    pub(super) buffer_objects: Rc<RefCell<BufferObjectMap>>,
    pub(super) buffer_flags: Rc<RefCell<BufferFlagMap>>,
    pub(super) data_view_prototype: ObjectHandle,
    pub(super) text_encoder_prototype: ObjectHandle,
    pub(super) bigint_prototype: ObjectHandle,
    pub(super) text_decoder_prototype: ObjectHandle,
    // NumberFormat, DateTimeFormat, Collator, PluralRules, RelativeTimeFormat and ListFormat
    pub(super) intl_prototypes: Vec<ObjectHandle>,
    pub(super) dom: super::interfaces::DomInterfaces,
    pub(super) events: super::events::EventInterfaces,
    pub(super) ranges: super::ranges::RangeInterfaces,
    pub(super) observers: super::observers::ObserverInterfaces,
    pub(super) xhr: super::xhr::XhrInterfaces,
    pub(super) sockets: super::sockets::SocketInterfaces,
    pub(super) event_sources: super::eventsource::SourceInterfaces,
    pub(super) workers: super::workers::WorkerInterfaces,
    pub(super) notices: super::notifications::NoticeInterfaces,
    pub(super) channels: super::broadcast::ChannelInterfaces,
    pub(super) watchers: super::close_watchers::WatcherInterfaces,
    pub(super) navigation: super::navigation_api::NavigationInterfaces,
    pub(super) readers: super::filereader::ReaderInterfaces,
    pub(super) ports: super::messaging::PortInterfaces,
    pub(super) traversal: super::traversal::TraversalInterfaces,
    pub(super) streams: super::streams::StreamInterfaces,
    pub(super) file_system: super::filesystem::FileSystemInterfaces,
    pub(super) navigator_apis: super::navigator_apis::NavigatorInterfaces,
    // prototypes of interfaces whose objects only the engine makes, by name
    pub(super) hosts: HashMap<&'static str, ObjectHandle>,
    pub(super) handlers: super::handlers::HandlerPrototypes,
    pub(super) perf_observers: super::perf_observers::PerfInterfaces,
    pub(super) paths: super::path2d::PathInterfaces,
    pub(super) matrices: super::matrices::MatrixInterfaces,
    pub(super) segmenters: super::segmenter::SegmenterInterfaces,
    pub(super) locales: super::locale::LocaleInterfaces,
    pub(super) display_names: super::displaynames::DisplayInterfaces,
    pub(super) duration_formats: super::durationformat::DurationInterfaces,
    pub(super) offscreen: super::offscreen::OffscreenInterfaces,
    pub(super) url_patterns: super::urlpattern::PatternInterfaces,
    pub(super) xpath: super::xpath::XPathInterfaces,
    pub(super) typed_om: super::typed_om::StyleOmInterfaces,
    pub(super) webgl: super::webgl::WebGlInterfaces,
    pub(super) highlights: super::highlights::HighlightInterfaces,
    pub(super) temporal: super::temporal::TemporalInterfaces,
    pub(super) disposables: super::disposables::DisposableInterfaces,
    pub(super) cssom: super::cssom::CssomInterfaces,
    pub(super) font_faces: super::fontfaces::FontInterfaces,
    pub(super) helpers: super::iterator_helpers::HelperInterfaces,
    pub(super) animations: super::animations::AnimInterfaces,
    pub(super) shapes: super::geometry_values::ShapeInterfaces,
    pub(super) urls: super::urls::UrlInterfaces,
    pub(super) audio: super::audio::AudioInterfaces,
    pub(super) text_tracks: super::media::TextTrackInterfaces,
    #[cfg(feature = "media")]
    pub(super) mse: super::media::mse::Interfaces,
    pub(super) wasm: super::wasm_api::WasmInterfaces,
    pub(super) webgpu: super::webgpu::WebGpuInterfaces,
    pub(super) webcodecs: super::webcodecs::WebCodecsInterfaces,
    pub(super) indexed_db: super::indexeddb::Prototypes,
    pub(super) caches: super::caches::Prototypes,
    pub(super) media_recorder: super::mediarecorder::MediaRecorderInterfaces,
}

fn plain(prototype: &ObjectHandle) -> ObjectHandle {
    new_object(JsObject::with_prototype(
        Some(prototype.clone()),
        ObjectClass::Ordinary,
    ))
}

pub(super) fn fixed(value: Value) -> Property {
    Property {
        slot: Slot::Data(value),
        enumerable: false,
        writable: false,
        configurable: false,
    }
}

// the legacy constants of DOMException: the name with that code, its constant, and the code
pub(super) const DOM_EXCEPTION_CODES: &[(&str, &str, u16)] = &[
    ("IndexSizeError", "INDEX_SIZE_ERR", 1),
    ("", "DOMSTRING_SIZE_ERR", 2),
    ("HierarchyRequestError", "HIERARCHY_REQUEST_ERR", 3),
    ("WrongDocumentError", "WRONG_DOCUMENT_ERR", 4),
    ("InvalidCharacterError", "INVALID_CHARACTER_ERR", 5),
    ("", "NO_DATA_ALLOWED_ERR", 6),
    (
        "NoModificationAllowedError",
        "NO_MODIFICATION_ALLOWED_ERR",
        7,
    ),
    ("NotFoundError", "NOT_FOUND_ERR", 8),
    ("NotSupportedError", "NOT_SUPPORTED_ERR", 9),
    ("InUseAttributeError", "INUSE_ATTRIBUTE_ERR", 10),
    ("InvalidStateError", "INVALID_STATE_ERR", 11),
    ("SyntaxError", "SYNTAX_ERR", 12),
    ("InvalidModificationError", "INVALID_MODIFICATION_ERR", 13),
    ("NamespaceError", "NAMESPACE_ERR", 14),
    ("InvalidAccessError", "INVALID_ACCESS_ERR", 15),
    ("", "VALIDATION_ERR", 16),
    ("TypeMismatchError", "TYPE_MISMATCH_ERR", 17),
    ("SecurityError", "SECURITY_ERR", 18),
    ("NetworkError", "NETWORK_ERR", 19),
    ("AbortError", "ABORT_ERR", 20),
    ("URLMismatchError", "URL_MISMATCH_ERR", 21),
    ("QuotaExceededError", "QUOTA_EXCEEDED_ERR", 22),
    ("TimeoutError", "TIMEOUT_ERR", 23),
    ("InvalidNodeTypeError", "INVALID_NODE_TYPE_ERR", 24),
    ("DataCloneError", "DATA_CLONE_ERR", 25),
];

impl Intrinsics {
    pub(super) fn remove_secure_members(&self) {
        for name in super::SECURE_NAVIGATOR_MEMBERS {
            self.hosts["Navigator"].borrow_mut().remove(name);
        }
        let mut crypto = self.hosts["Crypto"].borrow_mut();
        crypto.remove("randomUUID");
        crypto.remove("subtle");
        let mut screen = self.hosts["Screen"].borrow_mut();
        screen.remove("onchange");
        screen.remove("isExtended");
        self.audio.remove_secure_members();
    }

    pub(super) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Intrinsics,
    ) -> Option<ObjectHandle> {
        let pairs: [(&ObjectHandle, &ObjectHandle); 35] = [
            (&self.object_prototype, &other.object_prototype),
            (&self.function_prototype, &other.function_prototype),
            (
                &self.async_function_prototype,
                &other.async_function_prototype,
            ),
            (
                &self.generator_function_prototype,
                &other.generator_function_prototype,
            ),
            (
                &self.async_generator_function_prototype,
                &other.async_generator_function_prototype,
            ),
            (&self.generator_prototype, &other.generator_prototype),
            (
                &self.async_generator_prototype,
                &other.async_generator_prototype,
            ),
            (&self.array_prototype, &other.array_prototype),
            (&self.string_prototype, &other.string_prototype),
            (&self.number_prototype, &other.number_prototype),
            (&self.boolean_prototype, &other.boolean_prototype),
            (&self.symbol_prototype, &other.symbol_prototype),
            (&self.bigint_prototype, &other.bigint_prototype),
            (&self.error_prototype, &other.error_prototype),
            (&self.type_error_prototype, &other.type_error_prototype),
            (&self.range_error_prototype, &other.range_error_prototype),
            (&self.syntax_error_prototype, &other.syntax_error_prototype),
            (
                &self.reference_error_prototype,
                &other.reference_error_prototype,
            ),
            (&self.eval_error_prototype, &other.eval_error_prototype),
            (&self.uri_error_prototype, &other.uri_error_prototype),
            (
                &self.aggregate_error_prototype,
                &other.aggregate_error_prototype,
            ),
            (
                &self.suppressed_error_prototype,
                &other.suppressed_error_prototype,
            ),
            (
                &self.dom_exception_prototype,
                &other.dom_exception_prototype,
            ),
            (&self.promise_prototype, &other.promise_prototype),
            (&self.regexp_prototype, &other.regexp_prototype),
            (&self.iterator_prototype, &other.iterator_prototype),
            (&self.map_prototype, &other.map_prototype),
            (&self.set_prototype, &other.set_prototype),
            (&self.weak_map_prototype, &other.weak_map_prototype),
            (&self.weak_set_prototype, &other.weak_set_prototype),
            (&self.weak_ref_prototype, &other.weak_ref_prototype),
            (&self.registry_prototype, &other.registry_prototype),
            (&self.date_prototype, &other.date_prototype),
            (&self.array_buffer_prototype, &other.array_buffer_prototype),
            (
                &self.shared_array_buffer_prototype,
                &other.shared_array_buffer_prototype,
            ),
        ];
        for (mine, theirs) in pairs {
            if ObjectHandle::ptr_eq(proto, mine) {
                return Some(theirs.clone());
            }
        }
        if ObjectHandle::ptr_eq(proto, &self.data_view_prototype) {
            return Some(other.data_view_prototype.clone());
        }
        for (mine, theirs) in self
            .typed_prototypes
            .iter()
            .zip(other.typed_prototypes.iter())
        {
            if ObjectHandle::ptr_eq(proto, mine) {
                return Some(theirs.clone());
            }
        }
        #[cfg(feature = "media")]
        if let Some(other) = self.mse.matching_prototype(proto, &other.mse) {
            return Some(other);
        }
        self.wasm
            .matching_prototype(proto, &other.wasm)
            .or_else(|| self.webgpu.matching_prototype(proto, &other.webgpu))
            .or_else(|| self.webcodecs.matching_prototype(proto, &other.webcodecs))
            .or_else(|| {
                let (name, _) = self
                    .indexed_db
                    .iter()
                    .find(|(_, candidate)| ObjectHandle::ptr_eq(candidate, proto))?;
                other.indexed_db.get(name).cloned()
            })
            .or_else(|| {
                let (name, _) = self
                    .caches
                    .iter()
                    .find(|(_, candidate)| ObjectHandle::ptr_eq(candidate, proto))?;
                other.caches.get(name).cloned()
            })
            .or_else(|| {
                self.media_recorder
                    .matching_prototype(proto, &other.media_recorder)
            })
    }

    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend([
            self.object_prototype.clone(),
            self.function_prototype.clone(),
            self.async_function_prototype.clone(),
            self.generator_function_prototype.clone(),
            self.async_generator_function_prototype.clone(),
            self.generator_prototype.clone(),
            self.async_generator_prototype.clone(),
            self.array_prototype.clone(),
            self.array_constructor.clone(),
            self.eval_function.clone(),
            self.string_prototype.clone(),
            self.number_prototype.clone(),
            self.boolean_prototype.clone(),
            self.symbol_prototype.clone(),
            self.bigint_prototype.clone(),
            self.error_prototype.clone(),
            self.type_error_prototype.clone(),
            self.range_error_prototype.clone(),
            self.syntax_error_prototype.clone(),
            self.reference_error_prototype.clone(),
            self.eval_error_prototype.clone(),
            self.uri_error_prototype.clone(),
            self.aggregate_error_prototype.clone(),
            self.suppressed_error_prototype.clone(),
            self.dom_exception_prototype.clone(),
            self.promise_prototype.clone(),
            self.promise_constructor.clone(),
            self.regexp_prototype.clone(),
            self.regexp_constructor.clone(),
            self.regexp_string_iterator_prototype.clone(),
            self.iterator_prototype.clone(),
            self.array_iterator_prototype.clone(),
            self.map_prototype.clone(),
            self.set_prototype.clone(),
            self.weak_map_prototype.clone(),
            self.weak_set_prototype.clone(),
            self.weak_ref_prototype.clone(),
            self.registry_prototype.clone(),
            self.collection_iterator_prototype.clone(),
            self.set_iterator_prototype.clone(),
            self.string_iterator_prototype.clone(),
            self.date_prototype.clone(),
            self.array_buffer_prototype.clone(),
            self.array_buffer_constructor.clone(),
            self.shared_array_buffer_prototype.clone(),
            self.shared_array_buffer_constructor.clone(),
            self.data_view_prototype.clone(),
        ]);
        if let Value::Object(obj) = &self.throw_type_error {
            out.push(obj.clone());
        }
        if let Value::Object(obj) = &self.array_values {
            out.push(obj.clone());
        }
        out.extend(self.typed_prototypes.iter().cloned());
        out.extend(self.typed_constructors.iter().cloned());
        self.wasm.collect_roots(out);
        self.webgpu.collect_roots(out);
        self.webcodecs.collect_roots(out);
        out.extend(self.indexed_db.values().cloned());
        out.extend(self.caches.values().cloned());
        self.file_system.collect_roots(out);
        self.media_recorder.collect_roots(out);
        #[cfg(feature = "media")]
        self.mse.collect_roots(out);
    }
}

pub(super) struct Builder {
    function_prototype: ObjectHandle,
    tracked: Option<RefCell<Vec<ObjectHandle>>>,
}

impl Builder {
    pub(super) fn function(&self, native: Native, name: &str, length: u32) -> ObjectHandle {
        thread_local! {
            static FUNCTION: Rc<Shape> = Shape::root()
                .with_key_attrs("length", ATTR_CONFIGURABLE)
                .with_key_attrs("name", ATTR_CONFIGURABLE);
        }
        let prototype = Some(self.function_prototype.clone());
        let class = ObjectClass::Native(Rc::new(native));
        let build = |key, prototype, class| {
            JsObject::from_shape_with_class(
                FUNCTION.with(Rc::clone),
                vec![
                    Slot::Data(Value::Number(f64::from(length))),
                    Slot::Data(Value::String(key)),
                ],
                prototype,
                class,
            )
        };
        let object = if self.tracked.is_some() {
            // only the fixed built-ins of a new realm enter this cache
            thread_local! {
                static BUILTINS: RefCell<HashMap<JsStr, (u32, ObjectTemplate)>> = RefCell::default();
            }
            BUILTINS.with_borrow_mut(|templates| {
                if let Some((arity, template)) = templates.get(name) {
                    if *arity == length {
                        return JsObject::from_template(template, prototype, class);
                    }
                    return build(name.into(), prototype, class);
                }
                let key = JsStr::from(name);
                let mut object = build(key.clone(), prototype, class);
                if let Some(template) = object.template() {
                    templates.insert(key, (length, template));
                }
                object
            })
        } else {
            build(name.into(), prototype, class)
        };
        let handle = new_object(object);
        if let Some(tracked) = &self.tracked {
            tracked.borrow_mut().push(handle.clone());
        }
        handle
    }

    pub(super) fn method(&self, target: &ObjectHandle, key: &str, native: Native, length: u32) {
        let function = match symbol_description(key) {
            Some(description) => self.function(native, &format!("[{description}]"), length),
            None => self.function(native, key, length),
        };
        target
            .borrow_mut()
            .define_key(key, Property::hidden(Value::Object(function)));
    }

    pub(super) fn value(&self, target: &ObjectHandle, key: &str, value: Value) {
        // a toStringTag is configurable but not writable
        let writable = key != symbol_key!(toStringTag);
        target.borrow_mut().define_key(
            key,
            Property {
                writable,
                ..Property::hidden(value)
            },
        );
    }

    pub(super) fn getter(
        &self,
        target: &ObjectHandle,
        key: &str,
        getter: Native,
        setter: Option<Native>,
    ) {
        let name = match symbol_description(key) {
            Some(description) => format!("get [{description}]"),
            None => format!("get {key}"),
        };
        let get = Value::Object(self.function(getter, &name, 0));
        let set =
            setter.map(|setter| Value::Object(self.function(setter, &format!("set {key}"), 1)));
        target.borrow_mut().define_key(
            key,
            Property {
                slot: Slot::accessor(Some(get), set),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
    }

    // a constructor function linked both ways with its prototype object
    pub(super) fn constructor(
        &self,
        native: Native,
        name: &str,
        length: u32,
        prototype: &ObjectHandle,
    ) -> ObjectHandle {
        let constructor = self.function(native, name, length);
        constructor
            .borrow_mut()
            .define_key("prototype", fixed(Value::Object(prototype.clone())));
        prototype.borrow_mut().define_key(
            "constructor",
            Property::hidden(Value::Object(constructor.clone())),
        );
        // an interface object inherits its parent's statics, but nothing from Object
        let parent = prototype.borrow().prototype.clone();
        if let Some(parent) = parent
            && parent.borrow().prototype.is_some()
            && let Some(Value::Object(parent)) = parent.borrow().get("constructor")
        {
            constructor.borrow_mut().set_prototype(Some(parent.clone()));
        }
        constructor
    }
}

pub(super) fn create_intrinsics() -> (Intrinsics, Vec<(&'static str, Value)>) {
    let (intrinsics, globals, _) = create_intrinsics_inner(
        Rc::new(RefCell::new(HashMap::default())),
        Rc::new(RefCell::new(HashMap::default())),
        false,
    );
    (intrinsics, globals)
}

pub(super) fn create_intrinsics_for_realm(
    buffer_objects: Rc<RefCell<BufferObjectMap>>,
    buffer_flags: Rc<RefCell<BufferFlagMap>>,
) -> (Intrinsics, Vec<(&'static str, Value)>, Vec<ObjectHandle>) {
    create_intrinsics_inner(buffer_objects, buffer_flags, true)
}

struct PrimitiveIntrinsics {
    error: ObjectHandle,
    error_prototype: ObjectHandle,
    type_error_prototype: ObjectHandle,
    range_error_prototype: ObjectHandle,
    syntax_error_prototype: ObjectHandle,
    reference_error_prototype: ObjectHandle,
    eval_error_prototype: ObjectHandle,
    uri_error_prototype: ObjectHandle,
    aggregate_error_prototype: ObjectHandle,
    suppressed_error_prototype: ObjectHandle,
    dom_exception_prototype: ObjectHandle,
    boolean_prototype: ObjectHandle,
    number_prototype: ObjectHandle,
    eval_function: ObjectHandle,
    string_prototype: ObjectHandle,
    typed_om: super::typed_om::StyleOmInterfaces,
    webgl: super::webgl::WebGlInterfaces,
    highlights: super::highlights::HighlightInterfaces,
}

struct IterArrayIntrinsics {
    iterator_prototype: ObjectHandle,
    async_iterator_prototype: ObjectHandle,
    array_prototype: ObjectHandle,
    array_constructor: ObjectHandle,
    array_values: Value,
    array_iterator_prototype: ObjectHandle,
    generator_prototype: ObjectHandle,
    generator_function_prototype: ObjectHandle,
    async_generator_prototype: ObjectHandle,
    async_generator_function_prototype: ObjectHandle,
    async_function_prototype: ObjectHandle,
}

struct PromiseRegExpIntrinsics {
    promise_prototype: ObjectHandle,
    promise_constructor: ObjectHandle,
    regexp_prototype: ObjectHandle,
    regexp_constructor: ObjectHandle,
    regexp_string_iterator_prototype: ObjectHandle,
}

struct CollectionDateIntrinsics {
    collection_iterator_prototype: ObjectHandle,
    set_iterator_prototype: ObjectHandle,
    string_iterator_prototype: ObjectHandle,
    map_prototype: ObjectHandle,
    set_prototype: ObjectHandle,
    weak_map_prototype: ObjectHandle,
    weak_set_prototype: ObjectHandle,
    weak_ref_prototype: ObjectHandle,
    registry_prototype: ObjectHandle,
    date_prototype: ObjectHandle,
    temporal: super::temporal::TemporalInterfaces,
}

struct TypedBufferIntrinsics {
    typed_prototypes: Vec<ObjectHandle>,
    typed_constructors: Vec<ObjectHandle>,
    array_buffer_prototype: ObjectHandle,
    array_buffer_constructor: ObjectHandle,
    shared_array_buffer_prototype: ObjectHandle,
    shared_array_buffer_constructor: ObjectHandle,
    data_view_prototype: ObjectHandle,
    bigint_prototype: ObjectHandle,
    text_encoder_prototype: ObjectHandle,
    text_decoder_prototype: ObjectHandle,
}

struct IntlHostIntrinsics {
    intl_prototypes: Vec<ObjectHandle>,
    hosts: HashMap<&'static str, ObjectHandle>,
    perf_observers: super::perf_observers::PerfInterfaces,
    segmenters: super::segmenter::SegmenterInterfaces,
    locales: super::locale::LocaleInterfaces,
    display_names: super::displaynames::DisplayInterfaces,
    duration_formats: super::durationformat::DurationInterfaces,
    url_patterns: super::urlpattern::PatternInterfaces,
    xpath: super::xpath::XPathInterfaces,
    disposables: super::disposables::DisposableInterfaces,
}

struct DomWebApiIntrinsics {
    dom: super::interfaces::DomInterfaces,
    events: super::events::EventInterfaces,
    ranges: super::ranges::RangeInterfaces,
    observers: super::observers::ObserverInterfaces,
    xhr: super::xhr::XhrInterfaces,
    sockets: super::sockets::SocketInterfaces,
    workers: super::workers::WorkerInterfaces,
    event_sources: super::eventsource::SourceInterfaces,
    notices: super::notifications::NoticeInterfaces,
    channels: super::broadcast::ChannelInterfaces,
    watchers: super::close_watchers::WatcherInterfaces,
    navigation: super::navigation_api::NavigationInterfaces,
    readers: super::filereader::ReaderInterfaces,
    traversal: super::traversal::TraversalInterfaces,
    helpers: super::iterator_helpers::HelperInterfaces,
    paths: super::path2d::PathInterfaces,
    cssom: super::cssom::CssomInterfaces,
    font_faces: super::fontfaces::FontInterfaces,
}

struct PlatformWebApiIntrinsics {
    navigator_apis: super::navigator_apis::NavigatorInterfaces,
    streams: super::streams::StreamInterfaces,
    file_system: super::filesystem::FileSystemInterfaces,
    animations: super::animations::AnimInterfaces,
    shapes: super::geometry_values::ShapeInterfaces,
    matrices: super::matrices::MatrixInterfaces,
    ports: super::messaging::PortInterfaces,
    urls: super::urls::UrlInterfaces,
    audio: super::audio::AudioInterfaces,
    text_tracks: super::media::TextTrackInterfaces,
    #[cfg(feature = "media")]
    mse: super::media::mse::Interfaces,
    wasm: super::wasm_api::WasmInterfaces,
    webgpu: super::webgpu::WebGpuInterfaces,
    webcodecs: super::webcodecs::WebCodecsInterfaces,
    offscreen: super::offscreen::OffscreenInterfaces,
    indexed_db: super::indexeddb::Prototypes,
    caches: super::caches::Prototypes,
    media_recorder: super::mediarecorder::MediaRecorderInterfaces,
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_object_function_symbol(
    build: &Builder,
    object_prototype: &ObjectHandle,
    function_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (ObjectHandle, Value, ObjectHandle) {
    for (key, native, length) in [
        ("hasOwnProperty", Native::ObjectHasOwnProperty, 1),
        ("isPrototypeOf", Native::ObjectIsPrototypeOf, 1),
        (
            "propertyIsEnumerable",
            Native::ObjectPropertyIsEnumerable,
            1,
        ),
        ("toString", Native::ObjectToString, 0),
        ("toLocaleString", Native::ObjectToLocaleString, 0),
        ("valueOf", Native::ObjectValueOf, 0),
        ("__defineGetter__", Native::ObjectDefineGetter, 2),
        ("__defineSetter__", Native::ObjectDefineSetter, 2),
        ("__lookupGetter__", Native::ObjectLookupGetter, 1),
        ("__lookupSetter__", Native::ObjectLookupSetter, 1),
    ] {
        build.method(object_prototype, key, native, length);
    }
    build.getter(
        object_prototype,
        "__proto__",
        Native::ObjectProtoGetter,
        Some(Native::ObjectProtoSetter),
    );
    let object = build.constructor(Native::ObjectConstructor, "Object", 1, object_prototype);
    for (key, native, length) in [
        ("create", Native::ObjectCreate, 2),
        ("defineProperty", Native::ObjectDefineProperty, 3),
        ("defineProperties", Native::ObjectDefineProperties, 2),
        ("getPrototypeOf", Native::ObjectGetPrototypeOf, 1),
        ("setPrototypeOf", Native::ObjectSetPrototypeOf, 2),
        ("getOwnPropertyNames", Native::ObjectGetOwnPropertyNames, 1),
        (
            "getOwnPropertySymbols",
            Native::ObjectGetOwnPropertySymbols,
            1,
        ),
        (
            "getOwnPropertyDescriptor",
            Native::ObjectGetOwnPropertyDescriptor,
            2,
        ),
        (
            "getOwnPropertyDescriptors",
            Native::ObjectGetOwnPropertyDescriptors,
            1,
        ),
        ("keys", Native::ObjectKeys, 1),
        ("values", Native::ObjectValues, 1),
        ("entries", Native::ObjectEntries, 1),
        ("assign", Native::ObjectAssign, 2),
        ("fromEntries", Native::ObjectFromEntries, 1),
        ("is", Native::ObjectIs, 2),
        ("freeze", Native::ObjectFreeze, 1),
        ("isFrozen", Native::ObjectIsFrozen, 1),
        ("seal", Native::ObjectSeal, 1),
        ("isSealed", Native::ObjectIsSealed, 1),
        ("preventExtensions", Native::ObjectPreventExtensions, 1),
        ("isExtensible", Native::ObjectIsExtensible, 1),
        ("hasOwn", Native::ObjectHasOwn, 2),
        (
            "groupBy",
            Native::Collection(super::collections::CollectionMethod::GroupBy(false)),
            2,
        ),
    ] {
        build.method(&object, key, native, length);
    }
    globals.push(("Object", Value::Object(object)));

    for (key, native, length) in [
        ("call", Native::FunctionCall, 1),
        ("apply", Native::FunctionApply, 2),
        ("bind", Native::FunctionBind, 1),
        ("toString", Native::FunctionToString, 0),
    ] {
        build.method(function_prototype, key, native, length);
    }
    function_prototype.borrow_mut().define(
        symbol_key!(hasInstance).to_string(),
        fixed(Value::Object(build.function(
            Native::FunctionHasInstance,
            "[Symbol.hasInstance]",
            1,
        ))),
    );
    // a function's length and name, which Function.prototype has as 0 and the empty string,
    // read-only but configurable
    for (key, value) in [
        ("length", Value::Number(0.0)),
        ("name", Value::String(String::new().into())),
    ] {
        function_prototype.borrow_mut().define(
            key.to_string(),
            Property {
                writable: false,
                ..Property::hidden(value)
            },
        );
    }
    let throw_type_error = build.function(Native::ThrowTypeError, "", 0);
    {
        let mut obj = throw_type_error.borrow_mut();
        obj.extensible = false;
        for (key, value) in [
            ("length", Value::Number(0.0)),
            ("name", Value::String(String::new().into())),
        ] {
            obj.define(
                key.to_string(),
                Property {
                    slot: Slot::Data(value),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
    }
    let throw_type_error = Value::Object(throw_type_error);
    for key in ["caller", "arguments"] {
        function_prototype.borrow_mut().define(
            key.to_string(),
            Property {
                slot: Slot::accessor(
                    Some(throw_type_error.clone()),
                    Some(throw_type_error.clone()),
                ),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
    }
    let function = build.constructor(
        Native::FunctionConstructor,
        "Function",
        1,
        function_prototype,
    );
    let function_ctor = function.clone();
    globals.push(("Function", Value::Object(function)));

    let symbol_prototype = plain(object_prototype);
    build.method(&symbol_prototype, "toString", Native::SymbolToString, 0);
    build.method(&symbol_prototype, "valueOf", Native::SymbolValueOf, 0);
    let symbol_to_primitive = build.function(Native::SymbolToPrimitive, "[Symbol.toPrimitive]", 1);
    symbol_prototype.borrow_mut().define(
        symbol_key!(toPrimitive).to_string(),
        Property {
            slot: Slot::Data(Value::Object(symbol_to_primitive)),
            enumerable: false,
            writable: false,
            configurable: true,
        },
    );
    build.getter(
        &symbol_prototype,
        "description",
        Native::SymbolDescription,
        None,
    );
    build.value(
        &symbol_prototype,
        symbol_key!(toStringTag),
        Value::String("Symbol".to_string().into()),
    );
    let symbol = build.constructor(Native::SymbolConstructor, "Symbol", 0, &symbol_prototype);
    build.method(&symbol, "for", Native::SymbolFor, 1);
    build.method(&symbol, "keyFor", Native::SymbolKeyFor, 1);
    for name in [
        "iterator",
        "asyncIterator",
        "hasInstance",
        "toPrimitive",
        "toStringTag",
        "species",
        "isConcatSpreadable",
        "unscopables",
        "match",
        "matchAll",
        "replace",
        "search",
        "split",
        "dispose",
        "asyncDispose",
    ] {
        symbol.borrow_mut().define(
            name.to_string(),
            fixed(Value::Symbol(
                format!("{SYMBOL_PREFIX}:Symbol.{name}").into(),
            )),
        );
    }
    globals.push(("Symbol", Value::Object(symbol)));
    (function_ctor, throw_type_error, symbol_prototype)
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_errors_and_primitives(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<PrimitiveIntrinsics> {
    let error_prototype = plain(object_prototype);
    build.value(
        &error_prototype,
        "name",
        Value::String("Error".to_string().into()),
    );
    build.value(
        &error_prototype,
        "message",
        Value::String(String::new().into()),
    );
    build.method(&error_prototype, "toString", Native::ErrorToString, 0);
    build.getter(
        &error_prototype,
        "stack",
        Native::ErrorStackGet,
        Some(Native::ErrorStackSet),
    );
    let error = build.constructor(
        Native::ErrorConstructor("Error"),
        "Error",
        1,
        &error_prototype,
    );
    build.method(
        &error,
        "captureStackTrace",
        Native::ErrorCaptureStackTrace,
        2,
    );
    build.method(&error, "isError", Native::ErrorIsError, 1);
    error.borrow_mut().define(
        "stackTraceLimit".to_string(),
        Property::data(Value::Number(super::debugger::STACK_FRAMES as f64)),
    );
    globals.push(("Error", Value::Object(error.clone())));
    let mut error_prototypes = Vec::new();
    for kind in [
        "TypeError",
        "RangeError",
        "SyntaxError",
        "ReferenceError",
        "EvalError",
        "URIError",
        "AggregateError",
        "SuppressedError",
    ] {
        let prototype = plain(&error_prototype);
        build.value(&prototype, "name", Value::String(kind.to_string().into()));
        build.value(&prototype, "message", Value::String(String::new().into()));
        let length = match kind {
            "AggregateError" => 2,
            "SuppressedError" => 3,
            _ => 1,
        };
        let constructor =
            build.constructor(Native::ErrorConstructor(kind), kind, length, &prototype);
        constructor.borrow_mut().set_prototype(Some(error.clone()));
        globals.push((kind, Value::Object(constructor)));
        error_prototypes.push(prototype);
    }
    let [
        type_error_prototype,
        range_error_prototype,
        syntax_error_prototype,
        reference_error_prototype,
        eval_error_prototype,
        uri_error_prototype,
        aggregate_error_prototype,
        suppressed_error_prototype,
    ]: [ObjectHandle; 8] = error_prototypes
        .try_into()
        .unwrap_or_else(|_| unreachable!("eight error kinds"));

    let dom_exception_prototype = plain(&error_prototype);
    let dom_exception = build.constructor(
        Native::DomExceptionConstructor,
        "DOMException",
        0,
        &dom_exception_prototype,
    );
    dom_exception
        .borrow_mut()
        .set_prototype(Some(build.function_prototype.clone()));
    for (_, constant, code) in DOM_EXCEPTION_CODES {
        for target in [&dom_exception, &dom_exception_prototype] {
            target
                .borrow_mut()
                .define(constant.to_string(), fixed(Value::Number(f64::from(*code))));
        }
    }
    build.value(
        &dom_exception_prototype,
        symbol_key!(toStringTag),
        Value::String("DOMException".into()),
    );
    globals.push(("DOMException", Value::Object(dom_exception)));

    let boolean_prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Boolean(false),
    ));
    build.method(&boolean_prototype, "toString", Native::BooleanToString, 0);
    build.method(&boolean_prototype, "valueOf", Native::BooleanValueOf, 0);
    let boolean = build.constructor(Native::BooleanConstructor, "Boolean", 1, &boolean_prototype);
    globals.push(("Boolean", Value::Object(boolean)));

    let number_prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Number(0.0),
    ));
    build.method(&number_prototype, "toString", Native::NumberToString, 1);
    build.method(&number_prototype, "valueOf", Native::NumberValueOf, 0);
    for (key, format, length) in [
        ("toFixed", super::numbers::NumberFormat::Fixed, 1),
        ("toPrecision", super::numbers::NumberFormat::Precision, 1),
        (
            "toExponential",
            super::numbers::NumberFormat::Exponential,
            1,
        ),
        ("toLocaleString", super::numbers::NumberFormat::Locale, 0),
    ] {
        build.method(&number_prototype, key, Native::NumberFormat(format), length);
    }
    let number = build.constructor(Native::NumberConstructor, "Number", 1, &number_prototype);
    let parse_int = Value::Object(build.function(Native::ParseInt, "parseInt", 2));
    let parse_float = Value::Object(build.function(Native::ParseFloat, "parseFloat", 1));
    build.value(&number, "parseInt", parse_int.clone());
    build.value(&number, "parseFloat", parse_float.clone());
    globals.push(("parseInt", parse_int));
    let eval_function = build.function(Native::Eval, "eval", 1);
    globals.push(("eval", Value::Object(eval_function.clone())));
    globals.push(("parseFloat", parse_float));
    for (name, native) in [
        ("encodeURI", Native::EncodeUri(false)),
        ("encodeURIComponent", Native::EncodeUri(true)),
        ("decodeURI", Native::DecodeUri(false)),
        ("decodeURIComponent", Native::DecodeUri(true)),
        ("escape", Native::Escape(true)),
        ("unescape", Native::Escape(false)),
    ] {
        globals.push((name, Value::Object(build.function(native, name, 1))));
    }
    let css = plain(object_prototype);
    build.method(&css, "escape", Native::CssEscape, 1);
    build.method(&css, "supports", Native::CssSupports, 1);
    build.method(&css, "registerProperty", Native::CssRegisterProperty, 1);
    let typed_om = super::typed_om::create(build, object_prototype, &css, globals);
    let highlights = super::highlights::create(build, object_prototype, &css, globals);
    css.borrow_mut().expose_members(&[]);
    let webgl = super::webgl::create(build, object_prototype, globals);
    globals.push(("CSS", Value::Object(css)));
    globals.push((
        "isNaN",
        Value::Object(build.function(Native::GlobalIsNaN, "isNaN", 1)),
    ));
    globals.push((
        "isFinite",
        Value::Object(build.function(Native::GlobalIsFinite, "isFinite", 1)),
    ));
    build.method(&number, "isFinite", Native::NumberIsFinite, 1);
    build.method(&number, "isInteger", Native::NumberIsInteger, 1);
    build.method(&number, "isSafeInteger", Native::NumberIsSafeInteger, 1);
    build.method(&number, "isNaN", Native::NumberIsNaN, 1);
    for (name, value) in [
        ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
        ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
        ("EPSILON", f64::EPSILON),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("NaN", f64::NAN),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
    ] {
        number
            .borrow_mut()
            .define(name.to_string(), fixed(Value::Number(value)));
    }
    globals.push(("Number", Value::Object(number)));

    let string_prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::String(JsStr::default()),
    ));
    build.method(&string_prototype, "toString", Native::StringToString, 0);
    build.method(&string_prototype, "valueOf", Native::StringToString, 0);
    for (key, method, length) in super::strings::STRING_METHODS {
        build.method(&string_prototype, key, Native::String(*method), *length);
    }
    let string = build.constructor(Native::StringConstructor, "String", 1, &string_prototype);
    build.method(&string, "fromCharCode", Native::StringFromCharCode, 1);
    build.method(&string, "fromCodePoint", Native::StringFromCodePoint, 1);
    build.method(&string, "raw", Native::StringRaw, 1);
    globals.push(("String", Value::Object(string)));

    Box::new(PrimitiveIntrinsics {
        error,
        error_prototype,
        type_error_prototype,
        range_error_prototype,
        syntax_error_prototype,
        reference_error_prototype,
        eval_error_prototype,
        uri_error_prototype,
        aggregate_error_prototype,
        suppressed_error_prototype,
        dom_exception_prototype,
        boolean_prototype,
        number_prototype,
        eval_function,
        string_prototype,
        typed_om,
        webgl,
        highlights,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_iterators_arrays_generators(
    build: &Builder,
    object_prototype: &ObjectHandle,
    function_prototype: &ObjectHandle,
    function_ctor: ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<IterArrayIntrinsics> {
    let iterator_prototype = plain(object_prototype);
    build.method(
        &iterator_prototype,
        symbol_key!(iterator),
        Native::IteratorSelf,
        0,
    );
    let async_iterator_prototype = plain(object_prototype);
    build.method(
        &async_iterator_prototype,
        symbol_key!(asyncIterator),
        Native::IteratorSelf,
        0,
    );

    let array_prototype = plain(object_prototype);
    array_prototype.borrow_mut().define(
        "length".to_string(),
        Property {
            slot: Slot::Data(Value::Number(0.0)),
            enumerable: false,
            writable: true,
            configurable: false,
        },
    );
    let array_values = Value::Object(build.function(Native::ArrayValues, "values", 0));
    build.value(&array_prototype, "values", array_values.clone());
    build.value(
        &array_prototype,
        symbol_key!(iterator),
        array_values.clone(),
    );
    build.method(&array_prototype, "keys", Native::ArrayKeys, 0);
    build.method(&array_prototype, "entries", Native::ArrayEntries, 0);
    for (key, method, length) in super::arrays::ARRAY_METHODS {
        build.method(&array_prototype, key, Native::Array(*method), *length);
    }
    let unscopables = new_object(JsObject::with_prototype(None, ObjectClass::Ordinary));
    for key in [
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ] {
        unscopables
            .borrow_mut()
            .define(key.to_string(), Property::data(Value::Bool(true)));
    }
    array_prototype.borrow_mut().define(
        symbol_key!(unscopables).to_string(),
        Property {
            slot: Slot::Data(Value::Object(unscopables)),
            enumerable: false,
            writable: false,
            configurable: true,
        },
    );
    let array = build.constructor(Native::ArrayConstructor, "Array", 1, &array_prototype);
    build.method(&array, "isArray", Native::ArrayIsArray, 1);
    let _ = (Builtin::NumberIsFinite, Builtin::ArrayIsArray);
    build.method(&array, "from", Native::ArrayFrom, 1);
    build.method(&array, "of", Native::ArrayOf, 0);
    build.getter(&array, symbol_key!(species), Native::IteratorSelf, None);
    build.method(
        &array,
        "fromAsync",
        Native::Promise(Rc::new(super::promises::PromiseFunction::FromAsync)),
        1,
    );
    let array_constructor = array.clone();
    globals.push(("Array", Value::Object(array)));

    let array_iterator_prototype = plain(&iterator_prototype);
    build.method(
        &array_iterator_prototype,
        "next",
        Native::ArrayIteratorNext,
        0,
    );
    build.value(
        &array_iterator_prototype,
        symbol_key!(toStringTag),
        Value::String("Array Iterator".into()),
    );

    let generator_prototype = plain(&iterator_prototype);
    build.method(&generator_prototype, "next", Native::GeneratorNext, 1);
    build.method(&generator_prototype, "return", Native::GeneratorReturn, 1);
    build.method(&generator_prototype, "throw", Native::GeneratorThrow, 1);
    build.value(
        &generator_prototype,
        symbol_key!(toStringTag),
        Value::String("Generator".to_string().into()),
    );
    let generator_function_prototype = plain(function_prototype);
    generator_function_prototype.borrow_mut().define(
        "prototype".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(generator_prototype.clone()))
        },
    );
    build.value(
        &generator_function_prototype,
        symbol_key!(toStringTag),
        Value::String("GeneratorFunction".into()),
    );
    let generator_function = build.constructor(
        Native::GeneratorFunctionConstructor,
        "GeneratorFunction",
        1,
        &generator_function_prototype,
    );
    generator_function
        .borrow_mut()
        .set_prototype(Some(function_ctor.clone()));
    generator_function_prototype.borrow_mut().define(
        "constructor".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(generator_function))
        },
    );

    build.method(
        &async_iterator_prototype,
        symbol_key!(asyncDispose),
        Native::Helper(super::iterator_helpers::HelperMember::AsyncDispose),
        0,
    );
    let async_generator_prototype = plain(&async_iterator_prototype);
    build.method(
        &async_generator_prototype,
        "next",
        Native::AsyncGeneratorNext,
        1,
    );
    build.method(
        &async_generator_prototype,
        "return",
        Native::AsyncGeneratorReturn,
        1,
    );
    build.method(
        &async_generator_prototype,
        "throw",
        Native::AsyncGeneratorThrow,
        1,
    );
    build.value(
        &async_generator_prototype,
        symbol_key!(toStringTag),
        Value::String("AsyncGenerator".to_string().into()),
    );
    let async_generator_function_prototype = plain(function_prototype);
    async_generator_function_prototype.borrow_mut().define(
        "prototype".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(async_generator_prototype.clone()))
        },
    );
    build.value(
        &async_generator_function_prototype,
        symbol_key!(toStringTag),
        Value::String("AsyncGeneratorFunction".into()),
    );
    let async_generator_function = build.constructor(
        Native::AsyncGeneratorFunctionConstructor,
        "AsyncGeneratorFunction",
        1,
        &async_generator_function_prototype,
    );
    async_generator_function
        .borrow_mut()
        .set_prototype(Some(function_ctor.clone()));
    async_generator_function_prototype.borrow_mut().define(
        "constructor".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(async_generator_function))
        },
    );
    let async_function_prototype = plain(function_prototype);
    build.value(
        &async_function_prototype,
        symbol_key!(toStringTag),
        Value::String("AsyncFunction".to_string().into()),
    );
    let async_function = build.constructor(
        Native::AsyncFunctionConstructor,
        "AsyncFunction",
        1,
        &async_function_prototype,
    );
    async_function
        .borrow_mut()
        .set_prototype(Some(function_ctor));
    async_function_prototype.borrow_mut().define(
        "constructor".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(async_function))
        },
    );

    Box::new(IterArrayIntrinsics {
        iterator_prototype,
        async_iterator_prototype,
        array_prototype,
        array_constructor,
        array_values,
        array_iterator_prototype,
        generator_prototype,
        generator_function_prototype,
        async_generator_prototype,
        async_generator_function_prototype,
        async_function_prototype,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_promise_regexp_builtins(
    build: &Builder,
    object_prototype: &ObjectHandle,
    iterator_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<PromiseRegExpIntrinsics> {
    let promise_prototype = plain(object_prototype);
    build.value(
        &promise_prototype,
        symbol_key!(toStringTag),
        Value::String("Promise".to_string().into()),
    );
    use super::promises::PromiseFunction as P;
    let promise_native = |function| Native::Promise(Rc::new(function));
    for (key, function, length) in [
        ("then", P::Then, 2),
        ("catch", P::Catch, 1),
        ("finally", P::Finally, 1),
    ] {
        build.method(&promise_prototype, key, promise_native(function), length);
    }
    let promise_constructor = build.constructor(
        promise_native(P::Constructor),
        "Promise",
        1,
        &promise_prototype,
    );
    for (key, function, length) in [
        ("resolve", P::Resolve, 1),
        ("reject", P::Reject, 1),
        ("all", P::Combinator(super::promises::Combinator::All), 1),
        (
            "allSettled",
            P::Combinator(super::promises::Combinator::AllSettled),
            1,
        ),
        (
            "allKeyed",
            P::Combinator(super::promises::Combinator::AllKeyed),
            1,
        ),
        (
            "allSettledKeyed",
            P::Combinator(super::promises::Combinator::AllSettledKeyed),
            1,
        ),
        ("any", P::Combinator(super::promises::Combinator::Any), 1),
        ("race", P::Combinator(super::promises::Combinator::Race), 1),
        ("withResolvers", P::WithResolvers, 0),
        ("try", P::Try, 1),
    ] {
        build.method(&promise_constructor, key, promise_native(function), length);
    }
    build.getter(
        &promise_constructor,
        symbol_key!(species),
        promise_native(P::Species),
        None,
    );
    globals.push(("Promise", Value::Object(promise_constructor.clone())));
    let regexp_string_iterator_prototype = plain(iterator_prototype);
    build.method(
        &regexp_string_iterator_prototype,
        "next",
        Native::RegExp(super::regexp::RegExpMethod::MatchAllNext),
        0,
    );
    build.value(
        &regexp_string_iterator_prototype,
        symbol_key!(toStringTag),
        Value::String("RegExp String Iterator".to_string().into()),
    );
    let regexp_prototype = plain(object_prototype);
    for (key, method, length) in super::regexp::REGEXP_METHODS {
        build.method(&regexp_prototype, key, Native::RegExp(*method), *length);
    }
    for (key, method) in super::regexp::REGEXP_GETTERS {
        build.getter(&regexp_prototype, key, Native::RegExp(*method), None);
    }
    let regexp = build.constructor(
        Native::RegExp(super::regexp::RegExpMethod::Constructor),
        "RegExp",
        2,
        &regexp_prototype,
    );
    build.getter(
        &regexp,
        symbol_key!(species),
        Native::RegExp(super::regexp::RegExpMethod::Species),
        None,
    );
    build.method(&regexp, "escape", Native::RegExpEscape, 1);
    for (key, part) in super::regexp::REGEXP_STATICS {
        let of = |method: fn(super::regexp::MatchPart) -> _| Native::RegExp(method(*part));
        let getter = of(super::regexp::RegExpMethod::LastMatch);
        let setter = of(super::regexp::RegExpMethod::SetLastMatch);
        build.getter(&regexp, key, getter, Some(setter));
    }
    let regexp_constructor = regexp.clone();
    globals.push(("RegExp", Value::Object(regexp)));

    let math = plain(object_prototype);
    for (key, function, length) in super::numbers::MATH_FUNCTIONS {
        build.method(&math, key, Native::Math(*function), *length);
    }
    for (key, value) in super::numbers::MATH_CONSTANTS {
        math.borrow_mut()
            .define(key.to_string(), fixed(Value::Number(*value)));
    }
    build.value(
        &math,
        symbol_key!(toStringTag),
        Value::String("Math".into()),
    );
    globals.push(("Math", Value::Object(math)));

    let json = plain(object_prototype);
    build.method(&json, "parse", Native::JsonParse, 2);
    build.method(&json, "stringify", Native::JsonStringify, 3);
    build.method(&json, "rawJSON", Native::JsonRawJson, 1);
    build.method(&json, "isRawJSON", Native::JsonIsRawJson, 1);
    build.value(
        &json,
        symbol_key!(toStringTag),
        Value::String("JSON".into()),
    );
    globals.push(("JSON", Value::Object(json)));

    let atomics = plain(object_prototype);
    for (key, op, length) in super::atomics::ATOMICS_METHODS {
        build.method(&atomics, key, Native::Atomics(*op), *length);
    }
    build.value(
        &atomics,
        symbol_key!(toStringTag),
        Value::String("Atomics".into()),
    );
    globals.push(("Atomics", Value::Object(atomics)));

    let console = plain(object_prototype);
    build.value(
        &console,
        symbol_key!(toStringTag),
        Value::String("console".into()),
    );
    for (key, method) in super::console::CONSOLE_METHODS {
        build.method(&console, key, Native::Console(*method), 0);
    }
    globals.push(("console", Value::Object(console)));

    Box::new(PromiseRegExpIntrinsics {
        promise_prototype,
        promise_constructor,
        regexp_prototype,
        regexp_constructor,
        regexp_string_iterator_prototype,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_collections_and_dates(
    build: &Builder,
    object_prototype: &ObjectHandle,
    iterator_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<CollectionDateIntrinsics> {
    use super::collections::{CollectionKind, CollectionMethod as C, IterationKind};
    let collection_iterator_prototype = plain(iterator_prototype);
    build.method(
        &collection_iterator_prototype,
        "next",
        Native::Collection(C::CursorNext),
        0,
    );
    build.value(
        &collection_iterator_prototype,
        symbol_key!(toStringTag),
        Value::String("Map Iterator".into()),
    );
    let set_iterator_prototype = plain(iterator_prototype);
    build.method(
        &set_iterator_prototype,
        "next",
        Native::Collection(C::CursorNext),
        0,
    );
    build.value(
        &set_iterator_prototype,
        symbol_key!(toStringTag),
        Value::String("Set Iterator".into()),
    );
    let string_iterator_prototype = plain(iterator_prototype);
    build.method(
        &string_iterator_prototype,
        "next",
        Native::ArrayIteratorNext,
        0,
    );
    build.value(
        &string_iterator_prototype,
        symbol_key!(toStringTag),
        Value::String("String Iterator".into()),
    );

    let map_prototype = plain(object_prototype);
    for (key, method, length) in [
        ("get", C::Get(CollectionKind::Map), 1),
        ("set", C::Set(CollectionKind::Map), 2),
        ("has", C::Has(CollectionKind::Map), 1),
        ("delete", C::Delete(CollectionKind::Map), 1),
        ("clear", C::Clear(CollectionKind::Map), 0),
        ("forEach", C::ForEach(CollectionKind::Map), 1),
        (
            "keys",
            C::Iterate(CollectionKind::Map, IterationKind::Keys),
            0,
        ),
        (
            "values",
            C::Iterate(CollectionKind::Map, IterationKind::Values),
            0,
        ),
        ("getOrInsert", C::GetOrInsert(CollectionKind::Map), 2),
        (
            "getOrInsertComputed",
            C::GetOrInsertComputed(CollectionKind::Map),
            2,
        ),
    ] {
        build.method(&map_prototype, key, Native::Collection(method), length);
    }
    let map_entries = Value::Object(build.function(
        Native::Collection(C::Iterate(CollectionKind::Map, IterationKind::Entries)),
        "entries",
        0,
    ));
    build.value(&map_prototype, "entries", map_entries.clone());
    build.value(&map_prototype, symbol_key!(iterator), map_entries);
    build.getter(
        &map_prototype,
        "size",
        Native::Collection(C::Size(CollectionKind::Map)),
        None,
    );
    build.value(
        &map_prototype,
        symbol_key!(toStringTag),
        Value::String("Map".into()),
    );
    let map = build.constructor(
        Native::Collection(C::Constructor(CollectionKind::Map)),
        "Map",
        0,
        &map_prototype,
    );
    build.getter(&map, symbol_key!(species), Native::IteratorSelf, None);
    build.method(&map, "groupBy", Native::Collection(C::GroupBy(true)), 2);
    globals.push(("Map", Value::Object(map)));

    let set_prototype = plain(object_prototype);
    for (key, method, length) in [
        ("add", C::Add(CollectionKind::Set), 1),
        ("has", C::Has(CollectionKind::Set), 1),
        ("delete", C::Delete(CollectionKind::Set), 1),
        ("clear", C::Clear(CollectionKind::Set), 0),
        ("forEach", C::ForEach(CollectionKind::Set), 1),
        (
            "entries",
            C::Iterate(CollectionKind::Set, IterationKind::Entries),
            0,
        ),
        ("union", C::Union, 1),
        ("intersection", C::Intersection, 1),
        ("difference", C::Difference, 1),
        ("symmetricDifference", C::SymmetricDifference, 1),
        ("isSubsetOf", C::IsSubsetOf, 1),
        ("isSupersetOf", C::IsSupersetOf, 1),
        ("isDisjointFrom", C::IsDisjointFrom, 1),
    ] {
        build.method(&set_prototype, key, Native::Collection(method), length);
    }
    let set_values = Value::Object(build.function(
        Native::Collection(C::Iterate(CollectionKind::Set, IterationKind::Values)),
        "values",
        0,
    ));
    build.value(&set_prototype, "values", set_values.clone());
    build.value(&set_prototype, "keys", set_values.clone());
    build.value(&set_prototype, symbol_key!(iterator), set_values);
    build.getter(
        &set_prototype,
        "size",
        Native::Collection(C::Size(CollectionKind::Set)),
        None,
    );
    build.value(
        &set_prototype,
        symbol_key!(toStringTag),
        Value::String("Set".into()),
    );
    let set = build.constructor(
        Native::Collection(C::Constructor(CollectionKind::Set)),
        "Set",
        0,
        &set_prototype,
    );
    build.getter(&set, symbol_key!(species), Native::IteratorSelf, None);
    globals.push(("Set", Value::Object(set)));

    let weak_map_prototype = plain(object_prototype);
    for (key, method, length) in [
        ("get", C::Get(CollectionKind::WeakMap), 1),
        ("set", C::Set(CollectionKind::WeakMap), 2),
        ("has", C::Has(CollectionKind::WeakMap), 1),
        ("delete", C::Delete(CollectionKind::WeakMap), 1),
        ("getOrInsert", C::GetOrInsert(CollectionKind::WeakMap), 2),
        (
            "getOrInsertComputed",
            C::GetOrInsertComputed(CollectionKind::WeakMap),
            2,
        ),
    ] {
        build.method(&weak_map_prototype, key, Native::Collection(method), length);
    }
    build.value(
        &weak_map_prototype,
        symbol_key!(toStringTag),
        Value::String("WeakMap".into()),
    );
    let weak_map = build.constructor(
        Native::Collection(C::Constructor(CollectionKind::WeakMap)),
        "WeakMap",
        0,
        &weak_map_prototype,
    );
    globals.push(("WeakMap", Value::Object(weak_map)));

    let weak_set_prototype = plain(object_prototype);
    for (key, method, length) in [
        ("add", C::Add(CollectionKind::WeakSet), 1),
        ("has", C::Has(CollectionKind::WeakSet), 1),
        ("delete", C::Delete(CollectionKind::WeakSet), 1),
    ] {
        build.method(&weak_set_prototype, key, Native::Collection(method), length);
    }
    build.value(
        &weak_set_prototype,
        symbol_key!(toStringTag),
        Value::String("WeakSet".into()),
    );
    let weak_set = build.constructor(
        Native::Collection(C::Constructor(CollectionKind::WeakSet)),
        "WeakSet",
        0,
        &weak_set_prototype,
    );
    globals.push(("WeakSet", Value::Object(weak_set)));

    let weak_ref_prototype = plain(object_prototype);
    build.method(
        &weak_ref_prototype,
        "deref",
        Native::Collection(C::WeakRefDeref),
        0,
    );
    build.value(
        &weak_ref_prototype,
        symbol_key!(toStringTag),
        Value::String("WeakRef".into()),
    );
    let weak_ref = build.constructor(
        Native::Collection(C::WeakRefConstructor),
        "WeakRef",
        1,
        &weak_ref_prototype,
    );
    globals.push(("WeakRef", Value::Object(weak_ref)));
    let registry_prototype = plain(object_prototype);
    build.method(
        &registry_prototype,
        "register",
        Native::Collection(C::Register),
        2,
    );
    build.method(
        &registry_prototype,
        "unregister",
        Native::Collection(C::Unregister),
        1,
    );
    build.value(
        &registry_prototype,
        symbol_key!(toStringTag),
        Value::String("FinalizationRegistry".into()),
    );
    let registry = build.constructor(
        Native::Collection(C::RegistryConstructor),
        "FinalizationRegistry",
        1,
        &registry_prototype,
    );
    globals.push(("FinalizationRegistry", Value::Object(registry)));
    globals.push((
        "reportError",
        Value::Object(build.function(Native::ReportError, "reportError", 1)),
    ));

    let date_prototype = plain(object_prototype);
    for (key, method, length) in super::dates::DATE_METHODS {
        build.method(&date_prototype, key, Native::Date(*method), *length);
    }
    date_prototype.borrow_mut().define(
        symbol_key!(toPrimitive).to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::Object(build.function(
                Native::Date(super::dates::DateMethod::ToPrimitive),
                "[Symbol.toPrimitive]",
                1,
            )))
        },
    );
    let date = build.constructor(
        Native::Date(super::dates::DateMethod::Constructor),
        "Date",
        7,
        &date_prototype,
    );
    build.method(&date, "now", Native::Date(super::dates::DateMethod::Now), 0);
    build.method(
        &date,
        "parse",
        Native::Date(super::dates::DateMethod::Parse),
        1,
    );
    build.method(&date, "UTC", Native::Date(super::dates::DateMethod::Utc), 7);
    globals.push(("Date", Value::Object(date)));
    let temporal = super::temporal::create(build, object_prototype, &date_prototype, globals);

    Box::new(CollectionDateIntrinsics {
        collection_iterator_prototype,
        set_iterator_prototype,
        string_iterator_prototype,
        map_prototype,
        set_prototype,
        weak_map_prototype,
        weak_set_prototype,
        weak_ref_prototype,
        registry_prototype,
        date_prototype,
        temporal,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_typed_buffers_and_codecs(
    build: &Builder,
    object_prototype: &ObjectHandle,
    array_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<TypedBufferIntrinsics> {
    use super::typed::{ELEMENT_KINDS, TYPED_METHODS, TypedMethod as T, VIEW_ACCESSORS};
    let typed_prototype = plain(object_prototype);
    for (key, method, length) in TYPED_METHODS {
        build.method(&typed_prototype, key, Native::Typed(*method), *length);
    }
    if let Some(array_to_string) = array_prototype.borrow().get("toString").cloned() {
        build.value(&typed_prototype, "toString", array_to_string);
    }
    let typed_values = Value::Object(build.function(Native::Typed(T::Values), "values", 0));
    build.value(&typed_prototype, "values", typed_values.clone());
    build.value(&typed_prototype, symbol_key!(iterator), typed_values);
    for (key, method) in [
        ("buffer", T::Buffer),
        ("byteLength", T::ByteLength),
        ("byteOffset", T::ByteOffset),
        ("length", T::Length),
        (symbol_key!(toStringTag), T::ToStringTag),
    ] {
        build.getter(&typed_prototype, key, Native::Typed(method), None);
    }
    let typed_constructor = build.constructor(
        Native::Typed(T::AbstractConstructor),
        "TypedArray",
        0,
        &typed_prototype,
    );
    build.method(&typed_constructor, "from", Native::Typed(T::From), 1);
    build.method(&typed_constructor, "of", Native::Typed(T::Of), 0);
    build.getter(
        &typed_constructor,
        symbol_key!(species),
        Native::IteratorSelf,
        None,
    );
    let mut typed_prototypes = Vec::new();
    let mut typed_constructors = Vec::new();
    for (kind, name) in ELEMENT_KINDS {
        let prototype = plain(&typed_prototype);
        prototype.borrow_mut().define(
            "BYTES_PER_ELEMENT".to_string(),
            fixed(Value::Number(kind.size() as f64)),
        );
        let constructor =
            build.constructor(Native::Typed(T::Constructor(*kind)), name, 3, &prototype);
        constructor
            .borrow_mut()
            .set_prototype(Some(typed_constructor.clone()));
        constructor.borrow_mut().define(
            "BYTES_PER_ELEMENT".to_string(),
            fixed(Value::Number(kind.size() as f64)),
        );
        if *kind == super::typed::ElementKind::Uint8 {
            use super::base64::TextMethod as X;
            for (target, key, method, length) in [
                (&prototype, "toBase64", X::ToBase64, 0),
                (&prototype, "toHex", X::ToHex, 0),
                (&prototype, "setFromBase64", X::SetFromBase64, 1),
                (&prototype, "setFromHex", X::SetFromHex, 1),
                (&constructor, "fromBase64", X::FromBase64, 1),
                (&constructor, "fromHex", X::FromHex, 1),
            ] {
                build.method(target, key, Native::Typed(T::Text(method)), length);
            }
        }
        typed_constructors.push(constructor.clone());
        globals.push((name, Value::Object(constructor)));
        typed_prototypes.push(prototype);
    }
    let array_buffer_prototype = plain(object_prototype);
    build.getter(
        &array_buffer_prototype,
        "byteLength",
        Native::Typed(T::BufferByteLength),
        None,
    );
    build.method(
        &array_buffer_prototype,
        "slice",
        Native::Typed(T::BufferSlice),
        2,
    );
    for (key, member) in [
        ("maxByteLength", T::BufferMaxByteLength),
        ("resizable", T::BufferResizable),
        ("detached", T::BufferDetached),
        ("immutable", T::BufferImmutable),
    ] {
        build.getter(&array_buffer_prototype, key, Native::Typed(member), None);
    }
    for (key, member, length) in [
        ("resize", T::BufferResize, 1),
        ("transfer", T::BufferTransfer(true), 0),
        ("transferToFixedLength", T::BufferTransfer(false), 0),
        ("transferToImmutable", T::BufferTransferImmutable, 0),
        ("sliceToImmutable", T::BufferSliceImmutable, 2),
    ] {
        build.method(&array_buffer_prototype, key, Native::Typed(member), length);
    }
    build.value(
        &array_buffer_prototype,
        symbol_key!(toStringTag),
        Value::String("ArrayBuffer".into()),
    );
    let array_buffer = build.constructor(
        Native::Typed(T::BufferConstructor),
        "ArrayBuffer",
        1,
        &array_buffer_prototype,
    );
    build.method(&array_buffer, "isView", Native::Typed(T::BufferIsView), 1);
    build.getter(
        &array_buffer,
        symbol_key!(species),
        Native::IteratorSelf,
        None,
    );
    let array_buffer_constructor = array_buffer.clone();
    globals.push(("ArrayBuffer", Value::Object(array_buffer)));

    let shared_array_buffer_prototype = plain(object_prototype);
    for (key, member) in [
        ("byteLength", T::SharedBufferByteLength),
        ("maxByteLength", T::SharedBufferMaxByteLength),
        ("growable", T::SharedBufferGrowable),
    ] {
        build.getter(
            &shared_array_buffer_prototype,
            key,
            Native::Typed(member),
            None,
        );
    }
    for (key, member, length) in [
        ("grow", T::SharedBufferGrow, 1),
        ("slice", T::SharedBufferSlice, 2),
    ] {
        build.method(
            &shared_array_buffer_prototype,
            key,
            Native::Typed(member),
            length,
        );
    }
    build.value(
        &shared_array_buffer_prototype,
        symbol_key!(toStringTag),
        Value::String("SharedArrayBuffer".into()),
    );
    let shared_array_buffer = build.constructor(
        Native::Typed(T::SharedBufferConstructor),
        "SharedArrayBuffer",
        1,
        &shared_array_buffer_prototype,
    );
    build.getter(
        &shared_array_buffer,
        symbol_key!(species),
        Native::IteratorSelf,
        None,
    );
    let shared_array_buffer_constructor = shared_array_buffer.clone();
    globals.push(("SharedArrayBuffer", Value::Object(shared_array_buffer)));
    let data_view_prototype = plain(object_prototype);
    for (key, method) in [
        ("buffer", T::ViewBuffer),
        ("byteLength", T::ViewByteLength),
        ("byteOffset", T::ViewByteOffset),
    ] {
        build.getter(&data_view_prototype, key, Native::Typed(method), None);
    }
    for (name, kind) in VIEW_ACCESSORS {
        build.method(
            &data_view_prototype,
            &format!("get{name}"),
            Native::Typed(T::ViewGet(*kind)),
            1,
        );
        build.method(
            &data_view_prototype,
            &format!("set{name}"),
            Native::Typed(T::ViewSet(*kind)),
            2,
        );
    }
    build.value(
        &data_view_prototype,
        symbol_key!(toStringTag),
        Value::String("DataView".into()),
    );
    let data_view = build.constructor(
        Native::Typed(T::ViewConstructor),
        "DataView",
        1,
        &data_view_prototype,
    );
    globals.push(("DataView", Value::Object(data_view)));

    let bigint_prototype = plain(object_prototype);
    build.method(&bigint_prototype, "toString", Native::BigIntToString, 0);
    build.method(
        &bigint_prototype,
        "toLocaleString",
        Native::BigIntToLocaleString,
        0,
    );
    build.method(&bigint_prototype, "valueOf", Native::BigIntValueOf, 0);
    build.value(
        &bigint_prototype,
        symbol_key!(toStringTag),
        Value::String("BigInt".into()),
    );
    let bigint = build.constructor(Native::BigIntCall, "BigInt", 1, &bigint_prototype);
    build.method(&bigint, "asIntN", Native::BigIntAsN(true), 2);
    build.method(&bigint, "asUintN", Native::BigIntAsN(false), 2);
    globals.push(("BigInt", Value::Object(bigint)));

    use super::encoding::CodecMethod as E;
    let text_encoder_prototype = plain(object_prototype);
    build.value(
        &text_encoder_prototype,
        symbol_key!(toStringTag),
        Value::String("TextEncoder".into()),
    );
    build.method(
        &text_encoder_prototype,
        "encode",
        Native::Codec(E::Encode),
        0,
    );
    build.method(
        &text_encoder_prototype,
        "encodeInto",
        Native::Codec(E::EncodeInto),
        2,
    );
    build.getter(
        &text_encoder_prototype,
        "encoding",
        Native::Codec(E::EncoderEncoding),
        None,
    );
    let text_encoder = build.constructor(
        Native::Codec(E::EncoderConstructor),
        "TextEncoder",
        0,
        &text_encoder_prototype,
    );
    globals.push(("TextEncoder", Value::Object(text_encoder)));
    let text_decoder_prototype = plain(object_prototype);
    build.value(
        &text_decoder_prototype,
        symbol_key!(toStringTag),
        Value::String("TextDecoder".into()),
    );
    build.method(
        &text_decoder_prototype,
        "decode",
        Native::Codec(E::Decode),
        0,
    );
    for (key, method) in [
        ("encoding", E::DecoderEncoding),
        ("fatal", E::DecoderFatal),
        ("ignoreBOM", E::DecoderIgnoreBom),
    ] {
        build.getter(&text_decoder_prototype, key, Native::Codec(method), None);
    }
    let text_decoder = build.constructor(
        Native::Codec(E::DecoderConstructor),
        "TextDecoder",
        0,
        &text_decoder_prototype,
    );
    globals.push(("TextDecoder", Value::Object(text_decoder)));

    Box::new(TypedBufferIntrinsics {
        typed_prototypes,
        typed_constructors,
        array_buffer_prototype,
        array_buffer_constructor,
        shared_array_buffer_prototype,
        shared_array_buffer_constructor,
        data_view_prototype,
        bigint_prototype,
        text_encoder_prototype,
        text_decoder_prototype,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_intl_and_hosts(
    build: &Builder,
    object_prototype: &ObjectHandle,
    iterator_prototype: &ObjectHandle,
    dom_exception_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<IntlHostIntrinsics> {
    use super::intl::IntlMethod as I;
    let intl = plain(object_prototype);
    build.value(
        &intl,
        symbol_key!(toStringTag),
        Value::String("Intl".into()),
    );
    build.method(
        &intl,
        "getCanonicalLocales",
        Native::Intl(Rc::new(I::GetCanonicalLocales)),
        1,
    );
    let mut intl_prototypes = Vec::new();
    for (name, constructor, extra) in [
        ("NumberFormat", I::NumberFormatConstructor, "format"),
        ("DateTimeFormat", I::DateTimeFormatConstructor, "format"),
        ("Collator", I::CollatorConstructor, "compare"),
        ("PluralRules", I::PluralRulesConstructor, "select"),
        (
            "RelativeTimeFormat",
            I::RelativeTimeFormatConstructor,
            "format",
        ),
        ("ListFormat", I::ListFormatConstructor, "format"),
    ] {
        let prototype = plain(object_prototype);
        match (name, extra) {
            ("NumberFormat" | "DateTimeFormat", _) => build.getter(
                &prototype,
                "format",
                Native::Intl(Rc::new(I::FormatGetter)),
                None,
            ),
            ("Collator", _) => build.getter(
                &prototype,
                "compare",
                Native::Intl(Rc::new(I::CompareGetter)),
                None,
            ),
            ("PluralRules", _) => {
                build.method(&prototype, "select", Native::Intl(Rc::new(I::Select)), 1);
                build.method(
                    &prototype,
                    "selectRange",
                    Native::Intl(Rc::new(I::SelectRange)),
                    2,
                )
            }
            ("ListFormat", _) => {
                build.method(
                    &prototype,
                    "format",
                    Native::Intl(Rc::new(I::ListFormat)),
                    1,
                );
                build.method(
                    &prototype,
                    "formatToParts",
                    Native::Intl(Rc::new(I::ListFormatToParts)),
                    1,
                );
            }
            _ => {
                build.method(
                    &prototype,
                    "format",
                    Native::Intl(Rc::new(I::RelativeFormat)),
                    2,
                );
                build.method(
                    &prototype,
                    "formatToParts",
                    Native::Intl(Rc::new(I::RelativeFormatToParts)),
                    2,
                );
            }
        }
        if name == "NumberFormat" {
            build.method(
                &prototype,
                "formatToParts",
                Native::Intl(Rc::new(I::FormatNumberToParts)),
                1,
            );
            build.method(
                &prototype,
                "formatRange",
                Native::Intl(Rc::new(I::FormatNumberRange)),
                2,
            );
            build.method(
                &prototype,
                "formatRangeToParts",
                Native::Intl(Rc::new(I::FormatNumberRangeToParts)),
                2,
            );
        }
        if name == "DateTimeFormat" {
            build.method(
                &prototype,
                "formatToParts",
                Native::Intl(Rc::new(I::FormatDateToParts)),
                1,
            );
            build.method(
                &prototype,
                "formatRange",
                Native::Intl(Rc::new(I::FormatDateRange)),
                2,
            );
            build.method(
                &prototype,
                "formatRangeToParts",
                Native::Intl(Rc::new(I::FormatDateRangeToParts)),
                2,
            );
        }
        build.method(
            &prototype,
            "resolvedOptions",
            Native::Intl(Rc::new(I::ResolvedOptions)),
            0,
        );
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(format!("Intl.{name}").into()),
        );
        let function = build.constructor(Native::Intl(Rc::new(constructor)), name, 0, &prototype);
        build.method(
            &function,
            "supportedLocalesOf",
            Native::Intl(Rc::new(I::SupportedLocalesOf(name))),
            1,
        );
        intl.borrow_mut()
            .define(name.to_string(), Property::hidden(Value::Object(function)));
        intl_prototypes.push(prototype);
    }
    let mut hosts = HashMap::default();
    for name in HOST_INTERFACES.iter().chain(super::svg_dom::INTERFACES) {
        let prototype = match *name {
            "RadioNodeList" => plain(&hosts["NodeList"]),
            "HTMLFormControlsCollection" | "HTMLOptionsCollection" => {
                plain(&hosts["HTMLCollection"])
            }
            _ => plain(object_prototype),
        };
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String((*name).into()),
        );
        let constructor = build.constructor(Native::IllegalConstructor, name, 0, &prototype);
        globals.push((name, Value::Object(constructor)));
        hosts.insert(*name, prototype);
    }
    let transfer = plain(object_prototype);
    build.value(
        &transfer,
        symbol_key!(toStringTag),
        Value::String("DataTransfer".into()),
    );
    let constructor = build.constructor(
        Native::DataTransferConstructor,
        "DataTransfer",
        0,
        &transfer,
    );
    globals.push(("DataTransfer", Value::Object(constructor)));
    super::transfer::define_members(
        build,
        &transfer,
        &hosts["DataTransferItemList"],
        &hosts["DataTransferItem"],
    );
    hosts.insert("DataTransfer", transfer);
    let entry = super::transfer::file_entry_prototype(build, object_prototype);
    hosts.insert(super::transfer::FILE_ENTRY, entry);
    for name in [
        "CanvasRenderingContext2D",
        "OffscreenCanvasRenderingContext2D",
    ] {
        super::canvas::define_context_members(build, &hosts[name]);
    }
    super::internals::define_members(build, &hosts["ElementInternals"], &hosts["CustomStateSet"]);
    super::svg_dom::define_members(build, &hosts);
    for interface in ["HTMLCollection", "HTMLAllCollection"] {
        let length = Native::HtmlCollectionLength;
        build.getter(&hosts[interface], "length", length, None);
    }
    for (interface, name) in [
        ("HTMLOptionsCollection", "length"),
        ("HTMLOptionsCollection", "selectedIndex"),
        ("RadioNodeList", "value"),
        ("History", "scrollRestoration"),
    ] {
        build.getter(
            &hosts[interface],
            name,
            Native::HostGetter(interface, name),
            Some(Native::HostSetter(interface, name)),
        );
    }
    for name in NAVIGATOR_GETTERS {
        build.getter(
            &hosts["Navigator"],
            name,
            Native::NavigatorGetter(name),
            None,
        );
    }
    let headers_proto = plain(object_prototype);
    build.value(
        &headers_proto,
        symbol_key!(toStringTag),
        Value::String("Headers".into()),
    );
    for (name, member, length) in [
        ("append", super::HeadersMember::Append, 2),
        ("delete", super::HeadersMember::Delete, 1),
        ("get", super::HeadersMember::Get, 1),
        ("getSetCookie", super::HeadersMember::GetSetCookie, 0),
        ("has", super::HeadersMember::Has, 1),
        ("keys", super::HeadersMember::Keys, 0),
        ("values", super::HeadersMember::Values, 0),
        ("forEach", super::HeadersMember::ForEach, 1),
        ("set", super::HeadersMember::Set, 2),
    ] {
        build.method(&headers_proto, name, Native::Headers(member), length);
    }
    let entries_fn =
        Value::Object(build.function(Native::Headers(super::HeadersMember::Entries), "entries", 0));
    headers_proto
        .borrow_mut()
        .define("entries".to_string(), Property::hidden(entries_fn.clone()));
    headers_proto.borrow_mut().define(
        symbol_key!(iterator).to_string(),
        Property::hidden(entries_fn),
    );
    hosts.insert("Headers", headers_proto);
    for (interface, parent) in HOST_CLASSES {
        let proto = hosts
            .entry(interface)
            .or_insert_with(|| plain(object_prototype))
            .clone();
        if let Some(parent) = parent {
            proto
                .borrow_mut()
                .set_prototype(Some(hosts[parent].clone()));
        }
        build.value(
            &proto,
            symbol_key!(toStringTag),
            Value::String((*interface).into()),
        );
        let constructor = build.constructor(
            Native::HostConstructor(interface),
            interface,
            host_constructor_length(interface),
            &proto,
        );
        if *interface == "Response" {
            for (name, made) in [
                ("error", super::Builtin::ResponseErrorConstructor),
                ("json", super::Builtin::ResponseJsonConstructor),
                ("redirect", super::Builtin::ResponseRedirectConstructor),
            ] {
                build.value(&constructor, name, Value::builtin(made));
            }
        }
        globals.push((interface, Value::Object(constructor)));
    }
    for (interface, methods) in HOST_METHODS {
        for (name, length) in *methods {
            build.method(
                &hosts[interface],
                name,
                Native::HostMethod(interface, name),
                *length,
            );
        }
    }
    build.method(
        &hosts["CSSStyleDeclaration"],
        symbol_key!(iterator),
        Native::ArrayValues,
        0,
    );
    let form_data = &hosts["FormData"];
    let entries = form_data
        .borrow()
        .get("entries")
        .cloned()
        .expect("entries was just defined");
    form_data
        .borrow_mut()
        .define(symbol_key!(iterator).to_string(), Property::hidden(entries));
    hosts.insert("DOMException", dom_exception_prototype.clone());
    for (interface, names) in HOST_GETTERS {
        for name in *names {
            build.getter(
                &hosts[interface],
                name,
                Native::HostGetter(interface, name),
                None,
            );
        }
    }
    for (interface, names) in RECORDS {
        super::records::define_attributes(build, &hosts[interface], interface, names);
    }
    build.method(
        &hosts["IdleDeadline"],
        "timeRemaining",
        Native::Window(super::geometry::WindowMethod::IdleTimeRemaining),
        0,
    );
    build.method(
        &hosts["CaretPosition"],
        "getClientRect",
        Native::CaretRect,
        0,
    );
    super::attributes::define_members(build, &hosts["Attr"], &hosts["NamedNodeMap"]);
    for (interface, names) in [
        (
            "Screen",
            &[
                "availWidth",
                "availHeight",
                "width",
                "height",
                "colorDepth",
                "pixelDepth",
                "availLeft",
                "availTop",
                "orientation",
                "isExtended",
            ][..],
        ),
        ("ScreenOrientation", &["angle", "type"]),
    ] {
        for name in names {
            build.getter(
                &hosts[interface],
                name,
                Native::Window(super::geometry::WindowMethod::Screen(name)),
                None,
            );
        }
    }
    for (name, method, length) in [
        ("lock", super::geometry::WindowMethod::OrientationLock, 1),
        (
            "unlock",
            super::geometry::WindowMethod::OrientationUnlock,
            0,
        ),
    ] {
        build.method(
            &hosts["ScreenOrientation"],
            name,
            Native::Window(method),
            length,
        );
    }
    for name in [
        "offsetLeft",
        "offsetTop",
        "pageLeft",
        "pageTop",
        "width",
        "height",
        "scale",
    ] {
        build.getter(
            &hosts["VisualViewport"],
            name,
            Native::Window(super::geometry::WindowMethod::VisualViewport(name)),
            None,
        );
    }
    super::trusted_types::create(build, object_prototype, &mut hosts, globals);
    let perf_observers = super::perf_observers::create(build, object_prototype, globals);
    let segmenters = super::segmenter::create(build, object_prototype, iterator_prototype, &intl);
    let locales = super::locale::create(build, object_prototype, &intl);
    let display_names = super::displaynames::create(build, object_prototype, &intl);
    let duration_formats = super::durationformat::create(build, object_prototype, &intl);
    let url_patterns = super::urlpattern::create(build, object_prototype, globals);
    let xpath = super::xpath::create(build, object_prototype, globals);
    let (disposables, disposable_globals) = super::disposables::create(build, object_prototype);
    globals.extend(disposable_globals);
    globals.push(("Intl", Value::Object(intl)));

    let reflect = plain(object_prototype);
    for (key, method, length) in super::reflect::REFLECT_METHODS {
        build.method(&reflect, key, Native::Reflect(*method), *length);
    }
    build.value(
        &reflect,
        symbol_key!(toStringTag),
        Value::String("Reflect".into()),
    );
    globals.push(("Reflect", Value::Object(reflect)));
    let proxy = build.function(
        Native::Reflect(super::reflect::ReflectMethod::ProxyConstructor),
        "Proxy",
        2,
    );
    build.method(
        &proxy,
        "revocable",
        Native::Reflect(super::reflect::ReflectMethod::ProxyRevocable),
        2,
    );
    globals.push(("Proxy", Value::Object(proxy)));

    globals.push(("globalThis", Value::Window));

    Box::new(IntlHostIntrinsics {
        intl_prototypes,
        hosts,
        perf_observers,
        segmenters,
        locales,
        display_names,
        duration_formats,
        url_patterns,
        xpath,
        disposables,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_dom_web_apis(
    build: &Builder,
    object_prototype: &ObjectHandle,
    iterator_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<DomWebApiIntrinsics> {
    let dom = super::interfaces::create(build, object_prototype, globals);
    let events = super::events::create(build, object_prototype, globals);
    let ranges = super::ranges::create(build, object_prototype, globals);
    let observers = super::observers::create(build, object_prototype, globals);
    let xhr = super::xhr::create(build, &dom.prototype("EventTarget"), globals);
    let sockets = super::sockets::create(build, &dom.prototype("EventTarget"), globals);
    let event_sources = super::eventsource::create(build, &dom.prototype("EventTarget"), globals);
    let workers = super::workers::create(build, &dom.prototype("EventTarget"), globals);
    let notices = super::notifications::create(build, &dom.prototype("EventTarget"), globals);
    let channels = super::broadcast::create(build, &dom.prototype("EventTarget"), globals);
    let watchers = super::close_watchers::create(build, &dom.prototype("EventTarget"), globals);
    let navigation = super::navigation_api::create(
        build,
        object_prototype,
        &dom.prototype("EventTarget"),
        globals,
    );
    let readers = super::filereader::create(build, &dom.prototype("EventTarget"), globals);
    let traversal = super::traversal::create(build, object_prototype, globals);
    let helpers = super::iterator_helpers::create(build, iterator_prototype, globals);
    super::markup::create(build, object_prototype, globals);
    let paths = super::path2d::create(build, object_prototype, globals);
    let cssom = super::cssom::create(build, object_prototype, globals);
    let font_faces = super::fontfaces::create(
        build,
        object_prototype,
        &dom.prototype("EventTarget"),
        globals,
    );
    Box::new(DomWebApiIntrinsics {
        dom,
        events,
        ranges,
        observers,
        xhr,
        sockets,
        event_sources,
        workers,
        notices,
        channels,
        watchers,
        navigation,
        readers,
        traversal,
        helpers,
        paths,
        cssom,
        font_faces,
    })
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(debug_assertions, inline(never))]
fn init_platform_web_apis(
    build: &Builder,
    object_prototype: &ObjectHandle,
    async_iterator_prototype: &ObjectHandle,
    event_target_prototype: &ObjectHandle,
    event_prototype: &ObjectHandle,
    error_prototype: &ObjectHandle,
    error: &ObjectHandle,
    array_values: &Value,
    hosts: &HashMap<&'static str, ObjectHandle>,
    globals: &mut Vec<(&'static str, Value)>,
) -> Box<PlatformWebApiIntrinsics> {
    let navigator_apis =
        super::navigator_apis::create(build, object_prototype, event_target_prototype, globals);
    navigator_apis
        .overconstrained_error
        .borrow_mut()
        .set_prototype(Some(hosts["DOMException"].clone()));
    if let Some(bitmap_proto) = hosts.get("ImageBitmap") {
        build.getter(bitmap_proto, "width", Native::ImageBitmapWidth, None);
        build.getter(bitmap_proto, "height", Native::ImageBitmapHeight, None);
        let close = build.function(Native::ImageBitmapClose, "close", 0);
        bitmap_proto
            .borrow_mut()
            .define_key("close", Property::hidden(Value::Object(close)));
    }
    let renderer = &hosts["ImageBitmapRenderingContext"];
    build.getter(renderer, "canvas", Native::BitmapRendererCanvas, None);
    build.method(
        renderer,
        "transferFromImageBitmap",
        Native::BitmapRendererTransfer,
        1,
    );
    let streams =
        super::streams::create(build, object_prototype, async_iterator_prototype, globals);
    let file_system = super::filesystem::create(
        build,
        object_prototype,
        async_iterator_prototype,
        &streams.writable,
        globals,
    );
    let animations =
        super::animations::create(build, object_prototype, event_target_prototype, globals);
    let clipboard_item = build.constructor(
        Native::ClipboardItemConstructor,
        "ClipboardItem",
        1,
        &plain(object_prototype),
    );
    globals.push(("ClipboardItem", Value::Object(clipboard_item)));
    let shapes = super::geometry_values::create(build, object_prototype, globals);
    let matrices =
        super::matrices::create(build, object_prototype, &shapes.point_read_only, globals);
    let ports = super::messaging::create(build, event_target_prototype, object_prototype, globals);
    let urls = super::urls::create(build, object_prototype, globals);
    let audio = super::audio::create(
        build,
        event_target_prototype,
        object_prototype,
        &ports.prototype,
        globals,
    );
    let text_tracks =
        super::media::create_text_tracks(build, event_target_prototype, object_prototype, globals);
    #[cfg(feature = "media")]
    let mse = super::media::mse::create(build, event_target_prototype, object_prototype, globals);
    let wasm = super::wasm_api::create(build, object_prototype, error_prototype, error, globals);
    let webgpu = super::webgpu::create(build, object_prototype, globals);
    let offscreen = super::offscreen::create(build, event_target_prototype, globals);
    let webcodecs =
        super::webcodecs::create(build, object_prototype, event_target_prototype, globals);
    let caches = super::caches::create(build, object_prototype, globals);
    let indexed_db = super::indexeddb::create(
        build,
        object_prototype,
        event_target_prototype,
        array_values,
        globals,
    );
    let media_recorder =
        super::mediarecorder::create(build, event_target_prototype, event_prototype, globals);
    Box::new(PlatformWebApiIntrinsics {
        navigator_apis,
        streams,
        file_system,
        animations,
        shapes,
        matrices,
        ports,
        urls,
        audio,
        text_tracks,
        #[cfg(feature = "media")]
        mse,
        wasm,
        webgpu,
        offscreen,
        webcodecs,
        indexed_db,
        caches,
        media_recorder,
    })
}

fn create_intrinsics_inner(
    buffer_objects: Rc<RefCell<BufferObjectMap>>,
    buffer_flags: Rc<RefCell<BufferFlagMap>>,
    track_objects: bool,
) -> (Intrinsics, Vec<(&'static str, Value)>, Vec<ObjectHandle>) {
    let object_prototype = new_object(JsObject::with_prototype(None, ObjectClass::Ordinary));
    let function_prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Native(Rc::new(Native::FunctionPrototype)),
    ));
    let build = Builder {
        function_prototype: function_prototype.clone(),
        tracked: track_objects.then(|| RefCell::new(vec![function_prototype.clone()])),
    };
    let mut globals = Vec::new();

    let (function_ctor, throw_type_error, symbol_prototype) =
        init_object_function_symbol(&build, &object_prototype, &function_prototype, &mut globals);
    let prim = init_errors_and_primitives(&build, &object_prototype, &mut globals);
    let iter_arr = init_iterators_arrays_generators(
        &build,
        &object_prototype,
        &function_prototype,
        function_ctor,
        &mut globals,
    );
    let prom_re = init_promise_regexp_builtins(
        &build,
        &object_prototype,
        &iter_arr.iterator_prototype,
        &mut globals,
    );
    let coll = init_collections_and_dates(
        &build,
        &object_prototype,
        &iter_arr.iterator_prototype,
        &mut globals,
    );
    let typed = init_typed_buffers_and_codecs(
        &build,
        &object_prototype,
        &iter_arr.array_prototype,
        &mut globals,
    );
    let intl = init_intl_and_hosts(
        &build,
        &object_prototype,
        &iter_arr.iterator_prototype,
        &prim.dom_exception_prototype,
        &mut globals,
    );
    let dom_web = init_dom_web_apis(
        &build,
        &object_prototype,
        &iter_arr.iterator_prototype,
        &mut globals,
    );
    let event_target_prototype = dom_web.dom.prototype("EventTarget");
    let event_prototype = dom_web.events.prototype("Event");
    let platform = init_platform_web_apis(
        &build,
        &object_prototype,
        &iter_arr.async_iterator_prototype,
        &event_target_prototype,
        &event_prototype,
        &prim.error_prototype,
        &prim.error,
        &iter_arr.array_values,
        &intl.hosts,
        &mut globals,
    );
    // names some interfaces also go by, from when they were webkit's own
    for (old, name) in [
        ("WebKitCSSMatrix", "DOMMatrix"),
        ("WebKitMutationObserver", "MutationObserver"),
        ("webkitMediaStream", "MediaStream"),
        ("webkitURL", "URL"),
    ] {
        if let Some((_, interface)) = globals.iter().find(|(held, _)| *held == name) {
            globals.push((old, interface.clone()));
        }
    }
    for (name, value) in &globals {
        let Value::Object(constructor) = value else {
            continue;
        };
        if LANGUAGE_GLOBALS.contains(name) {
            continue;
        }
        let prototype = match constructor.borrow().slot_ref("prototype") {
            Some(Slot::Data(Value::Object(prototype))) => prototype.clone(),
            _ => continue,
        };
        let walks_as_array = matches!(
            prototype.borrow().slot_ref(symbol_key!(iterator)),
            Some(Slot::Data(Value::Object(walk)))
                if matches!(&walk.borrow().class, ObjectClass::Native(native)
                    if matches!(**native, Native::ArrayValues))
        );
        if walks_as_array || LISTS.contains(name) {
            let values = iter_arr.array_values.clone();
            build.value(&prototype, symbol_key!(iterator), values);
        }
        let tag = prototype.borrow().get(symbol_key!(toStringTag)).cloned();
        if let Some(tag) = tag {
            build.value(&prototype, symbol_key!(toStringTag), tag);
        }
        prototype.borrow_mut().expose_members(&["constructor"]);
        constructor
            .borrow_mut()
            .expose_members(&["length", "name", "prototype"]);
    }
    let object_proto_shape = object_prototype.borrow().shape_id();
    let array_proto_shape = iter_arr.array_prototype.borrow().shape_id();
    let string_proto_shape = prim.string_prototype.borrow().shape_id();
    let regexp_proto_shape = prom_re.regexp_prototype.borrow().shape_id();
    let regexp_ctor_shape = prom_re.regexp_constructor.borrow().shape_id();
    let (string_split_slot, string_split_fn) = {
        let obj = prim.string_prototype.borrow();
        let slot = obj
            .slot_position("split")
            .expect("String.prototype.split slot");
        match obj.slot_ref("split") {
            Some(Slot::Data(Value::Object(h))) => (slot, h.downgrade()),
            _ => unreachable!("String.prototype.split installed"),
        }
    };
    let (regexp_split_slot, regexp_split_fn) = {
        let obj = prom_re.regexp_prototype.borrow();
        let slot = obj
            .slot_position(symbol_key!(split))
            .expect("RegExp.prototype[@@split] slot");
        match obj.slot_ref(symbol_key!(split)) {
            Some(Slot::Data(Value::Object(h))) => (slot, h.downgrade()),
            _ => unreachable!("RegExp.prototype[@@split] installed"),
        }
    };
    let (array_pop_slot, array_pop_fn) = {
        let obj = iter_arr.array_prototype.borrow();
        let slot = obj.slot_position("pop").expect("Array.prototype.pop slot");
        match obj.slot_ref("pop") {
            Some(Slot::Data(Value::Object(h))) => (slot, h.downgrade()),
            _ => unreachable!("Array.prototype.pop installed"),
        }
    };
    let data_descriptor_shape =
        super::object::Shape::from_keys(&["value", "writable", "enumerable", "configurable"]);
    let accessor_descriptor_shape =
        super::object::Shape::from_keys(&["get", "set", "enumerable", "configurable"]);
    let mut regexp_seed = JsObject::with_prototype(None, ObjectClass::Ordinary);
    regexp_seed.define(
        "lastIndex".to_string(),
        Property {
            slot: Slot::Data(Value::Number(0.0)),
            enumerable: false,
            writable: true,
            configurable: false,
        },
    );
    let regexp_template = regexp_seed.template().expect("regexp template");
    let mut ctor_proto_seed = JsObject::with_prototype(None, ObjectClass::Ordinary);
    ctor_proto_seed.define(
        "constructor".to_string(),
        Property::hidden(Value::Undefined),
    );
    let ctor_proto_template = ctor_proto_seed.template().expect("ctor proto template");
    let intrinsics = Intrinsics {
        object_prototype,
        object_proto_shape,
        array_proto_shape,
        string_proto_shape,
        string_split_slot,
        string_split_fn,
        regexp_split_slot,
        regexp_split_fn,
        array_pop_slot,
        array_pop_fn,
        data_descriptor_shape,
        accessor_descriptor_shape,
        regexp_template,
        ctor_proto_template,
        function_prototype,
        async_function_prototype: iter_arr.async_function_prototype,
        generator_function_prototype: iter_arr.generator_function_prototype,
        async_generator_function_prototype: iter_arr.async_generator_function_prototype,
        generator_prototype: iter_arr.generator_prototype,
        async_generator_prototype: iter_arr.async_generator_prototype,
        array_prototype: iter_arr.array_prototype,
        array_constructor: iter_arr.array_constructor,
        eval_function: prim.eval_function,
        string_prototype: prim.string_prototype,
        number_prototype: prim.number_prototype,
        boolean_prototype: prim.boolean_prototype,
        symbol_prototype,
        throw_type_error,
        error_prototype: prim.error_prototype,
        type_error_prototype: prim.type_error_prototype,
        range_error_prototype: prim.range_error_prototype,
        syntax_error_prototype: prim.syntax_error_prototype,
        reference_error_prototype: prim.reference_error_prototype,
        eval_error_prototype: prim.eval_error_prototype,
        uri_error_prototype: prim.uri_error_prototype,
        aggregate_error_prototype: prim.aggregate_error_prototype,
        suppressed_error_prototype: prim.suppressed_error_prototype,
        dom_exception_prototype: prim.dom_exception_prototype,
        promise_prototype: prom_re.promise_prototype,
        promise_constructor: prom_re.promise_constructor,
        regexp_prototype: prom_re.regexp_prototype,
        regexp_constructor: prom_re.regexp_constructor,
        regexp_proto_shape,
        regexp_ctor_shape,
        last_match: super::regexp::LastMatch::default(),
        regexp_string_iterator_prototype: prom_re.regexp_string_iterator_prototype,
        array_values: iter_arr.array_values,
        iterator_prototype: iter_arr.iterator_prototype,
        array_iterator_prototype: iter_arr.array_iterator_prototype,
        map_prototype: coll.map_prototype,
        set_prototype: coll.set_prototype,
        weak_map_prototype: coll.weak_map_prototype,
        weak_set_prototype: coll.weak_set_prototype,
        weak_ref_prototype: coll.weak_ref_prototype,
        registry_prototype: coll.registry_prototype,
        collection_iterator_prototype: coll.collection_iterator_prototype,
        set_iterator_prototype: coll.set_iterator_prototype,
        string_iterator_prototype: coll.string_iterator_prototype,
        date_prototype: coll.date_prototype,
        typed_prototypes: typed.typed_prototypes,
        typed_constructors: typed.typed_constructors,
        array_buffer_prototype: typed.array_buffer_prototype,
        array_buffer_constructor: typed.array_buffer_constructor,
        shared_array_buffer_prototype: typed.shared_array_buffer_prototype,
        shared_array_buffer_constructor: typed.shared_array_buffer_constructor,
        buffer_objects,
        buffer_flags,
        data_view_prototype: typed.data_view_prototype,
        text_encoder_prototype: typed.text_encoder_prototype,
        text_decoder_prototype: typed.text_decoder_prototype,
        bigint_prototype: typed.bigint_prototype,
        intl_prototypes: intl.intl_prototypes,
        dom: dom_web.dom,
        events: dom_web.events,
        ranges: dom_web.ranges,
        observers: dom_web.observers,
        xhr: dom_web.xhr,
        sockets: dom_web.sockets,
        event_sources: dom_web.event_sources,
        workers: dom_web.workers,
        notices: dom_web.notices,
        channels: dom_web.channels,
        watchers: dom_web.watchers,
        navigation: dom_web.navigation,
        readers: dom_web.readers,
        ports: platform.ports,
        traversal: dom_web.traversal,
        streams: platform.streams,
        file_system: platform.file_system,
        navigator_apis: platform.navigator_apis,
        paths: dom_web.paths,
        matrices: platform.matrices,
        segmenters: intl.segmenters,
        locales: intl.locales,
        display_names: intl.display_names,
        duration_formats: intl.duration_formats,
        offscreen: platform.offscreen,
        url_patterns: intl.url_patterns,
        xpath: intl.xpath,
        typed_om: prim.typed_om,
        webgl: prim.webgl,
        highlights: prim.highlights,
        temporal: coll.temporal,
        handlers: super::handlers::define(&build, &globals, &intl.hosts),
        hosts: intl.hosts,
        perf_observers: intl.perf_observers,
        disposables: intl.disposables,
        cssom: dom_web.cssom,
        font_faces: dom_web.font_faces,
        helpers: dom_web.helpers,
        animations: platform.animations,
        shapes: platform.shapes,
        urls: platform.urls,
        audio: platform.audio,
        text_tracks: platform.text_tracks,
        #[cfg(feature = "media")]
        mse: platform.mse,
        wasm: platform.wasm,
        webgpu: platform.webgpu,
        webcodecs: platform.webcodecs,
        indexed_db: platform.indexed_db,
        caches: platform.caches,
        media_recorder: platform.media_recorder,
    };
    let tracked = build
        .tracked
        .map(|list| list.into_inner())
        .unwrap_or_default();
    (intrinsics, globals, tracked)
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

// how a function of the engine reads as text, which has to parse as javascript
fn native_source(name: &str) -> String {
    let (accessor, own) = match name.split_once(' ') {
        Some((kind @ ("get" | "set"), own)) => (format!("{kind} "), own),
        _ => (String::new(), name),
    };
    let identifier = own.starts_with(super::lexer::is_identifier_start)
        && own.chars().all(super::lexer::is_identifier_part);
    // a symbol is in brackets already, where any other name that is no identifier belongs too
    if own.is_empty() || own.starts_with('[') || identifier {
        format!("function {accessor}{own}() {{ [native code] }}")
    } else {
        format!("function {accessor}[{own:?}]() {{ [native code] }}")
    }
}

impl ScriptRuntime {
    fn check_string_compilation(&mut self) -> Result<(), ScriptError> {
        if self.is_extension() {
            return Err(self.throw_error(
                "EvalError",
                "Extension scripts cannot compile JavaScript strings",
            ));
        }
        Ok(())
    }

    // eval and the Function constructors, which a policy without 'unsafe-eval' turns off
    pub(super) fn check_eval_policy(&mut self) -> Result<(), ScriptError> {
        if let Err(message) = self.content_security_policy().eval() {
            self.report(message.clone());
            return Err(self.throw_error("EvalError", message));
        }
        Ok(())
    }

    // a function from source text, as the Function constructor and on* attributes build one
    pub(super) fn compile_function_text(
        &mut self,
        parameters: &str,
        body: &str,
    ) -> Result<Value, ScriptError> {
        self.compile_function_kind(parameters, body, false, false)
    }

    pub(super) fn compile_function_kind(
        &mut self,
        parameters: &str,
        body: &str,
        is_async: bool,
        is_generator: bool,
    ) -> Result<Value, ScriptError> {
        self.check_string_compilation()?;
        let (function, source) =
            super::parser::parse_function_source(parameters, body, is_async, is_generator)
                .map_err(|error| self.throw_error("SyntaxError", error.message))?;
        let code = Compiler::new(&source)
            .compile_function(&function)
            .map_err(|error| self.throw_error("SyntaxError", error.message))?;
        Ok(self.new_closure(code, None))
    }

    // an indirect eval: its source runs as sloppy global code
    pub(super) fn evaluate_indirect(&mut self, source: &JsStr) -> Result<Value, ScriptError> {
        let (code, scope) = self.instantiate_eval(source, false, EvalContext::default(), None)?;
        self.run_eval_code(code, scope)
    }

    // eval code compiled over the scope chain it runs on, with its declarations
    // instantiated: a sloppy one's vars and functions may not take a name a lexical
    // binding holds between it and its variable environment, a global one must be
    // declarable on the global, and a function's variable environment grows by the
    // names it lacks
    pub(super) fn instantiate_eval(
        &mut self,
        source: &JsStr,
        strict: bool,
        context: EvalContext,
        scope: Option<ScopeRef>,
    ) -> Result<(Rc<Code>, ScopeRef), ScriptError> {
        self.check_string_compilation()?;
        self.check_eval_policy()?;
        let script = super::parser::parse_eval_js(source, strict, context)
            .map_err(|error| self.throw_error("SyntaxError", error.message))?;
        let mut chain = Vec::new();
        let mut walk = scope.clone();
        while let Some(current) = walk {
            walk = current.borrow().parent.clone();
            chain.push(current);
        }
        let caller: Vec<CallerScope> = chain
            .iter()
            .map(|scope| {
                let scope = scope.borrow();
                CallerScope {
                    layout: scope.layout.clone(),
                    extra: scope.extra.to_vec(),
                }
            })
            .collect();
        let eval = Compiler::new(source)
            .compile_eval(&script, &caller, context)
            .map_err(|error| self.throw_error("SyntaxError", error.message))?;
        if !script.strict {
            self.check_eval_declarations(&chain, &eval)?;
        }
        if let Some(target) = chain.iter().find(|scope| {
            matches!(
                scope.borrow().layout.role,
                ScopeRole::Var | ScopeRole::Param
            )
        }) {
            let mut target = target.borrow_mut();
            for name in eval.grown {
                target.slots.push(Value::Undefined);
                target.extra.push(name);
            }
        }
        let scope = Scope::new(eval.code.layout.clone(), scope);
        Ok((eval.code, scope))
    }

    fn check_eval_declarations(
        &mut self,
        chain: &[ScopeRef],
        eval: &EvalCode,
    ) -> Result<(), ScriptError> {
        let declared: HashSet<&str> = eval.declared.iter().map(|name| &**name).collect();
        for scope in chain {
            let layout = scope.borrow().layout.clone();
            // annex b lets a var share a catch parameter's name
            if matches!(layout.role, ScopeRole::With | ScopeRole::Catch) {
                continue;
            }
            let var_scope = layout.role == ScopeRole::Var;
            let param_scope = layout.role == ScopeRole::Param;
            for (name, kind) in layout.names.iter().zip(layout.kinds.iter()) {
                let lexical = match kind {
                    BindingKind::Let | BindingKind::Const | BindingKind::Class => true,
                    BindingKind::Hidden => false,
                    _ => !var_scope,
                };
                if lexical && declared.contains(&**name) {
                    return Err(self.redeclaration(name));
                }
            }
            if var_scope || param_scope {
                return Ok(());
            }
        }
        let lexical = {
            let global = self.global.borrow();
            eval.declared
                .iter()
                .find(|name| global.lexicals.contains(&***name))
                .cloned()
        };
        if let Some(name) = lexical {
            return Err(self.redeclaration(&name));
        }
        let global_target = self.global_target();
        let extensible = self.is_extensible_value(&global_target)?;
        for name in &eval.functions {
            let declarable = match self.own_property_of(&global_target, name)? {
                None => extensible,
                Some(property) => {
                    property.configurable
                        || matches!(property.slot, Slot::Data(_))
                            && property.writable
                            && property.enumerable
                }
            };
            if !declarable {
                return Err(self.type_error(format!("cannot declare the global function {name}")));
            }
        }
        for name in &eval.declared {
            if eval.functions.contains(name) {
                continue;
            }
            if self.own_property_of(&global_target, name)?.is_none() && !extensible {
                return Err(self.type_error(format!("cannot declare the global variable {name}")));
            }
        }
        Ok(())
    }

    fn redeclaration(&mut self, name: &str) -> ScriptError {
        self.throw_error(
            "SyntaxError",
            format!("identifier '{name}' has already been declared"),
        )
    }

    pub(super) fn builder(&self) -> Builder {
        Builder {
            function_prototype: self.intrinsics.function_prototype.clone(),
            tracked: None,
        }
    }

    // a native function object created at run time, such as a proxy's revoke function
    pub(super) fn native_function(&self, native: Native, name: &str, length: u32) -> Value {
        let handle = self.builder().function(native, name, length);
        self.tag_object_realm(&handle);
        Value::Object(handle)
    }

    pub(super) fn is_constructor(value: &Value) -> bool {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Function(closure) => {
                    matches!(
                        closure.code.kind,
                        FunctionKind::Normal
                            | FunctionKind::ClassConstructor
                            | FunctionKind::DerivedConstructor
                    ) && !closure.code.is_async
                        && !closure.code.is_generator
                }
                ObjectClass::Bound(bound) => Self::is_constructor(&bound.target),
                ObjectClass::Native(native) => native.is_constructor(),
                ObjectClass::Proxy(proxy) => proxy.constructor,
                _ => false,
            },
            Value::Builtin(_) => false,
            other => is_callable(other),
        }
    }

    pub(super) fn descriptor_value(&self, property: &Property) -> Value {
        self.descriptor_value_ref(super::object::PropertyRef {
            slot: &property.slot,
            enumerable: property.enumerable,
            writable: property.writable,
            configurable: property.configurable,
        })
    }

    #[inline]
    pub(super) fn descriptor_value_fast(
        &self,
        heap: &super::heap::Heap,
        property: super::object::PropertyRef<'_>,
    ) -> Value {
        let shape = match property.slot {
            Slot::Data(_) => self.intrinsics.data_descriptor_shape.clone(),
            Slot::Accessor(_) => self.intrinsics.accessor_descriptor_shape.clone(),
        };
        let props = unsafe {
            super::object::Properties::fill4(heap, |base| match property.slot {
                Slot::Data(value) => {
                    base.write(Slot::Data(value.resolve()));
                    base.add(1)
                        .write(Slot::Data(Value::Bool(property.writable)));
                    base.add(2)
                        .write(Slot::Data(Value::Bool(property.enumerable)));
                    base.add(3)
                        .write(Slot::Data(Value::Bool(property.configurable)));
                }
                Slot::Accessor(accessors) => {
                    base.write(Slot::Data(
                        accessors.get.clone().unwrap_or(Value::Undefined),
                    ));
                    base.add(1).write(Slot::Data(
                        accessors.set.clone().unwrap_or(Value::Undefined),
                    ));
                    base.add(2)
                        .write(Slot::Data(Value::Bool(property.enumerable)));
                    base.add(3)
                        .write(Slot::Data(Value::Bool(property.configurable)));
                }
            })
        };
        let object = heap.alloc_object_fast(JsObject::from_shape_filled4(
            shape,
            props,
            Some(self.intrinsics.object_prototype.clone()),
        ));
        Value::Object(object)
    }

    pub(super) fn descriptor_value_ref(&self, property: super::object::PropertyRef<'_>) -> Value {
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        self.descriptor_value_fast(heap, property)
    }

    // the own property of any value, as getOwnPropertyDescriptor and hasOwnProperty see it
    // backing object for arraybuffer expandos and custom prototypes
    #[inline]
    pub(super) fn buffer_flags(&self, bytes: &BytesHandle) -> u8 {
        let map = self.intrinsics.buffer_flags.borrow();
        if map.is_empty() {
            return 0;
        }
        let key = Rc::as_ptr(bytes) as usize;
        map.get(&key)
            .filter(|(weak, _)| {
                weak.upgrade()
                    .is_some_and(|alive| Rc::ptr_eq(&alive, bytes))
            })
            .map_or(0, |(_, flags)| *flags)
    }

    #[inline]
    pub(super) fn is_shared_buffer(&self, bytes: &BytesHandle) -> bool {
        bytes.borrow().shared.is_some()
    }

    #[inline]
    pub(super) fn is_immutable_buffer(&self, bytes: &BytesHandle) -> bool {
        (self.buffer_flags(bytes) & BUFFER_FLAG_IMMUTABLE) != 0
    }

    pub(super) fn set_buffer_flag(&self, bytes: &BytesHandle, flag: u8) {
        let key = Rc::as_ptr(bytes) as usize;
        let mut map = self.intrinsics.buffer_flags.borrow_mut();
        if map.len() > 64 {
            map.retain(|_, (weak, _)| weak.strong_count() > 0);
        }
        let current = map
            .get(&key)
            .filter(|(weak, _)| {
                weak.upgrade()
                    .is_some_and(|alive| Rc::ptr_eq(&alive, bytes))
            })
            .map_or(0, |(_, flags)| *flags);
        map.insert(key, (Rc::downgrade(bytes), current | flag));
    }

    #[inline]
    pub(super) fn default_buffer_prototype(&self, bytes: &BytesHandle) -> ObjectHandle {
        if self.is_shared_buffer(bytes) {
            self.intrinsics.shared_array_buffer_prototype.clone()
        } else {
            self.intrinsics.array_buffer_prototype.clone()
        }
    }

    pub(super) fn buffer_object(&self, bytes: &BytesHandle) -> ObjectHandle {
        let key = Rc::as_ptr(bytes) as usize;
        {
            let map = self.intrinsics.buffer_objects.borrow();
            if let Some((weak, object)) = map.get(&key)
                && weak
                    .upgrade()
                    .is_some_and(|alive| Rc::ptr_eq(&alive, bytes))
            {
                return object.clone();
            }
        }
        let object = new_object(JsObject::with_prototype(
            Some(self.default_buffer_prototype(bytes)),
            ObjectClass::Ordinary,
        ));
        let mut map = self.intrinsics.buffer_objects.borrow_mut();
        if map.len() > 64 {
            map.retain(|_, (weak, _)| weak.strong_count() > 0);
        }
        map.insert(key, (Rc::downgrade(bytes), object.clone()));
        object
    }

    pub(super) fn existing_buffer_object(&self, bytes: &BytesHandle) -> Option<ObjectHandle> {
        let key = Rc::as_ptr(bytes) as usize;
        let map = self.intrinsics.buffer_objects.borrow();
        map.get(&key)
            .filter(|(weak, _)| {
                weak.upgrade()
                    .is_some_and(|alive| Rc::ptr_eq(&alive, bytes))
            })
            .map(|(_, object)| object.clone())
    }

    pub(super) fn belongs_to(&self, value: &Value, interface: &str) -> bool {
        // an element collection is the same kind of value as a node list
        let mut belongs = matches!(interface, "HTMLCollection" | "HTMLAllCollection")
            && matches!(value, Value::NodeList(_));
        let mut prototype = self.prototype_of(value);
        while let Some(current) = prototype.filter(|_| !belongs) {
            belongs = self.is_any_realms(&current, |realm| realm.hosts.get(interface));
            prototype = current.borrow().prototype.clone();
        }
        belongs
    }

    // what an object of a host interface answers for a name itself, for the accessor or
    // method its prototype has under that name
    fn host_member(
        &mut self,
        value: &Value,
        interface: &str,
        name: &str,
    ) -> Result<Value, ScriptError> {
        match value {
            _ if !self.belongs_to(value, interface) => Err(self.type_error("Illegal invocation")),
            // an object keeps these as its own values, and reading it any other way would
            // come back to its prototype
            Value::Object(_) => Ok(match self.own_property_of(value, name)? {
                Some(Property {
                    slot: Slot::Data(value),
                    ..
                }) => value,
                _ => Value::Null,
            }),
            _ => {
                self.builtins_only.set(true);
                let member = self.get_property(value, name);
                self.builtins_only.set(false);
                member
            }
        }
    }

    // what the window answers with by itself, even where a page put a property of its own over it,
    // which may well be the getter that asks
    fn own_window_value(&self, name: &str) -> Result<Value, ScriptError> {
        let (local, session) = &self.storage_handles;
        Ok(match name {
            "document" => Value::Document,
            "navigator" => Value::Navigator,
            "crypto" => Value::Crypto,
            "location" => Value::Location(self.location.clone()),
            "history" => Value::History(self.history.clone()),
            "localStorage" => Value::Storage(local.clone()),
            "sessionStorage" => Value::Storage(session.clone()),
            _ => return self.member_window(name),
        })
    }

    pub(super) fn own_property_of(
        &mut self,
        value: &Value,
        key: &str,
    ) -> Result<Option<Property>, ScriptError> {
        if let Value::Element(handle) = value
            && let Some(option) = self.option_property(handle.id, key)
        {
            return Ok(Some(Property::data(option)));
        }
        if let Some(object) = self.wrapper_object(value) {
            return self.own_property_of(&Value::Object(object), key);
        }
        if let Some(property) = self.added_property(value, key) {
            return Ok(Some(property));
        }
        if let Value::TypedArray(array) = value {
            if let Some(number) = super::typed::canonical_numeric_index(key) {
                let borrowed = array.borrow();
                let mutable = !self.is_immutable_buffer(&borrowed.buffer);
                return Ok(super::typed::valid_index(&borrowed, number)
                    .and_then(|index| super::typed::read_element(&borrowed, index))
                    .map(|element| Property {
                        slot: Slot::Data(element),
                        enumerable: true,
                        writable: mutable,
                        configurable: mutable,
                    }));
            }
            if array.borrow().object.is_none() {
                return Ok(None);
            }
            return self.own_property_of(&Value::Object(super::typed_object(array)), key);
        }
        if self.has_proxies
            && let Value::Object(object) = value
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            return self.proxy_own_property(&proxy, key);
        }
        Ok(match value {
            Value::Object(object) => {
                let deferred_key = match &object.borrow().class {
                    ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                    _ => None,
                };
                if let Some(module_key) = deferred_key {
                    if key == "then" {
                        return Ok(None);
                    }
                    if !is_symbol_key(key) {
                        self.ensure_deferred_evaluated(&module_key)?;
                    }
                }
                let borrowed = object.borrow();
                match borrowed.property(key) {
                    Some(property) => {
                        let mut property = property.to_property();
                        if matches!(
                            borrowed.class,
                            ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
                        ) && !is_symbol_key(key)
                            && let Slot::Data(ref val) = property.slot
                        {
                            let resolved = val.resolve();
                            if matches!(resolved, Value::Uninitialized) {
                                drop(borrowed);
                                return Err(self.reference_error(format!(
                                    "Cannot access '{key}' before initialization"
                                )));
                            }
                            property.slot = Slot::Data(resolved);
                        } else if let ObjectClass::Arguments(Some(mapped)) = &borrowed.class
                            && let Some((_, slot)) = mapped.slot_for(key)
                        {
                            property.slot =
                                Slot::Data(mapped.scope.borrow().slots[slot as usize].clone());
                        }
                        Some(property)
                    }
                    None => match &borrowed.class {
                        ObjectClass::String(text) => string_own_property(text, key),
                        ObjectClass::RuleList(_) => super::operations::exotic_own(&borrowed, key)
                            .map(|value| Property {
                                writable: false,
                                ..Property::data(value)
                            }),
                        ObjectClass::NamedNodeMap(_) => {
                            self.map_attribute(object, key).map(|attr| Property {
                                writable: false,
                                enumerable: super::object::array_index(key).is_some(),
                                ..Property::data(attr)
                            })
                        }
                        _ => None,
                    },
                }
            }
            Value::String(text) => string_own_property(text, key),
            Value::Builtin(builtin) => builtin_own_property(builtin, key),
            Value::Array(array) if array.borrow().own(key).is_some() => {
                let mut property = array.borrow().own(key).cloned().expect("checked above");
                let integrity = array.borrow().integrity();
                if integrity >= super::Integrity::Sealed {
                    property.configurable = false;
                }
                if integrity == super::Integrity::Frozen && matches!(property.slot, Slot::Data(_)) {
                    property.writable = false;
                }
                Some(property)
            }
            Value::Array(array) => {
                let integrity = array.borrow().integrity();
                if key == "length" {
                    Some(Property {
                        slot: Slot::Data(Value::Number(array.borrow().logical_len() as f64)),
                        enumerable: false,
                        writable: integrity != super::Integrity::Frozen
                            && !array.borrow().fixed_length(),
                        configurable: false,
                    })
                } else if let Some(index) = array_index(key) {
                    array
                        .borrow()
                        .get(index as usize)
                        .filter(|value| !matches!(value, Value::Uninitialized))
                        .cloned()
                        .map(|value| Property {
                            slot: Slot::Data(value),
                            enumerable: true,
                            writable: integrity != super::Integrity::Frozen,
                            configurable: integrity < super::Integrity::Sealed,
                        })
                } else {
                    None
                }
            }
            Value::Window => {
                if key.starts_with(super::operations::GLOBAL_LEXICAL_PREFIX) {
                    return Ok(None);
                }
                let stored = {
                    let global = self.page_global().borrow();
                    global.accessors.get(key).cloned().or_else(|| {
                        global.values.get(key).map(|value| Property {
                            enumerable: !global.hidden.contains(key),
                            ..Property::data(value.resolve())
                        })
                    })
                };
                // the window's own objects sit behind getters in browsers, and so does
                // everything it answers without storing it, bar functions
                let behind_getter = match &stored {
                    Some(Property {
                        slot: Slot::Data(value),
                        ..
                    }) => matches!(
                        (key, value),
                        ("window", Value::Window)
                            | ("document", Value::Document)
                            | ("navigator", Value::Navigator)
                            | ("crypto", Value::Crypto)
                            | ("location", Value::Location(_))
                            | ("history", Value::History(_))
                            | ("localStorage" | "sessionStorage", Value::Storage(_))
                    ),
                    Some(_) => false,
                    None => match self.member_window(key) {
                        Ok(value) if is_callable(&value) => {
                            return Ok(Some(Property {
                                enumerable: true,
                                ..Property::data(value)
                            }));
                        }
                        Ok(_) => true,
                        Err(_) => return Ok(None),
                    },
                };
                if !behind_getter {
                    return Ok(stored);
                }
                let getter = self.native_function(
                    Native::WindowGetter(key.into()),
                    &format!("get {key}"),
                    0,
                );
                let setter = (!is_read_only_window_member(key)).then(|| {
                    self.native_function(Native::WindowSetter(key.into()), &format!("set {key}"), 1)
                });
                Some(Property {
                    slot: Slot::accessor(Some(getter), setter),
                    enumerable: true,
                    writable: false,
                    configurable: !matches!(key, "window" | "document" | "location" | "top"),
                })
            }
            Value::Storage(_) => self
                .storage_items(value)
                .into_iter()
                .find(|(item_key, _)| item_key == key)
                .map(|(_, item)| Property::data(Value::String(item.into()))),
            Value::Dataset(_) => self
                .dataset_items(value)
                .into_iter()
                .find(|(item_key, _)| item_key == key)
                .map(|(_, item)| Property::data(Value::String(item.into()))),
            Value::ClassList(_) | Value::TokenList(_) => array_index(key)
                .and_then(|index| self.token_items(value).into_iter().nth(index as usize))
                .map(|token| Property {
                    writable: false,
                    ..Property::data(token)
                }),
            Value::NodeList(list) => {
                let indexed = match array_index(key) {
                    Some(index) => self
                        .list_nodes(list)
                        .get(index as usize)
                        .cloned()
                        .map(Value::Element),
                    None => None,
                };
                let enumerable = indexed.is_some();
                indexed
                    .or_else(|| {
                        (list.is_collection() && !self.inherits(value, key))
                            .then(|| self.named_item(list, key))
                            .flatten()
                    })
                    .map(|item| Property {
                        enumerable,
                        writable: enumerable && list.select().is_some(),
                        ..Property::data(item)
                    })
            }
            Value::Location(_)
                if self.worker_scope.is_none() && LOCATION_MEMBERS.contains(&key) =>
            {
                let member = self.get_property(value, key)?;
                let slot = if is_callable(&member) {
                    Slot::Data(member)
                } else {
                    let name = LOCATION_MEMBERS
                        .iter()
                        .find(|name| **name == key)
                        .expect("checked above");
                    let getter = self.native_function(
                        Native::HostGetter("Location", name),
                        &format!("get {key}"),
                        0,
                    );
                    let setter = (*name != "origin").then(|| {
                        self.native_function(
                            Native::HostSetter("Location", name),
                            &format!("set {key}"),
                            1,
                        )
                    });
                    Slot::accessor(Some(getter), setter)
                };
                Some(Property {
                    slot,
                    enumerable: true,
                    writable: false,
                    configurable: false,
                })
            }
            _ => None,
        })
    }

    pub(super) fn all_own_property_keys(
        &mut self,
        value: &Value,
    ) -> Result<Vec<String>, ScriptError> {
        if let Some(object) = self.wrapper_object(value) {
            let keys = self.all_own_property_keys(&Value::Object(object))?;
            return Ok(self.option_keys(value, keys));
        }
        if self.has_proxies
            && let Value::Object(object) = value
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            return self.proxy_own_keys(&proxy);
        }
        if let Value::Object(object) = value {
            let deferred_key = match &object.borrow().class {
                ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                _ => None,
            };
            if let Some(module_key) = deferred_key {
                self.ensure_deferred_evaluated(&module_key)?;
            }
        }
        let added = self.added_object(value).map(Value::Object);
        let mut keys = self.own_keys(value, false);
        if let Some(added) = &added {
            keys.extend(self.own_keys(added, false));
        }
        keys.extend(self.own_keys(value, true));
        if let Some(added) = &added {
            keys.extend(self.own_keys(added, true));
        }
        if let Value::TypedArray(array) = value
            && array.borrow().object.is_some()
        {
            let obj = Value::Object(super::typed_object(array));
            let sym_start = keys
                .iter()
                .position(|k| is_symbol_key(k))
                .unwrap_or(keys.len());
            let extra_str = self.own_keys(&obj, false);
            keys.splice(sym_start..sym_start, extra_str);
            keys.extend(self.own_keys(&obj, true));
        }
        Ok(keys)
    }

    pub(super) fn own_property_keys(
        &mut self,
        value: &Value,
        symbols: bool,
    ) -> Result<Vec<String>, ScriptError> {
        if let Some(object) = self.wrapper_object(value) {
            let keys = self.own_property_keys(&Value::Object(object), symbols)?;
            return Ok(if symbols {
                keys
            } else {
                self.option_keys(value, keys)
            });
        }
        if self.has_proxies
            && let Value::Object(object) = value
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            let keys = self.proxy_own_keys(&proxy)?;
            return Ok(keys
                .into_iter()
                .filter(|key| is_symbol_key(key) == symbols)
                .collect());
        }
        if let Value::Object(object) = value {
            let deferred_key = match &object.borrow().class {
                ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                _ => None,
            };
            if let Some(module_key) = deferred_key {
                self.ensure_deferred_evaluated(&module_key)?;
            }
        }
        let mut keys = self.own_keys(value, symbols);
        if let Some(added) = self.added_object(value) {
            keys.extend(self.own_keys(&Value::Object(added), symbols));
        }
        if let Value::TypedArray(array) = value
            && array.borrow().object.is_some()
        {
            keys.extend(self.own_keys(&Value::Object(super::typed_object(array)), symbols));
        }
        Ok(keys)
    }

    fn own_keys(&self, value: &Value, symbols: bool) -> Vec<String> {
        let keep = |key: &String| !is_private_key(key) && is_symbol_key(key) == symbols;
        match value {
            Value::Object(object) => {
                let borrowed = object.borrow();
                let mut keys: Vec<String> =
                    borrowed.ordered_keys().into_iter().filter(keep).collect();
                if let ObjectClass::String(text) = &borrowed.class
                    && !symbols
                {
                    let indices: Vec<String> = (0..super::strings::utf16_length(text))
                        .map(|index| index.to_string())
                        .collect();
                    keys.splice(0..0, indices);
                    let insert_at = keys
                        .iter()
                        .take_while(|key| array_index(key).is_some())
                        .count();
                    keys.insert(insert_at, "length".to_string());
                }
                if let ObjectClass::RuleList(_) = &borrowed.class
                    && !symbols
                {
                    let count = super::operations::exotic_length(&borrowed);
                    keys.splice(0..0, (0..count).map(|index| index.to_string()));
                }
                if let ObjectClass::NamedNodeMap(owner) = &borrowed.class
                    && !symbols
                {
                    let names = self.attribute_names(owner.id);
                    let indices = (0..names.len()).map(|index| index.to_string());
                    let mut listed: Vec<String> = indices.collect();
                    for name in names.into_iter().chain(keys) {
                        if !listed.contains(&name) {
                            listed.push(name);
                        }
                    }
                    keys = listed;
                }
                keys
            }
            Value::Array(array) => {
                let array = array.borrow();
                let mut indices: Vec<usize> = array
                    .iter()
                    .enumerate()
                    .filter(|(_, value)| !matches!(value, Value::Uninitialized))
                    .map(|(index, _)| index)
                    .chain(
                        array
                            .properties()
                            .iter()
                            .filter_map(|(name, _)| array_index(name).map(|index| index as usize)),
                    )
                    .collect();
                indices.sort_unstable();
                let mut keys: Vec<String> = if symbols {
                    Vec::new()
                } else {
                    indices.into_iter().map(|index| index.to_string()).collect()
                };
                if !symbols {
                    keys.push("length".to_string());
                }
                keys.extend(
                    array
                        .properties()
                        .iter()
                        .map(|(name, _)| name)
                        .filter(|name| array_index(name).is_none())
                        .filter(|name| keep(name))
                        .cloned(),
                );
                keys
            }
            Value::String(text) if !symbols => {
                let mut keys: Vec<String> = (0..super::strings::utf16_length(text))
                    .map(|index| index.to_string())
                    .collect();
                keys.push("length".to_string());
                keys
            }
            Value::TypedArray(array) if !symbols => {
                (0..super::typed::element_count(&array.borrow()))
                    .map(|index| index.to_string())
                    .collect()
            }
            Value::TypedArray(_) => Vec::new(),
            Value::Storage(_) if !symbols => self
                .storage_items(value)
                .into_iter()
                .map(|(key, _)| key)
                .collect(),
            Value::Dataset(_) if !symbols => self
                .dataset_items(value)
                .into_iter()
                .map(|(key, _)| key)
                .collect(),
            Value::Window if !symbols => {
                let global = self.page_global().borrow();
                let stored = |key: &str| {
                    global.values.contains_key(key) || global.accessors.contains_key(key)
                };
                let answered = WINDOW_MEMBERS
                    .iter()
                    .copied()
                    .chain(super::interfaces::window_handlers())
                    .filter(|key| {
                        self.worker_sender.is_none() && !stored(key) && self.exposes_global(key)
                    });
                answered
                    .map(str::to_string)
                    .chain(
                        global
                            .values
                            .keys()
                            .filter(|key| {
                                !key.starts_with(super::operations::GLOBAL_LEXICAL_PREFIX)
                            })
                            .chain(global.accessors.keys())
                            .cloned(),
                    )
                    .collect()
            }
            Value::ClassList(_) | Value::TokenList(_) if !symbols => {
                (0..self.token_items(value).len())
                    .map(|index| index.to_string())
                    .collect()
            }
            Value::NodeList(list) if !symbols => {
                let nodes = self.list_nodes(list);
                let mut keys: Vec<String> =
                    (0..nodes.len()).map(|index| index.to_string()).collect();
                if list.is_collection() {
                    let document = self.document.borrow();
                    let mut seen = HashSet::default();
                    keys.extend(
                        nodes
                            .iter()
                            .flat_map(|handle| {
                                ["id", "name"].map(|name| document.attribute(handle.id, name))
                            })
                            .flatten()
                            .filter(|name| !name.is_empty() && seen.insert(name.to_string()))
                            .map(|name| name.to_string()),
                    );
                }
                keys
            }
            Value::Location(_) if !symbols && self.worker_scope.is_none() => LOCATION_MEMBERS
                .iter()
                .map(|name| name.to_string())
                .collect(),
            other if !symbols => enumerable_object_properties(other.clone())
                .map(|entries| entries.into_iter().map(|(key, _)| key).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub(super) fn descriptor_from(
        &mut self,
        value: &Value,
    ) -> Result<(Property, [bool; 6]), ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("Property description must be an object"));
        }
        if let Value::Object(desc_h) = value {
            let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
            if let Some(desc_obj) = unsafe { heap.object_ref(desc_h) }
                && matches!(desc_obj.class, ObjectClass::Ordinary)
                && !desc_obj.is_orphan()
            {
                let proto_clean = match &desc_obj.prototype {
                    None => true,
                    Some(p) => {
                        ObjectHandle::ptr_eq(p, &self.intrinsics.object_prototype)
                            && unsafe { heap.object_ref(p) }
                                .is_some_and(|o| o.shape_id == self.intrinsics.object_proto_shape)
                    }
                };
                if proto_clean && let Some(parsed) = desc_obj.extract_plain_descriptor(heap) {
                    return Ok(parsed);
                }
            }
        }
        let mut present = [false; 6];
        let mut read =
            |runtime: &mut Self, key: &str, index: usize| -> Result<Option<Value>, ScriptError> {
                if runtime.has_property(value, key)? {
                    present[index] = true;
                    Ok(Some(runtime.get_property(value, key)?))
                } else {
                    Ok(None)
                }
            };
        let enumerable = read(self, "enumerable", 0)?.is_some_and(|value| value.truthy());
        let configurable = read(self, "configurable", 1)?.is_some_and(|value| value.truthy());
        let data = read(self, "value", 2)?;
        let writable = read(self, "writable", 3)?.is_some_and(|value| value.truthy());
        let get = read(self, "get", 4)?;
        let set = read(self, "set", 5)?;
        for accessor in [&get, &set].into_iter().flatten() {
            if !matches!(accessor, Value::Undefined) && !is_callable(accessor) {
                return Err(self.type_error("Getter and setter must be functions"));
            }
        }
        let is_accessor = present[4] || present[5];
        if is_accessor && (present[2] || present[3]) {
            return Err(self.type_error(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            ));
        }
        let slot = if is_accessor {
            Slot::accessor(
                get.filter(|value| !matches!(value, Value::Undefined)),
                set.filter(|value| !matches!(value, Value::Undefined)),
            )
        } else {
            Slot::Data(data.unwrap_or(Value::Undefined))
        };
        Ok((
            Property {
                slot,
                enumerable,
                writable,
                configurable,
            },
            present,
        ))
    }

    pub(super) fn descriptor_property(
        &mut self,
        descriptor: &Value,
    ) -> Result<Property, ScriptError> {
        Ok(self.descriptor_from(descriptor)?.0)
    }

    pub(super) fn create_data_property_or_throw(
        &mut self,
        target: &Value,
        key: String,
        value: Value,
    ) -> Result<(), ScriptError> {
        if self.has_proxies
            && let Value::Object(object) = target
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            let descriptor = self.object_from_entries(vec![
                ("value".to_string(), value),
                ("writable".to_string(), Value::Bool(true)),
                ("enumerable".to_string(), Value::Bool(true)),
                ("configurable".to_string(), Value::Bool(true)),
            ]);
            if !self.proxy_define(&proxy, &key, &descriptor)? {
                return Err(self.type_error(format!(
                    "'defineProperty' on proxy: trap returned falsish for property '{key}'"
                )));
            }
            return Ok(());
        }
        self.apply_property_descriptor(
            target,
            key,
            Property::data(value),
            [true, true, true, true, false, false],
        )
    }

    // ValidateAndApplyPropertyDescriptor for ordinary objects
    pub(super) fn define_property_value(
        &mut self,
        target: &Value,
        key: String,
        descriptor: &Value,
    ) -> Result<(), ScriptError> {
        if self.has_proxies
            && let Value::Object(object) = target
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            if !self.proxy_define(&proxy, &key, descriptor)? {
                return Err(self.type_error(format!(
                    "'defineProperty' on proxy: trap returned falsish for property '{key}'"
                )));
            }
            return Ok(());
        }
        let (property, present) = self.descriptor_from(descriptor)?;
        self.apply_property_descriptor(target, key, property, present)
    }

    pub(super) fn apply_property_descriptor(
        &mut self,
        target: &Value,
        key: String,
        mut property: Property,
        present: [bool; 6],
    ) -> Result<(), ScriptError> {
        if matches!(target, Value::ClassList(_) | Value::TokenList(_))
            && array_index(&key).is_some()
        {
            return Err(self.type_error(format!("Cannot redefine token list index '{key}'")));
        }
        if let Value::Element(handle) = target
            && let Some(index) = array_index(&key)
            && self.is_select(handle.id)
        {
            if let Slot::Data(value) = property.slot {
                return self.set_option_at(handle.id, index, value);
            }
            return Err(self.type_error(format!("Cannot redefine option '{key}'")));
        }
        let object = match target {
            Value::Object(object) => object.clone(),
            Value::TypedArray(array) => match super::typed::canonical_numeric_index(&key) {
                Some(number) => {
                    let index = super::typed::valid_index(&array.borrow(), number);
                    let immutable = self.is_immutable_buffer(&array.borrow().buffer);
                    if immutable {
                        let Some(index) = index else {
                            return Err(self.type_error(format!("Cannot redefine property: {key}")));
                        };
                        let refused = (present[1] && property.configurable)
                            || (present[0] && !property.enumerable)
                            || present[4]
                            || present[5]
                            || (present[3] && property.writable);
                        if refused {
                            return Err(self.type_error(format!("Cannot redefine property: {key}")));
                        }
                        if let (true, Slot::Data(value)) = (present[2], property.slot) {
                            let current = super::typed::read_element(&array.borrow(), index)
                                .unwrap_or(Value::Undefined);
                            if !same_value(&current, &value) {
                                return Err(
                                    self.type_error(format!("Cannot redefine property: {key}"))
                                );
                            }
                        }
                        return Ok(());
                    }
                    // a mutable element is always a writable, enumerable and configurable value
                    let refused = (present[1] && !property.configurable)
                        || (present[0] && !property.enumerable)
                        || present[4]
                        || present[5]
                        || (present[3] && !property.writable);
                    let Some(index) = index.filter(|_| !refused) else {
                        return Err(self.type_error(format!("Cannot redefine property: {key}")));
                    };
                    if let (true, Slot::Data(value)) = (present[2], property.slot) {
                        return self.typed_set(array, index, value);
                    }
                    return Ok(());
                }
                None => super::typed_object(array),
            },
            Value::Array(array) => {
                return self.define_array_property(array, key, property, present);
            }
            Value::Window => {
                let existing = self.own_property_of(&Value::Window, &key)?;
                if existing.is_none() && !self.page_global().borrow().extensible {
                    return Err(self.type_error(format!(
                        "Cannot define property {key}, object is not extensible"
                    )));
                }
                if let Some(current) = existing {
                    if !current.configurable {
                        let changes_kind = (present[4] || present[5])
                            != matches!(current.slot, Slot::Accessor { .. })
                            && (present[2] || present[3] || present[4] || present[5]);
                        let invalid = (present[1] && property.configurable)
                            || (present[0] && property.enumerable != current.enumerable)
                            || changes_kind
                            || match (&current.slot, &property.slot) {
                                (Slot::Data(old), Slot::Data(new)) => {
                                    !current.writable
                                        && ((present[3] && property.writable)
                                            || (present[2] && !same_value(old, new)))
                                }
                                (Slot::Accessor(old), Slot::Accessor(new)) => {
                                    (present[4] && !same_optional(&old.get, &new.get))
                                        || (present[5] && !same_optional(&old.set, &new.set))
                                }
                                _ => false,
                            };
                        if invalid {
                            return Err(self.type_error(format!("Cannot redefine property: {key}")));
                        }
                    }
                    if !present[0] {
                        property.enumerable = current.enumerable;
                    }
                    if !present[1] {
                        property.configurable = current.configurable;
                    }
                    match (&current.slot, &mut property.slot) {
                        (Slot::Data(old), Slot::Data(new)) if !(present[4] || present[5]) => {
                            if !present[2] {
                                *new = old.clone();
                            }
                            if !present[3] {
                                property.writable = current.writable;
                            }
                        }
                        (Slot::Accessor(old), Slot::Accessor(new)) => {
                            if !present[4] {
                                new.get = old.get.clone();
                            }
                            if !present[5] {
                                new.set = old.set.clone();
                            }
                        }
                        (Slot::Accessor { .. }, Slot::Data(_)) if !(present[2] || present[3]) => {
                            property.slot = current.slot.clone();
                        }
                        _ => {}
                    }
                }
                let mut global = self.page_global().borrow_mut();
                match property.slot {
                    Slot::Data(value)
                        if property.writable && property.enumerable && property.configurable =>
                    {
                        global.accessors.remove(&key);
                        global.hidden.remove(&key);
                        global.values.insert(key, value);
                    }
                    _ => {
                        global.values.remove(&key);
                        global.accessors.insert(key, property);
                    }
                }
                return Ok(());
            }
            // defining a value under a name sets the item, or the attribute of the element
            Value::Storage(_) | Value::Dataset(_)
                if !is_symbol_key(&key) && matches!(property.slot, Slot::Data(_)) =>
            {
                let Slot::Data(value) = property.slot else {
                    unreachable!("checked above")
                };
                return self.set_property(target, &key, value, true);
            }
            other => match self
                .wrapper_object(other)
                .or_else(|| self.added_object_or_new(other))
            {
                Some(object) => object,
                None => {
                    return Err(self.type_error("Object.defineProperty called on non-object"));
                }
            },
        };
        let is_deferred_ns = match &object.borrow().class {
            ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
            _ => None,
        };
        if let Some(module_key) = is_deferred_ns {
            if key == "then" {
                return Err(self.type_error(format!("Cannot define property {key}")));
            }
            if !is_symbol_key(&key) {
                self.ensure_deferred_evaluated(&module_key)?;
            }
        }
        if !is_symbol_key(&key)
            && matches!(
                object.borrow().class,
                ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
            )
        {
            let current = object.borrow().property(&key).map(|p| p.to_property());
            let Some(current) = current else {
                return Err(self.type_error(format!("Cannot define property {key}")));
            };
            let current_val = current
                .slot
                .value()
                .map(Value::resolve)
                .unwrap_or(Value::Undefined);
            if matches!(current_val, Value::Uninitialized) {
                return Err(
                    self.reference_error(format!("Cannot access '{key}' before initialization"))
                );
            }
            let invalid = (present[1] && property.configurable)
                || (present[0] && !property.enumerable)
                || present[4]
                || present[5]
                || (present[3] && !property.writable)
                || (present[2]
                    && !same_value(
                        &current_val,
                        property.slot.value().unwrap_or(&Value::Undefined),
                    ));
            if invalid {
                return Err(self.type_error(format!("Cannot redefine property: {key}")));
            }
            return Ok(());
        }
        let mapped_entry = {
            let borrowed = object.borrow();
            if let ObjectClass::Arguments(Some(mapped)) = &borrowed.class {
                mapped
                    .slot_for(&key)
                    .map(|(idx, slot)| (idx, slot, mapped.scope.clone()))
            } else {
                None
            }
        };
        let existing = {
            let borrowed = object.borrow();
            match borrowed.property(&key) {
                Some(property) => {
                    let mut property = property.to_property();
                    if let Some((_, slot, ref scope)) = mapped_entry {
                        property.slot = Slot::Data(scope.borrow().slots[slot as usize].clone());
                    }
                    Some(property)
                }
                None => match &borrowed.class {
                    ObjectClass::String(text) => string_own_property(text, &key),
                    _ => None,
                },
            }
        };
        match existing {
            None => {
                if !object.borrow().extensible {
                    return Err(self.type_error(format!(
                        "Cannot define property {key}, object is not extensible"
                    )));
                }
                object.borrow_mut().define(key.clone(), property);
                if ObjectHandle::ptr_eq(&object, &self.intrinsics.array_prototype) {
                    self.sync_array_prototype_length(&key);
                }
            }
            Some(current) => {
                if !current.configurable {
                    let changes_kind = (present[4] || present[5])
                        != matches!(current.slot, Slot::Accessor { .. })
                        && (present[2] || present[3] || present[4] || present[5]);
                    let invalid = (present[1] && property.configurable)
                        || (present[0] && property.enumerable != current.enumerable)
                        || changes_kind
                        || match (&current.slot, &property.slot) {
                            (Slot::Data(old), Slot::Data(new)) => {
                                !current.writable
                                    && ((present[3] && property.writable)
                                        || (present[2] && !same_value(old, new)))
                            }
                            (Slot::Accessor(old), Slot::Accessor(new)) => {
                                (present[4] && !same_optional(&old.get, &new.get))
                                    || (present[5] && !same_optional(&old.set, &new.set))
                            }
                            _ => false,
                        };
                    if invalid {
                        return Err(self.type_error(format!("Cannot redefine property: {key}")));
                    }
                }
                if !present[0] {
                    property.enumerable = current.enumerable;
                }
                if !present[1] {
                    property.configurable = current.configurable;
                }
                match (&current.slot, &mut property.slot) {
                    (Slot::Data(old), Slot::Data(new)) if !(present[4] || present[5]) => {
                        if !present[2] {
                            *new = old.clone();
                        }
                        if !present[3] {
                            property.writable = current.writable;
                        }
                    }
                    (Slot::Accessor(old), Slot::Accessor(new)) => {
                        if !present[4] {
                            new.get = old.get.clone();
                        }
                        if !present[5] {
                            new.set = old.set.clone();
                        }
                    }
                    (Slot::Accessor { .. }, Slot::Data(_)) if !(present[2] || present[3]) => {
                        property.slot = current.slot.clone();
                    }
                    _ => {}
                }
                let updated_data = if present[2] && !(present[4] || present[5]) {
                    property.slot.value().cloned()
                } else {
                    None
                };
                let unmap = mapped_entry.is_some()
                    && (present[4] || present[5] || (present[3] && !property.writable));
                object.borrow_mut().define(key.clone(), property);
                if ObjectHandle::ptr_eq(&object, &self.intrinsics.array_prototype) {
                    self.sync_array_prototype_length(&key);
                }
                if let Some((idx, slot, scope)) = mapped_entry {
                    if let Some(value) = updated_data {
                        scope.borrow_mut().slots[slot as usize] = value;
                    }
                    if unmap
                        && let ObjectClass::Arguments(Some(mapped)) = &mut object.borrow_mut().class
                    {
                        mapped.slots[idx] = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn define_properties(&mut self, target: &Value, properties: &Value) -> Result<(), ScriptError> {
        let props = self.coerce_object(properties.clone())?;
        let entries = self.own_enumerable_entries(&props)?;
        let mut parsed = Vec::with_capacity(entries.len());
        for (key, descriptor) in entries {
            let (property, present) = self.descriptor_from(&descriptor)?;
            parsed.push((key, descriptor, property, present));
        }
        for (key, descriptor, property, present) in parsed {
            if self.has_proxies
                && let Value::Object(object) = target
                && let Some(proxy) = super::reflect::proxy_of(object)
            {
                if !self.proxy_define(&proxy, &key, &descriptor)? {
                    return Err(self.type_error(format!(
                        "'defineProperty' on proxy: trap returned falsish for property '{key}'"
                    )));
                }
            } else {
                self.apply_property_descriptor(target, key, property, present)?;
            }
        }
        Ok(())
    }

    pub(super) fn function_source(&self, value: &Value) -> String {
        if let Value::Object(object) = value {
            let borrowed = object.borrow();
            match &borrowed.class {
                ObjectClass::Function(closure) => {
                    if let Some((source, start, end)) = &closure.code.source {
                        return source[*start..*end].to_string();
                    }
                }
                ObjectClass::Native(_) => {
                    let name = match borrowed.get("name") {
                        Some(Value::String(name)) => name.to_string(),
                        _ => String::new(),
                    };
                    return native_source(&name);
                }
                _ => {}
            }
        }
        "function () { [native code] }".to_string()
    }

    pub(super) fn array_like_values(&mut self, value: &Value) -> Result<Vec<Value>, ScriptError> {
        match value {
            Value::Undefined | Value::Null => Ok(Vec::new()),
            Value::Array(array) => {
                let list = {
                    let borrowed = array.borrow();
                    (borrowed.extra.is_none()
                        && !borrowed
                            .values
                            .iter()
                            .any(|v| matches!(v, Value::Uninitialized)))
                    .then(|| borrowed.to_vec())
                };
                match list {
                    Some(values) => Ok(values),
                    None => self.array_like_list(value),
                }
            }
            Value::Object(_) | Value::TypedArray(_) => self.array_like_list(value),
            _ => Err(self.type_error("CreateListFromArrayLike called on non-object")),
        }
    }

    pub(super) fn sync_array_prototype_length(&self, key: &str) {
        let Some(index) = array_index(key) else {
            return;
        };
        let mut proto = self.intrinsics.array_prototype.borrow_mut();
        let current = match proto.get("length") {
            Some(Value::Number(n)) => *n,
            _ => 0.0,
        };
        let needed = (index as f64) + 1.0;
        if needed > current
            && let Some(Slot::Data(slot)) = proto.slot_mut("length")
        {
            *slot = Value::Number(needed);
        }
    }

    fn this_number(&mut self, this: &Value, method: &str) -> Result<f64, ScriptError> {
        match this {
            Value::Number(number) => Ok(*number),
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Number(number) => Ok(*number),
                _ => Err(runtime_error(format!(
                    "Number.prototype.{method} requires that 'this' be a Number"
                ))),
            },
            _ => Err(runtime_error(format!(
                "Number.prototype.{method} requires that 'this' be a Number"
            ))),
        }
        .map_err(|error| self.type_error(error.message))
    }

    fn this_symbol(&mut self, this: &Value) -> Result<String, ScriptError> {
        match this {
            Value::Symbol(key) => Ok(key.to_string()),
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Symbol(key) => Ok(key.to_string()),
                _ => Err(runtime_error("not a symbol")),
            },
            _ => Err(runtime_error("not a symbol")),
        }
        .map_err(|_| self.type_error("Symbol.prototype method requires that 'this' be a Symbol"))
    }

    fn generator_state(
        &mut self,
        this: &Value,
    ) -> Result<Rc<RefCell<vm::GeneratorState>>, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::Generator(state) = &object.borrow().class
        {
            return Ok(state.clone());
        }
        Err(self.type_error("next method called on incompatible receiver"))
    }

    pub(super) fn call_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if let Some(answer) = self.wrong_receiver(native, &this) {
            return answer;
        }
        match native {
            Native::Dom(member) => self.call_dom(*member, this, arguments),
            Native::HtmlCollectionLength => match this {
                Value::NodeList(nodes) => Ok(Value::Number(self.list_nodes(&nodes).len() as f64)),
                _ => Err(self.type_error("Illegal invocation")),
            },
            Native::WindowGetter(name) => self.own_window_value(name),
            Native::WindowSetter(name) => {
                let value = arguments.into_iter().next().unwrap_or(Value::Undefined);
                self.window_set(name, value, false)?;
                Ok(Value::Undefined)
            }
            Native::NavigatorGetter(name) => match this {
                Value::Navigator => Ok(self.member_navigator(name).unwrap_or(Value::Undefined)),
                _ => Err(self.type_error("Illegal invocation")),
            },
            Native::HostGetter(interface, name) => self.host_member(&this, interface, name),
            Native::RecordGetter(interface, name) => self.record_attribute(&this, interface, name),
            Native::Trusted(member) => self.call_trusted(*member, &this, &arguments),
            Native::KeptGetter(name) => self.kept_attribute(&this, name),
            Native::TouchListItem => self.touch_list_item(&this, &arguments),
            Native::HostSetter(interface, name) => {
                if !self.belongs_to(&this, interface) {
                    return Err(self.type_error("Illegal invocation"));
                }
                let value = arguments.into_iter().next().unwrap_or(Value::Undefined);
                // a property added over the member may well call it
                let covered = self.added_property(&this, name).is_some();
                self.builtins_only.set(covered);
                let set = self.set_property(&this, name, value, true);
                self.builtins_only.set(false);
                set?;
                Ok(Value::Undefined)
            }
            Native::HandlerGetter(interface, name) => {
                self.handler_attribute(&this, interface, name)
            }
            Native::HandlerSetter(interface, name) => {
                let value = arguments.into_iter().next().unwrap_or(Value::Undefined);
                self.set_handler_attribute(&this, interface, name, value)
            }
            Native::HostMethod(interface, name) => {
                let method = self.host_member(&this, interface, name)?;
                self.call_function(method, this, arguments)
            }
            Native::CaretRect => self.host_member(&this, "CaretPosition", "\u{10ffff}#caretRect"),
            Native::String(method) => self.call_string_method_slice(*method, &this, &arguments),
            // an index nothing was put at leaves a method as undefined
            Native::Array(method) => self
                .call_array_method(*method, this, arguments)
                .map(Value::filled),
            Native::Collection(method) => self.call_collection(*method, this, arguments, None),
            Native::Math(function) => self.call_math(*function, arguments),
            Native::RegExp(method) => self.call_regexp(*method, this, arguments, None),
            Native::Reflect(method) => self.call_reflect(*method, arguments, None),
            Native::Promise(function) => {
                self.call_promise_function((**function).clone(), this, arguments)
            }
            Native::Event(member) => self.call_event_member(*member, this, arguments),
            Native::Window(method) => self.call_window_method(*method, this, arguments),
            Native::Global(builtin) if builtin.is_window_timer() => {
                self.call_window_timer(this, 0, Value::Builtin(builtin.clone()), arguments)
            }
            Native::Global(builtin) => match &**builtin {
                Builtin::Native(native) => self.call_native(native, this, arguments),
                _ => self.call_builtin(builtin.clone(), arguments),
            },
            Native::Frame(method) => self.call_frame_method(*method, this, arguments),
            Native::Remote(method) => self.call_remote_method(*method, arguments),
            Native::Console(method) => self.call_console(*method, arguments),
            Native::Helper(member) => self.call_iterator_helper(*member, this, arguments),
            Native::ArrayIteratorNext => self.call_array_iter_next(this),
            Native::IteratorSelf => Ok(this),
            Native::ObjectValues | Native::ObjectEntries => self.call_object_values_entries(
                matches!(native, Native::ObjectEntries),
                argument(&arguments, 0),
            ),
            Native::ObjectAssign => self.call_object_assign(argument(&arguments, 0), arguments),
            Native::ObjectFreeze
            | Native::ObjectSeal
            | Native::ObjectPreventExtensions
            | Native::ObjectIsFrozen
            | Native::ObjectIsSealed => self.call_object_integrity(native, argument(&arguments, 0)),
            Native::ObjectConstructor
            | Native::ObjectCreate
            | Native::ObjectDefineProperty
            | Native::ObjectDefineProperties
            | Native::ObjectGetPrototypeOf
            | Native::ObjectSetPrototypeOf
            | Native::ObjectGetOwnPropertyNames
            | Native::ObjectGetOwnPropertySymbols
            | Native::ObjectGetOwnPropertyDescriptor
            | Native::ObjectGetOwnPropertyDescriptors
            | Native::ObjectKeys
            | Native::ObjectFromEntries
            | Native::ObjectIs
            | Native::ObjectIsExtensible
            | Native::ObjectHasOwn
            | Native::ObjectHasOwnProperty
            | Native::ObjectIsPrototypeOf
            | Native::ObjectPropertyIsEnumerable
            | Native::ObjectToString
            | Native::ObjectToLocaleString
            | Native::ObjectValueOf
            | Native::ObjectProtoGetter
            | Native::ObjectProtoSetter
            | Native::ObjectDefineGetter
            | Native::ObjectDefineSetter
            | Native::ObjectLookupGetter
            | Native::ObjectLookupSetter => self.call_object_native(native, this, arguments),
            Native::FunctionConstructor
            | Native::AsyncFunctionConstructor
            | Native::GeneratorFunctionConstructor
            | Native::AsyncGeneratorFunctionConstructor
            | Native::FunctionPrototype
            | Native::FunctionCall
            | Native::FunctionApply
            | Native::FunctionBind
            | Native::FunctionToString
            | Native::FunctionHasInstance
            | Native::ThrowTypeError
            | Native::SymbolConstructor
            | Native::SymbolFor
            | Native::SymbolKeyFor
            | Native::SymbolToString
            | Native::SymbolValueOf
            | Native::SymbolToPrimitive
            | Native::SymbolDescription
            | Native::ErrorConstructor(_)
            | Native::ErrorToString
            | Native::ErrorIsError
            | Native::RegExpEscape
            | Native::ErrorStackGet
            | Native::ErrorStackSet
            | Native::CapturedStackGet
            | Native::CapturedStackSet
            | Native::ErrorCaptureStackTrace => {
                self.call_function_symbol_error_native(native, this, arguments)
            }
            Native::ArrayFrom => self.call_array_from(this, arguments),
            Native::Date(method) => self.call_date(*method, this, arguments, None),
            Native::Typed(method) => self.call_typed(*method, this, arguments, None),
            Native::Codec(method) => self.call_codec(*method, this, arguments, None),
            Native::Intl(method) => self.call_intl((**method).clone(), this, arguments),
            Native::Range(member) => self.call_range_member(*member, this, arguments),
            Native::FileSystem(member) => self.call_file_system(member.clone(), this, arguments),
            Native::Transfer(member) => self.call_transfer(*member, this, arguments),
            Native::Attribute(member) => self.call_attribute(*member, &this, &arguments),
            Native::Highlight(member) => self.call_highlight(*member, this, arguments),
            Native::Observer(method) => self.call_observer_method(*method, this, arguments),
            Native::Xhr(member) => self.call_xhr(*member, this, arguments),
            Native::Socket(member) => self.call_socket(*member, this, arguments),
            Native::Notice(member) => self.call_notice(*member, this, arguments),
            Native::Channel(member) => self.call_channel(*member, this, arguments),
            Native::ChannelDeliver => self.deliver_broadcasts(),
            Native::Watcher(member) => self.call_watcher(*member, this),
            Native::Reader(member) => self.call_reader(*member, this, arguments),
            Native::SyncRead(format) => self.read_sync(*format, &this, &arguments),
            Native::ReaderDeliver(id, generation) => self.deliver_reader(*id, *generation),
            Native::Port(member) => self.call_port(*member, this, arguments),
            Native::Walk(member) => self.call_walk(*member, this, arguments),
            Native::Markup(member) => self.call_markup(*member, this, arguments),
            Native::Path(member) => self.call_path(*member, this, arguments),
            Native::Matrix(member) => self.call_matrix(*member, this, arguments),
            Native::Svg(member) => self.call_svg(*member, &this, &arguments),
            Native::Segmenter(member) => self.call_segmenter(*member, this, arguments),
            Native::Disposable(member, asynchronous) => {
                self.call_disposable(*member, *asynchronous, this, arguments)
            }
            Native::Atomics(op) => self.call_atomics(*op, arguments),
            Native::Locale(member) => self.call_locale(*member, this, arguments),
            Native::DisplayNames(member) => self.call_display_names(*member, this, arguments),
            Native::DurationFormat(member) => self.call_duration_format(*member, this, arguments),
            Native::Offscreen(member) => self.call_offscreen(*member, this, arguments),
            Native::Canvas(member) => self.call_canvas(*member, &this, &arguments),
            Native::Internals(member) => self.call_internals(*member, &this, &arguments),
            Native::States(member) => self.call_states(*member, &this, &arguments),
            Native::UrlPattern(member) => self.call_url_pattern(*member, this, arguments),
            Native::MediaMetadata => Err(self.type_error(
                "Failed to construct 'MediaMetadata': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::OverconstrainedError => Err(self.type_error(
                "Failed to construct 'OverconstrainedError': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::XPath(member) => self.call_xpath(*member, this, arguments),
            Native::StyleOm(member) => self.call_style_om(*member, this, arguments),
            Native::Navigation(member) => self.call_navigation(*member, this, arguments),
            Native::WebGl(member) => self.call_webgl(*member, this, arguments),
            Native::Temporal(member) => self.call_temporal(*member, this, arguments),
            Native::PerfObserver(member) => self.call_perf_observer(*member, this, arguments),
            Native::PerfDeliver(observer) => self.deliver_perf_entries(observer),
            Native::PerfField(interface, field) => self.entry_field(&this, *interface, field),
            Native::PerfJson(interface) => self.entry_json(&this, *interface),
            Native::PerfBufferFull => self.resource_buffer_full(),
            Native::PerfMark => Err(self.type_error(
                "Failed to construct 'PerformanceMark': Please use the 'new' operator, this DOM \
                 object constructor cannot be called as a function.",
            )),
            Native::ViewTransition(transition, which) => {
                self.step_view_transition(transition, *which, argument(&arguments, 0))
            }
            Native::Cssom(member) => self.call_cssom(*member, this, arguments),
            Native::AdoptedSheets(root, method) => self.edit_adopted_sheets(*root, *method, arguments),
            Native::Font(member) => self.call_font(*member, this, arguments),
            Native::Stream(function) => self.call_stream((**function).clone(), this, arguments),
            Native::Nav(function) => self.call_nav((**function).clone(), this, arguments),
            Native::Anim(member) => self.call_animation(*member, this, arguments),
            Native::AnimEffect(member) => self.call_effect(*member, this, arguments),
            Native::AnimUpdate(id, generation) => {
                self.update_animation(*id, *generation);
                Ok(Value::Undefined)
            }
            Native::AnimFinish(id) => {
                self.finish_animation(*id);
                Ok(Value::Undefined)
            }
            Native::AnimEvent(id, kind, time) => {
                self.fire_animation_event(*id, kind, *time)?;
                Ok(Value::Undefined)
            }
            Native::Shape(member) => self.call_shape(*member, this, arguments),
            Native::PortDeliver => self.deliver_port_messages(),
            Native::Url(member) => self.call_url(*member, this, arguments),
            Native::UrlSearchParams(member) => {
                self.call_url_search_params(*member, this, arguments)
            }
            Native::CustomElements(method) => self.call_registry(*method, &this, arguments),
            Native::XhrDeliver(id, generation) => self.deliver_xhr(*id, *generation),
            Native::ImageDeliver(node, generation) => self.deliver_image(*node, *generation),
            Native::PageLoad => self.finish_loading(),
            Native::ScriptSupports => {
                let Some(kind) = arguments.first() else {
                    return Err(self.type_error(
                        "Failed to execute 'supports' on 'HTMLScriptElement': 1 argument required, but only 0 present.",
                    ));
                };
                let kind = self.coerce_string(kind.clone())?;
                Ok(Value::Bool(matches!(
                    kind.as_str(),
                    "classic" | "module" | "importmap"
                )))
            }
            Native::ScriptElement(node) => self.run_script_element(*node),
            Native::AsyncScript(script) => {
                let resources = self.resources.clone().unwrap_or_default();
                script.run(self, &resources);
                Ok(Value::Undefined)
            }
            Native::LinkElement(node, generation) => self.run_link_element(*node, *generation),
            Native::ParsedLink(node, loaded) => self.run_parsed_link(*node, *loaded),
            Native::Headers(member) => self.call_headers(*member, this, arguments),
            Native::DialogClose(node) => self.deliver_dialog_close(*node),
            Native::Toggle(node) => self.deliver_toggle(*node),
            Native::FieldSelected(node) => self.deliver_field_selection(*node),
            Native::SmilFrame => self.step_smil(),
            Native::RejectionHandled => {
                self.deliver_rejection_handled(&argument(&arguments, 0))
            }
            Native::HashChange(change) => self.deliver_hashchange(change),
            Native::MediaLoad(node, generation) => self.deliver_media_load(*node, *generation),
            Native::TrackLoad(node) => self.deliver_track_load(*node),
            #[cfg_attr(not(feature = "media"), allow(unreachable_code))]
            Native::MediaCue(cue) => {
                let (node, generation, cue) = (**cue).clone();
                self.deliver_media_cue(node, generation, cue)
            }
            Native::TextTrack(member) => self.call_text_track(*member, this, arguments),
            #[cfg(feature = "media")]
            Native::MediaSource(member) => {
                self.call_media_source((**member).clone(), this, arguments)
            }
            Native::Audio(member) => self.call_audio(*member, this, arguments),
            Native::AudioEvent(id, name) => self.deliver_audio_event(*id, name),
            Native::AudioWorkletPortPost => self.call_audio_worklet_port_post(arguments),
            Native::Wasm(member) => self.call_wasm(member, this, arguments),
            Native::WebGpu(member) => self.call_webgpu(member, this, arguments),
            Native::WebCodecs(member) => self.call_webcodecs(member, this, arguments),
            Native::Caches(interface, name) => self.call_caches(interface, name, &this, &arguments),
            Native::CacheStep(step) => self.step_cache(step, &arguments),
            Native::IndexedDb(interface, name) => {
                self.call_indexed_db(interface, name, &this, &arguments)
            }
            Native::MediaRecorder(member) => self.call_media_recorder(*member, this, arguments),
            Native::ImageBitmapWidth | Native::ImageBitmapHeight | Native::ImageBitmapClose => {
                self.call_image_bitmap(native, this)
            }
            Native::BitmapRendererCanvas => self.renderer_canvas(&this).map(|(canvas, _)| canvas),
            Native::BitmapRendererTransfer => self.show_image_bitmap(&this, arguments.first()),
            Native::FetchAbort(id) => self.abort_fetch(*id),
            Native::Source(member) => self.call_source(*member, this),
            Native::Worker(member) => self.call_worker(*member, this, arguments),
            Native::SourceReconnect(id) => self.reconnect_source(*id),
            Native::HostCreateRealm
            | Native::HostEvalScript(_)
            | Native::HostDetachArrayBuffer
            | Native::HostGc => self.call_host_realm_native(native, arguments),
            _ => self.call_builtin_misc_native(native, this, arguments),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_host_realm_native(
        &mut self,
        native: &Native,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match native {
            Native::HostCreateRealm => Ok(self.create_host_realm_object()),
            Native::HostEvalScript(realm_id) => {
                let source = match arguments.first() {
                    Some(Value::String(text)) => text.to_string(),
                    Some(other) => self.coerce_string(other.clone())?,
                    None => String::new(),
                };
                self.with_realm(*realm_id, |rt| rt.eval_script_value(&source))
            }
            Native::HostDetachArrayBuffer => {
                if let Some(Value::Bytes(buffer)) = arguments.first()
                    && !self.is_shared_buffer(buffer)
                {
                    if buffer.borrow().wasm.is_some() {
                        return Err(self.type_error("Cannot detach a WebAssembly memory buffer"));
                    }
                    buffer.borrow_mut().detach();
                }
                Ok(Value::Undefined)
            }
            Native::HostGc => Ok(Value::Undefined),
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_values_entries(
        &mut self,
        entries: bool,
        first: Value,
    ) -> Result<Value, ScriptError> {
        let target = self.coerce_object(first)?;
        if let Value::Object(obj) = &target {
            let borrowed = obj.borrow();
            if matches!(borrowed.class, ObjectClass::Ordinary)
                && borrowed.has_no_indexed_keys()
                && borrowed.has_no_accessors()
            {
                let keys = borrowed.shape_keys();
                let slots = borrowed.slots();
                let mut values = Vec::with_capacity(keys.len());
                for (index, (key, slot)) in keys.iter().zip(slots).enumerate() {
                    if !borrowed.is_slot_enumerable(index)
                        || is_symbol_key(key)
                        || super::object::is_private_key(key)
                    {
                        continue;
                    }
                    if let Slot::Data(val) = slot
                        && !matches!(val, Value::Binding(_) | Value::ConstBinding(_))
                    {
                        values.push(if entries {
                            Self::new_array(vec![Value::String(JsStr::from(&**key)), val.clone()])
                        } else {
                            val.clone()
                        });
                    }
                }
                return Ok(Self::new_array(values));
            }
        }
        let keys = self.all_own_property_keys(&target)?;
        let mut values = Vec::new();
        for key in keys {
            if is_symbol_key(&key) {
                continue;
            }
            if let Some(prop) = self.own_property_of(&target, &key)?
                && prop.enumerable
            {
                let value = self.get_property(&target, &key)?;
                values.push(if entries {
                    Self::new_array(vec![Value::String(key.into()), value])
                } else {
                    value
                });
            }
        }
        Ok(Self::new_array(values))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn try_object_assign_plain(
        &self,
        heap: &super::heap::Heap,
        target_h: &ObjectHandle,
        sources: &[Value],
    ) -> usize {
        let target_ok = unsafe { heap.object_ref(target_h) }.is_some_and(|t| {
            matches!(t.class, ObjectClass::Ordinary)
                && !t.is_orphan()
                && t.extensible
                && t.has_no_accessors()
                && match t.own_prototype() {
                    None => true,
                    Some(p) => {
                        ObjectHandle::ptr_eq(p, &self.intrinsics.object_prototype)
                            && unsafe { heap.object_ref(p) }
                                .is_some_and(|o| o.shape_id() == self.intrinsics.object_proto_shape)
                    }
                }
        });
        if !target_ok {
            return 0;
        }
        let mut done = 0usize;
        for source in sources {
            match source {
                Value::Undefined | Value::Null => {
                    done += 1;
                    continue;
                }
                Value::Object(from_h) => {
                    if ObjectHandle::ptr_eq(target_h, from_h) {
                        let ok = unsafe { heap.object_ref(from_h) }.is_some_and(|fb| {
                            matches!(fb.class, ObjectClass::Ordinary)
                                && !fb.is_orphan()
                                && fb.has_no_indexed_keys()
                                && fb.has_no_accessors()
                                && fb.slots().iter().all(|slot| {
                                    matches!(
                                        slot,
                                        Slot::Data(v)
                                            if !matches!(v, Value::Binding(_) | Value::ConstBinding(_))
                                    )
                                })
                        });
                        if ok {
                            done += 1;
                            continue;
                        }
                        break;
                    }
                    let extracted = {
                        let Some(fb) = (unsafe { heap.object_ref(from_h) }) else {
                            break;
                        };
                        if !matches!(fb.class, ObjectClass::Ordinary)
                            || fb.is_orphan()
                            || !fb.has_no_indexed_keys()
                            || !fb.has_no_accessors()
                            || fb.slots().len() > 8
                        {
                            None
                        } else {
                            let mut ok = true;
                            let mut count = 0usize;
                            let mut indices = [0u8; 8];
                            let mut vals = [const { Value::Undefined }; 8];
                            for (index, (key, slot)) in
                                fb.shape_keys().iter().zip(fb.slots()).enumerate()
                            {
                                if !fb.is_slot_enumerable(index)
                                    || super::object::is_private_key(key)
                                {
                                    continue;
                                }
                                if is_symbol_key(key) || &**key == "__proto__" {
                                    ok = false;
                                    break;
                                }
                                let Slot::Data(val) = slot else {
                                    ok = false;
                                    break;
                                };
                                if matches!(val, Value::Binding(_) | Value::ConstBinding(_)) {
                                    ok = false;
                                    break;
                                }
                                indices[count] = index as u8;
                                vals[count] = val.clone();
                                count += 1;
                            }
                            ok.then(|| (fb.shape.clone(), count, indices, vals))
                        }
                    };
                    let Some((from_shape, count, indices, mut vals)) = extracted else {
                        break;
                    };
                    let Some(target_obj) = (unsafe { heap.object_mut(target_h) }) else {
                        break;
                    };
                    for i in 0..count {
                        let key = &from_shape.keys[indices[i] as usize];
                        let val = std::mem::replace(&mut vals[i], Value::Undefined);
                        if let Err(returned) = target_obj.set_own_plain_data_or_add(
                            target_h,
                            heap,
                            &self.intrinsics.object_prototype,
                            self.intrinsics.object_proto_shape,
                            key,
                            val,
                        ) {
                            returned.fast_drop();
                            for leftover in vals.iter_mut().take(count).skip(i + 1) {
                                std::mem::replace(leftover, Value::Undefined).fast_drop();
                            }
                            return done;
                        }
                    }
                    done += 1;
                }
                _ => break,
            }
        }
        done
    }

    // Object.assign from an object that holds nothing but plain data, read by place for as long
    // as no setter of the target changes it. says whether the source was such an object
    fn assign_plain_source(
        &mut self,
        into: &ObjectHandle,
        from: &ObjectHandle,
    ) -> Result<bool, ScriptError> {
        let shape = {
            let from = from.borrow();
            if !matches!(from.class, ObjectClass::Ordinary)
                || from.is_orphan()
                || !from.has_no_indexed_keys()
                || !from.has_no_accessors()
            {
                return Ok(false);
            }
            from.shape.clone()
        };
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        let (target, source) = (Value::Object(into.clone()), Value::Object(from.clone()));
        for symbols in [false, true] {
            for (index, key) in shape.keys.iter().enumerate() {
                if super::object::is_private_key(key) || is_symbol_key(key) != symbols {
                    continue;
                }
                let unchanged = {
                    let from = from.borrow();
                    Rc::ptr_eq(&from.shape, &shape).then(|| {
                        let value = from.slots()[index].value().map(Value::resolve);
                        value.filter(|_| from.is_slot_enumerable(index))
                    })
                };
                let value = match unchanged {
                    Some(Some(value)) => value,
                    Some(None) => continue,
                    None => match self.own_property_of(&source, key)? {
                        Some(property) if property.enumerable => self.get_property(&source, key)?,
                        _ => continue,
                    },
                };
                let value = {
                    let written = into.borrow_mut().set_own_plain_data_or_add(
                        into,
                        heap,
                        &self.intrinsics.object_prototype,
                        self.intrinsics.object_proto_shape,
                        key,
                        value,
                    );
                    match written {
                        Ok(()) => continue,
                        Err(value) => value,
                    }
                };
                self.set_property(&target, key, value, true)?;
            }
        }
        Ok(true)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_assign(
        &mut self,
        first: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let target = self.coerce_object(first)?;
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        let mut skip = 1usize;
        if let Value::Object(target_h) = &target
            && arguments.len() > 1
        {
            skip += self.try_object_assign_plain(heap, target_h, &arguments[1..]);
        }
        for source in arguments.into_iter().skip(skip) {
            if matches!(source, Value::Undefined | Value::Null) {
                continue;
            }
            if let (Value::Object(into), Value::Object(from)) = (&target, &source)
                && self.assign_plain_source(into, from)?
            {
                continue;
            }
            let from = self.coerce_object(source)?;
            let keys = self.all_own_property_keys(&from)?;
            for key in keys {
                if let Some(prop) = self.own_property_of(&from, &key)?
                    && prop.enumerable
                {
                    let value = self.get_property(&from, &key)?;
                    self.set_property(&target, &key, value, true)?;
                }
            }
        }
        Ok(target)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_integrity(
        &mut self,
        native: &Native,
        first: Value,
    ) -> Result<Value, ScriptError> {
        match native {
            Native::ObjectFreeze | Native::ObjectSeal | Native::ObjectPreventExtensions => {
                if is_primitive(&first) {
                    return Ok(first);
                }
                if let Value::Object(object) = &first
                    && super::reflect::proxy_of(object).is_some()
                {
                    if !self.prevent_extensions_value(&first)? {
                        return Err(self.type_error("Cannot prevent extensions on proxy"));
                    }
                    if !matches!(native, Native::ObjectPreventExtensions) {
                        let frozen = matches!(native, Native::ObjectFreeze);
                        let keys = self.all_own_property_keys(&first)?;
                        for key in keys {
                            if frozen {
                                if let Some(desc) = self.own_property_of(&first, &key)? {
                                    let entries = if matches!(desc.slot, Slot::Accessor(_)) {
                                        vec![("configurable".to_string(), Value::Bool(false))]
                                    } else {
                                        vec![
                                            ("configurable".to_string(), Value::Bool(false)),
                                            ("writable".to_string(), Value::Bool(false)),
                                        ]
                                    };
                                    let descriptor = self.object_from_entries(entries);
                                    self.define_property_value(&first, key, &descriptor)?;
                                }
                            } else {
                                let descriptor = self.object_from_entries(vec![(
                                    "configurable".to_string(),
                                    Value::Bool(false),
                                )]);
                                self.define_property_value(&first, key, &descriptor)?;
                            }
                        }
                    }
                    return Ok(first);
                }
                if let Value::Object(object) = &first
                    && matches!(
                        object.borrow().class,
                        ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
                    )
                {
                    if !matches!(native, Native::ObjectPreventExtensions) {
                        let deferred_key = match &object.borrow().class {
                            ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                            _ => None,
                        };
                        if let Some(module_key) = deferred_key {
                            self.ensure_deferred_evaluated(&module_key)?;
                        }
                        let keys = self.own_keys(&first, false);
                        for key in &keys {
                            let _ = self.own_property_of(&first, key)?;
                        }
                        if matches!(native, Native::ObjectFreeze) && !keys.is_empty() {
                            return Err(self.type_error(
                                "Cannot redefine property on module namespace object",
                            ));
                        }
                    }
                    return Ok(first);
                }
                let target = match &first {
                    Value::TypedArray(array) => {
                        let immutable = self.is_immutable_buffer(&array.borrow().buffer);
                        if !matches!(native, Native::ObjectPreventExtensions)
                            && !immutable
                            && (super::typed::element_count(&array.borrow()) > 0
                                || array.borrow().buffer.borrow().max.is_some())
                        {
                            return Err(self.type_error(
                                "Cannot freeze or seal an array buffer view with elements",
                            ));
                        }
                        Some(super::typed_object(array))
                    }
                    Value::Bytes(bytes) => Some(self.buffer_object(bytes)),
                    Value::Object(object) => Some(object.clone()),
                    Value::Array(array) => {
                        let wanted = match native {
                            Native::ObjectFreeze => super::Integrity::Frozen,
                            Native::ObjectSeal => super::Integrity::Sealed,
                            _ => super::Integrity::Closed,
                        };
                        let mut array = array.borrow_mut();
                        let extra = array.extra_mut();
                        extra.integrity = extra.integrity.max(wanted);
                        if wanted >= super::Integrity::Sealed {
                            for (_, prop) in &mut extra.properties {
                                prop.configurable = false;
                                if wanted == super::Integrity::Frozen
                                    && matches!(prop.slot, Slot::Data(_))
                                {
                                    prop.writable = false;
                                }
                            }
                        }
                        None
                    }
                    Value::Window => {
                        self.page_global().borrow_mut().extensible = false;
                        None
                    }
                    _ => None,
                };
                if let Some(object) = &target {
                    let mut object = object.borrow_mut();
                    match native {
                        Native::ObjectFreeze => object.freeze(false),
                        Native::ObjectSeal => object.freeze(true),
                        _ => object.extensible = false,
                    }
                }
                Ok(first)
            }
            Native::ObjectIsFrozen | Native::ObjectIsSealed => {
                let frozen = matches!(native, Native::ObjectIsFrozen);
                if let Value::Object(object) = &first
                    && super::reflect::proxy_of(object).is_some()
                {
                    if self.is_extensible_value(&first)? {
                        return Ok(Value::Bool(false));
                    }
                    let keys = self.all_own_property_keys(&first)?;
                    for key in keys {
                        if let Some(desc) = self.own_property_of(&first, &key)?
                            && (desc.configurable
                                || (frozen && matches!(desc.slot, Slot::Data(_)) && desc.writable))
                        {
                            return Ok(Value::Bool(false));
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                Ok(Value::Bool(match &first {
                    Value::Object(object) => {
                        let object = object.borrow();
                        !object.extensible
                            && object.attrs().iter().all(|&attrs| {
                                (attrs & super::object::ATTR_CONFIGURABLE) == 0
                                    && (!frozen
                                        || (attrs & super::object::ATTR_WRITABLE) == 0
                                        || (attrs & super::object::ATTR_ACCESSOR) != 0)
                            })
                    }
                    Value::Bytes(bytes) => {
                        self.existing_buffer_object(bytes).is_some_and(|object| {
                            let object = object.borrow();
                            !object.extensible
                                && object.attrs().iter().all(|&attrs| {
                                    (attrs & super::object::ATTR_CONFIGURABLE) == 0
                                        && (!frozen
                                            || (attrs & super::object::ATTR_WRITABLE) == 0
                                            || (attrs & super::object::ATTR_ACCESSOR) != 0)
                                })
                        })
                    }
                    Value::TypedArray(array) => {
                        let borrowed = array.borrow();
                        let immutable = self.is_immutable_buffer(&borrowed.buffer);
                        let elem_ok = immutable
                            || (super::typed::element_count(&borrowed) == 0
                                && borrowed.buffer.borrow().max.is_none());
                        elem_ok
                            && borrowed.object.as_ref().is_some_and(|object| {
                                let object = object.borrow();
                                !object.extensible
                                    && object.attrs().iter().all(|&attrs| {
                                        (attrs & super::object::ATTR_CONFIGURABLE) == 0
                                            && (!frozen
                                                || (attrs & super::object::ATTR_WRITABLE) == 0
                                                || (attrs & super::object::ATTR_ACCESSOR) != 0)
                                    })
                            })
                    }
                    Value::Array(array) => {
                        let array = array.borrow();
                        let empty = array
                            .iter()
                            .all(|value| matches!(value, Value::Uninitialized));
                        let wanted = if frozen {
                            super::Integrity::Frozen
                        } else {
                            super::Integrity::Sealed
                        };
                        let integrity = array.integrity();
                        integrity >= wanted || (integrity == super::Integrity::Closed && empty)
                    }
                    value => is_primitive(value),
                }))
            }
            _ => unreachable!("unexpected integrity native"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_set_prototype_of(
        &mut self,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if matches!(first, Value::Undefined | Value::Null) {
            return Err(self.type_error("Object.setPrototypeOf called on null or undefined"));
        }
        let prototype = self.prototype_argument(&argument(arguments, 1))?;
        if let Value::Array(array) = &first {
            if !self.set_array_prototype(array, prototype) {
                return Err(self.type_error("#<Array> is not extensible"));
            }
            return Ok(first);
        }
        if let Value::TypedArray(array) = &first {
            let object = super::typed_object(array);
            self.set_object_prototype(&object, prototype)?;
            return Ok(first);
        }
        let target = self.wrapper_object(&first).map(Value::Object);
        if let Value::Object(object) = target.as_ref().unwrap_or(&first) {
            self.set_object_prototype(object, prototype)?;
        }
        Ok(first)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        match native {
            Native::ObjectConstructor => {
                self.construct_native(Native::ObjectConstructor, arguments, Value::Undefined, None)
            }
            Native::ObjectCreate
            | Native::ObjectGetOwnPropertyNames
            | Native::ObjectGetOwnPropertySymbols
            | Native::ObjectGetOwnPropertyDescriptor
            | Native::ObjectGetOwnPropertyDescriptors
            | Native::ObjectKeys
            | Native::ObjectFromEntries => {
                self.call_object_descriptors_and_entries(native, first, &arguments)
            }
            Native::ObjectDefineProperty => {
                if is_primitive(&first) {
                    return Err(self.type_error("Object.defineProperty called on non-object"));
                }
                let key = self.coerce_key(argument(&arguments, 1))?;
                self.define_property_value(&first, key, &argument(&arguments, 2))?;
                Ok(first)
            }
            Native::ObjectDefineProperties => {
                if is_primitive(&first) {
                    return Err(self.type_error("Object.defineProperties called on non-object"));
                }
                self.define_properties(&first, &argument(&arguments, 1))?;
                Ok(first)
            }
            Native::ObjectGetPrototypeOf => {
                if matches!(first, Value::Undefined | Value::Null) {
                    return Err(self.type_error("Cannot convert undefined or null to object"));
                }
                Ok(Self::prototype_value(self.prototype_of_value(&first)?))
            }
            Native::ObjectSetPrototypeOf => self.call_object_set_prototype_of(first, &arguments),
            Native::ObjectIs => Ok(Value::Bool(same_value(&first, &argument(&arguments, 1)))),
            Native::ObjectIsExtensible => {
                if is_primitive(&first) {
                    return Ok(Value::Bool(false));
                }
                Ok(Value::Bool(self.is_extensible_value(&first)?))
            }
            Native::ObjectHasOwn => {
                let target = self.coerce_object(first)?;
                let key = self.coerce_key(argument(&arguments, 1))?;
                Ok(Value::Bool(self.own_property_of(&target, &key)?.is_some()))
            }
            Native::ObjectHasOwnProperty => {
                let key = self.coerce_key(first)?;
                let target = self.coerce_object(this)?;
                Ok(Value::Bool(self.own_property_of(&target, &key)?.is_some()))
            }
            Native::ObjectPropertyIsEnumerable => {
                let key = self.coerce_key(first)?;
                let target = self.coerce_object(this)?;
                Ok(Value::Bool(
                    self.own_property_of(&target, &key)?
                        .is_some_and(|property| property.enumerable),
                ))
            }
            Native::ObjectToString => Ok(Value::String(self.object_to_string(&this)?.into())),
            Native::ObjectToLocaleString => {
                let method = self.get_property(&this, "toString")?;
                self.call_function(method, this, Vec::new())
            }
            Native::ObjectValueOf => self.coerce_object(this),
            Native::ObjectIsPrototypeOf
            | Native::ObjectProtoGetter
            | Native::ObjectProtoSetter
            | Native::ObjectDefineGetter
            | Native::ObjectDefineSetter
            | Native::ObjectLookupGetter
            | Native::ObjectLookupSetter => {
                self.call_object_proto_and_legacy(native, this, first, &arguments)
            }
            _ => unreachable!("unexpected object native"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_descriptors_and_entries(
        &mut self,
        native: &Native,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match native {
            Native::ObjectCreate => {
                let prototype = self.prototype_argument(&first)?;
                let object = Value::Object(new_object(JsObject::with_prototype(
                    prototype,
                    ObjectClass::Ordinary,
                )));
                let properties = argument(arguments, 1);
                if !matches!(properties, Value::Undefined) {
                    self.define_properties(&object, &properties)?;
                }
                Ok(object)
            }
            Native::ObjectGetOwnPropertyNames | Native::ObjectGetOwnPropertySymbols => {
                let symbols = matches!(native, Native::ObjectGetOwnPropertySymbols);
                let target = self.coerce_object(first)?;
                if !symbols
                    && let Value::Object(object) = &target
                    && let Some(borrowed) =
                        (unsafe { (&*super::heap::heap_ptr(self.heap_id)).object_ref(object) })
                    && (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0
                {
                    return Ok(Self::new_array(borrowed.own_string_key_values()));
                }
                let keys = self
                    .own_property_keys(&target, symbols)?
                    .into_iter()
                    .map(|key| {
                        if symbols {
                            Value::Symbol(key.into())
                        } else {
                            Value::String(key.into())
                        }
                    })
                    .collect();
                Ok(Self::new_array(keys))
            }
            Native::ObjectGetOwnPropertyDescriptor => {
                let target = self.coerce_object(first)?;
                let key = self.coerce_key(argument(arguments, 1))?;
                Ok(match self.own_property_of(&target, &key)? {
                    Some(property) => self.descriptor_value(&property),
                    None => Value::Undefined,
                })
            }
            Native::ObjectGetOwnPropertyDescriptors => {
                let target = self.coerce_object(first)?;
                let result = self.new_plain_object();
                let keys = self.all_own_property_keys(&target)?;
                for key in keys {
                    if let Some(property) = self.own_property_of(&target, &key)? {
                        let descriptor = self.descriptor_value(&property);
                        result.borrow_mut().insert(key, descriptor);
                    }
                }
                Ok(Value::Object(result))
            }
            Native::ObjectKeys => {
                let target = self.coerce_object(first)?;
                if let Value::Object(object) = &target
                    && let Some(borrowed) =
                        (unsafe { (&*super::heap::heap_ptr(self.heap_id)).object_ref(object) })
                    && (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0
                {
                    return Ok(Self::new_array(borrowed.own_enumerable_string_key_values()));
                }
                let keys = self.own_enumerable_keys(&target)?;
                Ok(Self::new_array(
                    keys.into_iter()
                        .map(|key| Value::String(key.into()))
                        .collect(),
                ))
            }
            Native::ObjectFromEntries => {
                let result = self.new_plain_object();
                self.for_each_iterated(first, |runtime, entry| {
                    if is_primitive(&entry) {
                        return Err(runtime.type_error("Iterator value is not an entry object"));
                    }
                    let raw_key = runtime.get_index(&entry, Value::Number(0.0))?;
                    let value = runtime.get_index(&entry, Value::Number(1.0))?;
                    let key = runtime.coerce_key(raw_key)?;
                    result.borrow_mut().define(key, Property::data(value));
                    Ok(())
                })?;
                Ok(Value::Object(result))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_object_proto_and_legacy(
        &mut self,
        native: &Native,
        this: Value,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match native {
            Native::ObjectIsPrototypeOf => {
                if is_primitive(&first) {
                    return Ok(Value::Bool(false));
                }
                let receiver = self.coerce_object(this)?;
                let target_proto = match receiver {
                    Value::Object(prototype) => prototype,
                    Value::Array(array) => self.array_prototype_wrapper(&array),
                    Value::TypedArray(array) => self.typed_prototype_wrapper(&array),
                    _ => return Ok(Value::Bool(false)),
                };
                let mut current = self.prototype_of_value(&first)?;
                while let Some(object) = current {
                    if Self::prototypes_equal(&object, &target_proto) {
                        return Ok(Value::Bool(true));
                    }
                    current = self.prototype_of_value(&Value::Object(object))?;
                }
                Ok(Value::Bool(false))
            }
            Native::ObjectProtoGetter => {
                let target = self.coerce_object(this)?;
                Ok(Self::prototype_value(self.prototype_of_value(&target)?))
            }
            Native::ObjectProtoSetter => {
                if matches!(this, Value::Undefined | Value::Null) {
                    return Err(self.type_error("Cannot convert undefined or null to object"));
                }
                let proto = match first {
                    Value::Null => Some(None),
                    value => self.prototype_object(&value).map(Some),
                };
                if let Some(prototype) = proto {
                    match &this {
                        Value::Object(object) => self.set_object_prototype(object, prototype)?,
                        Value::TypedArray(array) => {
                            let object = super::typed_object(array);
                            self.set_object_prototype(&object, prototype)?;
                        }
                        Value::Array(array)
                            if !self.set_array_prototype(array, prototype.clone()) =>
                        {
                            return Err(self.type_error("#<Array> is not extensible"));
                        }
                        _ => {
                            if let Some(object) = self.wrapper_object(&this) {
                                self.set_object_prototype(&object, prototype)?;
                            }
                        }
                    }
                }
                Ok(Value::Undefined)
            }
            Native::ObjectDefineGetter | Native::ObjectDefineSetter => {
                let getter = matches!(native, Native::ObjectDefineGetter);
                let target = self.coerce_object(this)?;
                let accessor = argument(arguments, 1);
                if !is_callable(&accessor) {
                    return Err(self.type_error(if getter {
                        "Getter must be a function"
                    } else {
                        "Setter must be a function"
                    }));
                }
                let key = self.coerce_key(argument(arguments, 0))?;
                let descriptor = self.new_plain_object();
                {
                    let mut object = descriptor.borrow_mut();
                    object.insert(if getter { "get" } else { "set" }.into(), accessor);
                    object.insert("enumerable".into(), Value::Bool(true));
                    object.insert("configurable".into(), Value::Bool(true));
                }
                self.define_property_value(&target, key, &Value::Object(descriptor))?;
                Ok(Value::Undefined)
            }
            Native::ObjectLookupGetter | Native::ObjectLookupSetter => {
                let getter = matches!(native, Native::ObjectLookupGetter);
                let mut target = self.coerce_object(this)?;
                let key = self.coerce_key(argument(arguments, 0))?;
                loop {
                    if let Some(property) = self.own_property_of(&target, &key)? {
                        return Ok(match property.slot {
                            Slot::Accessor(accessors) if getter => {
                                accessors.get.unwrap_or(Value::Undefined)
                            }
                            Slot::Accessor(accessors) => accessors.set.unwrap_or(Value::Undefined),
                            _ => Value::Undefined,
                        });
                    }
                    target = match Self::prototype_value(self.prototype_of_value(&target)?) {
                        Value::Null => return Ok(Value::Undefined),
                        prototype => prototype,
                    };
                }
            }
            _ => unreachable!(),
        }
    }

    fn error_header(&mut self, target: &Value) -> Result<String, ScriptError> {
        let name = match self.get_property(target, "name")? {
            Value::Undefined => "Error".to_string(),
            name => self.coerce_string(name)?,
        };
        let message = match self.get_property(target, "message")? {
            Value::Undefined => String::new(),
            message => self.coerce_string(message)?,
        };
        Ok(match (name.is_empty(), message.is_empty()) {
            (_, true) => name,
            (true, false) => message,
            (false, false) => format!("{name}: {message}"),
        })
    }

    const CAPTURED_STACK: &'static str = "\u{10ffff}#capturedStack";

    fn capture_stack(&mut self, target: &Value, skip: Option<&Value>) -> Result<(), ScriptError> {
        if is_primitive(target)
            || matches!(target, Value::Object(object) if super::reflect::proxy_of(object).is_some())
        {
            return Err(self.type_error("Error.captureStackTrace requires an object"));
        }
        if !self.is_extensible_value(target)? {
            return Err(self.type_error("Cannot define property stack, object is not extensible"));
        }
        const ACCESSORS: &str = "\u{10ffff}#stackAccessors";
        let prototype = &self.intrinsics.error_prototype;
        let cached = prototype
            .borrow()
            .property(ACCESSORS)
            .map(|p| p.to_property());
        let accessors = cached.unwrap_or_else(|| {
            let property = Property {
                slot: Slot::accessor(
                    Some(self.native_function(Native::CapturedStackGet, "", 0)),
                    Some(self.native_function(Native::CapturedStackSet, "", 1)),
                ),
                enumerable: false,
                writable: false,
                configurable: true,
            };
            prototype
                .borrow_mut()
                .define(ACCESSORS.into(), property.clone());
            property
        });
        self.apply_property_descriptor(
            target,
            "stack".into(),
            accessors,
            [true, true, false, false, true, true],
        )?;

        // capture the frames now, without invoking any user code on the target
        let mut frames = String::new();
        self.write_stack_before(&mut frames, skip);
        let mut record = JsObject::with_prototype(None, ObjectClass::Ordinary);
        record.insert("frames".into(), Value::String(frames.into()));
        let data = Property::hidden(Value::Object(new_object(record)));
        if let Some(object) = self
            .backing_object(target)
            .or_else(|| self.added_object(target))
        {
            object
                .borrow_mut()
                .define(Self::CAPTURED_STACK.into(), data);
            Ok(())
        } else {
            self.apply_property_descriptor(
                target,
                Self::CAPTURED_STACK.into(),
                data,
                [true, true, true, true, false, false],
            )
        }
    }

    fn captured_stack(&mut self, this: &Value, set: Option<Value>) -> Result<Value, ScriptError> {
        // use the holder's name and message, and never send a private key through a proxy trap
        let mut holder = this.clone();
        let record = loop {
            if is_primitive(&holder)
                || matches!(&holder, Value::Object(object) if super::reflect::proxy_of(object).is_some())
            {
                return Ok(Value::Undefined);
            }
            if let Some(Property {
                slot: Slot::Data(Value::Object(record)),
                ..
            }) = self.own_property_of(&holder, Self::CAPTURED_STACK)?
            {
                break record;
            }
            let Some(parent) = self.prototype_of(&holder) else {
                return Ok(Value::Undefined);
            };
            holder = Value::Object(parent);
        };
        let (value, result) = if let Some(value) = set {
            (value, Value::Undefined)
        } else {
            let frames = {
                let data = record.borrow();
                let Some(Value::String(frames)) = data.get("frames") else {
                    return Ok(data.get("value").cloned().unwrap_or(Value::Undefined));
                };
                frames.clone()
            };
            let mut text = self.error_header(&holder)?;
            text.push_str(&frames);
            let value = Value::String(text.into());
            (value.clone(), value)
        };
        let mut data = record.borrow_mut();
        data.remove("frames");
        data.insert("value".into(), value);
        Ok(result)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_function_symbol_error_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        match native {
            Native::FunctionConstructor
            | Native::AsyncFunctionConstructor
            | Native::GeneratorFunctionConstructor
            | Native::AsyncGeneratorFunctionConstructor => self.construct_native(
                native.clone(),
                arguments,
                Value::Undefined,
                None,
            ),
            Native::FunctionPrototype => Ok(Value::Undefined),
            Native::FunctionCall => {
                if !is_callable(&this) {
                    return Err(self.type_error("Function.prototype.call called on non-function"));
                }
                let mut arguments = arguments.into_iter();
                let receiver = arguments.next().unwrap_or(Value::Undefined);
                self.call_function(this, receiver, arguments.collect())
            }
            Native::FunctionApply => {
                if !is_callable(&this) {
                    return Err(
                        self.type_error("Function.prototype.apply was called on a non-function")
                    );
                }
                let list = self.array_like_values(&argument(&arguments, 1))?;
                self.call_function(this, first, list)
            }
            Native::FunctionBind => {
                if !is_callable(&this) {
                    return Err(self.type_error("Bind must be called on a function"));
                }
                let bound: Vec<Value> = arguments.iter().skip(1).cloned().collect();
                let target_length = if self.own_property_of(&this, "length")?.is_some() {
                    match self.get_property(&this, "length")? {
                        Value::Number(length) if length == f64::INFINITY => f64::INFINITY,
                        Value::Number(length) if length.is_finite() => length.trunc().max(0.0),
                        _ => 0.0,
                    }
                } else {
                    0.0
                };
                let target_name: JsStr = match self.get_property(&this, "name")? {
                    Value::String(name) => name,
                    _ => JsStr::default(),
                };
                let length = if target_length.is_infinite() {
                    f64::INFINITY
                } else {
                    (target_length - bound.len() as f64).max(0.0)
                };
                let prototype = self.prototype_of(&this);
                let class = ObjectClass::Bound(Box::new(super::object::BoundFunction {
                    target: this,
                    this: first,
                    arguments: bound,
                }));
                // binds of one function with as many arguments come out with the same length
                // and name, which they hold in common until one changes them
                let key = (target_name, length.to_bits());
                if let Some(template) = self.bound_templates.get(&key) {
                    return Ok(Value::Object(new_object(JsObject::from_template(
                        template, prototype, class,
                    ))));
                }
                let target_name = &key.0;
                let mut object = JsObject::with_prototype(prototype, class);
                object.define(
                    "length".to_string(),
                    Property {
                        writable: false,
                        ..Property::hidden(Value::Number(length))
                    },
                );
                object.define(
                    "name".to_string(),
                    Property {
                        writable: false,
                        ..Property::hidden(Value::String(format!("bound {target_name}").into()))
                    },
                );
                if self.bound_templates.len() >= 4096 {
                    self.bound_templates.clear();
                }
                if let Some(template) = object.template() {
                    self.bound_templates.insert(key, template);
                }
                Ok(Value::Object(new_object(object)))
            }
            Native::FunctionToString => {
                if !is_callable(&this) {
                    return Err(self.type_error(
                        "Function.prototype.toString requires that 'this' be a Function",
                    ));
                }
                Ok(Value::String(self.function_source(&this).into()))
            }
            Native::FunctionHasInstance => {
                if !is_callable(&this) {
                    return Ok(Value::Bool(false));
                }
                Ok(Value::Bool(self.ordinary_has_instance(&this, &first)?))
            }
            Native::ThrowTypeError => Err(self.type_error(
                "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them",
            )),
            Native::SymbolConstructor => {
                self.symbol_counter += 1;
                let key = match first {
                    Value::Undefined => format!("{SYMBOL_PREFIX}{}", self.symbol_counter),
                    other => {
                        let description = self.coerce_string(other)?;
                        format!("{SYMBOL_PREFIX}{}:{description}", self.symbol_counter)
                    }
                };
                Ok(Value::Symbol(key.into()))
            }
            Native::SymbolFor => {
                let description = self.coerce_string(first)?;
                let key = format!("{SYMBOL_PREFIX}for:{description}");
                Ok(Value::Symbol(key.into()))
            }
            Native::SymbolKeyFor => match first {
                Value::Symbol(key) => Ok(key
                    .strip_prefix(SYMBOL_PREFIX)
                    .and_then(|rest| rest.strip_prefix("for:"))
                    .map(|description| Value::String(description.to_string().into()))
                    .unwrap_or(Value::Undefined)),
                _ => Err(self.type_error("Symbol.keyFor requires a symbol")),
            },
            Native::SymbolToString => {
                let key = self.this_symbol(&this)?;
                Ok(Value::String(
                    format!("Symbol({})", symbol_description(&key).unwrap_or_default()).into(),
                ))
            }
            Native::SymbolValueOf | Native::SymbolToPrimitive => {
                Ok(Value::Symbol(self.this_symbol(&this)?.into()))
            }
            Native::SymbolDescription => {
                let key = self.this_symbol(&this)?;
                Ok(symbol_description(&key)
                    .map(|text| Value::String(text.into()))
                    .unwrap_or(Value::Undefined))
            }
            Native::ErrorConstructor(kind) => {
                let constructor = Value::Undefined;
                self.construct_error_object(kind, arguments, &constructor)
            }
            Native::ErrorToString => {
                if is_primitive(&this) {
                    return Err(self
                        .type_error("Error.prototype.toString requires that 'this' be an Object"));
                }
                let text = self.error_header(&this)?;
                Ok(Value::String(text.into()))
            }
            Native::ErrorIsError => Ok(Value::Bool(match first.resolve() {
                Value::Error(_) => true,
                Value::Object(object) => matches!(object.borrow().class, ObjectClass::Error),
                _ => false,
            })),
            Native::RegExpEscape => {
                let Value::String(text) = first.resolve() else {
                    return Err(self.type_error("RegExp.escape requires a string"));
                };
                Ok(Value::String(regexp_escape_js(&text).into()))
            }
            Native::ErrorStackGet => {
                if is_primitive(&this) {
                    return Err(
                        self.type_error("Error.prototype.stack getter requires an object receiver")
                    );
                }
                match &this {
                    Value::Object(object)
                        if matches!(object.borrow().class, ObjectClass::Error) =>
                    {
                        Ok(Value::String(
                            super::heap::get_error_stack(object).unwrap_or_default(),
                        ))
                    }
                    _ => Ok(Value::Undefined),
                }
            }
            Native::ErrorStackSet => {
                if is_primitive(&this) {
                    return Err(
                        self.type_error("Error.prototype.stack setter requires an object receiver")
                    );
                }
                if !matches!(first, Value::String(_)) {
                    return Err(self.type_error("Error.prototype.stack value must be a string"));
                }
                if let Value::Object(object) = &this
                    && ObjectHandle::ptr_eq(object, &self.intrinsics.error_prototype)
                {
                    return Err(self.type_error("Cannot set stack directly on Error.prototype"));
                }
                match self.own_property_of(&this, "stack")? {
                    None => {
                        self.create_data_property_or_throw(&this, "stack".to_string(), first)?;
                    }
                    Some(_) => {
                        self.set_property(&this, "stack", first, true)?;
                    }
                }
                Ok(Value::Undefined)
            }
            Native::ErrorCaptureStackTrace => {
                self.capture_stack(&first, arguments.get(1).filter(|value| is_callable(value)))?;
                Ok(Value::Undefined)
            }
            Native::CapturedStackGet => self.captured_stack(&this, None),
            Native::CapturedStackSet => self.captured_stack(&this, Some(first)),
            _ => unreachable!("unexpected function/symbol/error native"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_array_from(
        &mut self,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        let mapper = argument(&arguments, 1);
        let mapping = !matches!(mapper, Value::Undefined);
        if mapping && !is_callable(&mapper) {
            return Err(self.type_error("Array.from mapper is not a function"));
        }
        let this_arg = argument(&arguments, 2);
        if matches!(first, Value::Undefined | Value::Null) {
            return Err(self.type_error("Array.from requires an array-like or iterable object"));
        }
        let is_default_array = matches!(
            &this,
            Value::Object(object)
                if ObjectHandle::ptr_eq(object, &self.intrinsics.array_constructor)
        );
        let custom_ctor = !is_default_array && Self::is_constructor(&this);
        let iter_method = self.get_property(&first, symbol_key!(iterator))?;
        if !matches!(iter_method, Value::Undefined | Value::Null) {
            if !is_callable(&iter_method) {
                return Err(self.type_error("Symbol.iterator is not a function"));
            }
            return self.call_array_from_iterable(
                this,
                first,
                iter_method,
                mapper,
                mapping,
                this_arg,
                custom_ctor,
            );
        }
        self.call_array_from_array_like(this, first, mapper, mapping, this_arg, custom_ctor)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[allow(clippy::too_many_arguments)]
    fn call_array_from_iterable(
        &mut self,
        this: Value,
        first: Value,
        iter_method: Value,
        mapper: Value,
        mapping: bool,
        this_arg: Value,
        custom_ctor: bool,
    ) -> Result<Value, ScriptError> {
        if !custom_ctor {
            let is_plain_array_iter =
                matches!(&first, Value::Array(arr) if arr.borrow().extra.is_none())
                    && matches!(
                        &iter_method,
                        Value::Object(o)
                            if matches!(
                                o.borrow().class,
                                ObjectClass::Native(ref n) if matches!(**n, Native::ArrayValues)
                            )
                    )
                    && self
                        .intrinsics
                        .array_iterator_prototype
                        .borrow()
                        .property("next")
                        .and_then(|p| p.value().cloned())
                        .is_some_and(|v| {
                            matches!(
                                v,
                                Value::Object(o)
                                    if matches!(
                                        o.borrow().class,
                                        ObjectClass::Native(ref n) if matches!(**n, Native::ArrayIteratorNext)
                                    )
                            )
                        });
            if is_plain_array_iter && let Value::Array(arr) = &first {
                if !mapping
                    && !arr
                        .borrow()
                        .iter()
                        .any(|v| matches!(v, Value::Uninitialized))
                {
                    let elems = arr.borrow().to_vec();
                    return Ok(self.make_array(elems));
                }
                if mapping {
                    let fast_mapper = Self::simple_closure(&mapper);
                    let mut out = Vec::with_capacity(arr.borrow().len());
                    let mut k = 0usize;
                    loop {
                        let next_val = {
                            let borrowed = arr.borrow();
                            if k >= borrowed.len() {
                                break;
                            }
                            borrowed[k].clone()
                        };
                        let val = if matches!(next_val, Value::Uninitialized) {
                            self.get_index(&first, Value::Number(k as f64))?
                        } else {
                            next_val
                        };
                        let mapped = match &fast_mapper {
                            Some(closure) => self.call_simple_closure(
                                closure,
                                &mapper,
                                this_arg.clone(),
                                &[val, Value::Number(k as f64)],
                            ),
                            None => self.call_function(
                                mapper.clone(),
                                this_arg.clone(),
                                vec![val, Value::Number(k as f64)],
                            ),
                        };
                        match mapped {
                            Ok(value) => out.push(value),
                            Err(error) => {
                                let reason = self.take_thrown(error);
                                let iter_proto =
                                    Value::Object(self.intrinsics.array_iterator_prototype.clone());
                                if self.has_property(&iter_proto, "return").unwrap_or(false) {
                                    let iteration = ArrayIteration {
                                        target: first.clone(),
                                        index: k + 1,
                                        kind: ArrayIterationKind::Values,
                                        done: false,
                                    };
                                    let iter_obj =
                                        Value::Object(new_object(JsObject::with_prototype(
                                            Some(self.intrinsics.array_iterator_prototype.clone()),
                                            ObjectClass::ArrayIterator(Rc::new(RefCell::new(
                                                iteration,
                                            ))),
                                        )));
                                    let _ = self.close_iterator_object(&iter_obj);
                                }
                                return Err(self.throw_value(reason));
                            }
                        }
                        k += 1;
                    }
                    return Ok(self.make_array(out));
                }
            }
            let iterator = self.call_function(iter_method, first, Vec::new())?;
            if is_primitive(&iterator) {
                return Err(
                    self.type_error("Result of the Symbol.iterator method is not an object")
                );
            }
            let next = self.get_property(&iterator, "next")?;
            let fast_mapper = mapping.then(|| Self::simple_closure(&mapper)).flatten();
            let mut out = Vec::new();
            let mut k = 0u64;
            loop {
                let step = self.call_function(next.clone(), iterator.clone(), Vec::new())?;
                if is_primitive(&step) {
                    return Err(self.type_error("Iterator result is not an object"));
                }
                if self.get_property(&step, "done")?.truthy() {
                    return Ok(self.make_array(out));
                }
                let next_value = self.get_property(&step, "value")?;
                let mapped = if mapping {
                    let res = match &fast_mapper {
                        Some(closure) => self.call_simple_closure(
                            closure,
                            &mapper,
                            this_arg.clone(),
                            &[next_value, Value::Number(k as f64)],
                        ),
                        None => self.call_function(
                            mapper.clone(),
                            this_arg.clone(),
                            vec![next_value, Value::Number(k as f64)],
                        ),
                    };
                    match res {
                        Ok(value) => value,
                        Err(error) => {
                            let reason = self.take_thrown(error);
                            let _ = self.close_iterator_object(&iterator);
                            return Err(self.throw_value(reason));
                        }
                    }
                } else {
                    next_value
                };
                if out.len() >= MAX_RUNTIME_ARRAY_LENGTH {
                    let _ = self.close_iterator_object(&iterator);
                    return Err(self.range_error("array exceeds the deterministic length limit"));
                }
                out.push(mapped);
                k += 1;
            }
        }
        let target = self.construct(this, Vec::new(), None)?;
        let iterator = self.call_function(iter_method, first, Vec::new())?;
        if is_primitive(&iterator) {
            return Err(self.type_error("Result of the Symbol.iterator method is not an object"));
        }
        let next = self.get_property(&iterator, "next")?;
        let mut k = 0u64;
        loop {
            let step = self.call_function(next.clone(), iterator.clone(), Vec::new())?;
            if is_primitive(&step) {
                return Err(self.type_error("Iterator result is not an object"));
            }
            if self.get_property(&step, "done")?.truthy() {
                self.set_property(&target, "length", Value::Number(k as f64), true)?;
                return Ok(target);
            }
            let next_value = self.get_property(&step, "value")?;
            let mapped = if mapping {
                match self.call_function(
                    mapper.clone(),
                    this_arg.clone(),
                    vec![next_value, Value::Number(k as f64)],
                ) {
                    Ok(value) => value,
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        let _ = self.close_iterator_object(&iterator);
                        return Err(self.throw_value(reason));
                    }
                }
            } else {
                next_value
            };
            if let Err(error) = self.create_data_property_or_throw(&target, k.to_string(), mapped) {
                let reason = self.take_thrown(error);
                let _ = self.close_iterator_object(&iterator);
                return Err(self.throw_value(reason));
            }
            k += 1;
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_array_from_array_like(
        &mut self,
        this: Value,
        first: Value,
        mapper: Value,
        mapping: bool,
        this_arg: Value,
        custom_ctor: bool,
    ) -> Result<Value, ScriptError> {
        let array_like = self.coerce_object(first)?;
        let len = self.array_like_length(&array_like)?;
        if !custom_ctor {
            if len > u32::MAX as u64 {
                return Err(self.range_error("Invalid array length"));
            }
            if len > MAX_RUNTIME_ARRAY_LENGTH as u64 {
                return Err(self.range_error("array exceeds the deterministic length limit"));
            }
            let empty_idx_shape = if let Value::Object(obj) = &array_like {
                let b = obj.borrow();
                let proto_ok = match b.own_prototype() {
                    None => true,
                    Some(p) => {
                        ObjectHandle::ptr_eq(p, &self.intrinsics.object_prototype)
                            && p.borrow().shape_id() == self.intrinsics.object_proto_shape
                    }
                };
                (matches!(b.class, ObjectClass::Ordinary) && b.has_no_indexed_keys() && proto_ok)
                    .then(|| b.shape_id())
            } else {
                None
            };
            let fast_mapper = mapping.then(|| Self::simple_closure(&mapper)).flatten();
            let mut out = Vec::with_capacity(len as usize);
            for k in 0..len {
                let value = if let (Some(shape_id), Value::Object(obj)) =
                    (empty_idx_shape, &array_like)
                    && obj.borrow().shape_id() == shape_id
                    && self.intrinsics.object_prototype.borrow().shape_id()
                        == self.intrinsics.object_proto_shape
                {
                    Value::Undefined
                } else {
                    self.get_property(&array_like, &k.to_string())?
                };
                let mapped = if mapping {
                    match &fast_mapper {
                        Some(closure) => self.call_simple_closure(
                            closure,
                            &mapper,
                            this_arg.clone(),
                            &[value, Value::Number(k as f64)],
                        )?,
                        None => self.call_function(
                            mapper.clone(),
                            this_arg.clone(),
                            vec![value, Value::Number(k as f64)],
                        )?,
                    }
                } else {
                    value
                };
                out.push(mapped);
            }
            return Ok(self.make_array(out));
        }
        let target = self.construct(this, vec![Value::Number(len as f64)], None)?;
        for k in 0..len {
            let value = self.get_property(&array_like, &k.to_string())?;
            let mapped = if mapping {
                self.call_function(
                    mapper.clone(),
                    this_arg.clone(),
                    vec![value, Value::Number(k as f64)],
                )?
            } else {
                value
            };
            self.create_data_property_or_throw(&target, k.to_string(), mapped)?;
        }
        self.set_property(&target, "length", Value::Number(len as f64), true)?;
        Ok(target)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_array_iter_next(&mut self, this: Value) -> Result<Value, ScriptError> {
        let iteration = match &this {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::ArrayIterator(iteration) => Some(iteration.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(iteration) = iteration else {
            return Err(self.type_error("next called on an object that is not an Array Iterator"));
        };
        let (target, index, kind, done) = {
            let state = iteration.borrow();
            (state.target.clone(), state.index, state.kind, state.done)
        };
        if done {
            return Ok(self.iterator_result(Value::Undefined, true));
        }
        // the length is read on every step, so the iterator sees pushes and pops
        let length = match &target {
            Value::Array(array) => array.borrow().len(),
            Value::TypedArray(array) => {
                if super::typed::typed_range(&array.borrow()).is_none() {
                    return Err(self.type_error(
                        "Cannot iterate over a typed array whose buffer is detached or out of bounds",
                    ));
                }
                super::typed::element_count(&array.borrow())
            }
            other => {
                let length = self.get_property(other, "length")?;
                let length = self.coerce_number(length)?;
                if length.is_nan() || length <= 0.0 {
                    0
                } else {
                    length.min(9_007_199_254_740_991.0) as usize
                }
            }
        };
        if index >= length {
            iteration.borrow_mut().done = true;
            return Ok(self.iterator_result(Value::Undefined, true));
        }
        iteration.borrow_mut().index = index + 1;
        let key = Value::Number(index as f64);
        let value = match kind {
            ArrayIterationKind::Keys => key,
            ArrayIterationKind::Values => self.get_index(&target, key)?,
            ArrayIterationKind::Entries => {
                let element = self.get_index(&target, key.clone())?;
                Self::new_array(vec![key, element])
            }
        };
        Ok(self.iterator_result(value, false))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_builtin_misc_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match native {
            Native::BooleanConstructor
            | Native::BooleanToString
            | Native::BooleanValueOf
            | Native::NumberConstructor
            | Native::NumberToString
            | Native::NumberValueOf
            | Native::NumberIsInteger
            | Native::NumberIsSafeInteger
            | Native::NumberIsNaN
            | Native::NumberIsFinite
            | Native::NumberFormat(_)
            | Native::ArrayIsArray
            | Native::StringConstructor
            | Native::StringToString
            | Native::StringFromCharCode
            | Native::ArrayConstructor
            | Native::ArrayOf
            | Native::ArrayValues
            | Native::ArrayKeys
            | Native::ArrayEntries
            | Native::GeneratorNext
            | Native::GeneratorReturn
            | Native::GeneratorThrow
            | Native::AsyncGeneratorNext
            | Native::AsyncGeneratorReturn
            | Native::AsyncGeneratorThrow
            | Native::AsyncResume(_, _)
            | Native::IterResultWrap(_) => {
                self.call_primitive_array_gen_native(native, this, arguments)
            }
            Native::DomConstructor(_)
            | Native::EventConstructor(_)
            | Native::RangeConstructor(_)
            | Native::MatrixConstructor(_)
            | Native::UrlConstructor
            | Native::UrlSearchParamsConstructor
            | Native::AudioConstructor(_)
            | Native::VttCueConstructor
            | Native::XhrConstructor
            | Native::SocketConstructor
            | Native::NoticeConstructor
            | Native::ChannelConstructor
            | Native::WatcherConstructor
            | Native::ReaderConstructor
            | Native::SyncReaderConstructor
            | Native::MessageChannelConstructor
            | Native::DataTransferConstructor
            | Native::QuadConstructor
            | Native::PortConstructor
            | Native::HostConstructor(_)
            | Native::IllegalConstructor
            | Native::AnimConstructor
            | Native::EffectConstructor
            | Native::ClipboardItemConstructor
            | Native::SourceConstructor
            | Native::WorkerConstructor
            | Native::ReportError
            | Native::DomExceptionConstructor
            | Native::RectConstructor(_)
            | Native::PointConstructor(_)
            | Native::ObserverConstructor(_) => self.call_dom_ctor_error_native(native, arguments),
            _ => self.call_global_bigint_json_native(native, this, arguments),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_primitive_array_gen_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        match native {
            Native::BooleanConstructor => Ok(Value::Bool(super::operations::is_truthy(&first))),
            Native::BooleanToString | Native::BooleanValueOf => {
                let value = match &this {
                    Value::Bool(value) => Some(*value),
                    Value::Object(object) => match &object.borrow().class {
                        ObjectClass::Boolean(value) => Some(*value),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(value) = value else {
                    return Err(self
                        .type_error("Boolean.prototype method requires that 'this' be a Boolean"));
                };
                Ok(if matches!(native, Native::BooleanToString) {
                    Value::String(value.to_string().into())
                } else {
                    Value::Bool(value)
                })
            }
            Native::NumberConstructor => Ok(Value::Number(if arguments.is_empty() {
                0.0
            } else {
                match self.coerce_numeric(first)? {
                    Value::BigInt(value) => value.to_f64(),
                    numeric => self.coerce_number(numeric)?,
                }
            })),
            Native::NumberToString => {
                let number = self.this_number(&this, "toString")?;
                let radix = match first {
                    Value::Undefined => 10.0,
                    radix => self.coerce_number(radix)?.trunc(),
                };
                if !(2.0..=36.0).contains(&radix) {
                    return Err(self.range_error("toString() radix must be between 2 and 36"));
                }
                let text = if radix == 10.0 {
                    number_to_string(number)
                } else {
                    number_to_radix(number, radix as u32)
                };
                Ok(Value::String(text.into()))
            }
            Native::NumberValueOf => Ok(Value::Number(self.this_number(&this, "valueOf")?)),
            Native::NumberIsInteger => Ok(Value::Bool(
                matches!(first, Value::Number(number) if number.is_finite() && number.trunc() == number),
            )),
            Native::NumberIsSafeInteger => Ok(Value::Bool(matches!(first, Value::Number(number)
                if number.is_finite() && number.trunc() == number && number.abs() <= 9_007_199_254_740_991.0))),
            Native::NumberIsNaN => Ok(Value::Bool(
                matches!(first, Value::Number(number) if number.is_nan()),
            )),
            Native::NumberIsFinite => Ok(Value::Bool(
                matches!(first, Value::Number(number) if number.is_finite()),
            )),
            Native::ArrayIsArray => Ok(Value::Bool(self.is_array(&first)?)),
            Native::StringConstructor => {
                let text = match first {
                    Value::Undefined if arguments.is_empty() => String::new(),
                    Value::Symbol(key) => {
                        format!("Symbol({})", symbol_description(&key).unwrap_or_default())
                    }
                    other => self.coerce_string(other)?,
                };
                Ok(Value::String(text.into()))
            }
            Native::StringToString => {
                match &this {
                    Value::String(text) => Ok(Value::String(text.clone())),
                    Value::Object(object) => match &object.borrow().class {
                        ObjectClass::String(text) => Ok(Value::String(text.clone())),
                        _ => Err(runtime_error(
                            "String.prototype.toString requires that 'this' be a String",
                        )),
                    }
                    .map_err(|error| self.type_error(error.message)),
                    _ => Err(self
                        .type_error("String.prototype.toString requires that 'this' be a String")),
                }
            }
            Native::StringFromCharCode => {
                let mut units = Vec::with_capacity(arguments.len());
                for value in arguments {
                    units.push(to_uint32_from(self.coerce_number(value)?) as u16);
                }
                Ok(Value::String(JsStr::from_utf16(&units)))
            }
            Native::ArrayConstructor => {
                self.construct_native(Native::ArrayConstructor, arguments, Value::Undefined, None)
            }
            Native::ArrayOf => {
                let len = arguments.len();
                let is_default_array = matches!(
                    &this,
                    Value::Object(object)
                        if matches!(
                            object.borrow().class,
                            ObjectClass::Native(ref native) if matches!(**native, Native::ArrayConstructor)
                        )
                );
                if !is_default_array && Self::is_constructor(&this) {
                    let target = self.construct(this, vec![Value::Number(len as f64)], None)?;
                    for (k, value) in arguments.into_iter().enumerate() {
                        self.create_data_property_or_throw(&target, k.to_string(), value)?;
                    }
                    self.set_property(&target, "length", Value::Number(len as f64), true)?;
                    Ok(target)
                } else {
                    Ok(Self::new_array(arguments))
                }
            }
            Native::ArrayValues | Native::ArrayKeys | Native::ArrayEntries => {
                if matches!(this, Value::Undefined | Value::Null) {
                    return Err(
                        self.type_error("Array.prototype.values called on null or undefined")
                    );
                }
                let kind = match native {
                    Native::ArrayValues => ArrayIterationKind::Values,
                    Native::ArrayKeys => ArrayIterationKind::Keys,
                    _ => ArrayIterationKind::Entries,
                };
                let iteration = ArrayIteration {
                    target: this,
                    index: 0,
                    kind,
                    done: false,
                };
                Ok(Value::Object(new_object(JsObject::with_prototype(
                    Some(self.intrinsics.array_iterator_prototype.clone()),
                    ObjectClass::ArrayIterator(Rc::new(RefCell::new(iteration))),
                ))))
            }
            Native::GeneratorNext | Native::GeneratorReturn | Native::GeneratorThrow => {
                let state = self.generator_state(&this)?;
                let mode = match native {
                    Native::GeneratorNext => ResumeMode::Next,
                    Native::GeneratorReturn => ResumeMode::Return,
                    _ => ResumeMode::Throw,
                };
                self.generator_resume(&state, mode, first)
            }
            Native::AsyncGeneratorNext
            | Native::AsyncGeneratorReturn
            | Native::AsyncGeneratorThrow => {
                let data = match &this {
                    Value::Object(object) => match &object.borrow().class {
                        ObjectClass::AsyncGenerator(data) => Some(data.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(data) = data else {
                    let error =
                        self.make_error("TypeError", "next method called on incompatible receiver");
                    return Ok(Value::Promise(self.rejected_promise_value(error)));
                };
                let mode = match native {
                    Native::AsyncGeneratorNext => ResumeMode::Next,
                    Native::AsyncGeneratorReturn => ResumeMode::Return,
                    _ => ResumeMode::Throw,
                };
                self.async_generator_enqueue(&data, mode, first)
            }
            Native::AsyncResume(handle, rejected) => {
                self.async_resume(&handle.0, first, *rejected)?;
                Ok(Value::Undefined)
            }
            Native::IterResultWrap(done) => Ok(self.iterator_result(first, *done)),
            Native::NumberFormat(super::numbers::NumberFormat::Locale) => {
                let number = self.this_number(&this, "toLocaleString")?;
                let options = self.number_options(&first, &argument(&arguments, 1))?;
                Ok(Value::String(
                    super::intl::format_number(&options, number).into(),
                ))
            }
            Native::NumberFormat(format) => {
                let number = self.this_number(&this, "toFixed")?;
                self.format_number(*format, number, first)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_dom_ctor_error_native(
        &mut self,
        native: &Native,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        match native {
            Native::DomConstructor(name)
            | Native::EventConstructor(name) => Err(self.type_error(format!(
                "Failed to construct '{name}': Please use the 'new' operator"
            ))),
            Native::RangeConstructor(name) => Err(self.type_error(format!(
                "Failed to construct '{name}': Please use the 'new' operator, this DOM object constructor cannot be called as a function."
            ))),
            Native::MatrixConstructor(_) => Err(self.type_error(
                "Failed to construct 'DOMMatrix': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::UrlConstructor => {
                Err(self.type_error("Failed to construct 'URL': Please use the 'new' operator"))
            }
            Native::UrlSearchParamsConstructor => Err(self.type_error(
                "Failed to construct 'URLSearchParams': Please use the 'new' operator",
            )),
            Native::AudioConstructor(class) => Err(self.type_error(format!(
                "Failed to construct '{}': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
                super::audio::class_name(*class)
            ))),
            Native::HostConstructor(name) => Err(self.type_error(format!(
                "Failed to construct '{name}': Please use the 'new' operator, this DOM object constructor cannot be called as a function."
            ))),
            Native::VttCueConstructor => Err(self.type_error(
                "Failed to construct 'VTTCue': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::XhrConstructor => Err(self
                .type_error("Failed to construct 'XMLHttpRequest': Please use the 'new' operator")),
            Native::SocketConstructor => Err(self
                .type_error("Failed to construct 'WebSocket': Please use the 'new' operator")),
            Native::NoticeConstructor => Err(self.type_error(
                "Failed to construct 'Notification': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::WatcherConstructor => Err(self.type_error(
                "Failed to construct 'CloseWatcher': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::ChannelConstructor => Err(self.type_error(
                "Failed to construct 'BroadcastChannel': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::ReaderConstructor => Err(self.type_error(
                "Failed to construct 'FileReader': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::SyncReaderConstructor => Err(self.type_error(
                "Failed to construct 'FileReaderSync': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::MessageChannelConstructor => Err(self.type_error(
                "Failed to construct 'MessageChannel': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::DataTransferConstructor => {
                Err(self.type_error("Constructor DataTransfer requires 'new'"))
            }
            Native::QuadConstructor => Err(self.type_error("Constructor DOMQuad requires 'new'")),
            Native::PortConstructor | Native::IllegalConstructor => {
                Err(self.type_error("Illegal constructor"))
            }
            Native::AnimConstructor => Err(self.type_error(
                "Failed to construct 'Animation': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::EffectConstructor => Err(self.type_error(
                "Failed to construct 'KeyframeEffect': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::ClipboardItemConstructor => Err(self.type_error(
                "Failed to construct 'ClipboardItem': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::SourceConstructor => Err(self.type_error(
                "Failed to construct 'EventSource': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::WorkerConstructor => Err(self.type_error(
                "Failed to construct 'Worker': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::ReportError => {
                let error = self.throw_value(first);
                self.report_exception(error);
                Ok(Value::Undefined)
            }
            Native::DomExceptionConstructor => Err(self.type_error(
                "Failed to construct 'DOMException': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::RectConstructor(_) | Native::PointConstructor(_) => Err(self.type_error(
                "Failed to construct: Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            )),
            Native::ObserverConstructor(kind) => Err(self.type_error(format!(
                "Failed to construct '{}': Please use the 'new' operator",
                kind.name()
            ))),
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_global_bigint_json_native(
        &mut self,
        native: &Native,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        match native {
            Native::ParseInt => {
                let text = self.coerce_string(first)?;
                let radix = self.coerce_int32(argument(&arguments, 1))?;
                Ok(Value::Number(super::numbers::parse_int(&text, radix)))
            }
            Native::ParseFloat => {
                let text = self.coerce_string(first)?;
                Ok(Value::Number(super::numbers::parse_float(&text)))
            }
            // every call through the native is an indirect eval, so source runs as
            // global code with only its own directive deciding strictness
            Native::Eval => match first {
                Value::String(source) => self.evaluate_indirect(&source),
                script if let Some(source) = Self::trusted_text(&script, "TrustedScript") => {
                    self.evaluate_indirect(&source)
                }
                other => Ok(other),
            },
            Native::EncodeUri(component) => {
                let text = self.coerce_string(first)?;
                let keep = if *component {
                    ""
                } else {
                    super::strings::URI_RESERVED
                };
                Ok(Value::String(
                    super::strings::encode_uri(&text, keep).into(),
                ))
            }
            Native::CssEscape => {
                if arguments.is_empty() {
                    return Err(self.type_error("CSS.escape requires an argument"));
                }
                let text = self.coerce_string(first)?;
                Ok(Value::String(super::strings::css_escape(&text).into()))
            }
            // CSS.supports(property, value) or CSS.supports(condition), where a condition
            // that doesn't parse is tried again wrapped in parentheses
            Native::CssSupports => {
                if arguments.is_empty() {
                    return Err(self.type_error("CSS.supports requires an argument"));
                }
                let first_text = self.coerce_string(first)?;
                let supported = match arguments.get(1) {
                    Some(value) => {
                        let value = self.coerce_string(value.clone())?;
                        crate::css::supports_declaration(&first_text, &value)
                    }
                    None => {
                        crate::media::supports(&first_text)
                            || crate::media::supports(&format!("({first_text})"))
                    }
                };
                Ok(Value::Bool(supported))
            }
            Native::CssRegisterProperty => {
                if !matches!(first, Value::Object(_)) {
                    return Err(self.type_error("CSS.registerProperty takes a property definition"));
                }
                let read = |key: &str| self.member(first.clone(), key);
                let (name, syntax, inherits, initial) = (
                    read("name")?,
                    read("syntax")?,
                    read("inherits")?,
                    read("initialValue")?,
                );
                if matches!(name, Value::Undefined) || matches!(inherits, Value::Undefined) {
                    return Err(
                        self.type_error("CSS.registerProperty needs the name and inherits members")
                    );
                }
                let name = self.coerce_string(name)?;
                let syntax = match syntax {
                    Value::Undefined => "*".to_string(),
                    syntax => self.coerce_string(syntax)?,
                };
                let initial = match initial {
                    Value::Undefined => None,
                    initial => Some(self.coerce_string(initial)?),
                };
                let registered = self.document.borrow_mut().register_property(
                    &name,
                    &syntax,
                    inherits.truthy(),
                    initial.as_deref(),
                );
                match registered {
                    Ok(()) => Ok(Value::Undefined),
                    Err(error) => {
                        let kind = match error {
                            crate::css::PropertyRegistrationError::AlreadyRegistered => {
                                "InvalidModificationError"
                            }
                            _ => "SyntaxError",
                        };
                        Err(self.throw_value(super::dom_exception(
                            kind,
                            &format!("Failed to execute 'registerProperty' on 'CSS': {error}."),
                        )))
                    }
                }
            }
            Native::LockPointer(node, active) => {
                if let Value::Promise(promise) = &first {
                    self.lock_pointer(*node, *active, promise)?;
                }
                Ok(Value::Undefined)
            }
            Native::UnlockPointer => {
                self.leave_pointer_lock(true)?;
                Ok(Value::Undefined)
            }
            Native::DecodeUri(component) => {
                let text = self.coerce_string(first)?;
                let keep = if *component {
                    ""
                } else {
                    super::strings::URI_RESERVED
                };
                match super::strings::decode_uri(&text, keep) {
                    Some(decoded) => Ok(Value::String(decoded.into())),
                    None => Err(self.throw_error("URIError", "URI malformed")),
                }
            }
            Native::Escape(escape) => {
                let units = super::strings::units(&self.coerce_string(first)?);
                Ok(Value::String(
                    if *escape {
                        super::strings::escape(&units)
                    } else {
                        super::strings::unescape(&units)
                    }
                    .into(),
                ))
            }
            Native::GlobalIsNaN => Ok(Value::Bool(self.coerce_number(first)?.is_nan())),
            Native::GlobalIsFinite => Ok(Value::Bool(self.coerce_number(first)?.is_finite())),
            Native::StringRaw => {
                let strings = first;
                let raw = self.get_property(&strings, "raw")?;
                let parts = self.array_like_list(&raw)?;
                let mut text = String::new();
                for (index, part) in parts.iter().enumerate() {
                    text.push_str(&self.coerce_string(part.clone())?);
                    if index + 1 < parts.len()
                        && let Some(substitution) = arguments.get(index + 1)
                    {
                        text.push_str(&self.coerce_string(substitution.clone())?);
                    }
                }
                Ok(Value::String(text.into()))
            }
            Native::StringFromCodePoint => {
                let mut text = String::with_capacity(arguments.len());
                for value in arguments {
                    let number = self.coerce_number(value)?;
                    let character = (number.fract() == 0.0
                        && (0.0..=1_114_111.0).contains(&number))
                    .then(|| char::from_u32(number as u32).unwrap_or('\u{fffd}'));
                    match character {
                        Some(character) => text.push(character),
                        None => {
                            return Err(self.range_error(format!(
                                "Invalid code point {}",
                                number_to_string(number)
                            )));
                        }
                    }
                }
                Ok(Value::String(text.into()))
            }
            Native::ProxyRevoke(proxy) => {
                *proxy.target.borrow_mut() = None;
                *proxy.handler.borrow_mut() = None;
                Ok(Value::Undefined)
            }
            Native::BigIntCall => {
                let primitive = self.coerce_primitive(first, super::operations::Hint::Number)?;
                match primitive {
                    Value::Number(number) => match super::bigint::BigInt::from_f64(number) {
                        Some(value) => Ok(Value::BigInt(Rc::new(value))),
                        None => Err(self.range_error(format!(
                            "The number {} cannot be converted to a BigInt because it is not an integer",
                            number_to_string(number)
                        ))),
                    },
                    other => Ok(Value::BigInt(self.coerce_bigint(other)?)),
                }
            }
            Native::BigIntAsN(signed) => {
                let bits = self.coerce_number(first)?;
                let bits = if bits.is_nan() { 0.0 } else { bits.trunc() };
                if !(0.0..=9_007_199_254_740_991.0).contains(&bits) {
                    return Err(
                        self.range_error("Invalid value: not (convertible to) a safe integer")
                    );
                }
                let value = self.coerce_bigint(argument(&arguments, 1))?;
                Ok(Value::BigInt(Rc::new(
                    value.as_bits(bits.min(1_048_576.0) as usize, *signed),
                )))
            }
            Native::BigIntToString | Native::BigIntToLocaleString | Native::BigIntValueOf => {
                let value = match &this {
                    Value::BigInt(value) => Some(value.clone()),
                    Value::Object(object) => match &object.borrow().class {
                        ObjectClass::BigInt(value) => Some(value.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(value) = value else {
                    let name = match native {
                        Native::BigIntToString => "toString",
                        Native::BigIntToLocaleString => "toLocaleString",
                        _ => "valueOf",
                    };
                    return Err(self.type_error(format!(
                        "BigInt.prototype.{name} requires that 'this' be a BigInt"
                    )));
                };
                if matches!(native, Native::BigIntValueOf) {
                    return Ok(Value::BigInt(value));
                }
                if matches!(native, Native::BigIntToLocaleString) {
                    let options = self.number_options(&first, &argument(&arguments, 1))?;
                    let number = self.intl_number(Value::BigInt(value))?;
                    return Ok(Value::String(
                        super::intl::format_number(&options, number).into(),
                    ));
                }
                let radix = match first {
                    Value::Undefined => 10.0,
                    radix => self.coerce_number(radix)?.trunc(),
                };
                if !(2.0..=36.0).contains(&radix) {
                    return Err(self.range_error("toString() radix must be between 2 and 36"));
                }
                Ok(Value::String(value.to_string_radix(radix as u32).into()))
            }
            Native::NumericCompare => {
                if let (Value::BigInt(left), Value::BigInt(right)) =
                    (&first, &argument(&arguments, 1))
                {
                    return Ok(Value::Number(match left.compare(right) {
                        std::cmp::Ordering::Less => -1.0,
                        std::cmp::Ordering::Equal => 0.0,
                        std::cmp::Ordering::Greater => 1.0,
                    }));
                }
                let left = self.coerce_number(first)?;
                let right = self.coerce_number(argument(&arguments, 1))?;
                Ok(Value::Number(match (left.is_nan(), right.is_nan()) {
                    (true, true) => 0.0,
                    (true, false) => 1.0,
                    (false, true) => -1.0,
                    _ if left < right
                        || (left == 0.0
                            && right == 0.0
                            && left.is_sign_negative()
                            && !right.is_sign_negative()) =>
                    {
                        -1.0
                    }
                    _ if left > right
                        || (left == 0.0
                            && right == 0.0
                            && !left.is_sign_negative()
                            && right.is_sign_negative()) =>
                    {
                        1.0
                    }
                    _ => 0.0,
                }))
            }
            Native::JsonParse => self.json_parse(first, argument(&arguments, 1)),
            Native::JsonRawJson => self.raw_json(first),
            Native::JsonIsRawJson => Ok(Value::Bool(matches!(
                &first,
                Value::Object(object) if matches!(object.borrow().class, ObjectClass::RawJson)
            ))),
            Native::JsonStringify => {
                let text =
                    self.json_stringify(first, argument(&arguments, 1), argument(&arguments, 2))?;
                Ok(text.map_or(Value::Undefined, |text| Value::String(text.into())))
            }
            _ => unreachable!("handled in call_native"),
        }
    }

    fn illegal_constructor(&mut self, callee: Option<&ObjectHandle>) -> ScriptError {
        let name = callee.and_then(|callee| match callee.borrow().get("name") {
            Some(Value::String(name)) => Some(name.to_string()),
            _ => None,
        });
        self.type_error(match name {
            Some(name) => format!("Failed to construct '{name}': Illegal constructor"),
            None => "Illegal constructor".into(),
        })
    }

    pub(super) fn construct_native(
        &mut self,
        native: Native,
        arguments: Vec<Value>,
        new_target: Value,
        active: Option<&ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        let subclass = matches!(
            &new_target,
            Value::Object(target) if active.is_none_or(|callee| !ObjectHandle::ptr_eq(target, callee))
        );
        let prototype_for =
            |runtime: &mut Self, fallback: ObjectHandle| -> Result<ObjectHandle, ScriptError> {
                if subclass {
                    runtime.prototype_from_constructor_or(&new_target, &fallback)
                } else {
                    Ok(fallback)
                }
            };
        match native {
            Native::ObjectConstructor => {
                if !matches!(first, Value::Undefined | Value::Null) && !subclass {
                    return self.coerce_object(first);
                }
                let fallback = self.intrinsics.object_prototype.clone();
                let prototype = prototype_for(self, fallback)?;
                Ok(Value::Object(new_object(JsObject::with_prototype(
                    Some(prototype),
                    ObjectClass::Ordinary,
                ))))
            }
            Native::FunctionConstructor
            | Native::AsyncFunctionConstructor
            | Native::GeneratorFunctionConstructor
            | Native::AsyncGeneratorFunctionConstructor => {
                let mut parameters = Vec::new();
                for value in arguments.iter().take(arguments.len().saturating_sub(1)) {
                    parameters.push(self.coerce_string(value.clone())?);
                }
                let body = match arguments.last() {
                    Some(body) => self.coerce_string(body.clone())?,
                    None => String::new(),
                };
                self.check_eval_policy()?;
                let is_async = matches!(
                    native,
                    Native::AsyncFunctionConstructor | Native::AsyncGeneratorFunctionConstructor
                );
                let is_generator = matches!(
                    native,
                    Native::GeneratorFunctionConstructor
                        | Native::AsyncGeneratorFunctionConstructor
                );
                let func = self.compile_function_kind(
                    &parameters.join(","),
                    &body,
                    is_async,
                    is_generator,
                )?;
                if subclass && let Value::Object(object) = &func {
                    let fallback = match (is_async, is_generator) {
                        (true, true) => self.intrinsics.async_generator_function_prototype.clone(),
                        (true, false) => self.intrinsics.async_function_prototype.clone(),
                        (false, true) => self.intrinsics.generator_function_prototype.clone(),
                        (false, false) => self.intrinsics.function_prototype.clone(),
                    };
                    let prototype = self.prototype_from_constructor_or(&new_target, &fallback)?;
                    object.borrow_mut().set_prototype(Some(prototype));
                }
                Ok(func)
            }
            Native::SymbolConstructor => Err(self.type_error("Symbol is not a constructor")),
            Native::BigIntCall => Err(self.type_error("BigInt is not a constructor")),
            Native::ErrorConstructor(kind) => {
                let target = if subclass {
                    new_target
                } else {
                    Value::Undefined
                };
                self.construct_error_object(kind, arguments, &target)
            }
            Native::BooleanConstructor | Native::NumberConstructor => {
                let primitive = self.call_native(&native, Value::Undefined, arguments)?;
                let wrapped = self.coerce_object(primitive)?;
                if subclass && let Value::Object(object) = &wrapped {
                    let default = match native {
                        Native::BooleanConstructor => self.intrinsics.boolean_prototype.clone(),
                        _ => self.intrinsics.number_prototype.clone(),
                    };
                    let prototype = self.prototype_from_constructor_or(&new_target, &default)?;
                    object.borrow_mut().set_prototype(Some(prototype));
                }
                Ok(wrapped)
            }
            Native::StringConstructor => {
                let text = match arguments.first() {
                    None => String::new(),
                    Some(other) => self.coerce_string(other.clone())?,
                };
                let wrapped = self.coerce_object(Value::String(text.into()))?;
                if subclass && let Value::Object(object) = &wrapped {
                    let default = self.intrinsics.string_prototype.clone();
                    let prototype = self.prototype_from_constructor_or(&new_target, &default)?;
                    object.borrow_mut().set_prototype(Some(prototype));
                }
                Ok(wrapped)
            }
            Native::ArrayConstructor => {
                let mut sparse_len = None;
                let values = if let [Value::Number(length)] = arguments.as_slice() {
                    let length = *length;
                    if length < 0.0 || length.fract() != 0.0 || length > 4_294_967_295.0 {
                        return Err(self.range_error("Invalid array length"));
                    }
                    let count = length as usize;
                    if count > MAX_RUNTIME_ARRAY_LENGTH || count > super::SPARSE_ARRAY_GAP {
                        sparse_len = Some(count as u32);
                        Vec::new()
                    } else {
                        vec![Value::Uninitialized; count]
                    }
                } else {
                    arguments
                };
                let array = Self::new_array(values);
                if let Some(len) = sparse_len
                    && let Value::Array(handle) = &array
                {
                    handle.borrow_mut().extra_mut().sparse_len = Some(len);
                }
                if subclass && let Value::Array(handle) = &array {
                    let default = self.intrinsics.array_prototype.clone();
                    let prototype = self.prototype_from_constructor_or(&new_target, &default)?;
                    handle.borrow_mut().extra_mut().prototype = Some(Some(prototype));
                }
                Ok(array)
            }
            Native::RegExp(method) => {
                self.call_regexp(method, Value::Undefined, arguments, Some(new_target))
            }
            Native::Reflect(super::reflect::ReflectMethod::ProxyConstructor) => self.call_reflect(
                super::reflect::ReflectMethod::ProxyConstructor,
                arguments,
                Some(new_target),
            ),
            Native::Collection(method) => {
                self.call_collection(method, Value::Undefined, arguments, Some(new_target))
            }
            Native::Date(method) => {
                if !matches!(method, super::dates::DateMethod::Constructor) {
                    return Err(self.type_error("Value is not a constructor"));
                }
                self.call_date(method, Value::Undefined, arguments, Some(new_target))
            }
            Native::Typed(method) => {
                if !Native::Typed(method).is_constructor() {
                    return Err(self.type_error("Value is not a constructor"));
                }
                self.call_typed(method, Value::Undefined, arguments, Some(new_target))
            }
            Native::DomConstructor(name) => self.construct_dom(name, arguments, new_target),
            Native::HostConstructor(name) => {
                let required = host_constructor_length(name) as usize;
                if arguments.len() < required {
                    return Err(self.type_error(format!(
                        "Failed to construct '{name}': {required} argument{} required, but only {} present.",
                        if required == 1 { "" } else { "s" },
                        arguments.len()
                    )));
                }
                let fallback = self.intrinsics.hosts[name].clone();
                let prototype = prototype_for(self, fallback)?;
                let made = self.construct_interface(name, arguments)?;
                if subclass && let Some(object) = self.wrapper_object(&made) {
                    object.borrow_mut().set_prototype(Some(prototype));
                }
                Ok(made)
            }
            Native::EventConstructor(name) => self.construct_event(name, arguments, new_target),
            Native::RangeConstructor(name) => self.construct_range(name, arguments, new_target),
            Native::ObserverConstructor(kind) => {
                self.construct_observer(kind, arguments, new_target)
            }
            Native::XhrConstructor => self.construct_xhr(new_target),
            Native::SocketConstructor => self.construct_socket(arguments, new_target),
            Native::SourceConstructor => self.construct_source(arguments, new_target),
            Native::WorkerConstructor => self.construct_worker(arguments, new_target),
            Native::NoticeConstructor => self.construct_notice(arguments, new_target),
            Native::ChannelConstructor => self.construct_channel(arguments, new_target),
            Native::WatcherConstructor => self.construct_watcher(arguments, new_target),
            Native::ReaderConstructor => self.construct_reader(new_target),
            Native::SyncReaderConstructor => self.construct_sync_reader(new_target),
            Native::MessageChannelConstructor => self.construct_message_channel(new_target),
            Native::AnimConstructor => self.construct_animation(&arguments),
            Native::EffectConstructor => self.construct_effect(&arguments),
            Native::DomExceptionConstructor => {
                let message = match argument(&arguments, 0) {
                    Value::Undefined => String::new(),
                    value => self.coerce_string(value)?,
                };
                let name = match argument(&arguments, 1) {
                    Value::Undefined => "Error".to_string(),
                    value => self.coerce_string(value)?,
                };
                if !subclass {
                    return Ok(super::dom_exception(&name, &message));
                }
                let prototype =
                    prototype_for(self, self.intrinsics.dom_exception_prototype.clone())?;
                let code = DOM_EXCEPTION_CODES
                    .iter()
                    .find(|(known, ..)| *known == name)
                    .map_or(0, |(.., code)| *code);
                let mut object = JsObject::with_prototype(Some(prototype), ObjectClass::Error);
                for (key, value) in [
                    ("name", Value::String(name.into())),
                    ("message", Value::String(message.into())),
                    ("code", Value::Number(f64::from(code))),
                ] {
                    object.define(key.to_string(), Property::hidden(value));
                }
                Ok(self.with_stack(object))
            }
            Native::Helper(_) => self.construct_iterator(new_target),
            Native::Markup(_) => self.construct_markup(new_target),
            Native::Path(_) => self.construct_path(arguments, new_target),
            Native::Segmenter(_) => self.construct_segmenter(arguments, new_target),
            Native::Disposable(_, asynchronous) => {
                self.construct_disposable(asynchronous, new_target)
            }
            Native::Cssom(super::cssom::CssomMember::SheetConstructor) => {
                self.construct_sheet(arguments, new_target)
            }
            Native::Cssom(_) => Err(self.illegal_constructor(active)),
            Native::Font(super::fontfaces::FontMember::FaceConstructor) => {
                self.construct_font_face(arguments, new_target)
            }
            Native::Font(_) => Err(self.illegal_constructor(active)),
            Native::MatrixConstructor(read_only) => {
                self.construct_matrix(read_only, arguments, new_target)
            }
            Native::Stream(function) if function.is_illegal() => {
                Err(self.illegal_constructor(active))
            }
            Native::Stream(function) => self.construct_stream(&function, arguments, new_target),
            Native::Promise(function)
                if matches!(*function, super::promises::PromiseFunction::Constructor) =>
            {
                self.construct_promise_object(arguments, new_target)
            }
            Native::ClipboardItemConstructor => {
                self.call_clipboard_member(super::Builtin::ClipboardItemConstructor, arguments)
            }
            Native::RectConstructor(read_only) => {
                self.construct_rect(read_only, arguments, new_target)
            }
            Native::PointConstructor(read_only) => {
                self.construct_point(read_only, arguments, new_target)
            }
            Native::DataTransferConstructor => Ok(self.new_data_transfer()),
            Native::QuadConstructor => self.construct_quad(arguments, new_target),
            Native::Locale(_) => self.construct_locale(arguments, new_target),
            Native::DisplayNames(_) => self.construct_display_names(arguments, new_target),
            Native::DurationFormat(_) => self.construct_duration_format(arguments, new_target),
            Native::Offscreen(_) => self.construct_offscreen(arguments, new_target),
            Native::UrlPattern(_) => self.construct_url_pattern(arguments, new_target),
            Native::MediaMetadata => self.construct_media_metadata(&arguments, &new_target),
            Native::OverconstrainedError => self.construct_overconstrained(&arguments),
            Native::XPath(_) => self.construct_xpath_evaluator(new_target),
            Native::Temporal(super::temporal::TemporalMember::Construct(kind)) => {
                self.construct_temporal(kind, arguments, new_target)
            }
            Native::StyleOm(super::typed_om::StyleMember::Construct(name)) => {
                self.construct_style_om(name, arguments, new_target)
            }
            Native::PerfObserver(member) => {
                self.construct_perf_observer(member, arguments, new_target)
            }
            Native::PerfMark => self.construct_performance_mark(&arguments, &new_target),
            Native::PortConstructor | Native::IllegalConstructor => {
                Err(self.illegal_constructor(active))
            }
            Native::UrlConstructor => self.construct_url(arguments, new_target),
            Native::UrlSearchParamsConstructor => {
                self.construct_url_search_params(arguments, new_target)
            }
            Native::AudioConstructor(class) => self.construct_audio(class, arguments, new_target),
            Native::VttCueConstructor => self.construct_vtt_cue(arguments, new_target),
            #[cfg(feature = "media")]
            Native::MediaSource(_) => self.construct_media_source(new_target),
            Native::Wasm(member) => self.construct_wasm(&member, arguments, new_target),
            Native::WebCodecs(member) => self.construct_webcodecs(&member, arguments, new_target),
            Native::MediaRecorder(member) => {
                self.construct_media_recorder(member, arguments, new_target)
            }
            Native::Codec(method) => {
                self.call_codec(method, Value::Undefined, arguments, Some(new_target))
            }
            Native::Intl(method) => self.call_intl((*method).clone(), Value::Undefined, arguments),
            other => {
                let name = format!("{other:?}");
                Err(self.type_error(format!("{name} is not a constructor")))
            }
        }
    }

    // ValidateAndApplyPropertyDescriptor for an array: an element or name keeps its plain
    // slot while it is an ordinary writable, enumerable, configurable value, and moves to the
    // array's property list once an accessor or other attributes set it apart
    fn define_array_property(
        &mut self,
        array: &ArrayHandle,
        key: String,
        mut property: Property,
        present: [bool; 6],
    ) -> Result<(), ScriptError> {
        if key == "length" {
            // length is a data property that is never enumerable or configurable
            let accessor = present[4] || present[5];
            if !present[2] {
                if accessor
                    || (present[1] && property.configurable)
                    || (present[0] && property.enumerable)
                {
                    return Err(self.type_error("Cannot redefine property: length"));
                }
                let fixed = array.borrow().fixed_length()
                    || array.borrow().integrity() == super::Integrity::Frozen;
                if fixed && present[3] && property.writable {
                    return Err(self.type_error("Cannot redefine property: length"));
                }
                if present[3] && !property.writable {
                    array.borrow_mut().extra_mut().fixed_length = true;
                }
                return Ok(());
            }
            let Slot::Data(value) = property.slot else {
                unreachable!("data descriptor checked in descriptor_from");
            };
            let wanted = self.parse_array_length(value)?;
            if accessor
                || (present[1] && property.configurable)
                || (present[0] && property.enumerable)
            {
                return Err(self.type_error("Cannot redefine property: length"));
            }
            let new_writable = present[3].then_some(property.writable);
            if !self.apply_array_length(array, wanted, new_writable)? {
                return Err(self.type_error("Cannot redefine property: length"));
            }
            return Ok(());
        }
        let index = array_index(&key).map(|index| index as usize);
        if let Some(index) = index
            && index >= array.borrow().logical_len()
            && (array.borrow().fixed_length()
                || array.borrow().integrity() == super::Integrity::Frozen)
        {
            return Err(self.type_error(format!(
                "Cannot define property {key}, the array's length is read-only"
            )));
        }
        let current = self.own_property_of(&Value::Array(array.clone()), &key)?;
        let refuse =
            |runtime: &mut Self| runtime.type_error(format!("Cannot redefine property: {key}"));
        match &current {
            None => {
                if array.borrow().integrity() != super::Integrity::Open {
                    return Err(self.type_error(format!(
                        "Cannot define property {key}, object is not extensible"
                    )));
                }
            }
            Some(current) => {
                let accessor = present[4] || present[5];
                let data = present[2] || present[3];
                let is_accessor = matches!(current.slot, Slot::Accessor { .. });
                if !current.configurable {
                    let changes_kind = (accessor && !is_accessor) || (data && is_accessor);
                    let unchanged = match (&current.slot, &property.slot) {
                        (Slot::Data(old), Slot::Data(new)) => {
                            super::operations::same_value(old, new)
                        }
                        _ => true,
                    };
                    let same_accessors = match (&current.slot, &property.slot) {
                        (Slot::Accessor(old), Slot::Accessor(new)) => {
                            (!present[4]
                                || super::operations::same_value(
                                    old.get.as_ref().unwrap_or(&Value::Undefined),
                                    new.get.as_ref().unwrap_or(&Value::Undefined),
                                ))
                                && (!present[5]
                                    || super::operations::same_value(
                                        old.set.as_ref().unwrap_or(&Value::Undefined),
                                        new.set.as_ref().unwrap_or(&Value::Undefined),
                                    ))
                        }
                        _ => true,
                    };
                    let invalid = (present[1] && property.configurable)
                        || (present[0] && property.enumerable != current.enumerable)
                        || changes_kind
                        || (!is_accessor
                            && !current.writable
                            && ((present[3] && property.writable) || (present[2] && !unchanged)))
                        || (is_accessor && !same_accessors);
                    if invalid {
                        return Err(refuse(self));
                    }
                }
                // what the descriptor leaves out keeps its current setting
                if !present[0] {
                    property.enumerable = current.enumerable;
                }
                if !present[1] {
                    property.configurable = current.configurable;
                }
                match (&current.slot, &mut property.slot) {
                    (Slot::Data(old), Slot::Data(new)) if !accessor => {
                        if !present[2] {
                            *new = old.clone();
                        }
                        if !present[3] {
                            property.writable = current.writable;
                        }
                    }
                    (Slot::Accessor(old), Slot::Accessor(new)) => {
                        if !present[4] {
                            new.get = old.get.clone();
                        }
                        if !present[5] {
                            new.set = old.set.clone();
                        }
                    }
                    (Slot::Accessor { .. }, Slot::Data(_)) if !(present[2] || present[3]) => {
                        property.slot = current.slot.clone();
                    }
                    _ => {}
                }
            }
        }
        let plain = matches!(property.slot, Slot::Data(_))
            && property.writable
            && property.enumerable
            && property.configurable;
        let mut data = array.borrow_mut();
        match (index, plain) {
            (Some(index), true) => {
                if let Some(extra) = data.extra.as_mut() {
                    extra.properties.retain(|(name, _)| *name != key);
                }
                let Slot::Data(value) = property.slot else {
                    unreachable!("plain is data")
                };
                drop(data);
                set_array_element_unchecked(array, index, value)
            }
            (Some(index), false) => {
                if index < data.values.len() {
                    data.values[index] = Value::Uninitialized;
                } else if !data.is_sparse()
                    && index < MAX_RUNTIME_ARRAY_LENGTH
                    && index <= data.values.len().saturating_add(super::SPARSE_ARRAY_GAP)
                {
                    data.values.resize(index + 1, Value::Uninitialized);
                } else {
                    let next_len = data.logical_len().max(index + 1) as u32;
                    data.extra_mut().sparse_len = Some(next_len);
                }
                let props = &mut data.extra_mut().properties;
                match props.iter_mut().find(|(name, _)| *name == key) {
                    Some((_, slot)) => *slot = property,
                    None => props.push((key, property)),
                }
                Ok(())
            }
            (None, _) => {
                let props = &mut data.extra_mut().properties;
                match props.iter_mut().find(|(name, _)| *name == key) {
                    Some((_, slot)) => *slot = property,
                    None => props.push((key, property)),
                }
                Ok(())
            }
        }
    }

    // an array's own prototype; one closed to extension keeps the one it has
    pub(super) fn set_array_prototype(
        &mut self,
        array: &ArrayHandle,
        prototype: Option<ObjectHandle>,
    ) -> bool {
        let current = self.prototype_of(&Value::Array(array.clone()));
        let same = match (&current, &prototype) {
            (Some(current), Some(prototype)) => Self::prototypes_equal(current, prototype),
            (None, None) => true,
            _ => false,
        };
        if same {
            return true;
        }
        if array.borrow().integrity() != super::Integrity::Open {
            return false;
        }
        let mut cursor = prototype.clone();
        while let Some(link) = cursor {
            if matches!(&link.borrow().class, ObjectClass::ArrayProto(other) if ArrayHandle::ptr_eq(other, array))
            {
                return false;
            }
            cursor = link.borrow().prototype_or(&self.intrinsics);
        }
        array.borrow_mut().extra_mut().prototype = Some(prototype);
        true
    }

    pub(super) fn set_object_prototype(
        &mut self,
        object: &ObjectHandle,
        prototype: Option<ObjectHandle>,
    ) -> Result<(), ScriptError> {
        if self.has_proxies
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            if self.proxy_set_prototype(&proxy, prototype)? {
                return Ok(());
            }
            return Err(self.type_error("'setPrototypeOf' on proxy: trap returned falsish"));
        }
        if ObjectHandle::ptr_eq(object, &self.intrinsics.object_prototype) {
            if prototype.is_none() {
                return Ok(());
            }
            return Err(self.type_error(
                "Immutable prototype object '#<Object>' cannot have their prototype set",
            ));
        }
        let unchanged = match (&object.borrow().prototype_or(&self.intrinsics), &prototype) {
            (Some(current), Some(next)) => Self::prototypes_equal(current, next),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        if !object.borrow().extensible {
            return Err(self.type_error("#<Object> is not extensible"));
        }
        let mut current = prototype.clone();
        while let Some(link) = current {
            if Self::prototypes_equal(&link, object) {
                return Err(self.type_error("Cyclic __proto__ value"));
            }
            current = link.borrow().prototype_or(&self.intrinsics);
        }
        object.borrow_mut().set_prototype(prototype);
        Ok(())
    }

    pub(super) fn object_to_string(&mut self, this: &Value) -> Result<String, ScriptError> {
        let builtin = match this {
            Value::Undefined => return Ok("[object Undefined]".to_string()),
            Value::Null => return Ok("[object Null]".to_string()),
            array if self.is_array(array)? => "Array",
            Value::Bool(_) => "Boolean",
            Value::Number(_) => "Number",
            Value::String(_) => "String",
            Value::Error(_) => "Error",
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Function(_) | ObjectClass::Bound(_) | ObjectClass::Native(_) => {
                    "Function"
                }
                ObjectClass::Proxy(proxy) if proxy.callable => "Function",
                ObjectClass::Error => "Error",
                ObjectClass::Boolean(_) => "Boolean",
                ObjectClass::Number(_) => "Number",
                ObjectClass::String(_) => "String",
                ObjectClass::Date(_) => "Date",
                ObjectClass::RegExp(_) => "RegExp",
                ObjectClass::Arguments(_) => "Arguments",
                ObjectClass::ArrayProto(_) => "Array",
                _ => "Object",
            },
            other if is_callable(other) => "Function",
            _ => "Object",
        };
        // primitives read the tag through their prototype, as ToObject would
        let tag = self.get_property(this, symbol_key!(toStringTag))?;
        if let Value::String(tag) = tag {
            return Ok(format!("[object {tag}]"));
        }
        if builtin == "Object"
            && !matches!(this, Value::Object(_))
            && let Some(tag) = this
                .string_value()
                .strip_prefix("[object ")
                .and_then(|rest| rest.strip_suffix(']'))
        {
            return Ok(format!("[object {tag}]"));
        }
        Ok(format!("[object {builtin}]"))
    }
}

fn same_optional(left: &Option<Value>, right: &Option<Value>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => same_value(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn to_uint32_from(value: f64) -> u32 {
    super::operations::to_uint32_number(value)
}

pub(super) fn builtin_own_property(builtin: &Builtin, key: &str) -> Option<Property> {
    let (name, length) = match builtin {
        Builtin::ArrayIsArray => ("isArray", 1.0),
        Builtin::NumberIsFinite => ("isFinite", 1.0),
        _ => return None,
    };
    let value = match key {
        "name" => Value::String(name.into()),
        "length" => Value::Number(length),
        _ => return None,
    };
    Some(Property {
        slot: Slot::Data(value),
        enumerable: false,
        writable: false,
        configurable: true,
    })
}

fn string_own_property(text: &JsStr, key: &str) -> Option<Property> {
    if key == "length" {
        return Some(fixed(Value::Number(text.utf16_len() as f64)));
    }
    let index = array_index(key)?;
    super::strings::unit_at(text, index as usize).map(|unit| Property {
        slot: Slot::Data(unit),
        enumerable: true,
        writable: false,
        configurable: false,
    })
}

// Number.prototype.toString for radixes other than ten
fn number_to_radix(value: f64, radix: u32) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let negative = value < 0.0;
    let value = value.abs();
    let base = f64::from(radix);
    let digit_of = |digit: u32| std::char::from_digit(digit, radix).expect("digit in radix");
    let mut integer = value.trunc();
    let mut fraction = value - integer;
    // half the way to the next double: digits past this say nothing about the value
    let mut delta = (0.5 * (value.next_up() - value)).max(f64::from_bits(1));
    let mut places: Vec<u32> = Vec::new();
    while fraction >= delta {
        fraction *= base;
        delta *= base;
        let digit = fraction as u32;
        places.push(digit);
        fraction -= f64::from(digit);
        if (fraction > 0.5 || fraction == 0.5 && digit % 2 == 1) && fraction + delta > 1.0 {
            while places.last().is_some_and(|&digit| digit + 1 == radix) {
                places.pop();
            }
            match places.last_mut() {
                Some(digit) => *digit += 1,
                None => integer += 1.0,
            }
            break;
        }
    }
    let mut digits = Vec::new();
    // past the precision of a double the low digits are unknown, and zero, as v8 writes them
    while integer >= 9_007_199_254_740_992.0 * base {
        integer /= base;
        digits.push('0');
    }
    loop {
        let rest = integer % base;
        digits.push(digit_of(rest as u32));
        integer = (integer - rest) / base;
        if integer <= 0.0 {
            break;
        }
    }
    digits.reverse();
    let mut text: String = digits.into_iter().collect();
    if !places.is_empty() {
        text.push('.');
        text.extend(places.into_iter().map(digit_of));
    }
    if negative {
        text.insert(0, '-');
    }
    text
}

fn regexp_escape_char(index: usize, character: char, escaped: &mut String) {
    let code = u32::from(character);
    let hex = || {
        if code <= 0xff {
            format!("\\x{code:02x}")
        } else {
            format!("\\u{code:04x}")
        }
    };
    let piece = match character {
        _ if index == 0 && character.is_ascii_alphanumeric() => hex(),
        _ if "^$\\.*+?()[]{}|/".contains(character) => format!("\\{character}"),
        '\t' => "\\t".to_string(),
        '\n' => "\\n".to_string(),
        '\u{b}' => "\\v".to_string(),
        '\u{c}' => "\\f".to_string(),
        '\r' => "\\r".to_string(),
        _ if ",-=<>#&!%:;@~'`\"".contains(character)
            || character.is_whitespace()
            || character == '\u{feff}' =>
        {
            hex()
        }
        _ => character.to_string(),
    };
    escaped.push_str(&piece);
}

pub(super) fn regexp_escape_js(text: &JsStr) -> String {
    let Some(units) = text.surrogate_units() else {
        return regexp_escape(text);
    };
    let mut escaped = String::with_capacity(units.len() * 6);
    let mut i = 0;
    let mut cp_idx = 0;
    while i < units.len() {
        let u = units[i];
        if (0xd800..0xdc00).contains(&u)
            && let Some(&low) = units.get(i + 1)
            && (0xdc00..0xe000).contains(&low)
        {
            let cp = 0x10000 + ((u32::from(u) - 0xd800) << 10) + (u32::from(low) - 0xdc00);
            if let Some(ch) = char::from_u32(cp) {
                regexp_escape_char(cp_idx, ch, &mut escaped);
            }
            i += 2;
        } else if (0xd800..0xe000).contains(&u) {
            escaped.push_str(&format!("\\u{u:04x}"));
            i += 1;
        } else {
            if let Some(ch) = char::from_u32(u32::from(u)) {
                regexp_escape_char(cp_idx, ch, &mut escaped);
            }
            i += 1;
        }
        cp_idx += 1;
    }
    escaped
}

// a string as a pattern that matches it exactly: syntax characters take a backslash, and a
// leading letter or digit, punctuators and white space are written as escapes, so the result
// can follow anything in a larger pattern
pub(super) fn regexp_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len() * 2);
    for (index, character) in text.chars().enumerate() {
        regexp_escape_char(index, character, &mut escaped);
    }
    escaped
}
