// the DOM interfaces as prototype objects: every node gets a wrapper object whose prototype
// chain runs through its interfaces, so instanceof, `name in element`, prototype patching and
// expando properties behave as pages expect

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::realm::{Builder, Native};
use super::*;
use crate::dom::{Namespace, NodeKind};
use std::cmp::Ordering as TreeOrdering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Get,
    Set,
    Call,
}

// one property of one interface, carried by the native function that implements it; the
// entry points into the static tables so the native stays two words wide
#[derive(Clone, Copy, Debug)]
pub(super) struct DomMember {
    entry: &'static (&'static str, Kind),
    pub(super) access: Access,
}

impl DomMember {
    pub(super) fn name(self) -> &'static str {
        self.entry.0
    }

    // how many arguments a call must have
    #[inline]
    fn needs(self) -> usize {
        match (self.access, self.entry.1) {
            (Access::Call, Method(length) | OwnCall(length) | SvgCall(length)) => length as usize,
            _ => 0,
        }
    }

    fn interface(self) -> Option<&'static str> {
        let holds = |members: &'static [(&'static str, Kind)]| {
            members.iter().any(|entry| std::ptr::eq(entry, self.entry))
        };
        INTERFACES
            .iter()
            .find(|interface| holds(interface.members))
            .map(|interface| interface.name)
    }

    #[inline]
    pub(super) fn is_leaf_hot(self) -> bool {
        matches!(
            (self.entry.0, self.access),
            (
                "setAttribute" | "removeAttribute" | "getAttribute",
                Access::Call
            ) | (
                "firstChild"
                    | "lastChild"
                    | "nextSibling"
                    | "previousSibling"
                    | "parentNode"
                    | "parentElement"
                    | "firstElementChild"
                    | "nextElementSibling"
                    | "previousElementSibling"
                    | "nodeType"
                    | "nodeName"
                    | "tagName"
                    | "style"
                    | "className"
                    | "id"
                    | "data",
                Access::Get
            )
        )
    }

    #[inline]
    pub(super) fn is_hot(self) -> bool {
        matches!(
            (self.entry.0, self.access),
            (
                "setAttribute"
                    | "removeAttribute"
                    | "getAttribute"
                    | "insertBefore"
                    | "appendChild"
                    | "removeChild"
                    | "cloneNode"
                    | "importNode"
                    | "createElement"
                    | "createElementNS"
                    | "createTextNode"
                    | "createComment",
                Access::Call
            ) | (
                "firstChild"
                    | "lastChild"
                    | "nextSibling"
                    | "previousSibling"
                    | "parentNode"
                    | "parentElement"
                    | "firstElementChild"
                    | "nextElementSibling"
                    | "previousElementSibling"
                    | "nodeType"
                    | "nodeName"
                    | "tagName"
                    | "style"
                    | "className"
                    | "id"
                    | "data",
                Access::Get
            )
        )
    }

    fn reflect(self) -> Reflect {
        match self.entry.1 {
            Attr(attribute) => Reflect::Text(attribute),
            Flag(attribute) => Reflect::Flag(attribute),
            Url(attribute) => Reflect::Url(attribute),
            Nullable(attribute) => Reflect::Nullable(attribute),
            _ => Reflect::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reflect {
    None,
    Text(&'static str),
    Flag(&'static str),
    Url(&'static str),
    Nullable(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    ReadOnly,
    FrameContent(&'static str),
    ReadWrite,
    Method(u32),
    Reflect(&'static str),
    Flag(&'static str),
    // an attribute holding a URL, read resolved against the document's base
    Url(&'static str),
    // an attribute read as null while it is absent, and removed by setting null
    Nullable(&'static str),
    // a colour the document keeps in an attribute of its body
    BodyColor(&'static str),
    // an on* event handler property
    Handler,
    // a member html_member answers, ahead of every member known only by its name
    Own,
    OwnSet,
    OwnCall(u32),
    // an attribute holding an unsigned number, with its default and the range it is held to
    Count(&'static str, u32, u32, u32),
    // an attribute holding a signed number, with its default
    Integer(&'static str, i32),
    // an attribute limited to known keywords, with what a missing and an unknown one read as
    Enumerated(
        &'static str,
        &'static [&'static str],
        &'static str,
        &'static str,
    ),
    // an attribute naming an element by its id, or several
    Reference(&'static str),
    References(&'static str),
    // a live view of an svg attribute, on its own or behind baseVal and animVal
    Live(&'static str, SvgKind),
    Animated(&'static str, SvgKind, &'static str),
    // a member svg_element_member answers
    SvgOwn,
    SvgCall(u32),
}

use super::svg_dom::SvgKind;
use Kind::{
    Animated, BodyColor, Count, Enumerated, Flag, FrameContent, Handler, Integer, Live, Method,
    Nullable, Own, OwnCall, OwnSet, ReadOnly, ReadWrite, Reference, References, Reflect as Attr,
    SvgCall, SvgOwn, Url,
};
use SvgKind::{
    Angle, AspectRatio, Boolean, Enumeration, Length, Lengths, Number, NumberPart, Numbers, Orient,
    Points, Rect, Text, Texts, Transforms, Whole, WholePart,
};

const ANY: u32 = i32::MAX as u32;
const PRIORITY: Kind = Enumerated("fetchpriority", &["high", "low", "auto"], "auto", "auto");
const REFERRER: Kind = Enumerated(
    "referrerpolicy",
    &[
        "no-referrer",
        "no-referrer-when-downgrade",
        "same-origin",
        "origin",
        "strict-origin",
        "origin-when-cross-origin",
        "strict-origin-when-cross-origin",
        "unsafe-url",
    ],
    "",
    "",
);
const FORM_METHOD: Kind = Enumerated("formmethod", &["get", "post", "dialog"], "", "get");
const FORM_ENCTYPE: Kind = Enumerated(
    "formenctype",
    &[
        "application/x-www-form-urlencoded",
        "multipart/form-data",
        "text/plain",
    ],
    "",
    "application/x-www-form-urlencoded",
);

const SVG_UNITS: SvgKind = Enumeration(&["userSpaceOnUse", "objectBoundingBox"]);
const SVG_HREF: Kind = Animated("href", Text, "");

struct Interface {
    name: &'static str,
    parent: &'static str,
    members: &'static [(&'static str, Kind)],
}

static FORM_VALIDATION: &[(&str, Kind)] = &[
    ("form", ReadOnly),
    ("validity", ReadOnly),
    ("willValidate", ReadOnly),
    ("validationMessage", ReadOnly),
    ("checkValidity", Method(0)),
    ("reportValidity", Method(0)),
    ("setCustomValidity", Method(1)),
];

// the GlobalEventHandlers mixin of HTML and SVG elements and the document
static EVENT_HANDLERS: &[(&str, Kind)] = &[
    ("onabort", Handler),
    ("onanimationcancel", Handler),
    ("onanimationend", Handler),
    ("onanimationiteration", Handler),
    ("onanimationstart", Handler),
    ("onauxclick", Handler),
    ("onbeforeinput", Handler),
    ("onbeforematch", Handler),
    ("onbeforetoggle", Handler),
    ("onblur", Handler),
    ("oncancel", Handler),
    ("oncommand", Handler),
    ("oncanplay", Handler),
    ("oncanplaythrough", Handler),
    ("onchange", Handler),
    ("onclick", Handler),
    ("onclose", Handler),
    ("oncontextlost", Handler),
    ("oncontextmenu", Handler),
    ("oncontextrestored", Handler),
    ("oncopy", Handler),
    ("oncuechange", Handler),
    ("oncut", Handler),
    ("ondblclick", Handler),
    ("ondrag", Handler),
    ("ondragend", Handler),
    ("ondragenter", Handler),
    ("ondragleave", Handler),
    ("ondragover", Handler),
    ("ondragstart", Handler),
    ("ondrop", Handler),
    ("ondurationchange", Handler),
    ("onemptied", Handler),
    ("onended", Handler),
    ("onerror", Handler),
    ("onfocus", Handler),
    ("onfocusin", Handler),
    ("onfocusout", Handler),
    ("onformdata", Handler),
    ("onfullscreenchange", Handler),
    ("onfullscreenerror", Handler),
    ("ongotpointercapture", Handler),
    ("oninput", Handler),
    ("oninvalid", Handler),
    ("onkeydown", Handler),
    ("onkeypress", Handler),
    ("onkeyup", Handler),
    ("onload", Handler),
    ("onloadeddata", Handler),
    ("onloadedmetadata", Handler),
    ("onloadstart", Handler),
    ("onlostpointercapture", Handler),
    ("onmousedown", Handler),
    ("onmouseenter", Handler),
    ("onmouseleave", Handler),
    ("onmousemove", Handler),
    ("onmouseout", Handler),
    ("onmouseover", Handler),
    ("onmouseup", Handler),
    ("onpaste", Handler),
    ("onpause", Handler),
    ("onplay", Handler),
    ("onplaying", Handler),
    ("onpointercancel", Handler),
    ("onpointerdown", Handler),
    ("onpointerenter", Handler),
    ("onpointerleave", Handler),
    ("onpointermove", Handler),
    ("onpointerout", Handler),
    ("onpointerover", Handler),
    ("onpointerup", Handler),
    ("onprogress", Handler),
    ("onratechange", Handler),
    ("onreset", Handler),
    ("onresize", Handler),
    ("onscroll", Handler),
    ("onscrollend", Handler),
    ("onsecuritypolicyviolation", Handler),
    ("onseeked", Handler),
    ("onseeking", Handler),
    ("onselect", Handler),
    ("onselectionchange", Handler),
    ("onselectstart", Handler),
    ("onslotchange", Handler),
    ("onstalled", Handler),
    ("onsubmit", Handler),
    ("onsuspend", Handler),
    ("ontimeupdate", Handler),
    ("ontoggle", Handler),
    ("ontransitioncancel", Handler),
    ("ontransitionend", Handler),
    ("ontransitionrun", Handler),
    ("ontransitionstart", Handler),
    ("onvolumechange", Handler),
    ("onwaiting", Handler),
    ("onwebkitanimationend", Handler),
    ("onwebkitanimationiteration", Handler),
    ("onwebkitanimationstart", Handler),
    ("onwebkittransitionend", Handler),
    ("onwheel", Handler),
];
const HANDLING: &[&str] = &["Document", "HTMLElement", "MathMLElement", "SVGElement"];

// the handlers of the mixin a window leaves to elements and the document
const ELEMENT_HANDLERS: &[&str] = &[
    "oncopy",
    "oncut",
    "onfocusin",
    "onfocusout",
    "onfullscreenchange",
    "onfullscreenerror",
    "onpaste",
];

// the window's own events this engine fires, and those a desktop browser never fires either
const WINDOW_HANDLERS: &[&str] = &[
    "onafterprint",
    "onappinstalled",
    "onbeforeinstallprompt",
    "onbeforeprint",
    "onbeforeunload",
    "ondevicemotion",
    "ondeviceorientation",
    "ondeviceorientationabsolute",
    "ongamepadconnected",
    "ongamepaddisconnected",
    "onhashchange",
    "onlanguagechange",
    "onmessage",
    "onmessageerror",
    "onoffline",
    "ononline",
    "onpagehide",
    "onpageshow",
    "onpopstate",
    "onrejectionhandled",
    "onstorage",
    "onunhandledrejection",
    "onunload",
];

pub(super) fn window_handlers() -> impl Iterator<Item = &'static str> {
    let shared = EVENT_HANDLERS
        .iter()
        .map(|&(handler, _)| handler)
        .filter(|handler| !ELEMENT_HANDLERS.contains(handler));
    WINDOW_HANDLERS.iter().copied().chain(shared)
}

pub(super) fn is_element_handler(name: &str) -> bool {
    name.starts_with("on") && EVENT_HANDLERS.iter().any(|&(handler, _)| handler == name)
}

pub(super) fn is_window_handler(name: &str) -> bool {
    name.starts_with("on")
        && (WINDOW_HANDLERS.contains(&name)
            || (!ELEMENT_HANDLERS.contains(&name)
                && EVENT_HANDLERS.iter().any(|&(handler, _)| handler == name)))
}

// the ARIAMixin every element has, as WAI-ARIA 1.3 lists it
static ARIA: &[(&str, Kind)] = &[
    ("role", Nullable("role")),
    (
        "ariaActiveDescendantElement",
        Reference("aria-activedescendant"),
    ),
    ("ariaControlsElements", References("aria-controls")),
    ("ariaDescribedByElements", References("aria-describedby")),
    ("ariaDetailsElements", References("aria-details")),
    ("ariaErrorMessageElements", References("aria-errormessage")),
    ("ariaFlowToElements", References("aria-flowto")),
    ("ariaLabelledByElements", References("aria-labelledby")),
    ("ariaOwnsElements", References("aria-owns")),
    ("ariaAtomic", Nullable("aria-atomic")),
    ("ariaAutoComplete", Nullable("aria-autocomplete")),
    ("ariaBrailleLabel", Nullable("aria-braillelabel")),
    (
        "ariaBrailleRoleDescription",
        Nullable("aria-brailleroledescription"),
    ),
    ("ariaBusy", Nullable("aria-busy")),
    ("ariaChecked", Nullable("aria-checked")),
    ("ariaColCount", Nullable("aria-colcount")),
    ("ariaColIndex", Nullable("aria-colindex")),
    ("ariaColIndexText", Nullable("aria-colindextext")),
    ("ariaColSpan", Nullable("aria-colspan")),
    ("ariaCurrent", Nullable("aria-current")),
    ("ariaDescription", Nullable("aria-description")),
    ("ariaDisabled", Nullable("aria-disabled")),
    ("ariaExpanded", Nullable("aria-expanded")),
    ("ariaHasPopup", Nullable("aria-haspopup")),
    ("ariaHidden", Nullable("aria-hidden")),
    ("ariaInvalid", Nullable("aria-invalid")),
    ("ariaKeyShortcuts", Nullable("aria-keyshortcuts")),
    ("ariaLabel", Nullable("aria-label")),
    ("ariaLevel", Nullable("aria-level")),
    ("ariaLive", Nullable("aria-live")),
    ("ariaModal", Nullable("aria-modal")),
    ("ariaMultiLine", Nullable("aria-multiline")),
    ("ariaMultiSelectable", Nullable("aria-multiselectable")),
    ("ariaOrientation", Nullable("aria-orientation")),
    ("ariaPlaceholder", Nullable("aria-placeholder")),
    ("ariaPosInSet", Nullable("aria-posinset")),
    ("ariaPressed", Nullable("aria-pressed")),
    ("ariaReadOnly", Nullable("aria-readonly")),
    ("ariaRelevant", Nullable("aria-relevant")),
    ("ariaRequired", Nullable("aria-required")),
    ("ariaRoleDescription", Nullable("aria-roledescription")),
    ("ariaRowCount", Nullable("aria-rowcount")),
    ("ariaRowIndex", Nullable("aria-rowindex")),
    ("ariaRowIndexText", Nullable("aria-rowindextext")),
    ("ariaRowSpan", Nullable("aria-rowspan")),
    ("ariaSelected", Nullable("aria-selected")),
    ("ariaSetSize", Nullable("aria-setsize")),
    ("ariaSort", Nullable("aria-sort")),
    ("ariaValueMax", Nullable("aria-valuemax")),
    ("ariaValueMin", Nullable("aria-valuemin")),
    ("ariaValueNow", Nullable("aria-valuenow")),
    ("ariaValueText", Nullable("aria-valuetext")),
];

// role and the aria string properties, which ElementInternals carries too
pub(super) fn aria_properties() -> impl Iterator<Item = &'static str> {
    ARIA.iter().map(|&(name, _)| name)
}

static TEXT_SELECTION: &[(&str, Kind)] = &[
    ("selectionStart", ReadWrite),
    ("selectionEnd", ReadWrite),
    ("selectionDirection", ReadWrite),
    ("select", Method(0)),
    ("setSelectionRange", Method(2)),
    ("setRangeText", Method(1)),
];

// parents come before their children
static INTERFACES: &[Interface] = &[
    Interface {
        name: "EventTarget",
        parent: "",
        members: &[
            ("addEventListener", Method(2)),
            ("removeEventListener", Method(2)),
            ("dispatchEvent", Method(1)),
        ],
    },
    Interface {
        name: "Window",
        parent: "EventTarget",
        members: &[],
    },
    Interface {
        name: "AbortSignal",
        parent: "EventTarget",
        members: &[
            ("aborted", ReadOnly),
            ("reason", ReadOnly),
            ("onabort", Handler),
            ("throwIfAborted", Method(0)),
        ],
    },
    Interface {
        name: "TaskSignal",
        parent: "AbortSignal",
        members: &[("priority", ReadOnly), ("onprioritychange", Handler)],
    },
    Interface {
        name: "Node",
        parent: "EventTarget",
        members: &[
            ("nodeType", ReadOnly),
            ("nodeName", ReadOnly),
            ("nodeValue", ReadWrite),
            ("textContent", ReadWrite),
            ("parentNode", ReadOnly),
            ("parentElement", ReadOnly),
            ("childNodes", ReadOnly),
            ("firstChild", ReadOnly),
            ("lastChild", ReadOnly),
            ("previousSibling", ReadOnly),
            ("nextSibling", ReadOnly),
            ("isConnected", ReadOnly),
            ("ownerDocument", ReadOnly),
            ("hasChildNodes", Method(0)),
            ("cloneNode", Method(0)),
            ("normalize", Method(0)),
            ("appendChild", Method(1)),
            ("insertBefore", Method(2)),
            ("removeChild", Method(1)),
            ("replaceChild", Method(2)),
            ("contains", Method(1)),
            ("getRootNode", Method(0)),
            ("compareDocumentPosition", Method(1)),
            ("isSameNode", Method(1)),
            ("isEqualNode", Method(1)),
            ("lookupNamespaceURI", Method(1)),
            ("lookupPrefix", Method(1)),
            ("isDefaultNamespace", Method(1)),
            ("baseURI", ReadOnly),
        ],
    },
    Interface {
        name: "Element",
        parent: "Node",
        members: &[
            ("prefix", Own),
            ("getAttributeNode", OwnCall(1)),
            ("setAttributeNode", OwnCall(1)),
            ("setAttributeNodeNS", OwnCall(1)),
            ("removeAttributeNode", OwnCall(1)),
            ("getAttributeNodeNS", OwnCall(2)),
            ("moveBefore", OwnCall(2)),
            ("requestFullscreen", Method(0)),
            ("requestPointerLock", Method(0)),
            ("tagName", ReadOnly),
            ("localName", ReadOnly),
            ("namespaceURI", ReadOnly),
            ("id", ReadWrite),
            ("className", ReadWrite),
            ("classList", ReadWrite),
            ("part", ReadWrite),
            ("attributes", ReadOnly),
            ("attributeStyleMap", ReadOnly),
            ("computedStyleMap", Method(0)),
            ("currentCSSZoom", ReadOnly),
            ("innerHTML", ReadWrite),
            ("outerHTML", ReadWrite),
            ("children", ReadOnly),
            ("firstElementChild", ReadOnly),
            ("lastElementChild", ReadOnly),
            ("childElementCount", ReadOnly),
            ("previousElementSibling", ReadOnly),
            ("nextElementSibling", ReadOnly),
            ("scrollTop", ReadWrite),
            ("scrollLeft", ReadWrite),
            ("slot", Attr("slot")),
            ("getAttribute", Method(1)),
            ("setAttribute", Method(2)),
            ("removeAttribute", Method(1)),
            ("hasAttribute", Method(1)),
            ("toggleAttribute", Method(1)),
            ("getAttributeNames", Method(0)),
            ("attachShadow", Method(1)),
            ("shadowRoot", ReadOnly),
            ("assignedSlot", ReadOnly),
            ("getBoundingClientRect", Method(0)),
            ("getClientRects", Method(0)),
            ("animate", Method(1)),
            ("getAnimations", Method(0)),
            ("checkVisibility", Method(0)),
            ("scrollIntoView", Method(0)),
            ("scrollIntoViewIfNeeded", Method(0)),
            ("scroll", Method(0)),
            ("scrollTo", Method(0)),
            ("scrollBy", Method(0)),
            ("setPointerCapture", Method(1)),
            ("releasePointerCapture", Method(1)),
            ("hasPointerCapture", Method(1)),
            ("clientWidth", ReadOnly),
            ("clientHeight", ReadOnly),
            ("clientTop", ReadOnly),
            ("clientLeft", ReadOnly),
            ("scrollWidth", ReadOnly),
            ("scrollHeight", ReadOnly),
            ("hasAttributes", Method(0)),
            ("querySelector", Method(1)),
            ("querySelectorAll", Method(1)),
            ("closest", Method(1)),
            ("matches", Method(1)),
            ("getElementsByTagName", Method(1)),
            ("getElementsByTagNameNS", Method(2)),
            ("getElementsByClassName", Method(1)),
            ("append", Method(0)),
            ("prepend", Method(0)),
            ("replaceChildren", Method(0)),
            ("before", Method(0)),
            ("after", Method(0)),
            ("replaceWith", Method(0)),
            ("remove", Method(0)),
            ("insertAdjacentHTML", Method(2)),
            ("setHTMLUnsafe", Method(1)),
            ("insertAdjacentElement", Method(2)),
            ("insertAdjacentText", Method(2)),
            ("webkitMatchesSelector", Method(1)),
            ("getAttributeNS", Method(2)),
            ("setAttributeNS", Method(3)),
            ("removeAttributeNS", Method(2)),
            ("hasAttributeNS", Method(2)),
            ("getHTML", Method(0)),
            ("role", ReadWrite),
            ("ariaAtomic", ReadWrite),
            ("ariaAutoComplete", ReadWrite),
            ("ariaBusy", ReadWrite),
            ("ariaChecked", ReadWrite),
            ("ariaColCount", ReadWrite),
            ("ariaColIndex", ReadWrite),
            ("ariaColSpan", ReadWrite),
            ("ariaCurrent", ReadWrite),
            ("ariaDescription", ReadWrite),
            ("ariaDisabled", ReadWrite),
            ("ariaExpanded", ReadWrite),
            ("ariaHasPopup", ReadWrite),
            ("ariaHidden", ReadWrite),
            ("ariaInvalid", ReadWrite),
            ("ariaKeyShortcuts", ReadWrite),
            ("ariaLabel", ReadWrite),
            ("ariaLevel", ReadWrite),
            ("ariaLive", ReadWrite),
            ("ariaModal", ReadWrite),
            ("ariaMultiLine", ReadWrite),
            ("ariaMultiSelectable", ReadWrite),
            ("ariaOrientation", ReadWrite),
            ("ariaPlaceholder", ReadWrite),
            ("ariaPosInSet", ReadWrite),
            ("ariaPressed", ReadWrite),
            ("ariaReadOnly", ReadWrite),
            ("ariaRelevant", ReadWrite),
            ("ariaRequired", ReadWrite),
            ("ariaRoleDescription", ReadWrite),
            ("ariaRowCount", ReadWrite),
            ("ariaRowIndex", ReadWrite),
            ("ariaRowSpan", ReadWrite),
            ("ariaSelected", ReadWrite),
            ("ariaSetSize", ReadWrite),
            ("ariaSort", ReadWrite),
            ("ariaValueMax", ReadWrite),
            ("ariaValueMin", ReadWrite),
            ("ariaValueNow", ReadWrite),
            ("ariaValueText", ReadWrite),
        ],
    },
    Interface {
        name: "CharacterData",
        parent: "Node",
        members: &[
            ("data", ReadWrite),
            ("length", ReadOnly),
            ("previousElementSibling", ReadOnly),
            ("nextElementSibling", ReadOnly),
            ("substringData", Method(2)),
            ("appendData", Method(1)),
            ("insertData", Method(2)),
            ("deleteData", Method(2)),
            ("replaceData", Method(3)),
            ("before", Method(0)),
            ("after", Method(0)),
            ("replaceWith", Method(0)),
            ("remove", Method(0)),
        ],
    },
    Interface {
        name: "Text",
        parent: "CharacterData",
        members: &[
            ("splitText", Method(1)),
            ("wholeText", ReadOnly),
            ("assignedSlot", ReadOnly),
        ],
    },
    Interface {
        name: "Comment",
        parent: "CharacterData",
        members: &[],
    },
    Interface {
        name: "CDATASection",
        parent: "Text",
        members: &[],
    },
    Interface {
        name: "ProcessingInstruction",
        parent: "CharacterData",
        members: &[("target", ReadOnly)],
    },
    Interface {
        name: "DocumentType",
        parent: "Node",
        members: &[
            ("name", Own),
            ("publicId", Own),
            ("systemId", Own),
            ("after", Method(0)),
            ("before", Method(0)),
            ("remove", Method(0)),
            ("replaceWith", Method(0)),
        ],
    },
    Interface {
        name: "DocumentFragment",
        parent: "Node",
        members: &[
            ("moveBefore", OwnCall(2)),
            ("children", ReadOnly),
            ("firstElementChild", ReadOnly),
            ("lastElementChild", ReadOnly),
            ("childElementCount", ReadOnly),
            ("getElementById", Method(1)),
            ("querySelector", Method(1)),
            ("querySelectorAll", Method(1)),
            ("append", Method(0)),
            ("prepend", Method(0)),
            ("replaceChildren", Method(0)),
        ],
    },
    Interface {
        name: "ShadowRoot",
        parent: "DocumentFragment",
        members: &[
            ("host", ReadOnly),
            ("mode", ReadOnly),
            ("delegatesFocus", ReadOnly),
            ("clonable", ReadOnly),
            ("serializable", ReadOnly),
            ("onslotchange", Handler),
            ("activeElement", ReadOnly),
            ("pointerLockElement", ReadOnly),
            ("fullscreenElement", ReadOnly),
            ("pictureInPictureElement", ReadOnly),
            ("elementFromPoint", Method(2)),
            ("elementsFromPoint", Method(2)),
            ("getSelection", OwnCall(0)),
            ("getAnimations", OwnCall(0)),
            ("innerHTML", ReadWrite),
            ("setHTMLUnsafe", Method(1)),
            ("getHTML", Method(0)),
            ("styleSheets", ReadOnly),
            ("adoptedStyleSheets", ReadWrite),
        ],
    },
    Interface {
        name: "Document",
        parent: "Node",
        members: &[
            ("moveBefore", OwnCall(2)),
            ("captureEvents", OwnCall(0)),
            ("clear", OwnCall(0)),
            ("hasStorageAccess", OwnCall(0)),
            ("releaseEvents", OwnCall(0)),
            ("requestStorageAccess", OwnCall(0)),
            ("createAttributeNS", OwnCall(2)),
            ("createAttribute", OwnCall(1)),
            ("open", Method(0)),
            ("write", Method(0)),
            ("writeln", Method(0)),
            ("close", Method(0)),
            ("doctype", ReadOnly),
            ("all", ReadOnly),
            ("applets", ReadOnly),
            ("bgColor", BodyColor("bgcolor")),
            ("fgColor", BodyColor("text")),
            ("linkColor", BodyColor("link")),
            ("alinkColor", BodyColor("alink")),
            ("vlinkColor", BodyColor("vlink")),
            ("documentElement", ReadOnly),
            ("body", ReadWrite),
            ("head", ReadOnly),
            ("title", ReadWrite),
            ("activeElement", ReadOnly),
            ("defaultView", ReadOnly),
            ("readyState", ReadOnly),
            ("onreadystatechange", Handler),
            ("onvisibilitychange", Handler),
            ("onpointerlockchange", Handler),
            ("onpointerlockerror", Handler),
            ("domain", ReadWrite),
            ("visibilityState", ReadOnly),
            ("hidden", ReadOnly),
            ("styleSheets", ReadOnly),
            ("adoptedStyleSheets", ReadWrite),
            ("fonts", ReadOnly),
            ("timeline", ReadOnly),
            ("fullscreenElement", ReadOnly),
            ("fullscreenEnabled", ReadOnly),
            ("fullscreen", ReadOnly),
            ("exitFullscreen", Method(0)),
            ("pointerLockElement", ReadOnly),
            ("exitPointerLock", Method(0)),
            ("pictureInPictureEnabled", ReadOnly),
            ("pictureInPictureElement", ReadOnly),
            ("exitPictureInPicture", Method(0)),
            ("children", ReadOnly),
            ("firstElementChild", ReadOnly),
            ("lastElementChild", ReadOnly),
            ("childElementCount", ReadOnly),
            ("getElementById", Method(1)),
            ("getElementsByTagName", Method(1)),
            ("getElementsByTagNameNS", Method(2)),
            ("getElementsByClassName", Method(1)),
            ("querySelector", Method(1)),
            ("querySelectorAll", Method(1)),
            ("createElement", Method(1)),
            ("createElementNS", Method(2)),
            ("createTextNode", Method(1)),
            ("createComment", Method(1)),
            ("createCDATASection", Method(1)),
            ("createProcessingInstruction", Method(2)),
            ("createDocumentFragment", Method(0)),
            ("importNode", Method(1)),
            ("adoptNode", Method(1)),
            ("createEvent", Method(1)),
            ("startViewTransition", Method(0)),
            ("execCommand", Method(1)),
            ("queryCommandSupported", Method(1)),
            ("queryCommandEnabled", Method(1)),
            ("queryCommandState", Method(1)),
            ("queryCommandIndeterm", Method(1)),
            ("queryCommandValue", Method(1)),
            ("activeViewTransition", ReadOnly),
            ("currentScript", ReadOnly),
            ("createRange", Method(0)),
            ("createTreeWalker", Method(1)),
            ("getAnimations", Method(0)),
            ("createNodeIterator", Method(1)),
            ("evaluate", Method(2)),
            ("createExpression", Method(1)),
            ("createNSResolver", Method(1)),
            ("getSelection", Method(0)),
            ("elementFromPoint", Method(2)),
            ("caretPositionFromPoint", Method(2)),
            ("caretRangeFromPoint", Method(0)),
            ("elementsFromPoint", Method(2)),
            ("append", Method(0)),
            ("prepend", Method(0)),
            ("replaceChildren", Method(0)),
            ("URL", ReadOnly),
            ("documentURI", ReadOnly),
            ("characterSet", ReadOnly),
            ("charset", ReadOnly),
            ("inputEncoding", ReadOnly),
            ("contentType", ReadOnly),
            ("compatMode", ReadOnly),
            ("designMode", ReadWrite),
            ("implementation", ReadOnly),
            ("referrer", ReadOnly),
            ("lastModified", ReadOnly),
            ("prerendering", ReadOnly),
            ("wasDiscarded", ReadOnly),
            ("xmlEncoding", ReadOnly),
            ("xmlVersion", ReadOnly),
            ("xmlStandalone", ReadOnly),
            ("rootElement", ReadOnly),
            ("dir", ReadWrite),
            ("cookie", ReadWrite),
            ("location", ReadOnly),
            ("scrollingElement", ReadOnly),
            ("forms", ReadOnly),
            ("images", ReadOnly),
            ("links", ReadOnly),
            ("scripts", ReadOnly),
            ("embeds", ReadOnly),
            ("plugins", ReadOnly),
            ("anchors", ReadOnly),
            ("getElementsByName", Method(1)),
            ("hasFocus", Method(0)),
            ("hasStorageAccess", Method(0)),
            ("requestStorageAccess", Method(0)),
        ],
    },
    Interface {
        name: "HTMLDocument",
        parent: "Document",
        members: &[],
    },
    Interface {
        name: "XMLDocument",
        parent: "Document",
        members: &[],
    },
    Interface {
        name: "HTMLElement",
        parent: "Element",
        members: &[
            ("autocapitalize", OwnSet),
            ("autocorrect", OwnSet),
            ("writingSuggestions", OwnSet),
            ("style", ReadWrite),
            ("dataset", ReadOnly),
            ("innerText", ReadWrite),
            ("outerText", ReadWrite),
            ("offsetWidth", ReadOnly),
            ("offsetHeight", ReadOnly),
            ("offsetTop", ReadOnly),
            ("offsetLeft", ReadOnly),
            ("offsetParent", ReadOnly),
            ("hidden", Flag("hidden")),
            ("title", Attr("title")),
            ("lang", Attr("lang")),
            ("dir", Attr("dir")),
            ("accessKey", Attr("accesskey")),
            ("inputMode", Attr("inputmode")),
            (
                "enterKeyHint",
                Enumerated(
                    "enterkeyhint",
                    &["enter", "done", "go", "next", "previous", "search", "send"],
                    "",
                    "",
                ),
            ),
            ("autofocus", Flag("autofocus")),
            ("inert", Flag("inert")),
            ("nonce", ReadWrite),
            ("tabIndex", ReadWrite),
            ("popover", ReadWrite),
            ("showPopover", Method(0)),
            ("hidePopover", Method(0)),
            ("togglePopover", Method(0)),
            ("attachInternals", Method(0)),
            ("draggable", ReadWrite),
            ("spellcheck", ReadWrite),
            ("translate", ReadWrite),
            ("contentEditable", ReadWrite),
            ("isContentEditable", ReadOnly),
            ("click", Method(0)),
            ("focus", Method(0)),
            ("blur", Method(0)),
        ],
    },
    Interface {
        name: "SVGElement",
        parent: "Element",
        members: &[
            ("style", ReadWrite),
            ("dataset", ReadOnly),
            ("nonce", ReadWrite),
            ("ownerSVGElement", SvgOwn),
            ("viewportElement", SvgOwn),
            ("autofocus", Flag("autofocus")),
            ("tabIndex", ReadWrite),
            ("focus", Method(0)),
            ("blur", Method(0)),
        ],
    },
    Interface {
        name: "SVGGraphicsElement",
        parent: "SVGElement",
        members: &[
            ("transform", Animated("transform", Transforms, "")),
            ("nearestViewportElement", SvgOwn),
            ("farthestViewportElement", SvgOwn),
            ("requiredExtensions", Live("requiredExtensions", Texts)),
            ("systemLanguage", Live("systemLanguage", Texts)),
            ("getBBox", SvgCall(0)),
            ("getCTM", SvgCall(0)),
            ("getScreenCTM", SvgCall(0)),
        ],
    },
    Interface {
        name: "SVGSVGElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("viewBox", Animated("viewBox", Rect, "0 0 0 0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
            ("animationsPaused", SvgCall(0)),
            ("getCurrentTime", SvgCall(0)),
            ("pauseAnimations", SvgCall(0)),
            ("setCurrentTime", SvgCall(1)),
            ("unpauseAnimations", SvgCall(0)),
            ("createSVGAngle", SvgCall(0)),
            ("createSVGNumber", SvgCall(0)),
            ("createSVGLength", SvgCall(0)),
            ("createSVGPoint", SvgCall(0)),
            ("createSVGMatrix", SvgCall(0)),
            ("createSVGRect", SvgCall(0)),
            ("createSVGTransform", SvgCall(0)),
            ("createSVGTransformFromMatrix", SvgCall(1)),
            ("getElementById", SvgCall(1)),
            ("suspendRedraw", SvgCall(1)),
            ("unsuspendRedraw", SvgCall(1)),
            ("unsuspendRedrawAll", SvgCall(0)),
            ("forceRedraw", SvgCall(0)),
        ],
    },
    Interface {
        name: "SVGGeometryElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("pathLength", Animated("pathLength", Number, "0")),
            ("isPointInFill", SvgCall(0)),
            ("isPointInStroke", SvgCall(0)),
            ("getTotalLength", SvgCall(0)),
            ("getPointAtLength", SvgCall(1)),
        ],
    },
    Interface {
        name: "SVGTextContentElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("textLength", Animated("textLength", Length, "0")),
            (
                "lengthAdjust",
                Animated(
                    "lengthAdjust",
                    Enumeration(&["spacing", "spacingAndGlyphs"]),
                    "spacing",
                ),
            ),
            ("getCharNumAtPosition", SvgCall(0)),
            ("getComputedTextLength", SvgCall(0)),
            ("getEndPositionOfChar", SvgCall(1)),
            ("getExtentOfChar", SvgCall(1)),
            ("getNumberOfChars", SvgCall(0)),
            ("getRotationOfChar", SvgCall(1)),
            ("getStartPositionOfChar", SvgCall(1)),
            ("getSubStringLength", SvgCall(2)),
        ],
    },
    Interface {
        name: "SVGTextPositioningElement",
        parent: "SVGTextContentElement",
        members: &[
            ("x", Animated("x", Lengths, "")),
            ("y", Animated("y", Lengths, "")),
            ("dx", Animated("dx", Lengths, "")),
            ("dy", Animated("dy", Lengths, "")),
            ("rotate", Animated("rotate", Numbers, "")),
        ],
    },
    Interface {
        name: "SVGTextPathElement",
        parent: "SVGTextContentElement",
        members: &[
            ("startOffset", Animated("startOffset", Length, "0")),
            (
                "method",
                Animated("method", Enumeration(&["align", "stretch"]), "align"),
            ),
            (
                "spacing",
                Animated("spacing", Enumeration(&["auto", "exact"]), "exact"),
            ),
            ("href", SVG_HREF),
            (
                "side",
                Animated("side", Enumeration(&["left", "right"]), "left"),
            ),
        ],
    },
    Interface {
        name: "SVGGradientElement",
        parent: "SVGElement",
        members: &[
            (
                "gradientUnits",
                Animated("gradientUnits", SVG_UNITS, "objectBoundingBox"),
            ),
            (
                "gradientTransform",
                Animated("gradientTransform", Transforms, ""),
            ),
            (
                "spreadMethod",
                Animated(
                    "spreadMethod",
                    Enumeration(&["pad", "reflect", "repeat"]),
                    "pad",
                ),
            ),
            ("href", SVG_HREF),
        ],
    },
    Interface {
        name: "SVGAnimationElement",
        parent: "SVGElement",
        members: &[
            ("targetElement", SvgOwn),
            ("getStartTime", SvgCall(0)),
            ("getCurrentTime", SvgCall(0)),
            ("getSimpleDuration", SvgCall(0)),
            ("beginElement", SvgCall(0)),
            ("beginElementAt", SvgCall(1)),
            ("endElement", SvgCall(0)),
            ("endElementAt", SvgCall(1)),
            ("requiredExtensions", Live("requiredExtensions", Texts)),
            ("systemLanguage", Live("systemLanguage", Texts)),
        ],
    },
    Interface {
        name: "SVGPathElement",
        parent: "SVGGeometryElement",
        members: &[],
    },
    Interface {
        name: "SVGCircleElement",
        parent: "SVGGeometryElement",
        members: &[
            ("cx", Animated("cx", Length, "0")),
            ("cy", Animated("cy", Length, "0")),
            ("r", Animated("r", Length, "0")),
        ],
    },
    Interface {
        name: "SVGRectElement",
        parent: "SVGGeometryElement",
        members: &[
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "0")),
            ("height", Animated("height", Length, "0")),
            ("rx", Animated("rx", Length, "0")),
            ("ry", Animated("ry", Length, "0")),
        ],
    },
    Interface {
        name: "SVGEllipseElement",
        parent: "SVGGeometryElement",
        members: &[
            ("cx", Animated("cx", Length, "0")),
            ("cy", Animated("cy", Length, "0")),
            ("rx", Animated("rx", Length, "0")),
            ("ry", Animated("ry", Length, "0")),
        ],
    },
    Interface {
        name: "SVGLineElement",
        parent: "SVGGeometryElement",
        members: &[
            ("x1", Animated("x1", Length, "0")),
            ("y1", Animated("y1", Length, "0")),
            ("x2", Animated("x2", Length, "0")),
            ("y2", Animated("y2", Length, "0")),
        ],
    },
    Interface {
        name: "SVGPolylineElement",
        parent: "SVGGeometryElement",
        members: &[
            ("animatedPoints", Live("points", Points)),
            ("points", Live("points", Points)),
        ],
    },
    Interface {
        name: "SVGPolygonElement",
        parent: "SVGGeometryElement",
        members: &[
            ("animatedPoints", Live("points", Points)),
            ("points", Live("points", Points)),
        ],
    },
    Interface {
        name: "SVGGElement",
        parent: "SVGGraphicsElement",
        members: &[],
    },
    Interface {
        name: "SVGUseElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "0")),
            ("height", Animated("height", Length, "0")),
            ("href", SVG_HREF),
        ],
    },
    Interface {
        name: "SVGImageElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "0")),
            ("height", Animated("height", Length, "0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
            ("href", SVG_HREF),
            ("crossOrigin", ReadWrite),
            ("decoding", ReadWrite),
            ("decode", Method(0)),
        ],
    },
    Interface {
        name: "SVGForeignObjectElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "0")),
            ("height", Animated("height", Length, "0")),
        ],
    },
    Interface {
        name: "SVGAElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("target", Animated("target", Text, "")),
            ("href", SVG_HREF),
            ("download", Attr("download")),
            ("ping", Attr("ping")),
            ("rel", Attr("rel")),
            ("relList", ReadWrite),
            ("hreflang", Attr("hreflang")),
            ("type", Attr("type")),
            ("referrerPolicy", REFERRER),
        ],
    },
    Interface {
        name: "SVGSwitchElement",
        parent: "SVGGraphicsElement",
        members: &[],
    },
    Interface {
        name: "SVGDefsElement",
        parent: "SVGGraphicsElement",
        members: &[],
    },
    Interface {
        name: "SVGSymbolElement",
        parent: "SVGGraphicsElement",
        members: &[
            ("viewBox", Animated("viewBox", Rect, "0 0 0 0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
        ],
    },
    Interface {
        name: "SVGTextElement",
        parent: "SVGTextPositioningElement",
        members: &[],
    },
    Interface {
        name: "SVGTSpanElement",
        parent: "SVGTextPositioningElement",
        members: &[],
    },
    Interface {
        name: "SVGLinearGradientElement",
        parent: "SVGGradientElement",
        members: &[
            ("x1", Animated("x1", Length, "0%")),
            ("y1", Animated("y1", Length, "0%")),
            ("x2", Animated("x2", Length, "100%")),
            ("y2", Animated("y2", Length, "0%")),
        ],
    },
    Interface {
        name: "SVGRadialGradientElement",
        parent: "SVGGradientElement",
        members: &[
            ("cx", Animated("cx", Length, "50%")),
            ("cy", Animated("cy", Length, "50%")),
            ("r", Animated("r", Length, "50%")),
            ("fx", Animated("fx", Length, "50%")),
            ("fy", Animated("fy", Length, "50%")),
            ("fr", Animated("fr", Length, "0%")),
        ],
    },
    Interface {
        name: "SVGStopElement",
        parent: "SVGElement",
        members: &[("offset", Animated("offset", Number, "0"))],
    },
    Interface {
        name: "SVGClipPathElement",
        parent: "SVGElement",
        members: &[
            (
                "clipPathUnits",
                Animated("clipPathUnits", SVG_UNITS, "userSpaceOnUse"),
            ),
            ("transform", Animated("transform", Transforms, "")),
        ],
    },
    Interface {
        name: "SVGMaskElement",
        parent: "SVGElement",
        members: &[
            (
                "maskUnits",
                Animated("maskUnits", SVG_UNITS, "objectBoundingBox"),
            ),
            (
                "maskContentUnits",
                Animated("maskContentUnits", SVG_UNITS, "userSpaceOnUse"),
            ),
            ("x", Animated("x", Length, "-10%")),
            ("y", Animated("y", Length, "-10%")),
            ("width", Animated("width", Length, "120%")),
            ("height", Animated("height", Length, "120%")),
            ("requiredExtensions", Live("requiredExtensions", Texts)),
            ("systemLanguage", Live("systemLanguage", Texts)),
        ],
    },
    Interface {
        name: "SVGPatternElement",
        parent: "SVGElement",
        members: &[
            (
                "patternUnits",
                Animated("patternUnits", SVG_UNITS, "objectBoundingBox"),
            ),
            (
                "patternContentUnits",
                Animated("patternContentUnits", SVG_UNITS, "userSpaceOnUse"),
            ),
            (
                "patternTransform",
                Animated("patternTransform", Transforms, ""),
            ),
            ("x", Animated("x", Length, "0")),
            ("y", Animated("y", Length, "0")),
            ("width", Animated("width", Length, "0")),
            ("height", Animated("height", Length, "0")),
            ("viewBox", Animated("viewBox", Rect, "0 0 0 0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
            ("href", SVG_HREF),
            ("requiredExtensions", Live("requiredExtensions", Texts)),
            ("systemLanguage", Live("systemLanguage", Texts)),
        ],
    },
    Interface {
        name: "SVGFilterElement",
        parent: "SVGElement",
        members: &[
            (
                "filterUnits",
                Animated("filterUnits", SVG_UNITS, "objectBoundingBox"),
            ),
            (
                "primitiveUnits",
                Animated("primitiveUnits", SVG_UNITS, "userSpaceOnUse"),
            ),
            ("x", Animated("x", Length, "-10%")),
            ("y", Animated("y", Length, "-10%")),
            ("width", Animated("width", Length, "120%")),
            ("height", Animated("height", Length, "120%")),
            ("href", SVG_HREF),
        ],
    },
    Interface {
        name: "SVGStyleElement",
        parent: "SVGElement",
        members: &[],
    },
    Interface {
        name: "SVGTitleElement",
        parent: "SVGElement",
        members: &[],
    },
    Interface {
        name: "SVGAnimateElement",
        parent: "SVGAnimationElement",
        members: &[],
    },
    Interface {
        name: "HTMLInputElement",
        parent: "HTMLElement",
        members: &[
            ("showPicker", OwnCall(0)),
            ("formAction", OwnSet),
            ("formEnctype", FORM_ENCTYPE),
            ("formMethod", FORM_METHOD),
            ("formNoValidate", Flag("formnovalidate")),
            ("formTarget", Attr("formtarget")),
            ("popoverTargetElement", Reference("popovertarget")),
            ("list", Own),
            ("width", Count("width", 0, 0, ANY)),
            ("height", Count("height", 0, 0, ANY)),
            ("useMap", Attr("usemap")),
            ("align", Attr("align")),
            ("value", ReadWrite),
            ("valueAsNumber", ReadWrite),
            ("valueAsDate", ReadWrite),
            ("defaultValue", ReadWrite),
            ("checked", ReadWrite),
            ("defaultChecked", ReadWrite),
            ("disabled", ReadWrite),
            ("readOnly", ReadWrite),
            ("required", ReadWrite),
            ("maxLength", ReadWrite),
            ("minLength", ReadWrite),
            ("files", ReadWrite),
            ("type", ReadWrite),
            ("name", Attr("name")),
            ("placeholder", Attr("placeholder")),
            ("dirName", Attr("dirname")),
            ("min", Attr("min")),
            ("max", Attr("max")),
            ("step", Attr("step")),
            ("pattern", Attr("pattern")),
            ("accept", Attr("accept")),
            ("autocomplete", Attr("autocomplete")),
            ("multiple", Flag("multiple")),
            ("autofocus", Flag("autofocus")),
            ("indeterminate", ReadWrite),
            ("popoverTargetAction", ReadWrite),
            ("alt", Attr("alt")),
            ("src", Url("src")),
            ("size", ReadWrite),
            ("labels", ReadOnly),
            ("stepUp", Method(0)),
            ("stepDown", Method(0)),
        ],
    },
    Interface {
        name: "HTMLTextAreaElement",
        parent: "HTMLElement",
        members: &[
            ("autocomplete", Attr("autocomplete")),
            ("value", ReadWrite),
            ("defaultValue", ReadWrite),
            ("disabled", ReadWrite),
            ("readOnly", ReadWrite),
            ("required", ReadWrite),
            ("maxLength", ReadWrite),
            ("minLength", ReadWrite),
            ("name", Attr("name")),
            ("placeholder", Attr("placeholder")),
            ("wrap", Attr("wrap")),
            ("dirName", Attr("dirname")),
            ("type", ReadOnly),
            ("labels", ReadOnly),
            ("cols", ReadWrite),
            ("rows", ReadWrite),
            ("textLength", ReadOnly),
            ("autofocus", Flag("autofocus")),
        ],
    },
    Interface {
        name: "HTMLSelectElement",
        parent: "HTMLElement",
        members: &[
            ("autocomplete", Attr("autocomplete")),
            ("size", Count("size", 0, 0, ANY)),
            ("namedItem", OwnCall(1)),
            ("value", ReadWrite),
            ("selectedIndex", ReadWrite),
            ("multiple", ReadWrite),
            ("options", ReadOnly),
            ("length", ReadWrite),
            ("add", Method(1)),
            ("item", Method(1)),
            ("remove", Method(0)),
            ("selectedOptions", ReadOnly),
            ("showPicker", Method(0)),
            ("type", ReadOnly),
            ("labels", ReadOnly),
            ("disabled", ReadWrite),
            ("required", ReadWrite),
            ("name", Attr("name")),
            ("autofocus", Flag("autofocus")),
        ],
    },
    Interface {
        name: "HTMLOptionElement",
        parent: "HTMLElement",
        members: &[
            ("value", ReadWrite),
            ("selected", ReadWrite),
            ("defaultSelected", ReadWrite),
            ("index", ReadOnly),
            ("text", ReadWrite),
            ("form", ReadOnly),
            ("label", Attr("label")),
            ("disabled", Flag("disabled")),
        ],
    },
    Interface {
        name: "HTMLOptGroupElement",
        parent: "HTMLElement",
        members: &[("label", Attr("label")), ("disabled", Flag("disabled"))],
    },
    Interface {
        name: "HTMLFieldSetElement",
        parent: "HTMLElement",
        members: &[
            ("name", Attr("name")),
            ("type", ReadOnly),
            ("disabled", Flag("disabled")),
            ("elements", ReadOnly),
        ],
    },
    Interface {
        name: "HTMLButtonElement",
        parent: "HTMLElement",
        members: &[
            ("formAction", OwnSet),
            ("formEnctype", FORM_ENCTYPE),
            ("formMethod", FORM_METHOD),
            ("formNoValidate", Flag("formnovalidate")),
            ("formTarget", Attr("formtarget")),
            ("popoverTargetElement", Reference("popovertarget")),
            ("commandForElement", Reference("commandfor")),
            ("command", ReadWrite),
            ("value", ReadWrite),
            ("disabled", ReadWrite),
            ("name", Attr("name")),
            ("type", ReadWrite),
            ("labels", ReadOnly),
            ("autofocus", Flag("autofocus")),
            ("popoverTargetAction", ReadWrite),
        ],
    },
    Interface {
        name: "HTMLFormElement",
        parent: "HTMLElement",
        members: &[
            ("action", OwnSet),
            (
                "autocomplete",
                Enumerated("autocomplete", &["on", "off"], "on", "on"),
            ),
            ("rel", Attr("rel")),
            ("relList", ReadWrite),
            ("elements", ReadOnly),
            ("length", ReadOnly),
            ("requestSubmit", Method(0)),
            ("submit", Method(0)),
            ("target", Attr("target")),
            ("acceptCharset", Attr("accept-charset")),
            ("reset", Method(0)),
            ("checkValidity", Method(0)),
            ("reportValidity", Method(0)),
            ("method", ReadWrite),
            ("enctype", ReadWrite),
            ("encoding", ReadWrite),
            ("name", Attr("name")),
            ("noValidate", Flag("novalidate")),
        ],
    },
    Interface {
        name: "HTMLCanvasElement",
        parent: "HTMLElement",
        members: &[
            ("width", ReadWrite),
            ("height", ReadWrite),
            ("getContext", Method(1)),
            #[cfg(feature = "media")]
            ("captureStream", Method(0)),
            ("toDataURL", Method(0)),
            ("toBlob", Method(1)),
            ("transferControlToOffscreen", Method(0)),
        ],
    },
    Interface {
        name: "HTMLDetailsElement",
        parent: "HTMLElement",
        members: &[("name", Attr("name")), ("open", Flag("open"))],
    },
    Interface {
        name: "HTMLDialogElement",
        parent: "HTMLElement",
        members: &[
            ("open", Flag("open")),
            ("returnValue", ReadWrite),
            ("closedBy", ReadWrite),
            ("show", Method(0)),
            ("showModal", Method(0)),
            ("close", Method(0)),
            ("requestClose", Method(0)),
        ],
    },
    Interface {
        name: "HTMLTemplateElement",
        parent: "HTMLElement",
        members: &[
            ("content", ReadOnly),
            ("shadowRootMode", ReadWrite),
            ("shadowRootDelegatesFocus", Flag("shadowrootdelegatesfocus")),
            ("shadowRootSerializable", Flag("shadowrootserializable")),
            ("shadowRootClonable", Flag("shadowrootclonable")),
        ],
    },
    Interface {
        name: "HTMLFrameElement",
        parent: "HTMLElement",
        members: &[
            ("name", Attr("name")),
            ("scrolling", Attr("scrolling")),
            ("src", Url("src")),
            ("frameBorder", Attr("frameborder")),
            ("longDesc", Url("longdesc")),
            ("noResize", Flag("noresize")),
            ("contentDocument", FrameContent("frame")),
            ("contentWindow", FrameContent("frame")),
            ("marginHeight", Attr("marginheight")),
            ("marginWidth", Attr("marginwidth")),
        ],
    },
    Interface {
        name: "HTMLIFrameElement",
        parent: "HTMLElement",
        members: &[
            (
                "loading",
                Enumerated("loading", &["eager", "lazy"], "eager", "eager"),
            ),
            ("referrerPolicy", REFERRER),
            ("allowFullscreen", Flag("allowfullscreen")),
            ("longDesc", Url("longdesc")),
            ("align", Attr("align")),
            ("frameBorder", Attr("frameborder")),
            ("scrolling", Attr("scrolling")),
            ("marginHeight", Attr("marginheight")),
            ("marginWidth", Attr("marginwidth")),
            ("src", Url("src")),
            ("name", Attr("name")),
            ("width", Attr("width")),
            ("height", Attr("height")),
            ("allow", Attr("allow")),
            ("sandbox", ReadWrite),
            ("srcdoc", Attr("srcdoc")),
            ("contentWindow", FrameContent("iframe")),
            ("contentDocument", FrameContent("iframe")),
        ],
    },
    Interface {
        name: "HTMLAnchorElement",
        parent: "HTMLElement",
        members: &[
            ("referrerPolicy", REFERRER),
            ("toString", OwnCall(0)),
            ("rev", Attr("rev")),
            ("charset", Attr("charset")),
            ("coords", Attr("coords")),
            ("shape", Attr("shape")),
            ("href", Url("href")),
            ("target", Attr("target")),
            ("rel", Attr("rel")),
            ("relList", ReadWrite),
            ("download", Attr("download")),
            ("name", Attr("name")),
            ("hreflang", Attr("hreflang")),
            ("type", Attr("type")),
            ("ping", Attr("ping")),
            ("text", ReadWrite),
            ("origin", ReadOnly),
            ("protocol", ReadWrite),
            ("username", ReadWrite),
            ("password", ReadWrite),
            ("host", ReadWrite),
            ("hostname", ReadWrite),
            ("port", ReadWrite),
            ("pathname", ReadWrite),
            ("search", ReadWrite),
            ("hash", ReadWrite),
        ],
    },
    Interface {
        name: "HTMLImageElement",
        parent: "HTMLElement",
        members: &[
            ("x", Own),
            ("y", Own),
            ("referrerPolicy", REFERRER),
            ("fetchPriority", PRIORITY),
            ("longDesc", Url("longdesc")),
            ("lowsrc", Url("lowsrc")),
            ("hspace", Count("hspace", 0, 0, ANY)),
            ("vspace", Count("vspace", 0, 0, ANY)),
            ("align", Attr("align")),
            ("border", Attr("border")),
            ("src", Url("src")),
            ("alt", Attr("alt")),
            ("width", ReadWrite),
            ("height", ReadWrite),
            ("name", Attr("name")),
            ("useMap", Attr("usemap")),
            ("isMap", Flag("ismap")),
            ("srcset", Attr("srcset")),
            ("sizes", Attr("sizes")),
            ("crossOrigin", ReadWrite),
            ("decoding", ReadWrite),
            ("loading", ReadWrite),
            ("naturalWidth", ReadOnly),
            ("naturalHeight", ReadOnly),
            ("complete", ReadOnly),
            ("currentSrc", ReadOnly),
            ("decode", Method(0)),
        ],
    },
    #[cfg(feature = "media")]
    Interface {
        name: "HTMLMediaElement",
        parent: "HTMLElement",
        members: &[
            ("src", Url("src")),
            ("currentSrc", ReadOnly),
            ("srcObject", ReadWrite),
            ("crossOrigin", ReadWrite),
            ("networkState", ReadOnly),
            ("preload", ReadWrite),
            ("load", Method(0)),
            ("canPlayType", Method(1)),
            ("buffered", ReadOnly),
            ("seekable", ReadOnly),
            ("played", ReadOnly),
            ("sinkId", ReadOnly),
            ("setSinkId", Method(1)),
            ("controlsList", OwnSet),
            ("disableRemotePlayback", Flag("disableremoteplayback")),
            ("readyState", ReadOnly),
            ("seeking", ReadOnly),
            ("currentTime", ReadWrite),
            ("fastSeek", Method(1)),
            ("duration", ReadOnly),
            ("paused", ReadOnly),
            ("defaultPlaybackRate", ReadWrite),
            ("playbackRate", ReadWrite),
            ("preservesPitch", ReadWrite),
            ("ended", ReadOnly),
            ("autoplay", Flag("autoplay")),
            ("loop", Flag("loop")),
            ("play", Method(0)),
            ("pause", Method(0)),
            ("controls", Flag("controls")),
            ("volume", ReadWrite),
            ("muted", ReadWrite),
            ("defaultMuted", Flag("muted")),
            ("error", ReadOnly),
            ("textTracks", ReadOnly),
            ("addTextTrack", Method(1)),
        ],
    },
    Interface {
        name: "HTMLTrackElement",
        parent: "HTMLElement",
        members: &[
            ("kind", Attr("kind")),
            ("src", Url("src")),
            ("srclang", Attr("srclang")),
            ("label", Attr("label")),
            ("default", Flag("default")),
            ("readyState", ReadOnly),
            ("track", ReadOnly),
        ],
    },
    #[cfg(feature = "media")]
    Interface {
        name: "HTMLVideoElement",
        parent: "HTMLMediaElement",
        members: &[
            ("width", Count("width", 0, 0, ANY)),
            ("height", Count("height", 0, 0, ANY)),
            ("videoWidth", ReadOnly),
            ("videoHeight", ReadOnly),
            ("poster", Url("poster")),
            ("disablePictureInPicture", Flag("disablepictureinpicture")),
            ("requestPictureInPicture", Method(0)),
            ("onenterpictureinpicture", Handler),
            ("onleavepictureinpicture", Handler),
            ("playsInline", Flag("playsinline")),
            ("requestVideoFrameCallback", Method(1)),
            ("cancelVideoFrameCallback", Method(1)),
            ("getVideoPlaybackQuality", Method(0)),
        ],
    },
    #[cfg(feature = "media")]
    Interface {
        name: "HTMLAudioElement",
        parent: "HTMLMediaElement",
        members: &[],
    },
    Interface {
        name: "HTMLLabelElement",
        parent: "HTMLElement",
        members: &[("control", Own), ("form", Own), ("htmlFor", Attr("for"))],
    },
    Interface {
        name: "HTMLScriptElement",
        parent: "HTMLElement",
        members: &[
            ("async", OwnSet),
            ("crossOrigin", ReadWrite),
            ("integrity", Attr("integrity")),
            ("referrerPolicy", REFERRER),
            ("fetchPriority", PRIORITY),
            ("htmlFor", Attr("for")),
            ("charset", Attr("charset")),
            ("event", Attr("event")),
            ("src", Url("src")),
            ("type", Attr("type")),
            ("text", ReadWrite),
            ("noModule", Flag("nomodule")),
            ("defer", Flag("defer")),
        ],
    },
    Interface {
        name: "HTMLLinkElement",
        parent: "HTMLElement",
        members: &[
            ("sizes", OwnSet),
            ("fetchPriority", PRIORITY),
            ("referrerPolicy", REFERRER),
            ("target", Attr("target")),
            ("charset", Attr("charset")),
            ("rev", Attr("rev")),
            ("href", Url("href")),
            ("rel", Attr("rel")),
            ("relList", ReadWrite),
            ("sheet", ReadOnly),
            ("media", Attr("media")),
            ("disabled", ReadWrite),
            ("as", ReadWrite),
            ("crossOrigin", ReadWrite),
            ("type", Attr("type")),
            ("hreflang", Attr("hreflang")),
            ("integrity", Attr("integrity")),
            ("imageSrcset", Attr("imagesrcset")),
            ("imageSizes", Attr("imagesizes")),
        ],
    },
    Interface {
        name: "HTMLStyleElement",
        parent: "HTMLElement",
        members: &[
            ("disabled", ReadWrite),
            ("sheet", ReadOnly),
            ("media", Attr("media")),
            ("type", Attr("type")),
        ],
    },
    Interface {
        name: "HTMLMetaElement",
        parent: "HTMLElement",
        members: &[
            ("media", Attr("media")),
            ("scheme", Attr("scheme")),
            ("name", Attr("name")),
            ("content", Attr("content")),
            ("httpEquiv", Attr("http-equiv")),
        ],
    },
    Interface {
        name: "HTMLDivElement",
        parent: "HTMLElement",
        members: &[("align", Attr("align"))],
    },
    Interface {
        name: "HTMLSpanElement",
        parent: "HTMLElement",
        members: &[],
    },
    Interface {
        name: "HTMLParagraphElement",
        parent: "HTMLElement",
        members: &[("align", Attr("align"))],
    },
    Interface {
        name: "HTMLHeadingElement",
        parent: "HTMLElement",
        members: &[("align", Attr("align"))],
    },
    Interface {
        name: "HTMLUListElement",
        parent: "HTMLElement",
        members: &[("compact", Flag("compact")), ("type", Attr("type"))],
    },
    Interface {
        name: "HTMLOListElement",
        parent: "HTMLElement",
        members: &[
            ("start", Integer("start", 1)),
            ("reversed", Flag("reversed")),
            ("compact", Flag("compact")),
            ("type", Attr("type")),
        ],
    },
    Interface {
        name: "HTMLLIElement",
        parent: "HTMLElement",
        members: &[("value", Integer("value", 0)), ("type", Attr("type"))],
    },
    Interface {
        name: "HTMLBodyElement",
        parent: "HTMLElement",
        members: &[
            ("text", Attr("text")),
            ("link", Attr("link")),
            ("vLink", Attr("vlink")),
            ("aLink", Attr("alink")),
            ("bgColor", Attr("bgcolor")),
            ("background", Attr("background")),
            ("onafterprint", Handler),
            ("onbeforeprint", Handler),
            ("onbeforeunload", Handler),
            ("onblur", Handler),
            ("onerror", Handler),
            ("onfocus", Handler),
            ("ongamepadconnected", Handler),
            ("ongamepaddisconnected", Handler),
            ("onhashchange", Handler),
            ("onlanguagechange", Handler),
            ("onload", Handler),
            ("onmessage", Handler),
            ("onmessageerror", Handler),
            ("onoffline", Handler),
            ("ononline", Handler),
            ("onpagehide", Handler),
            ("onpageshow", Handler),
            ("onpopstate", Handler),
            ("onrejectionhandled", Handler),
            ("onresize", Handler),
            ("onscroll", Handler),
            ("onstorage", Handler),
            ("onunhandledrejection", Handler),
            ("onunload", Handler),
        ],
    },
    Interface {
        name: "HTMLHeadElement",
        parent: "HTMLElement",
        members: &[],
    },
    Interface {
        name: "HTMLHtmlElement",
        parent: "HTMLElement",
        members: &[("version", Attr("version"))],
    },
    Interface {
        name: "HTMLTableElement",
        parent: "HTMLElement",
        members: &[
            ("caption", OwnSet),
            ("tHead", OwnSet),
            ("tFoot", OwnSet),
            ("rows", Own),
            ("tBodies", Own),
            ("createCaption", OwnCall(0)),
            ("deleteCaption", OwnCall(0)),
            ("createTHead", OwnCall(0)),
            ("deleteTHead", OwnCall(0)),
            ("createTFoot", OwnCall(0)),
            ("deleteTFoot", OwnCall(0)),
            ("createTBody", OwnCall(0)),
            ("insertRow", OwnCall(0)),
            ("deleteRow", OwnCall(1)),
            ("align", Attr("align")),
            ("bgColor", Attr("bgcolor")),
            ("border", Attr("border")),
            ("cellPadding", Attr("cellpadding")),
            ("cellSpacing", Attr("cellspacing")),
            ("frame", Attr("frame")),
            ("rules", Attr("rules")),
            ("summary", Attr("summary")),
            ("width", Attr("width")),
        ],
    },
    Interface {
        name: "HTMLSlotElement",
        parent: "HTMLElement",
        members: &[
            ("name", Attr("name")),
            ("assignedNodes", Method(0)),
            ("assignedElements", Method(0)),
        ],
    },
    Interface {
        name: "HTMLPreElement",
        parent: "HTMLElement",
        members: &[("width", Integer("width", 0))],
    },
    Interface {
        name: "HTMLTableRowElement",
        parent: "HTMLElement",
        members: &[
            ("rowIndex", Own),
            ("sectionRowIndex", Own),
            ("cells", Own),
            ("insertCell", OwnCall(0)),
            ("deleteCell", OwnCall(1)),
            ("ch", Attr("char")),
            ("chOff", Attr("charoff")),
            ("vAlign", Attr("valign")),
            ("align", Attr("align")),
            ("bgColor", Attr("bgcolor")),
        ],
    },
    Interface {
        name: "HTMLTableCellElement",
        parent: "HTMLElement",
        members: &[
            ("cellIndex", Own),
            ("colSpan", Count("colspan", 1, 1, 1000)),
            ("rowSpan", Count("rowspan", 1, 0, 65534)),
            (
                "scope",
                Enumerated("scope", &["row", "col", "rowgroup", "colgroup"], "", ""),
            ),
            ("noWrap", Flag("nowrap")),
            ("ch", Attr("char")),
            ("chOff", Attr("charoff")),
            ("vAlign", Attr("valign")),
            ("headers", Attr("headers")),
            ("abbr", Attr("abbr")),
            ("align", Attr("align")),
            ("axis", Attr("axis")),
            ("bgColor", Attr("bgcolor")),
            ("height", Attr("height")),
            ("width", Attr("width")),
        ],
    },
    Interface {
        name: "HTMLPictureElement",
        parent: "HTMLElement",
        members: &[],
    },
    Interface {
        name: "HTMLSourceElement",
        parent: "HTMLElement",
        members: &[
            ("width", Count("width", 0, 0, ANY)),
            ("height", Count("height", 0, 0, ANY)),
            ("src", Url("src")),
            ("type", Attr("type")),
            ("srcset", Attr("srcset")),
            ("sizes", Attr("sizes")),
            ("media", Attr("media")),
        ],
    },
    Interface {
        name: "HTMLAreaElement",
        parent: "HTMLElement",
        members: &[
            ("toString", OwnCall(0)),
            ("relList", ReadWrite),
            ("noHref", Flag("nohref")),
            ("referrerPolicy", REFERRER),
            ("origin", ReadOnly),
            ("protocol", ReadWrite),
            ("username", ReadWrite),
            ("password", ReadWrite),
            ("host", ReadWrite),
            ("hostname", ReadWrite),
            ("port", ReadWrite),
            ("pathname", ReadWrite),
            ("search", ReadWrite),
            ("hash", ReadWrite),
            ("alt", Attr("alt")),
            ("coords", Attr("coords")),
            ("shape", Attr("shape")),
            ("target", Attr("target")),
            ("download", Attr("download")),
            ("ping", Attr("ping")),
            ("rel", Attr("rel")),
            ("href", Url("href")),
        ],
    },
    Interface {
        name: "HTMLBRElement",
        parent: "HTMLElement",
        members: &[("clear", Attr("clear"))],
    },
    Interface {
        name: "HTMLBaseElement",
        parent: "HTMLElement",
        members: &[("href", Url("href")), ("target", Attr("target"))],
    },
    Interface {
        name: "HTMLDListElement",
        parent: "HTMLElement",
        members: &[("compact", Flag("compact"))],
    },
    Interface {
        name: "HTMLDataElement",
        parent: "HTMLElement",
        members: &[("value", Attr("value"))],
    },
    Interface {
        name: "HTMLDataListElement",
        parent: "HTMLElement",
        members: &[("options", Own)],
    },
    Interface {
        name: "HTMLEmbedElement",
        parent: "HTMLElement",
        members: &[
            ("src", Url("src")),
            ("type", Attr("type")),
            ("width", Attr("width")),
            ("height", Attr("height")),
            ("align", Attr("align")),
            ("name", Attr("name")),
        ],
    },
    Interface {
        name: "HTMLHRElement",
        parent: "HTMLElement",
        members: &[
            ("align", Attr("align")),
            ("color", Attr("color")),
            ("noShade", Flag("noshade")),
            ("size", Attr("size")),
            ("width", Attr("width")),
        ],
    },
    Interface {
        name: "HTMLLegendElement",
        parent: "HTMLElement",
        members: &[("form", Own), ("align", Attr("align"))],
    },
    Interface {
        name: "HTMLMapElement",
        parent: "HTMLElement",
        members: &[("areas", Own), ("name", Attr("name"))],
    },
    Interface {
        name: "HTMLMenuElement",
        parent: "HTMLElement",
        members: &[("compact", Flag("compact"))],
    },
    Interface {
        name: "HTMLMeterElement",
        parent: "HTMLElement",
        members: &[
            ("value", OwnSet),
            ("min", OwnSet),
            ("max", OwnSet),
            ("low", OwnSet),
            ("high", OwnSet),
            ("optimum", OwnSet),
            ("labels", ReadOnly),
        ],
    },
    Interface {
        name: "HTMLModElement",
        parent: "HTMLElement",
        members: &[("cite", Url("cite")), ("dateTime", Attr("datetime"))],
    },
    Interface {
        name: "HTMLObjectElement",
        parent: "HTMLElement",
        members: &[
            ("declare", Flag("declare")),
            ("hspace", Count("hspace", 0, 0, ANY)),
            ("vspace", Count("vspace", 0, 0, ANY)),
            ("codeBase", Url("codebase")),
            ("align", Attr("align")),
            ("archive", Attr("archive")),
            ("border", Attr("border")),
            ("code", Attr("code")),
            ("codeType", Attr("codetype")),
            ("standby", Attr("standby")),
            ("data", Url("data")),
            ("type", Attr("type")),
            ("name", Attr("name")),
            ("width", Attr("width")),
            ("height", Attr("height")),
            ("useMap", Attr("usemap")),
        ],
    },
    Interface {
        name: "HTMLOutputElement",
        parent: "HTMLElement",
        members: &[
            ("value", OwnSet),
            ("defaultValue", OwnSet),
            ("htmlFor", OwnSet),
            ("labels", ReadOnly),
            ("name", Attr("name")),
            ("type", ReadOnly),
        ],
    },
    Interface {
        name: "HTMLProgressElement",
        parent: "HTMLElement",
        members: &[
            ("value", OwnSet),
            ("max", OwnSet),
            ("position", Own),
            ("labels", ReadOnly),
        ],
    },
    Interface {
        name: "HTMLQuoteElement",
        parent: "HTMLElement",
        members: &[("cite", Url("cite"))],
    },
    Interface {
        name: "HTMLTableCaptionElement",
        parent: "HTMLElement",
        members: &[("align", Attr("align"))],
    },
    Interface {
        name: "HTMLTableColElement",
        parent: "HTMLElement",
        members: &[
            ("span", Count("span", 1, 1, 1000)),
            ("ch", Attr("char")),
            ("chOff", Attr("charoff")),
            ("vAlign", Attr("valign")),
            ("align", Attr("align")),
            ("width", Attr("width")),
        ],
    },
    Interface {
        name: "HTMLTableSectionElement",
        parent: "HTMLElement",
        members: &[
            ("rows", Own),
            ("insertRow", OwnCall(0)),
            ("deleteRow", OwnCall(1)),
            ("ch", Attr("char")),
            ("chOff", Attr("charoff")),
            ("vAlign", Attr("valign")),
            ("align", Attr("align")),
        ],
    },
    Interface {
        name: "HTMLTimeElement",
        parent: "HTMLElement",
        members: &[("dateTime", Attr("datetime"))],
    },
    Interface {
        name: "HTMLTitleElement",
        parent: "HTMLElement",
        members: &[("text", OwnSet)],
    },
    Interface {
        name: "SVGSetElement",
        parent: "SVGAnimationElement",
        members: &[],
    },
    Interface {
        name: "SVGAnimateMotionElement",
        parent: "SVGAnimationElement",
        members: &[],
    },
    Interface {
        name: "SVGAnimateTransformElement",
        parent: "SVGAnimationElement",
        members: &[],
    },
    Interface {
        name: "SVGDescElement",
        parent: "SVGElement",
        members: &[],
    },
    Interface {
        name: "SVGMetadataElement",
        parent: "SVGElement",
        members: &[],
    },
    Interface {
        name: "SVGMPathElement",
        parent: "SVGElement",
        members: &[("href", SVG_HREF)],
    },
    Interface {
        name: "SVGScriptElement",
        parent: "SVGElement",
        members: &[
            ("type", Attr("type")),
            ("href", SVG_HREF),
            ("async", Flag("async")),
        ],
    },
    Interface {
        name: "SVGViewElement",
        parent: "SVGElement",
        members: &[
            ("viewBox", Animated("viewBox", Rect, "0 0 0 0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
        ],
    },
    Interface {
        name: "SVGMarkerElement",
        parent: "SVGElement",
        members: &[
            ("refX", Animated("refX", Length, "0")),
            ("refY", Animated("refY", Length, "0")),
            (
                "markerUnits",
                Animated(
                    "markerUnits",
                    Enumeration(&["userSpaceOnUse", "strokeWidth"]),
                    "strokeWidth",
                ),
            ),
            ("markerWidth", Animated("markerWidth", Length, "3")),
            ("markerHeight", Animated("markerHeight", Length, "3")),
            ("orientType", Animated("orient", Orient, "0")),
            ("orientAngle", Animated("orient", Angle, "0")),
            ("viewBox", Animated("viewBox", Rect, "0 0 0 0")),
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
            ("setOrientToAngle", SvgCall(1)),
            ("setOrientToAuto", SvgCall(0)),
        ],
    },
    Interface {
        name: "SVGComponentTransferFunctionElement",
        parent: "SVGElement",
        members: &[
            (
                "type",
                Animated(
                    "type",
                    Enumeration(&["identity", "table", "discrete", "linear", "gamma"]),
                    "identity",
                ),
            ),
            ("tableValues", Animated("tableValues", Numbers, "")),
            ("slope", Animated("slope", Number, "1")),
            ("intercept", Animated("intercept", Number, "0")),
            ("amplitude", Animated("amplitude", Number, "1")),
            ("exponent", Animated("exponent", Number, "1")),
            ("offset", Animated("offset", Number, "0")),
        ],
    },
    Interface {
        name: "SVGFEFuncRElement",
        parent: "SVGComponentTransferFunctionElement",
        members: &[],
    },
    Interface {
        name: "SVGFEFuncGElement",
        parent: "SVGComponentTransferFunctionElement",
        members: &[],
    },
    Interface {
        name: "SVGFEFuncBElement",
        parent: "SVGComponentTransferFunctionElement",
        members: &[],
    },
    Interface {
        name: "SVGFEFuncAElement",
        parent: "SVGComponentTransferFunctionElement",
        members: &[],
    },
    Interface {
        name: "SVGFEBlendElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("in2", Animated("in2", Text, "")),
            (
                "mode",
                Animated(
                    "mode",
                    Enumeration(&[
                        "normal",
                        "multiply",
                        "screen",
                        "darken",
                        "lighten",
                        "overlay",
                        "color-dodge",
                        "color-burn",
                        "hard-light",
                        "soft-light",
                        "difference",
                        "exclusion",
                        "hue",
                        "saturation",
                        "color",
                        "luminosity",
                    ]),
                    "normal",
                ),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEColorMatrixElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            (
                "type",
                Animated(
                    "type",
                    Enumeration(&["matrix", "saturate", "hueRotate", "luminanceToAlpha"]),
                    "matrix",
                ),
            ),
            ("values", Animated("values", Numbers, "")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEComponentTransferElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFECompositeElement",
        parent: "SVGElement",
        members: &[
            ("in2", Animated("in2", Text, "")),
            ("in1", Animated("in", Text, "")),
            (
                "operator",
                Animated(
                    "operator",
                    Enumeration(&["over", "in", "out", "atop", "xor", "arithmetic"]),
                    "over",
                ),
            ),
            ("k1", Animated("k1", Number, "0")),
            ("k2", Animated("k2", Number, "0")),
            ("k3", Animated("k3", Number, "0")),
            ("k4", Animated("k4", Number, "0")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEConvolveMatrixElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("orderX", Animated("order", WholePart(false), "3")),
            ("orderY", Animated("order", WholePart(true), "3")),
            ("kernelMatrix", Animated("kernelMatrix", Numbers, "")),
            ("divisor", Animated("divisor", Number, "1")),
            ("bias", Animated("bias", Number, "0")),
            ("targetX", Animated("targetX", Whole, "0")),
            ("targetY", Animated("targetY", Whole, "0")),
            (
                "edgeMode",
                Animated(
                    "edgeMode",
                    Enumeration(&["duplicate", "wrap", "none"]),
                    "duplicate",
                ),
            ),
            (
                "kernelUnitLengthX",
                Animated("kernelUnitLength", NumberPart(false), "0"),
            ),
            (
                "kernelUnitLengthY",
                Animated("kernelUnitLength", NumberPart(true), "0"),
            ),
            ("preserveAlpha", Animated("preserveAlpha", Boolean, "false")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEDiffuseLightingElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("surfaceScale", Animated("surfaceScale", Number, "1")),
            ("diffuseConstant", Animated("diffuseConstant", Number, "1")),
            (
                "kernelUnitLengthX",
                Animated("kernelUnitLength", NumberPart(false), "0"),
            ),
            (
                "kernelUnitLengthY",
                Animated("kernelUnitLength", NumberPart(true), "0"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEDisplacementMapElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("in2", Animated("in2", Text, "")),
            ("scale", Animated("scale", Number, "0")),
            (
                "xChannelSelector",
                Animated("xChannelSelector", Enumeration(&["R", "G", "B", "A"]), "A"),
            ),
            (
                "yChannelSelector",
                Animated("yChannelSelector", Enumeration(&["R", "G", "B", "A"]), "A"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEDistantLightElement",
        parent: "SVGElement",
        members: &[
            ("azimuth", Animated("azimuth", Number, "0")),
            ("elevation", Animated("elevation", Number, "0")),
        ],
    },
    Interface {
        name: "SVGFEDropShadowElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("dx", Animated("dx", Number, "2")),
            ("dy", Animated("dy", Number, "2")),
            (
                "stdDeviationX",
                Animated("stdDeviation", NumberPart(false), "2"),
            ),
            (
                "stdDeviationY",
                Animated("stdDeviation", NumberPart(true), "2"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
            ("setStdDeviation", SvgCall(2)),
        ],
    },
    Interface {
        name: "SVGFEFloodElement",
        parent: "SVGElement",
        members: &[
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEGaussianBlurElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            (
                "stdDeviationX",
                Animated("stdDeviation", NumberPart(false), "0"),
            ),
            (
                "stdDeviationY",
                Animated("stdDeviation", NumberPart(true), "0"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
            ("setStdDeviation", SvgCall(2)),
        ],
    },
    Interface {
        name: "SVGFEImageElement",
        parent: "SVGElement",
        members: &[
            (
                "preserveAspectRatio",
                Animated("preserveAspectRatio", AspectRatio, "xMidYMid meet"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
            ("href", SVG_HREF),
        ],
    },
    Interface {
        name: "SVGFEMergeElement",
        parent: "SVGElement",
        members: &[
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEMergeNodeElement",
        parent: "SVGElement",
        members: &[("in1", Animated("in", Text, ""))],
    },
    Interface {
        name: "SVGFEMorphologyElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            (
                "operator",
                Animated("operator", Enumeration(&["erode", "dilate"]), "erode"),
            ),
            ("radiusX", Animated("radius", NumberPart(false), "0")),
            ("radiusY", Animated("radius", NumberPart(true), "0")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEOffsetElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("dx", Animated("dx", Number, "0")),
            ("dy", Animated("dy", Number, "0")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFEPointLightElement",
        parent: "SVGElement",
        members: &[
            ("x", Animated("x", Number, "0")),
            ("y", Animated("y", Number, "0")),
            ("z", Animated("z", Number, "0")),
        ],
    },
    Interface {
        name: "SVGFESpecularLightingElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("surfaceScale", Animated("surfaceScale", Number, "1")),
            (
                "specularConstant",
                Animated("specularConstant", Number, "1"),
            ),
            (
                "specularExponent",
                Animated("specularExponent", Number, "1"),
            ),
            (
                "kernelUnitLengthX",
                Animated("kernelUnitLength", NumberPart(false), "0"),
            ),
            (
                "kernelUnitLengthY",
                Animated("kernelUnitLength", NumberPart(true), "0"),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFESpotLightElement",
        parent: "SVGElement",
        members: &[
            ("x", Animated("x", Number, "0")),
            ("y", Animated("y", Number, "0")),
            ("z", Animated("z", Number, "0")),
            ("pointsAtX", Animated("pointsAtX", Number, "0")),
            ("pointsAtY", Animated("pointsAtY", Number, "0")),
            ("pointsAtZ", Animated("pointsAtZ", Number, "0")),
            (
                "specularExponent",
                Animated("specularExponent", Number, "1"),
            ),
            (
                "limitingConeAngle",
                Animated("limitingConeAngle", Number, "0"),
            ),
        ],
    },
    Interface {
        name: "SVGFETileElement",
        parent: "SVGElement",
        members: &[
            ("in1", Animated("in", Text, "")),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "SVGFETurbulenceElement",
        parent: "SVGElement",
        members: &[
            (
                "baseFrequencyX",
                Animated("baseFrequency", NumberPart(false), "0"),
            ),
            (
                "baseFrequencyY",
                Animated("baseFrequency", NumberPart(true), "0"),
            ),
            ("numOctaves", Animated("numOctaves", Whole, "1")),
            ("seed", Animated("seed", Number, "0")),
            (
                "stitchTiles",
                Animated(
                    "stitchTiles",
                    Enumeration(&["stitch", "noStitch"]),
                    "noStitch",
                ),
            ),
            (
                "type",
                Animated(
                    "type",
                    Enumeration(&["fractalNoise", "turbulence"]),
                    "turbulence",
                ),
            ),
            ("x", Animated("x", Length, "0%")),
            ("y", Animated("y", Length, "0%")),
            ("width", Animated("width", Length, "100%")),
            ("height", Animated("height", Length, "100%")),
            ("result", Animated("result", Text, "")),
        ],
    },
    Interface {
        name: "MathMLElement",
        parent: "Element",
        members: &[
            ("style", ReadWrite),
            ("dataset", ReadOnly),
            ("nonce", ReadWrite),
            ("autofocus", Flag("autofocus")),
            ("tabIndex", ReadWrite),
            ("focus", Method(0)),
            ("blur", Method(0)),
        ],
    },
    Interface {
        name: "HTMLDirectoryElement",
        parent: "HTMLElement",
        members: &[("compact", Flag("compact"))],
    },
    Interface {
        name: "HTMLFontElement",
        parent: "HTMLElement",
        members: &[
            ("color", Attr("color")),
            ("face", Attr("face")),
            ("size", Attr("size")),
        ],
    },
    Interface {
        name: "HTMLFrameSetElement",
        parent: "HTMLElement",
        members: &[("cols", Attr("cols")), ("rows", Attr("rows"))],
    },
    Interface {
        name: "HTMLMarqueeElement",
        parent: "HTMLElement",
        members: &[
            ("behavior", Attr("behavior")),
            ("bgColor", Attr("bgcolor")),
            ("direction", Attr("direction")),
            ("height", Attr("height")),
            ("hspace", Count("hspace", 0, 0, ANY)),
            ("loop", Integer("loop", -1)),
            ("scrollAmount", Count("scrollamount", 6, 0, ANY)),
            ("scrollDelay", Count("scrolldelay", 85, 0, ANY)),
            ("trueSpeed", Flag("truespeed")),
            ("vspace", Count("vspace", 0, 0, ANY)),
            ("width", Attr("width")),
        ],
    },
    Interface {
        name: "HTMLParamElement",
        parent: "HTMLElement",
        members: &[
            ("name", Attr("name")),
            ("value", Attr("value")),
            ("type", Attr("type")),
            ("valueType", Attr("valuetype")),
        ],
    },
    Interface {
        name: "HTMLUnknownElement",
        parent: "HTMLElement",
        members: &[],
    },
];

// the interfaces that add form validation and text selection, besides their own members
const VALIDATING: &[&str] = &[
    "HTMLInputElement",
    "HTMLTextAreaElement",
    "HTMLSelectElement",
    "HTMLButtonElement",
    "HTMLFieldSetElement",
    "HTMLObjectElement",
    "HTMLOutputElement",
];
const SELECTABLE: &[&str] = &["HTMLInputElement", "HTMLTextAreaElement"];

// members under the names webkit gave them before there was a standard
const PREFIXED: &[(&str, &str, &str)] = &[
    ("Element", "webkitRequestFullscreen", "requestFullscreen"),
    ("Element", "webkitRequestFullScreen", "requestFullscreen"),
    ("Document", "webkitCancelFullScreen", "exitFullscreen"),
    (
        "Document",
        "webkitCurrentFullScreenElement",
        "fullscreenElement",
    ),
    ("Document", "webkitExitFullscreen", "exitFullscreen"),
    ("Document", "webkitFullscreenElement", "fullscreenElement"),
    ("Document", "webkitFullscreenEnabled", "fullscreenEnabled"),
    ("Document", "webkitHidden", "hidden"),
    ("Document", "webkitIsFullScreen", "fullscreen"),
    ("Document", "webkitVisibilityState", "visibilityState"),
];

// constants shared by Node and its prototype
const NODE_CONSTANTS: &[(&str, f64)] = &[
    ("ELEMENT_NODE", 1.0),
    ("ATTRIBUTE_NODE", 2.0),
    ("TEXT_NODE", 3.0),
    ("CDATA_SECTION_NODE", 4.0),
    ("ENTITY_REFERENCE_NODE", 5.0),
    ("ENTITY_NODE", 6.0),
    ("PROCESSING_INSTRUCTION_NODE", 7.0),
    ("COMMENT_NODE", 8.0),
    ("DOCUMENT_NODE", 9.0),
    ("DOCUMENT_TYPE_NODE", 10.0),
    ("DOCUMENT_FRAGMENT_NODE", 11.0),
    ("NOTATION_NODE", 12.0),
    ("DOCUMENT_POSITION_DISCONNECTED", 1.0),
    ("DOCUMENT_POSITION_PRECEDING", 2.0),
    ("DOCUMENT_POSITION_FOLLOWING", 4.0),
    ("DOCUMENT_POSITION_CONTAINS", 8.0),
    ("DOCUMENT_POSITION_CONTAINED_BY", 16.0),
    ("DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC", 32.0),
];

// presentational attributes that take null for the empty string
const NULL_AS_EMPTY: &[&str] = &[
    "color",
    "aLink",
    "bgColor",
    "cellPadding",
    "cellSpacing",
    "link",
    "marginHeight",
    "marginWidth",
    "text",
    "vLink",
];
const TRACK_CONSTANTS: &[(&str, f64)] = &[
    ("NONE", 0.0),
    ("LOADING", 1.0),
    ("LOADED", 2.0),
    ("ERROR", 3.0),
];
const MEDIA_CONSTANTS: &[(&str, f64)] = &[
    ("NETWORK_EMPTY", 0.0),
    ("NETWORK_IDLE", 1.0),
    ("NETWORK_LOADING", 2.0),
    ("NETWORK_NO_SOURCE", 3.0),
    ("HAVE_NOTHING", 0.0),
    ("HAVE_METADATA", 1.0),
    ("HAVE_CURRENT_DATA", 2.0),
    ("HAVE_FUTURE_DATA", 3.0),
    ("HAVE_ENOUGH_DATA", 4.0),
];

pub(super) struct DomInterfaces {
    prototypes: HashMap<&'static str, ObjectHandle>,
}

impl DomInterfaces {
    pub(super) fn prototype(&self, name: &str) -> ObjectHandle {
        self.prototypes
            .get(name)
            .cloned()
            .expect("every interface named by the DOM has a prototype")
    }
}

fn define_member(build: &Builder, prototype: &ObjectHandle, entry: &'static (&'static str, Kind)) {
    let (name, kind) = *entry;
    let member = |access| DomMember { entry, access };
    let (getter, setter) = match kind {
        Method(length) | OwnCall(length) | SvgCall(length) => {
            let function = build.function(Native::Dom(member(Access::Call)), name, length);
            prototype.borrow_mut().define_key(
                name,
                Property {
                    enumerable: true,
                    ..Property::data(Value::Object(function))
                },
            );
            return;
        }
        ReadOnly | FrameContent(_) | Own | Live(..) | Animated(..) | SvgOwn => (true, false),
        _ => (true, true),
    };
    let get = getter.then(|| {
        Value::Object(build.function(Native::Dom(member(Access::Get)), &format!("get {name}"), 0))
    });
    let set = setter.then(|| {
        Value::Object(build.function(Native::Dom(member(Access::Set)), &format!("set {name}"), 1))
    });
    prototype.borrow_mut().define_key(
        name,
        Property {
            slot: Slot::accessor(get, set),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> DomInterfaces {
    let mut prototypes: HashMap<&'static str, ObjectHandle> = HashMap::default();
    let mut constructors: HashMap<&'static str, ObjectHandle> = HashMap::default();
    for interface in INTERFACES {
        let parent = if interface.parent.is_empty() {
            object_prototype.clone()
        } else {
            prototypes[interface.parent].clone()
        };
        let prototype = new_object(JsObject::with_prototype(
            Some(parent),
            ObjectClass::Ordinary,
        ));
        for entry in interface.members {
            define_member(build, &prototype, entry);
        }
        if VALIDATING.contains(&interface.name) {
            for entry in FORM_VALIDATION {
                define_member(build, &prototype, entry);
            }
        }
        if SELECTABLE.contains(&interface.name) {
            for entry in TEXT_SELECTION {
                define_member(build, &prototype, entry);
            }
        }
        if HANDLING.contains(&interface.name) {
            for entry in EVENT_HANDLERS {
                define_member(build, &prototype, entry);
            }
        }
        if interface.name == "Element" {
            for entry in ARIA {
                define_member(build, &prototype, entry);
            }
        }
        for (_, old, name) in PREFIXED.iter().filter(|(on, ..)| *on == interface.name) {
            let member = prototype.borrow().property(name).map(|it| it.to_property());
            if let Some(member) = member {
                prototype.borrow_mut().define((*old).to_string(), member);
            }
        }
        let unscopable = match interface.name {
            "Document" | "DocumentFragment" => &["append", "prepend", "replaceChildren"][..],
            "CharacterData" | "DocumentType" => &["after", "before", "remove", "replaceWith"],
            "Element" => &[
                "after",
                "append",
                "before",
                "prepend",
                "remove",
                "replaceChildren",
                "replaceWith",
                "slot",
            ],
            _ => &[],
        };
        if !unscopable.is_empty() {
            let mut names = JsObject::with_prototype(None, ObjectClass::Ordinary);
            for name in unscopable {
                names.insert((*name).to_string(), Value::Bool(true));
            }
            prototype.borrow_mut().define(
                symbol_key!(unscopables).to_string(),
                Property {
                    writable: false,
                    ..Property::hidden(Value::Object(new_object(names)))
                },
            );
        }
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(interface.name.into()))
            },
        );
        let constructor = build.constructor(
            Native::DomConstructor(interface.name),
            interface.name,
            0,
            &prototype,
        );
        // an interface object inherits its parent's statics, as HTMLVideoElement.HAVE_NOTHING does
        if let Some(parent) = constructors.get(interface.parent) {
            constructor.borrow_mut().set_prototype(Some(parent.clone()));
        }
        constructors.insert(interface.name, constructor.clone());
        let constants = match interface.name {
            "Node" => NODE_CONSTANTS,
            "HTMLMediaElement" => MEDIA_CONSTANTS,
            "HTMLTrackElement" => TRACK_CONSTANTS,
            "SVGGradientElement" => &[
                ("SVG_SPREADMETHOD_UNKNOWN", 0.0),
                ("SVG_SPREADMETHOD_PAD", 1.0),
                ("SVG_SPREADMETHOD_REFLECT", 2.0),
                ("SVG_SPREADMETHOD_REPEAT", 3.0),
            ],
            "SVGMarkerElement" => &[
                ("SVG_MARKERUNITS_UNKNOWN", 0.0),
                ("SVG_MARKERUNITS_USERSPACEONUSE", 1.0),
                ("SVG_MARKERUNITS_STROKEWIDTH", 2.0),
                ("SVG_MARKER_ORIENT_UNKNOWN", 0.0),
                ("SVG_MARKER_ORIENT_AUTO", 1.0),
                ("SVG_MARKER_ORIENT_ANGLE", 2.0),
            ],
            "SVGFETurbulenceElement" => &[
                ("SVG_TURBULENCE_TYPE_UNKNOWN", 0.0),
                ("SVG_TURBULENCE_TYPE_FRACTALNOISE", 1.0),
                ("SVG_TURBULENCE_TYPE_TURBULENCE", 2.0),
                ("SVG_STITCHTYPE_UNKNOWN", 0.0),
                ("SVG_STITCHTYPE_STITCH", 1.0),
                ("SVG_STITCHTYPE_NOSTITCH", 2.0),
            ],
            "SVGFEMorphologyElement" => &[
                ("SVG_MORPHOLOGY_OPERATOR_UNKNOWN", 0.0),
                ("SVG_MORPHOLOGY_OPERATOR_ERODE", 1.0),
                ("SVG_MORPHOLOGY_OPERATOR_DILATE", 2.0),
            ],
            "SVGFEDisplacementMapElement" => &[
                ("SVG_CHANNEL_UNKNOWN", 0.0),
                ("SVG_CHANNEL_R", 1.0),
                ("SVG_CHANNEL_G", 2.0),
                ("SVG_CHANNEL_B", 3.0),
                ("SVG_CHANNEL_A", 4.0),
            ],
            "SVGFEConvolveMatrixElement" => &[
                ("SVG_EDGEMODE_UNKNOWN", 0.0),
                ("SVG_EDGEMODE_DUPLICATE", 1.0),
                ("SVG_EDGEMODE_WRAP", 2.0),
                ("SVG_EDGEMODE_NONE", 3.0),
            ],
            "SVGFECompositeElement" => &[
                ("SVG_FECOMPOSITE_OPERATOR_UNKNOWN", 0.0),
                ("SVG_FECOMPOSITE_OPERATOR_OVER", 1.0),
                ("SVG_FECOMPOSITE_OPERATOR_IN", 2.0),
                ("SVG_FECOMPOSITE_OPERATOR_OUT", 3.0),
                ("SVG_FECOMPOSITE_OPERATOR_ATOP", 4.0),
                ("SVG_FECOMPOSITE_OPERATOR_XOR", 5.0),
                ("SVG_FECOMPOSITE_OPERATOR_ARITHMETIC", 6.0),
            ],
            "SVGFEColorMatrixElement" => &[
                ("SVG_FECOLORMATRIX_TYPE_UNKNOWN", 0.0),
                ("SVG_FECOLORMATRIX_TYPE_MATRIX", 1.0),
                ("SVG_FECOLORMATRIX_TYPE_SATURATE", 2.0),
                ("SVG_FECOLORMATRIX_TYPE_HUEROTATE", 3.0),
                ("SVG_FECOLORMATRIX_TYPE_LUMINANCETOALPHA", 4.0),
            ],
            "SVGFEBlendElement" => &[
                ("SVG_FEBLEND_MODE_UNKNOWN", 0.0),
                ("SVG_FEBLEND_MODE_NORMAL", 1.0),
                ("SVG_FEBLEND_MODE_MULTIPLY", 2.0),
                ("SVG_FEBLEND_MODE_SCREEN", 3.0),
                ("SVG_FEBLEND_MODE_DARKEN", 4.0),
                ("SVG_FEBLEND_MODE_LIGHTEN", 5.0),
                ("SVG_FEBLEND_MODE_OVERLAY", 6.0),
                ("SVG_FEBLEND_MODE_COLOR_DODGE", 7.0),
                ("SVG_FEBLEND_MODE_COLOR_BURN", 8.0),
                ("SVG_FEBLEND_MODE_HARD_LIGHT", 9.0),
                ("SVG_FEBLEND_MODE_SOFT_LIGHT", 10.0),
                ("SVG_FEBLEND_MODE_DIFFERENCE", 11.0),
                ("SVG_FEBLEND_MODE_EXCLUSION", 12.0),
                ("SVG_FEBLEND_MODE_HUE", 13.0),
                ("SVG_FEBLEND_MODE_SATURATION", 14.0),
                ("SVG_FEBLEND_MODE_COLOR", 15.0),
                ("SVG_FEBLEND_MODE_LUMINOSITY", 16.0),
            ],
            "SVGComponentTransferFunctionElement" => &[
                ("SVG_FECOMPONENTTRANSFER_TYPE_UNKNOWN", 0.0),
                ("SVG_FECOMPONENTTRANSFER_TYPE_IDENTITY", 1.0),
                ("SVG_FECOMPONENTTRANSFER_TYPE_TABLE", 2.0),
                ("SVG_FECOMPONENTTRANSFER_TYPE_DISCRETE", 3.0),
                ("SVG_FECOMPONENTTRANSFER_TYPE_LINEAR", 4.0),
                ("SVG_FECOMPONENTTRANSFER_TYPE_GAMMA", 5.0),
            ],
            "SVGTextContentElement" => &[
                ("LENGTHADJUST_UNKNOWN", 0.0),
                ("LENGTHADJUST_SPACING", 1.0),
                ("LENGTHADJUST_SPACINGANDGLYPHS", 2.0),
            ],
            "SVGTextPathElement" => &[
                ("TEXTPATH_METHODTYPE_UNKNOWN", 0.0),
                ("TEXTPATH_METHODTYPE_ALIGN", 1.0),
                ("TEXTPATH_METHODTYPE_STRETCH", 2.0),
                ("TEXTPATH_SPACINGTYPE_UNKNOWN", 0.0),
                ("TEXTPATH_SPACINGTYPE_AUTO", 1.0),
                ("TEXTPATH_SPACINGTYPE_EXACT", 2.0),
                ("TEXTPATH_SIDETYPE_UNKNOWN", 0.0),
                ("TEXTPATH_SIDETYPE_LEFT", 1.0),
                ("TEXTPATH_SIDETYPE_RIGHT", 2.0),
            ],
            _ => &[],
        };
        for &(name, value) in constants {
            for target in [&constructor, &prototype] {
                target.borrow_mut().define(
                    name.to_string(),
                    Property {
                        slot: Slot::Data(Value::Number(value)),
                        enumerable: true,
                        writable: false,
                        configurable: false,
                    },
                );
            }
        }
        if interface.name == "Document" {
            let parse = Native::Markup(super::markup::MarkupMember::ParseUnsafe);
            build.method(&constructor, "parseHTMLUnsafe", parse, 1);
        }
        if interface.name == "HTMLScriptElement" {
            build.method(&constructor, "supports", Native::ScriptSupports, 1);
        }
        if interface.name == "AbortSignal" {
            for (name, builtin) in [
                ("abort", Builtin::AbortSignalAbort),
                ("timeout", Builtin::AbortSignalTimeout),
                ("any", Builtin::AbortSignalAny),
            ] {
                constructor
                    .borrow_mut()
                    .define(name.to_string(), Property::hidden(Value::builtin(builtin)));
            }
        }
        if interface.name == "TaskSignal" {
            let any = navigator_apis::native(navigator_apis::NavFunction::AnyTaskSignal);
            build.method(&constructor, "any", any, 1);
        }
        globals.push((interface.name, Value::Object(constructor)));
        prototypes.insert(interface.name, prototype);
    }
    // the legacy factories share their element's prototype rather than owning one
    let factories = [
        ("Image", "HTMLImageElement"),
        ("Option", "HTMLOptionElement"),
        #[cfg(feature = "media")]
        ("Audio", "HTMLAudioElement"),
    ];
    for (name, element) in factories {
        let factory = build.function(Native::DomConstructor(name), name, 0);
        factory.borrow_mut().define(
            "prototype".to_string(),
            Property {
                slot: Slot::Data(Value::Object(prototypes[element].clone())),
                enumerable: false,
                writable: false,
                configurable: false,
            },
        );
        globals.push((name, Value::Object(factory)));
    }
    let image_data = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    build.value(
        &image_data,
        symbol_key!(toStringTag),
        Value::String("ImageData".into()),
    );
    let constructor = build.constructor(
        Native::DomConstructor("ImageData"),
        "ImageData",
        2,
        &image_data,
    );
    globals.push(("ImageData", Value::Object(constructor)));
    prototypes.insert("ImageData", image_data);
    DomInterfaces { prototypes }
}

// the most specific interface for a node
pub(super) fn interface_of(document: &Document, node: NodeId) -> &'static str {
    match document.kind(node) {
        Some(NodeKind::Document) => "HTMLDocument",
        Some(NodeKind::Text(_)) => "Text",
        Some(NodeKind::Comment(_)) => "Comment",
        Some(NodeKind::Doctype(_)) => "DocumentType",
        Some(NodeKind::Fragment) if document.shadow_host(node).is_some() => "ShadowRoot",
        Some(NodeKind::Fragment) => "DocumentFragment",
        Some(NodeKind::Element(element)) => match element.namespace {
            Namespace::Svg => match element.name.as_str() {
                "svg" => "SVGSVGElement",
                "path" => "SVGPathElement",
                "circle" => "SVGCircleElement",
                "rect" => "SVGRectElement",
                "ellipse" => "SVGEllipseElement",
                "line" => "SVGLineElement",
                "polyline" => "SVGPolylineElement",
                "polygon" => "SVGPolygonElement",
                "g" => "SVGGElement",
                "use" => "SVGUseElement",
                "image" => "SVGImageElement",
                "foreignObject" | "foreignobject" => "SVGForeignObjectElement",
                "a" => "SVGAElement",
                "switch" => "SVGSwitchElement",
                "defs" => "SVGDefsElement",
                "symbol" => "SVGSymbolElement",
                "text" => "SVGTextElement",
                "tspan" => "SVGTSpanElement",
                "textPath" | "textpath" => "SVGTextPathElement",
                "linearGradient" | "lineargradient" => "SVGLinearGradientElement",
                "radialGradient" | "radialgradient" => "SVGRadialGradientElement",
                "stop" => "SVGStopElement",
                "clipPath" | "clippath" => "SVGClipPathElement",
                "mask" => "SVGMaskElement",
                "pattern" => "SVGPatternElement",
                "filter" => "SVGFilterElement",
                "style" => "SVGStyleElement",
                "title" => "SVGTitleElement",
                "animate" => "SVGAnimateElement",
                "set" => "SVGSetElement",
                "animateMotion" => "SVGAnimateMotionElement",
                "animateTransform" => "SVGAnimateTransformElement",
                "desc" => "SVGDescElement",
                "metadata" => "SVGMetadataElement",
                "mpath" => "SVGMPathElement",
                "script" => "SVGScriptElement",
                "view" => "SVGViewElement",
                "marker" => "SVGMarkerElement",
                "feBlend" => "SVGFEBlendElement",
                "feColorMatrix" => "SVGFEColorMatrixElement",
                "feComponentTransfer" => "SVGFEComponentTransferElement",
                "feComposite" => "SVGFECompositeElement",
                "feConvolveMatrix" => "SVGFEConvolveMatrixElement",
                "feDiffuseLighting" => "SVGFEDiffuseLightingElement",
                "feDisplacementMap" => "SVGFEDisplacementMapElement",
                "feDistantLight" => "SVGFEDistantLightElement",
                "feDropShadow" => "SVGFEDropShadowElement",
                "feFlood" => "SVGFEFloodElement",
                "feFuncA" => "SVGFEFuncAElement",
                "feFuncB" => "SVGFEFuncBElement",
                "feFuncG" => "SVGFEFuncGElement",
                "feFuncR" => "SVGFEFuncRElement",
                "feGaussianBlur" => "SVGFEGaussianBlurElement",
                "feImage" => "SVGFEImageElement",
                "feMerge" => "SVGFEMergeElement",
                "feMergeNode" => "SVGFEMergeNodeElement",
                "feMorphology" => "SVGFEMorphologyElement",
                "feOffset" => "SVGFEOffsetElement",
                "fePointLight" => "SVGFEPointLightElement",
                "feSpecularLighting" => "SVGFESpecularLightingElement",
                "feSpotLight" => "SVGFESpotLightElement",
                "feTile" => "SVGFETileElement",
                "feTurbulence" => "SVGFETurbulenceElement",
                _ => "SVGElement",
            },
            Namespace::MathMl => "MathMLElement",
            Namespace::Html => match element.name.as_str() {
                "input" => "HTMLInputElement",
                "textarea" => "HTMLTextAreaElement",
                "select" => "HTMLSelectElement",
                "option" => "HTMLOptionElement",
                "button" => "HTMLButtonElement",
                "form" => "HTMLFormElement",
                "canvas" => "HTMLCanvasElement",
                "details" => "HTMLDetailsElement",
                "dialog" => "HTMLDialogElement",
                "template" => "HTMLTemplateElement",
                "frame" => "HTMLFrameElement",
                "iframe" => "HTMLIFrameElement",
                "a" => "HTMLAnchorElement",
                "img" => "HTMLImageElement",
                #[cfg(feature = "media")]
                "video" => "HTMLVideoElement",
                #[cfg(feature = "media")]
                "audio" => "HTMLAudioElement",
                "track" => "HTMLTrackElement",
                "label" => "HTMLLabelElement",
                "script" => "HTMLScriptElement",
                "link" => "HTMLLinkElement",
                "style" => "HTMLStyleElement",
                "meta" => "HTMLMetaElement",
                "div" => "HTMLDivElement",
                "span" => "HTMLSpanElement",
                "p" => "HTMLParagraphElement",
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "HTMLHeadingElement",
                "ul" => "HTMLUListElement",
                "ol" => "HTMLOListElement",
                "li" => "HTMLLIElement",
                "body" => "HTMLBodyElement",
                "head" => "HTMLHeadElement",
                "html" => "HTMLHtmlElement",
                "table" => "HTMLTableElement",
                "tr" => "HTMLTableRowElement",
                "td" | "th" => "HTMLTableCellElement",
                "pre" | "listing" | "xmp" => "HTMLPreElement",
                "picture" => "HTMLPictureElement",
                "source" => "HTMLSourceElement",
                "fieldset" => "HTMLFieldSetElement",
                "optgroup" => "HTMLOptGroupElement",
                "slot" => "HTMLSlotElement",
                "area" => "HTMLAreaElement",
                "br" => "HTMLBRElement",
                "base" => "HTMLBaseElement",
                "dl" => "HTMLDListElement",
                "data" => "HTMLDataElement",
                "datalist" => "HTMLDataListElement",
                "embed" => "HTMLEmbedElement",
                "hr" => "HTMLHRElement",
                "legend" => "HTMLLegendElement",
                "map" => "HTMLMapElement",
                "menu" => "HTMLMenuElement",
                "meter" => "HTMLMeterElement",
                "ins" | "del" => "HTMLModElement",
                "object" => "HTMLObjectElement",
                "output" => "HTMLOutputElement",
                "progress" => "HTMLProgressElement",
                "blockquote" | "q" => "HTMLQuoteElement",
                "caption" => "HTMLTableCaptionElement",
                "col" | "colgroup" => "HTMLTableColElement",
                "thead" | "tbody" | "tfoot" => "HTMLTableSectionElement",
                "time" => "HTMLTimeElement",
                "dir" => "HTMLDirectoryElement",
                "font" => "HTMLFontElement",
                "frameset" => "HTMLFrameSetElement",
                "marquee" => "HTMLMarqueeElement",
                "param" => "HTMLParamElement",
                "title" => "HTMLTitleElement",
                name if is_known_html_element(name) || name.contains('-') => "HTMLElement",
                _ => "HTMLUnknownElement",
            },
        },
        None => "Node",
    }
}

fn is_known_html_element(name: &str) -> bool {
    matches!(
        name,
        "abbr"
            | "acronym"
            | "basefont"
            | "big"
            | "center"
            | "nobr"
            | "noembed"
            | "noframes"
            | "plaintext"
            | "rb"
            | "rtc"
            | "search"
            | "strike"
            | "tt"
            | "address"
            | "article"
            | "aside"
            | "b"
            | "bdi"
            | "bdo"
            | "cite"
            | "code"
            | "dd"
            | "dfn"
            | "dt"
            | "em"
            | "figcaption"
            | "figure"
            | "footer"
            | "header"
            | "hgroup"
            | "i"
            | "kbd"
            | "main"
            | "mark"
            | "nav"
            | "noscript"
            | "rp"
            | "rt"
            | "ruby"
            | "s"
            | "samp"
            | "section"
            | "small"
            | "strong"
            | "sub"
            | "summary"
            | "sup"
            | "u"
            | "var"
            | "wbr"
            | "br"
            | "hr"
            | "pre"
            | "blockquote"
            | "dl"
            | "fieldset"
            | "legend"
            | "details"
            | "dialog"
            | "menu"
            | "meta"
            | "title"
            | "base"
            | "frame"
            | "iframe"
            | "video"
            | "audio"
            | "source"
            | "track"
            | "picture"
            | "svg"
            | "slot"
            | "output"
            | "progress"
            | "meter"
            | "optgroup"
            | "datalist"
            | "caption"
            | "colgroup"
            | "col"
            | "tbody"
            | "thead"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "data"
            | "time"
            | "q"
            | "del"
            | "ins"
            | "map"
            | "area"
            | "object"
            | "embed"
    )
}

impl ScriptRuntime {
    // the wrapper object of a node or event value, which holds its expandos and prototype
    pub(super) fn wrapper_object(&self, value: &Value) -> Option<ObjectHandle> {
        match value {
            Value::Element(handle) => Some(handle.object.clone()),
            Value::Event(event) => Some(event.object.clone()),
            Value::Range(range) => Some(range.object.clone()),
            Value::Selection(selection) => Some(selection.object.clone()),
            Value::AbortSignal(signal) => Some(signal.borrow().object.clone()),
            Value::Promise(promise) => Some(super::promise_object(promise)),
            Value::Bytes(bytes) => Some(self.buffer_object(bytes)),
            Value::Document => Some(self.node_handle(self.document_node()).object.clone()),
            _ => {
                let (interface, held) = value.host_interface()?;
                Some(self.existing_host_object(&held).unwrap_or_else(|| {
                    let object = new_object(JsObject::with_prototype(
                        Some(self.intrinsics.hosts[interface].clone()),
                        ObjectClass::Ordinary,
                    ));
                    self.host_objects.borrow_mut().insert(
                        super::heap::held_address(&held),
                        (Rc::downgrade(&held), object.clone()),
                    );
                    object
                }))
            }
        }
    }

    pub(super) fn existing_host_object(
        &self,
        held: &Rc<dyn std::any::Any>,
    ) -> Option<ObjectHandle> {
        self.host_objects
            .borrow()
            .get(&super::heap::held_address(held))
            .map(|(_, object)| object.clone())
    }

    pub(super) fn backing_object(&self, value: &Value) -> Option<ObjectHandle> {
        match value {
            Value::Object(object) => Some(object.clone()),
            other => self.wrapper_object(other),
        }
    }

    pub(super) fn new_node_wrapper(&self, node: NodeId) -> ObjectHandle {
        let interface = self.node_interface(node);
        let realm = self.wrapper_realm(node);
        let mut wrapper = JsObject::with_prototype(
            Some(self.intrinsics_of(realm).dom.prototype(interface)),
            ObjectClass::Ordinary,
        );
        // a form's controls read as its members, which a cached miss would hide
        if interface == "HTMLFormElement" {
            wrapper.jit_flags |= super::object::JIT_FLAG_NO_PROTO_IC;
        }
        new_object(wrapper)
    }

    // the node a DOM method runs on, with the document standing in as its root node
    fn this_node(&mut self, this: &Value, member: DomMember) -> Result<ElementHandle, ScriptError> {
        match this {
            Value::Element(handle) => Ok(handle.clone()),
            Value::Document => Ok(self.node_handle(self.document_node())),
            _ => Err(self.type_error(format!(
                "Illegal invocation of '{}' on a value that is not a node",
                member.name()
            ))),
        }
    }

    // a DOM member with its custom element reactions, which run before the call returns
    pub(super) fn call_dom(
        &mut self,
        member: DomMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if member.name() == "createElement"
            && match &this {
                Value::Document => true,
                Value::Element(handle) => self.is_document_root(handle.id),
                _ => false,
            }
            && self.has_custom_elements()
        {
            let name = match arguments.first() {
                Some(name) => self.coerce_string(name.clone())?.to_ascii_lowercase(),
                None => String::new(),
            };
            if let Some(element) = self.create_custom_element(&name)? {
                return Ok(element);
            }
        }
        let result = self.call_dom_member(member, this, arguments);
        if self.has_custom_elements() {
            self.run_element_reactions()?;
        }
        result
    }

    #[inline]
    fn create_dom_node_fast(&mut self, member: DomMember, arguments: &[Value]) -> Option<Value> {
        if self.has_custom_elements() {
            return None;
        }
        let created = match member.name() {
            "createElement" => {
                let Some(Value::String(name)) = arguments.first() else {
                    return None;
                };
                if !crate::script::valid_element_local_name(name.as_str()) {
                    return None;
                }
                self.document.borrow_mut().create_element(name.as_str())
            }
            "createElementNS" => {
                let Some(Value::String(uri)) = arguments.first() else {
                    return None;
                };
                let Some(Value::String(qualified)) = arguments.get(1) else {
                    return None;
                };
                let namespace = Namespace::from_uri(uri.as_str())?;
                if !super::valid_element_local_name(qualified.as_str())
                    || qualified.as_str() == "xmlns"
                    || !self.plain_element(self.document_node(), namespace, qualified.as_str())
                {
                    return None;
                }
                self.document
                    .borrow_mut()
                    .create_element_ns(namespace, qualified.as_str())
            }
            "createTextNode" => {
                let text = match arguments.first() {
                    Some(Value::String(s)) => s.as_str(),
                    _ => return None,
                };
                self.document.borrow_mut().create_text(text)
            }
            "createComment" => {
                let text = match arguments.first() {
                    Some(Value::String(s)) => s.as_str(),
                    _ => return None,
                };
                self.document.borrow_mut().create_comment(text)
            }
            _ => return None,
        };
        self.note_created(created);
        Some(self.node_value(created))
    }

    // infallible, non-reentrant leaf path for hot DOM calls used directly by JIT leaf_call_dom;
    // returns None without mutating state whenever validation or JS reentrancy may be needed, as
    // the compiled caller has not put away what it holds and a script run here would write over it
    pub(super) fn call_dom_leaf_hot(
        &mut self,
        member: DomMember,
        this: &Value,
        arguments: &[Value],
    ) -> Option<Value> {
        if arguments.len() < member.needs() {
            return None;
        }
        if member.is_leaf_hot() {
            if !matches!(this, Value::Element(_)) {
                return None;
            }
            // an object runs the page's own code as it becomes a string, and a symbol throws
            if arguments.iter().take(2).any(|value| {
                matches!(value, Value::Symbol(_)) || !super::operations::is_primitive(value)
            }) {
                return None;
            }
            if member.access == Access::Call
                && member.name() != "getAttribute"
                && let Some(Value::String(name)) = arguments.first()
                && acts_as_it_changes(name)
            {
                return None;
            }
            return self.call_dom_hot(member, this, arguments).ok().flatten();
        }
        let name = member.name();
        match (this, name, member.access) {
            // custom elements in the copy run their constructors
            (Value::Element(_), "cloneNode", Access::Call)
            | (Value::Document, "importNode", Access::Call)
                if self.has_custom_elements() =>
            {
                None
            }
            (Value::Element(handle), "cloneNode", Access::Call) => {
                let deep = arguments.first().is_some_and(Value::truthy);
                let copy = self.clone_with_state(handle.id, deep)?;
                Some(self.node_value(copy))
            }
            (
                Value::Document,
                "createElement" | "createElementNS" | "createTextNode" | "createComment",
                Access::Call,
            ) => self.create_dom_node_fast(member, arguments),
            (Value::Document, "importNode", Access::Call) => {
                let Some(Value::Element(handle)) = arguments.first().map(Value::resolve) else {
                    return None;
                };
                if self.document.borrow().shadow_host(handle.id).is_some() {
                    return None;
                }
                let deep = arguments.get(1).is_some_and(Value::truthy);
                let copy = self.import_with_state(handle.id, deep)?;
                Some(self.node_value(copy))
            }
            (Value::Element(parent), "removeChild", Access::Call) => {
                if self.composition.is_some() || self.focused_element.is_some() {
                    return None;
                }
                let Some(Value::Element(child)) = arguments.first().map(Value::resolve) else {
                    return None;
                };
                if self.document.borrow().parent(child.id) != Some(parent.id) {
                    return None;
                }
                if self.document.borrow_mut().remove(child.id).is_some() {
                    self.refresh_select_state_after_remove(parent.id);
                }
                Some(self.node_value(child.id))
            }
            (Value::Element(parent), "appendChild" | "insertBefore", Access::Call) => {
                let Some(Value::Element(child)) = arguments.first().map(Value::resolve) else {
                    return None;
                };
                let reference = if name == "appendChild" {
                    None
                } else {
                    match arguments.get(1).map(Value::resolve) {
                        None | Some(Value::Null) | Some(Value::Undefined) => None,
                        Some(Value::Element(r)) => Some(r.id),
                        Some(_) => return None,
                    }
                };
                let (old_parent, has_select, parent_in_select) = {
                    let doc = self.document.borrow();
                    if doc
                        .validate_insertion(parent.id, child.id, reference)
                        .is_err()
                    {
                        return None;
                    }
                    let old_parent = doc.parent(child.id);
                    let holds_media = |el: &Element| matches!(el.name.as_str(), "audio" | "video");
                    if doc.element(parent.id).is_some_and(holds_media) {
                        return None;
                    }
                    let live = doc.is_connected(parent.id)
                        || self.is_content_script
                        || self.frame_of_node(parent.id).is_some();
                    let acts = |el: &Element| {
                        live && matches!(el.name.as_str(), "script" | "link" | "iframe" | "frame")
                    };
                    let (mut found_select, mut found_acting) = (false, false);
                    // the shadow trees in it are inserted along with it
                    doc.walk_subtree(child.id, |node| {
                        if let Some(el) = doc.element(node) {
                            found_acting |= acts(el);
                            found_select |= el.name == "select";
                        }
                        !found_acting && (live || (old_parent.is_none() && !found_select))
                    });
                    if found_acting {
                        return None;
                    }
                    let in_select = old_parent.is_none()
                        && (doc.element(parent.id).is_some_and(|el| el.name == "select")
                            || doc.select_ancestor(parent.id).is_some());
                    (old_parent, found_select, in_select)
                };
                let inserted = self
                    .document
                    .borrow_mut()
                    .insert_before(parent.id, child.id, reference)
                    .ok()?;
                self.load_arrived_images();
                match old_parent {
                    Some(old_parent) => self.refresh_select_state_after_move(old_parent, child.id),
                    None if has_select || parent_in_select => {
                        for &node in &inserted {
                            self.refresh_select_state_after_append(parent.id, node);
                        }
                    }
                    None => {}
                }
                Some(self.node_value(child.id))
            }
            _ => None,
        }
    }

    // direct fast path for the hottest DOM methods and getters, bypassing member() and call_builtin()
    pub(super) fn call_dom_hot(
        &mut self,
        member: DomMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        if arguments.len() < member.needs() {
            return Ok(None);
        }
        let name = member.name();
        match (this, name, member.access) {
            (Value::Element(handle), "setAttribute", Access::Call) => {
                if !self.has_custom_elements()
                    && !self.document.borrow().records_mutations()
                    && let (Some(Value::String(attr_s)), Some(val_arg)) =
                        (arguments.first(), arguments.get(1))
                    && !attr_s.as_bytes().iter().any(u8::is_ascii_uppercase)
                    && !attr_s.starts_with("on")
                    && !matches!(
                        attr_s.as_str(),
                        "src"
                            | "srcdoc"
                            | "style"
                            | "value"
                            | "width"
                            | "height"
                            | "checked"
                            | "selected"
                            | "multiple"
                    )
                {
                    let mut int_buf = [0u8; 24];
                    let val_str = match val_arg {
                        Value::String(s) => Some(s.as_str()),
                        Value::Bool(b) => Some(if *b { "true" } else { "false" }),
                        Value::Undefined => Some("undefined"),
                        Value::Null => Some("null"),
                        Value::Number(n)
                            if n.is_finite()
                                && n.fract() == 0.0
                                && n.abs() <= 9_007_199_254_740_991.0 =>
                        {
                            let n = *n as i64;
                            if n == 0 {
                                Some("0")
                            } else {
                                let neg = n < 0;
                                let mut v = n.unsigned_abs();
                                let mut i = int_buf.len();
                                while v > 0 {
                                    i -= 1;
                                    int_buf[i] = b'0' + (v % 10) as u8;
                                    v /= 10;
                                }
                                if neg {
                                    i -= 1;
                                    int_buf[i] = b'-';
                                }
                                std::str::from_utf8(&int_buf[i..]).ok()
                            }
                        }
                        _ => None,
                    };
                    if let Some(expected) = val_str
                        && self.document.borrow().attribute(handle.id, attr_s.as_str())
                            == Some(expected)
                    {
                        return Ok(Some(Value::Undefined));
                    }
                }
                let name_owned;
                let attr: &str = match arguments.first() {
                    Some(Value::String(s)) => s,
                    Some(other) => {
                        name_owned = self.coerce_string(other.clone())?;
                        &name_owned
                    }
                    None => "",
                };
                let value = match arguments.get(1) {
                    Some(Value::String(s)) => s.as_str().to_owned(),
                    Some(other) => self.coerce_string(other.clone())?,
                    None => String::new(),
                };
                self.check_attribute_name("setAttribute", attr)?;
                self.set_element_attribute(handle, attr, value);
                Ok(Some(Value::Undefined))
            }
            (Value::Element(handle), "removeAttribute", Access::Call) => {
                let name_owned;
                let attr: &str = match arguments.first() {
                    Some(Value::String(s)) => s,
                    Some(other) => {
                        name_owned = self.coerce_string(other.clone())?;
                        &name_owned
                    }
                    None => "",
                };
                self.remove_element_attribute(handle, attr);
                Ok(Some(Value::Undefined))
            }
            (Value::Element(handle), "getAttribute", Access::Call) => {
                let name_owned;
                let attr: &str = match arguments.first() {
                    Some(Value::String(s)) => s,
                    Some(other) => {
                        name_owned = self.coerce_string(other.clone())?;
                        &name_owned
                    }
                    None => "",
                };
                if let Some(base) = self.animated_base(handle.id, attr) {
                    let base = base.map(|text| Value::String(text.into()));
                    return Ok(Some(base.unwrap_or(Value::Null)));
                }
                Ok(Some(
                    self.document
                        .borrow()
                        .attribute(handle.id, attr)
                        .map(|text| Value::String(text.into()))
                        .unwrap_or(Value::Null),
                ))
            }
            (Value::Element(parent), "insertBefore", Access::Call) => {
                let child = self.node_argument(arguments, 0, "insertBefore")?;
                let reference = match arguments.get(1).map(Value::resolve) {
                    None | Some(Value::Null) | Some(Value::Undefined) => None,
                    Some(Value::Element(reference)) => Some(reference.id),
                    Some(_) => {
                        return Err(self.type_error(
                            "Failed to execute 'insertBefore' on 'Node': parameter 2 is not of type 'Node'.",
                        ));
                    }
                };
                self.insert_node(parent.id, child, reference)?;
                Ok(Some(self.node_value(child)))
            }
            (Value::Element(parent), "appendChild", Access::Call) => {
                let child = self.node_argument(arguments, 0, "appendChild")?;
                self.insert_node(parent.id, child, None)?;
                Ok(Some(self.node_value(child)))
            }
            (Value::Element(parent), "removeChild", Access::Call) => {
                let child = self.node_argument(arguments, 0, "removeChild")?;
                if self.document.borrow().parent(child) != Some(parent.id) {
                    return Err(self.throw_value(dom_exception(
                        "NotFoundError",
                        "The node to be removed is not a child of this node.",
                    )));
                }
                self.remove_node(child)?;
                Ok(Some(self.node_value(child)))
            }
            (Value::Element(handle), "cloneNode", Access::Call) => {
                let deep = arguments.first().is_some_and(Value::truthy);
                let copy = self
                    .clone_with_state(handle.id, deep)
                    .ok_or_else(|| runtime_error("node is no longer in the document"))?;
                let value = self.node_value(copy);
                self.upgrade_tree(copy)?;
                Ok(Some(value))
            }
            (
                Value::Document,
                "createElement" | "createElementNS" | "createTextNode" | "createComment",
                Access::Call,
            ) => Ok(self.create_dom_node_fast(member, arguments)),
            (Value::Document, "importNode", Access::Call) => {
                if let Some(copy) = arguments.first().and_then(|attr| self.clone_attr(attr)) {
                    return Ok(Some(copy));
                }
                let node = match arguments.first().map(Value::resolve) {
                    Some(Value::Element(handle)) => handle.id,
                    Some(Value::Document) => {
                        return Err(self.throw_value(dom_exception(
                            "NotSupportedError",
                            "Failed to execute 'importNode' on 'Document': The node provided is a document, which may not be imported.",
                        )));
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to execute 'importNode' on 'Document': parameter 1 is not of type 'Node'.",
                        ));
                    }
                };
                if self.document.borrow().shadow_host(node).is_some() {
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        "Failed to execute 'importNode' on 'Document': The node provided is a shadow root, which may not be imported.",
                    )));
                }
                let deep = arguments.get(1).is_some_and(Value::truthy);
                let copy = self
                    .import_with_state(node, deep)
                    .ok_or_else(|| runtime_error("node is no longer in the document"))?;
                let value = self.node_value(copy);
                // the copy belongs to this document, so its custom elements upgrade before the
                // caller sees them
                self.upgrade_tree(copy)?;
                Ok(Some(value))
            }
            (Value::Element(handle), "firstChild", Access::Get) => {
                let found = self.document.borrow().children(handle.id).first().copied();
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "lastChild", Access::Get) => {
                let found = self.document.borrow().children(handle.id).last().copied();
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "nextSibling", Access::Get) => {
                let found = self.document.borrow().sibling(handle.id, true);
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "previousSibling", Access::Get) => {
                let found = self.document.borrow().sibling(handle.id, false);
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "parentNode", Access::Get) => {
                let found = self.document.borrow().parent(handle.id);
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "parentElement", Access::Get) => {
                let found = self.document.borrow().parent_element(handle.id);
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "firstElementChild", Access::Get) => {
                let found = self.document.borrow().element_children(handle.id).next();
                Ok(Some(self.optional_node(found)))
            }
            (
                Value::Element(handle),
                "nextElementSibling" | "previousElementSibling",
                Access::Get,
            ) => {
                let next = name == "nextElementSibling";
                let found = self.document.borrow().element_sibling(handle.id, next);
                Ok(Some(self.optional_node(found)))
            }
            (Value::Element(handle), "tagName", Access::Get) => {
                let is_element = self.document.borrow().is_element(handle.id);
                Ok(is_element.then(|| Value::String(self.element_node_name_js(handle))))
            }
            (Value::Element(handle), "id", Access::Get) => {
                let id = self.element_attribute(handle, "id").unwrap_or_default();
                Ok(Some(Value::String(id.into())))
            }
            (Value::Element(handle), "nodeType", Access::Get) => {
                Ok(Some(Value::Number(self.node_type(handle.id).into())))
            }
            (Value::Element(handle), "nodeName", Access::Get) => {
                Ok(Some(Value::String(self.element_node_name_js(handle))))
            }
            (Value::Element(handle), "style", Access::Get) => {
                Ok(Some(Value::Style(handle.clone())))
            }
            (Value::Element(handle), "className", Access::Get) => {
                Ok(Some(if self.is_svg(handle.id) {
                    Value::AnimatedClass(handle.clone())
                } else {
                    Value::String(
                        self.element_attribute(handle, "class")
                            .unwrap_or_default()
                            .into(),
                    )
                }))
            }
            (Value::Element(handle), "data", Access::Get) => {
                Ok(Some(self.element_node_value(handle)))
            }
            _ => Ok(None),
        }
    }

    fn call_dom_member(
        &mut self,
        member: DomMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if arguments.len() < member.needs() {
            let interface = match (member.interface(), &this) {
                (Some(interface), _) => interface,
                (None, Value::Element(handle)) => self.node_interface(handle.id),
                (None, _) => "HTMLElement",
            };
            let failed = format!("Failed to execute '{}' on '{interface}'", member.name());
            return Err(self.too_few_arguments(&failed, member.needs(), arguments.len()));
        }
        match member.entry.1 {
            BodyColor(attribute) => {
                let handle = self.this_node(&this, member)?;
                let body = self.document.borrow().body_of(handle.id);
                let Some(body) = body.map(|body| self.node_handle(body)) else {
                    return Ok(match member.access {
                        Access::Get => Value::String("".into()),
                        _ => Value::Undefined,
                    });
                };
                if member.access == Access::Get {
                    let value = self.element_attribute(&body, attribute);
                    return Ok(Value::String(value.unwrap_or_default().into()));
                }
                let colour = match arguments.into_iter().next().unwrap_or(Value::Undefined) {
                    Value::Null => String::new(),
                    colour => self.coerce_string(colour)?,
                };
                self.set_element_attribute(&body, attribute, colour);
                return Ok(Value::Undefined);
            }
            FrameContent(tag) => {
                let handle = self.this_node(&this, member)?;
                if !self
                    .document
                    .borrow()
                    .element(handle.id)
                    .is_some_and(|el| el.namespace == Namespace::Html && el.name == tag)
                {
                    return Err(self.type_error("Illegal invocation"));
                }
                return self.frame_content(handle.id, member.name() == "contentDocument");
            }
            Own | OwnSet | OwnCall(_) => {
                let handle = self.this_node(&this, member)?;
                return self.html_member(member.name(), &handle, member.access, &arguments);
            }
            Live(attr, kind) => {
                let handle = self.this_node(&this, member)?;
                return Ok(self.svg_attribute(&handle, attr, kind, "", false));
            }
            Animated(attr, kind, default) => {
                let handle = self.this_node(&this, member)?;
                return Ok(self.svg_attribute(&handle, attr, kind, default, true));
            }
            SvgOwn | SvgCall(_) => {
                let handle = self.this_node(&this, member)?;
                return self.svg_element_member(member.name(), &handle, &arguments);
            }
            kind @ (Count(..) | Integer(..) | Enumerated(..) | Reference(_) | References(_)) => {
                let handle = self.this_node(&this, member)?;
                let first = arguments.into_iter().next().unwrap_or(Value::Undefined);
                return self.reflected_member(kind, &handle, member.access, first);
            }
            _ => {}
        }
        if let Some(result) = self.call_dom_hot(member, &this, &arguments)? {
            return Ok(result);
        }
        if let Some(result) = self.call_event_target(member, &this, &arguments)? {
            return Ok(result);
        }
        if let Some(result) =
            self.call_attr_node(member.name(), member.access, &this, &arguments)?
        {
            return Ok(result);
        }
        if let Value::AbortSignal(signal) = this.resolve() {
            return match (member.name(), member.access) {
                ("aborted", Access::Get) => Ok(Value::Bool(signal.borrow().aborted)),
                ("reason", Access::Get) => {
                    Ok(signal.borrow().reason.clone().unwrap_or(Value::Undefined))
                }
                ("throwIfAborted", Access::Call) => {
                    if let Some(reason) = signal.borrow().reason.clone() {
                        return Err(self.throw_value(reason));
                    }
                    Ok(Value::Undefined)
                }
                ("priority", Access::Get) if signal.borrow().priority.is_some() => {
                    let priority = scheduler::signal_priority(&signal);
                    Ok(priority.map_or(Value::Undefined, |it| Value::String(it.name().into())))
                }
                _ => Err(self.type_error("Illegal invocation")),
            };
        }
        let handle = self.this_node(&this, member)?;
        let node = handle.id;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match (member.reflect(), member.access) {
            (Reflect::Text(attribute), Access::Get) => {
                return Ok(Value::String(
                    self.document
                        .borrow()
                        .attribute(node, attribute)
                        .unwrap_or_default()
                        .into(),
                ));
            }
            (Reflect::Nullable(attribute), Access::Get) => {
                return Ok(self
                    .document
                    .borrow()
                    .attribute(node, attribute)
                    .map_or(Value::Null, |value| Value::String(value.into())));
            }
            (Reflect::Nullable(attribute), Access::Set) => {
                if matches!(first, Value::Null) {
                    self.remove_element_attribute(&handle, attribute);
                } else {
                    let value = self.coerce_string(first)?;
                    self.set_element_attribute(&handle, attribute, value);
                }
                return Ok(Value::Undefined);
            }
            (Reflect::Flag("hidden"), Access::Get) if self.hidden_until_found(node) => {
                return Ok(Value::String("until-found".into()));
            }
            (Reflect::Flag(attribute), Access::Get) => {
                return Ok(Value::Bool(
                    self.document.borrow().attribute(node, attribute).is_some(),
                ));
            }
            (Reflect::Url(attribute), Access::Get) => {
                let value = self
                    .document
                    .borrow()
                    .attribute(node, attribute)
                    .map(String::from);
                return Ok(Value::String(
                    value
                        .map(|value| {
                            self.resolve_node_url(node, &value)
                                .map_or(value, |url| url.to_string())
                        })
                        .unwrap_or_default()
                        .into(),
                ));
            }
            (Reflect::Text(attribute) | Reflect::Url(attribute), Access::Set) => {
                let value = match first {
                    Value::Null if NULL_AS_EMPTY.contains(&member.name()) => String::new(),
                    first => self.coerce_string(first)?,
                };
                self.set_element_attribute(&handle, attribute, value);
                return Ok(Value::Undefined);
            }
            (Reflect::Flag("hidden"), Access::Set)
                if !matches!(
                    first,
                    Value::Bool(_) | Value::Number(_) | Value::Undefined | Value::Null
                ) =>
            {
                let value = self.coerce_string(first)?;
                if value.is_empty() {
                    self.remove_element_attribute(&handle, "hidden");
                } else {
                    let hidden = if value.eq_ignore_ascii_case("until-found") {
                        "until-found"
                    } else {
                        ""
                    };
                    self.set_element_attribute(&handle, "hidden", hidden.into());
                }
                return Ok(Value::Undefined);
            }
            (Reflect::Flag(attribute), Access::Set) => {
                if first.truthy() {
                    self.set_element_attribute(&handle, attribute, String::new());
                } else {
                    self.remove_element_attribute(&handle, attribute);
                }
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        if member.name() == "style" && member.access == Access::Set {
            self.assign_member(Value::Style(handle), "cssText", first)?;
            return Ok(Value::Undefined);
        }
        if let Some(result) = self.call_dom_native(member, &this, &handle, &arguments)? {
            return Ok(result);
        }
        // the remaining members are implemented on the host values themselves
        let parsed_document = !matches!(this, Value::Document)
            && matches!(
                self.document.borrow().kind(handle.id),
                Some(NodeKind::Document)
            );
        let target = match (&this, member.name()) {
            (
                Value::Document,
                "getElementById" | "querySelector" | "querySelectorAll" | "createElement"
                | "createTextNode" | "createRange" | "getSelection" | "documentElement"
                | "activeElement" | "importNode" | "adoptNode" | "createTreeWalker"
                | "createNodeIterator" | "getAnimations",
            ) => Value::Document,
            // a parsed document makes its nodes in the same tree store as the page's
            (
                _,
                "createElement" | "createTextNode" | "createRange" | "importNode" | "adoptNode"
                | "createTreeWalker" | "createNodeIterator" | "getAnimations",
            ) if parsed_document => Value::Document,
            _ => Value::Element(handle),
        };
        match member.access {
            Access::Get => self.member(target, member.name()),
            Access::Set => {
                self.assign_member(target, member.name(), first)?;
                Ok(Value::Undefined)
            }
            Access::Call => {
                let method = self.member(target.clone(), member.name())?;
                if let Value::Builtin(builtin) = method {
                    self.call_builtin(builtin, arguments)
                } else {
                    self.call_function(method, target, arguments)
                }
            }
        }
    }

    // EventTarget members and on* handlers, which the window shares with nodes
    fn call_event_target(
        &mut self,
        member: DomMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        let name = member.name();
        let handler = matches!(member.entry.1, Handler);
        if !handler
            && !matches!(
                name,
                "addEventListener" | "removeEventListener" | "dispatchEvent"
            )
        {
            return Ok(None);
        }
        // called bare, as addEventListener(...) in a script, the target is the window
        let window = self.global_this_value();
        let this = match this {
            Value::Undefined | Value::Null => &window,
            this => this,
        };
        let Some(target) = self.listener_target(this) else {
            return Err(self.type_error(format!(
                "Illegal invocation of '{name}' on a value that is not an EventTarget"
            )));
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        Ok(Some(match (name, member.access) {
            (_, Access::Get) => self.handler_member(target, super::events::handled_event(name)),
            (_, Access::Set) => {
                self.set_handler_member(target, super::events::handled_event(name), first)?;
                Value::Undefined
            }
            ("addEventListener", _) => {
                self.add_event_listener(target, arguments)?;
                Value::Undefined
            }
            ("removeEventListener", _) => {
                self.remove_event_listener(target, arguments)?;
                Value::Undefined
            }
            _ => self.dispatch_event_from_script(target, &first)?,
        }))
    }

    // the labels naming a labelable element: those whose for is its id, and those with no for
    // whose first labelable descendant it is
    pub(super) fn labels_of(&self, node: NodeId) -> Vec<NodeId> {
        let document = self.document.borrow();
        let id = document.attribute(node, "id").map(String::from);
        document
            .descendants(document.root())
            .filter(|&label| {
                let Some(element) = document.element(label) else {
                    return false;
                };
                if element.name != "label" {
                    return false;
                }
                match element.attr("for") {
                    Some(target) => id.as_deref() == Some(target),
                    // a label without for names the first labelable control in it
                    None => {
                        document
                            .descendants(label)
                            .find(|&inside| self.is_labelable(&document, inside))
                            == Some(node)
                    }
                }
            })
            .collect()
    }

    fn selector_list(&mut self, source: &str) -> Result<Vec<crate::css::Selector>, ScriptError> {
        crate::css::Selector::parse_list(source).map_err(|_| {
            self.throw_value(dom_exception(
                "SyntaxError",
                &format!("'{source}' is not a valid selector."),
            ))
        })
    }

    pub(super) fn query_selector(
        &mut self,
        root: Option<NodeId>,
        arguments: &[Value],
        all: bool,
    ) -> Result<Value, ScriptError> {
        let Some(arg) = arguments.first() else {
            return Err(self.type_error("A selector is required."));
        };
        let source = self.coerce_string(arg.clone())?;
        let root = root.unwrap_or_else(|| self.document.borrow().root());
        let xml = self.is_xml(root);
        let selectors = crate::css::with_exact_names(xml, || self.selector_list(&source))?;
        let state = self.query_state(&source);
        let document = self.document.borrow();
        let select = || {
            let _query = crate::css::sibling_query();
            if !xml && let Some(nodes) = document.indexed_matches(root, &selectors, &state) {
                return if all {
                    self.node_list(nodes.to_vec())
                } else {
                    self.optional_node(nodes.first().copied())
                };
            }
            let mut matches = document.matching_within(root, &selectors, &state);
            if all {
                self.node_list(matches.collect())
            } else {
                self.optional_node(matches.next())
            }
        };
        Ok(if document.is_element(root) {
            crate::css::with_scope_root(root, select)
        } else {
            select()
        })
    }

    pub(super) fn node_list(&self, nodes: Vec<NodeId>) -> Value {
        Value::NodeList(NodeListData::fixed(
            nodes
                .into_iter()
                .map(|node| self.node_handle(node))
                .collect(),
        ))
    }

    pub(super) fn optional_node(&self, node: Option<NodeId>) -> Value {
        node.map_or(Value::Null, |node| self.node_value(node))
    }

    // members implemented here rather than on the host values; None hands the call on
    fn call_dom_native(
        &mut self,
        member: DomMember,
        this: &Value,
        handle: &ElementHandle,
        arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        let node = handle.id;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let second = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        // the page's document, or one DOMParser made
        let on_document = matches!(this, Value::Document)
            || matches!(self.document.borrow().kind(node), Some(NodeKind::Document));
        let parsed_document = on_document && !matches!(this, Value::Document);
        if member.access != Access::Set
            && let Some(measured) = self.element_geometry(node, member.name())?
        {
            return Ok(Some(measured));
        }
        if let Some(value) = self.media_member(node, member.name(), member.access, arguments)? {
            return Ok(Some(value));
        }
        if on_document
            && member.access == Access::Call
            && matches!(member.name(), "open" | "write" | "writeln" | "close")
        {
            return self
                .write_document(node, parsed_document, member.name(), arguments)
                .map(Some);
        }
        if let Some(value) = self.call_dom_document_and_tree_native(
            member,
            handle,
            &first,
            on_document,
            parsed_document,
        )? {
            return Ok(Some(value));
        }
        if let Some(value) = self.call_dom_element_attrs_and_queries_native(
            member,
            handle,
            arguments,
            &first,
            &second,
            on_document,
        )? {
            return Ok(Some(value));
        }
        if let Some(value) = self.call_dom_mutations_and_doc_props_native(
            member,
            handle,
            arguments,
            &first,
            &second,
            on_document,
        )? {
            return Ok(Some(value));
        }
        self.call_dom_forms_shadow_and_misc_native(
            member,
            handle,
            arguments,
            &first,
            &second,
            on_document,
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_dom_document_and_tree_native(
        &mut self,
        member: DomMember,
        handle: &ElementHandle,
        first: &Value,
        on_document: bool,
        parsed_document: bool,
    ) -> Result<Option<Value>, ScriptError> {
        let node = handle.id;
        let value = match (member.name(), member.access) {
            ("tagName", Access::Get) if self.xml_nodes.contains_key(&node) => self
                .xml_node_name(node)
                .map_or(Value::Null, |name| Value::String(name.into())),
            ("tagName", Access::Get) | ("localName", Access::Get) => {
                let document = self.document.borrow();
                document.element(node).map_or(Value::Null, |element| {
                    Value::String(
                        if member.name() == "tagName" {
                            element.tag_name()
                        } else {
                            element.name.clone()
                        }
                        .into(),
                    )
                })
            }
            ("namespaceURI", Access::Get) => self.with_xml(|view| {
                view.namespace(node)
                    .map_or(Value::Null, |uri| Value::String(uri.into()))
            }),
            ("ownerDocument", Access::Get) => {
                if on_document {
                    Value::Null
                } else {
                    let top = {
                        let document = self.document.borrow();
                        let mut top = node;
                        while let Some(parent) = document.parent(top) {
                            top = parent;
                        }
                        matches!(document.kind(top), Some(NodeKind::Document)).then_some(top)
                    };
                    match top {
                        Some(top) if top != self.document_node() => self.node_value(top),
                        _ => Value::Document,
                    }
                }
            }
            ("sheet", Access::Get) => self.style_sheet_of(node),
            ("disabled", Access::Get) if self.owns_style_sheet(node) => {
                Value::Bool(self.document.borrow().sheet_owner_disabled(node))
            }
            ("disabled", Access::Set) if self.owns_style_sheet(node) => {
                let mut document = self.document.borrow_mut();
                if document.element(node).is_some_and(|el| el.name == "style") {
                    document.set_sheet_disabled(node, first.truthy());
                } else if first.truthy() {
                    document.set_attribute(node, "disabled", String::new());
                } else {
                    document.remove_attribute(node, "disabled");
                }
                Value::Undefined
            }
            ("fonts", Access::Get) if on_document => self.with_realm(0, Self::font_set),
            ("requestFullscreen", Access::Call) => self.request_fullscreen(node)?,
            ("requestPointerLock", Access::Call) => self.request_pointer_lock(node),
            ("exitPointerLock", Access::Call) if on_document => {
                self.schedule_native_task(Native::UnlockPointer);
                Value::Undefined
            }
            ("pointerLockElement", Access::Get) => {
                let element = self
                    .pointer_lock_element()
                    .and_then(|element| self.seen_from(node, element));
                self.optional_node(element)
            }
            ("hasStorageAccess", Access::Call) if on_document => {
                Value::Promise(self.ask_storage_access(false))
            }
            ("requestStorageAccess", Access::Call) if on_document => {
                Value::Promise(self.ask_storage_access(true))
            }
            ("exitFullscreen", Access::Call) if on_document => {
                if self.leave_fullscreen()? {
                    Value::Promise(self.fulfilled_promise(Value::Undefined))
                } else {
                    Value::Promise(self.rejected_promise("Document not active"))
                }
            }
            ("pictureInPictureEnabled", Access::Get) if on_document => {
                Value::Bool(self.picture_in_picture_enabled())
            }
            ("pictureInPictureElement", Access::Get) => {
                let element = self
                    .picture_in_picture_element()
                    .and_then(|element| self.seen_from(node, element));
                self.optional_node(element)
            }
            ("exitPictureInPicture", Access::Call) if on_document => {
                self.exit_picture_in_picture()?
            }
            ("timeline", Access::Get) if on_document => self.document_timeline(),
            ("fullscreenElement", Access::Get) => {
                let element =
                    (self.fullscreen_element).and_then(|element| self.seen_from(node, element));
                self.optional_node(element)
            }
            ("fullscreenEnabled", Access::Get) if on_document => Value::Bool(true),
            ("fullscreen", Access::Get) if on_document => {
                Value::Bool(self.fullscreen_element.is_some())
            }
            ("styleSheets", Access::Get) => self.style_sheets_of(node),
            ("adoptedStyleSheets", Access::Get) => self.adopted_sheets_value(node),
            ("adoptedStyleSheets", Access::Set) => {
                self.set_adopted_sheets(node, first.clone())?;
                Value::Undefined
            }
            ("doctype", Access::Get) => {
                if !on_document {
                    return Err(self.type_error("Illegal invocation"));
                }
                let doctype = self.document.borrow().doctype_of(node);
                self.optional_node(doctype)
            }
            ("getSelection", Access::Call) if parsed_document => self
                .frame_of_node(node)
                .and_then(|owner| self.frame_windows.get(&owner))
                .map_or(Value::Null, |frame| {
                    Value::Selection(frame.selection.clone())
                }),
            ("documentElement", Access::Get) if parsed_document => {
                let element = self.document.borrow().document_element_of(node);
                self.optional_node(element)
            }
            ("getElementById", Access::Call) if parsed_document => {
                let id = self.coerce_string(first.clone())?;
                let found = {
                    let document = self.document.borrow();
                    document.descendants(node).find(|&candidate| {
                        document
                            .element(candidate)
                            .is_some_and(|element| element.attr("id") == Some(id.as_str()))
                    })
                };
                self.optional_node(found)
            }
            ("textContent", Access::Get) if on_document => Value::Null,
            ("nodeValue", Access::Get) if self.document.borrow().character_data(node).is_none() => {
                Value::Null
            }
            ("length", Access::Set) => {
                let count = self.coerce_uint32(first.clone())?;
                self.set_option_count(node, count)?;
                Value::Undefined
            }
            ("length", Access::Get) if let Some(options) = self.indexed_options(node) => {
                Value::Number(options.len() as f64)
            }
            ("length", Access::Get) if self.document.borrow().form_controls(node).is_some() => {
                Value::Number(self.form_listed(node, true).unwrap_or_default().len() as f64)
            }
            ("length", Access::Get) => Value::Number(super::strings::utf16_length(
                self.document
                    .borrow()
                    .character_data(node)
                    .unwrap_or_default(),
            ) as f64),
            ("wholeText", Access::Get) => {
                let document = self.document.borrow();
                let siblings = document
                    .parent(node)
                    .map(|parent| document.children(parent).to_vec())
                    .unwrap_or_else(|| vec![node]);
                let index = siblings
                    .iter()
                    .position(|&sibling| sibling == node)
                    .unwrap_or(0);
                let start = siblings[..index]
                    .iter()
                    .rposition(|&sibling| !document.is_text(sibling))
                    .map_or(0, |position| position + 1);
                let end = siblings[index..]
                    .iter()
                    .position(|&sibling| !document.is_text(sibling))
                    .map_or(siblings.len(), |position| index + position);
                Value::String(
                    siblings[start..end]
                        .iter()
                        .filter_map(|&sibling| document.text(sibling))
                        .collect::<String>()
                        .into(),
                )
            }
            ("innerText", Access::Get) => Value::String(self.rendered_text(node).into()),
            ("innerText", Access::Set) => {
                let text = self.coerce_string(first.clone())?;
                if self.document.borrow().element(node).is_some() {
                    self.set_inner_text(node, &text)?;
                } else {
                    self.set_element_text_content(handle, text)?;
                }
                Value::Undefined
            }
            ("outerText", Access::Get) => Value::String(self.rendered_text(node).into()),
            ("outerText", Access::Set) => {
                let text = self.coerce_string(first.clone())?;
                self.set_outer_text(node, &text)?;
                Value::Undefined
            }
            ("attributes", Access::Get) => self.attributes_object(handle),
            ("content", Access::Get) => {
                let content = self.document.borrow_mut().ensure_template_content(node);
                self.optional_node(content)
            }
            ("body", Access::Get) => {
                let body = self.document.borrow().body_of(node);
                self.optional_node(body)
            }
            ("body", Access::Set) => {
                let given = self.node_object_id(first);
                let name = given
                    .and_then(|given| self.with_element(given, |element| element.name.clone()));
                let failed = "Failed to set the 'body' property on 'Document'";
                let given = match (given, name.as_deref()) {
                    (Some(given), Some("body" | "frameset")) => given,
                    (Some(_), Some(name)) => {
                        let name = name.to_ascii_uppercase();
                        return Err(self.throw_value(dom_exception(
                            "HierarchyRequestError",
                            &format!("{failed}: The new body element is of type '{name}'. It must be either a 'BODY' or 'FRAMESET' element."),
                        )));
                    }
                    _ => {
                        return Err(self.throw_value(dom_exception(
                            "HierarchyRequestError",
                            &format!("{failed}: The 1st argument provided is either null, or an invalid HTMLElement object."),
                        )));
                    }
                };
                let (old, root) = {
                    let document = self.document.borrow();
                    (document.body_of(node), document.document_element_of(node))
                };
                match (old, root) {
                    (Some(old), _) if old == given => {}
                    (Some(old), Some(root)) => {
                        self.replace_node(root, given, old)?;
                    }
                    (None, Some(root)) => {
                        self.insert_node(root, given, None)?;
                    }
                    (_, None) => {
                        return Err(self.throw_value(dom_exception(
                            "HierarchyRequestError",
                            &format!("{failed}: No document element exists."),
                        )));
                    }
                }
                Value::Undefined
            }
            ("head", Access::Get) => {
                let head = self.document.borrow().head_of(node);
                self.optional_node(head)
            }
            ("title", Access::Get) if on_document => Value::String(
                self.document
                    .borrow()
                    .title_of(node)
                    .unwrap_or_default()
                    .into(),
            ),
            ("designMode", Access::Get) => {
                let on = self.design_documents.contains(&node);
                Value::String(if on { "on" } else { "off" }.into())
            }
            ("designMode", Access::Set) => {
                let mode = self.coerce_string(first.clone())?;
                if mode.eq_ignore_ascii_case("on") {
                    self.design_documents.insert(node);
                } else if mode.eq_ignore_ascii_case("off") {
                    self.design_documents.remove(&node);
                    let body = self.document.borrow().body_of(node);
                    let frame = self.frame_of_node(node);
                    let left = body.filter(|&body| {
                        self.focused_element == Some(body) && !self.is_focusable(body)
                    });
                    if left.is_some() {
                        self.change_focus(frame, None)?;
                    }
                }
                Value::Undefined
            }
            ("title", Access::Set) if on_document => {
                let title = self.coerce_string(first.clone())?;
                let existing = self.document.borrow().title_element(node);
                let element = match existing {
                    Some(element) => element,
                    None => {
                        let (parent, created, before) = {
                            let mut document = self.document.borrow_mut();
                            if let Some(svg) = document.svg_document_root(node) {
                                let created = document.create_element_ns(Namespace::Svg, "title");
                                (svg, created, document.children(svg).first().copied())
                            } else if let Some(head) = document.head_of(node)
                                && document
                                    .element(head)
                                    .is_some_and(|e| e.namespace == Namespace::Html)
                            {
                                (head, document.create_element("title"), None)
                            } else {
                                return Ok(Some(Value::Undefined));
                            }
                        };
                        self.insert_node(parent, created, before)?;
                        created
                    }
                };
                let element = self.node_handle(element);
                self.set_element_text_content(&element, title)?;
                Value::Undefined
            }
            ("defaultView", Access::Get) if parsed_document => self.document_view(node),
            ("defaultView", Access::Get) => Value::Window,
            ("readyState", Access::Get) => Value::String(
                if parsed_document {
                    self.frame_readiness(node)
                } else {
                    self.ready_state.get()
                }
                .into(),
            ),
            ("domain", Access::Get) => {
                let loc = self.location.borrow();
                let host = loc.host();
                let hostname = host.split_once(':').map_or(host, |(h, _)| h);
                Value::String(hostname.into())
            }
            // a document keeps its own origin, whatever part of its host it names
            ("domain", Access::Set) => {
                let domain = self.coerce_string(first.clone())?.to_ascii_lowercase();
                let host = {
                    let location = self.location.borrow();
                    let host = location.host();
                    host.split_once(':')
                        .map_or(host, |(name, _)| name)
                        .to_string()
                };
                let holds = host == domain
                    || host.strip_suffix(&domain).is_some_and(|rest| {
                        rest.ends_with('.')
                            && domain.contains('.')
                            && host.parse::<std::net::Ipv4Addr>().is_err()
                    });
                if !holds {
                    return Err(self.throw_value(dom_exception(
                        "SecurityError",
                        &format!("Failed to set the 'domain' property on 'Document': '{domain}' is not a suffix of '{host}'."),
                    )));
                }
                Value::Undefined
            }
            // a document in no window is never seen
            ("visibilityState", Access::Get)
                if parsed_document && self.frame_of_node(node).is_none() =>
            {
                Value::String("hidden".into())
            }
            ("hidden", Access::Get) if parsed_document && self.frame_of_node(node).is_none() => {
                Value::Bool(true)
            }
            ("visibilityState", Access::Get) => {
                Value::String(if self.visible { "visible" } else { "hidden" }.into())
            }
            ("hidden", Access::Get) => Value::Bool(!self.visible),
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_dom_element_attrs_and_queries_native(
        &mut self,
        member: DomMember,
        handle: &ElementHandle,
        arguments: &[Value],
        first: &Value,
        second: &Value,
        on_document: bool,
    ) -> Result<Option<Value>, ScriptError> {
        let node = handle.id;
        let value = match (member.name(), member.access) {
            ("width" | "height", access)
                if self
                    .document
                    .borrow()
                    .element(node)
                    .is_some_and(|element| element.name == "img") =>
            {
                let horizontal = member.name() == "width";
                if access == Access::Set {
                    let size = self.coerce_uint32(first.clone())?;
                    self.set_element_attribute(handle, member.name(), size.to_string());
                    return Ok(Some(Value::Undefined));
                }
                // the rendered size, else the attribute, else the picture's own
                let sizes = self.in_frame(node, |rt| rt.box_sizes(node));
                let sizes = sizes.unwrap_or_else(|| self.box_sizes(node));
                let rendered = sizes.map(|(_, content)| {
                    if horizontal {
                        content.width
                    } else {
                        content.height
                    }
                });
                let attribute = self
                    .document
                    .borrow()
                    .attribute(node, member.name())
                    .and_then(|value| value.trim().parse::<u32>().ok());
                match (rendered, attribute) {
                    (Some(size), _) => Value::Number(f64::from(size.round().max(0.0) as u32)),
                    (None, Some(size)) => Value::Number(f64::from(size)),
                    (None, None) => self.image_member(
                        node,
                        if horizontal {
                            "naturalWidth"
                        } else {
                            "naturalHeight"
                        },
                    ),
                }
            }
            ("width" | "height", Access::Get) => {
                self.canvas_element_member(handle, member.name(), None)?
            }
            ("width" | "height", Access::Set) => {
                self.canvas_element_member(handle, member.name(), Some(first.clone()))?
            }
            ("setPointerCapture" | "releasePointerCapture" | "hasPointerCapture", Access::Call) => {
                self.pointer_capture_member(node, member.name(), first.clone())?
            }
            ("popover" | "popoverTargetAction", _)
            | ("showPopover" | "hidePopover" | "togglePopover", Access::Call) => {
                self.popover_member(handle, member.name(), member.access, first.clone())?
            }
            ("command", Access::Get) => Value::String(self.button_command(node).into()),
            ("command", _) => {
                let value = self.coerce_string(first.clone())?;
                self.set_element_attribute(handle, "command", value);
                Value::Undefined
            }
            ("returnValue" | "closedBy", _)
            | ("show" | "showModal" | "close" | "requestClose", Access::Call) => {
                self.dialog_member(handle, member.name(), member.access, first.clone())?
            }
            ("transferControlToOffscreen", Access::Call) => self.transfer_control(node)?,
            ("toDataURL" | "toBlob", Access::Call) => {
                self.export_canvas(node, member.name(), arguments)?
            }
            ("naturalWidth" | "naturalHeight" | "complete" | "currentSrc", Access::Get)
            | ("decode", Access::Call) => self.image_member(node, member.name()),
            ("crossOrigin", Access::Get) => {
                match self.document.borrow().attribute(node, "crossorigin") {
                    None => Value::Null,
                    Some(mode) if mode.eq_ignore_ascii_case("use-credentials") => {
                        Value::String("use-credentials".into())
                    }
                    Some(_) => Value::String("anonymous".into()),
                }
            }
            ("crossOrigin", Access::Set) => {
                if matches!(first, Value::Null) {
                    self.remove_element_attribute(handle, "crossorigin");
                } else {
                    let mode = self.coerce_string(first.clone())?;
                    self.set_element_attribute(handle, "crossorigin", mode);
                }
                Value::Undefined
            }
            ("decoding" | "loading" | "as", Access::Get) => {
                let (keywords, default): (&[&str], &str) = match member.name() {
                    "decoding" => (&["sync", "async", "auto"], "auto"),
                    "loading" => (&["lazy", "eager"], "eager"),
                    // the request destinations a link's as can name
                    _ => (
                        &[
                            "fetch",
                            "audio",
                            "audioworklet",
                            "document",
                            "embed",
                            "font",
                            "frame",
                            "iframe",
                            "image",
                            "json",
                            "manifest",
                            "object",
                            "paintworklet",
                            "report",
                            "script",
                            "serviceworker",
                            "sharedworker",
                            "style",
                            "track",
                            "video",
                            "webidentity",
                            "worker",
                            "xslt",
                        ],
                        "",
                    ),
                };
                let document = self.document.borrow();
                let keyword = document
                    .attribute(node, member.name())
                    .and_then(|value| {
                        keywords
                            .iter()
                            .find(|keyword| keyword.eq_ignore_ascii_case(value))
                    })
                    .copied()
                    .unwrap_or(default);
                Value::String(keyword.into())
            }
            ("decoding" | "loading" | "as", Access::Set) => {
                let keyword = self.coerce_string(first.clone())?;
                self.set_element_attribute(handle, member.name(), keyword);
                Value::Undefined
            }
            ("hasAttribute", Access::Call) => {
                let name = self.coerce_string(first.clone())?;
                Value::Bool(self.document.borrow().attribute(node, &name).is_some())
            }
            ("hasAttributes", Access::Call) => Value::Bool(
                self.document
                    .borrow()
                    .element(node)
                    .is_some_and(|element| !element.attrs.is_empty()),
            ),
            ("getAttributeNames", Access::Call) => {
                let names = self
                    .document
                    .borrow()
                    .element(node)
                    .map(|element| element.attrs.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                Self::new_array(
                    names
                        .into_iter()
                        .map(|name| Value::String(name.into()))
                        .collect(),
                )
            }
            ("toggleAttribute", Access::Call) => {
                let name = self.coerce_string(first.clone())?;
                self.check_attribute_name("toggleAttribute", &name)?;
                let present = self.document.borrow().attribute(node, &name).is_some();
                let enabled = match second {
                    Value::Undefined => !present,
                    force => force.truthy(),
                };
                if enabled && !present {
                    self.set_element_attribute(handle, &name, String::new());
                } else if !enabled && present {
                    self.remove_element_attribute(handle, &name);
                }
                Value::Bool(enabled)
            }
            ("matches" | "webkitMatchesSelector", Access::Call) => {
                let source = self.coerce_string(first.clone())?;
                let selectors = crate::css::with_exact_names(self.is_xml(node), || {
                    self.selector_list(&source)
                })?;
                let state = self.query_state(&source);
                Value::Bool(crate::css::with_scope_root(node, || {
                    self.document
                        .borrow()
                        .matches_selectors_in(node, &selectors, &state)
                }))
            }
            ("closest", Access::Call) => {
                let source = self.coerce_string(first.clone())?;
                let selectors = crate::css::with_exact_names(self.is_xml(node), || {
                    self.selector_list(&source)
                })?;
                let state = self.query_state(&source);
                let found = crate::css::with_scope_root(node, || {
                    let document = self.document.borrow();
                    std::iter::once(node)
                        .chain(document.ancestors(node))
                        .find(|&candidate| {
                            document.matches_selectors_in(candidate, &selectors, &state)
                        })
                });
                self.optional_node(found)
            }
            ("getElementsByTagName", Access::Call) => {
                let name = self.coerce_string(first.clone())?;
                Value::NodeList(self.kept_list(LiveQuery::TagName(node, name)))
            }
            ("getElementsByTagNameNS", Access::Call) => {
                let namespace = match first {
                    Value::Undefined | Value::Null => String::new(),
                    value => self.coerce_string(value.clone())?,
                };
                let local = self.coerce_string(second.clone())?;
                Value::NodeList(self.kept_list(LiveQuery::TagNameNs(node, namespace, local)))
            }
            ("getElementsByClassName", Access::Call) => {
                let names = self.coerce_string(first.clone())?;
                let classes = names.split_ascii_whitespace().map(String::from).collect();
                Value::NodeList(self.kept_list(LiveQuery::ClassNames(node, classes)))
            }
            ("getElementById", Access::Call) if !on_document => {
                let id = self.coerce_string(first.clone())?;
                let found = {
                    let document = self.document.borrow();
                    document
                        .descendants(node)
                        .find(|&candidate| document.attribute(candidate, "id") == Some(id.as_str()))
                };
                self.optional_node(found)
            }
            ("contains", Access::Call) => match self.node_object_id(first) {
                Some(other) => {
                    Value::Bool(self.document.borrow().is_inclusive_ancestor(node, other))
                }
                None if matches!(first, Value::Null | Value::Undefined) => Value::Bool(false),
                None => {
                    return Err(self.type_error(
                        "Failed to execute 'contains' on 'Node': parameter 1 is not of type 'Node'.",
                    ));
                }
            },
            ("isSameNode", Access::Call) => Value::Bool(self.node_object_id(first) == Some(node)),
            ("lookupNamespaceURI", Access::Call) => {
                let prefix = match first {
                    Value::Undefined | Value::Null => None,
                    value => {
                        Some(self.coerce_string(value.clone())?).filter(|prefix| !prefix.is_empty())
                    }
                };
                self.lookup_namespace(node, prefix.as_deref())
            }
            ("lookupPrefix" | "isDefaultNamespace", Access::Call) => {
                let namespace = match first {
                    Value::Undefined | Value::Null => None,
                    value => Some(self.coerce_string(value.clone())?).filter(|uri| !uri.is_empty()),
                };
                if member.name() == "lookupPrefix" {
                    namespace.map_or(Value::Null, |uri| self.lookup_prefix(node, &uri))
                } else {
                    let default = match self.lookup_namespace(node, None) {
                        Value::String(uri) => Some(uri.to_string()),
                        _ => None,
                    };
                    Value::Bool(default == namespace)
                }
            }
            ("evaluate", Access::Call) if on_document => self.call_xpath_evaluator(
                super::xpath::XPathMember::Evaluate,
                arguments,
                "Document",
            )?,
            ("createExpression", Access::Call) if on_document => self.call_xpath_evaluator(
                super::xpath::XPathMember::CreateExpression,
                arguments,
                "Document",
            )?,
            ("createNSResolver", Access::Call) if on_document => first.clone(),
            ("isEqualNode", Access::Call) => match self.node_object_id(first) {
                Some(other) => Value::Bool(self.with_xml(|view| equal_nodes(view, node, other))),
                None => Value::Bool(false),
            },
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_dom_mutations_and_doc_props_native(
        &mut self,
        member: DomMember,
        handle: &ElementHandle,
        arguments: &[Value],
        first: &Value,
        second: &Value,
        on_document: bool,
    ) -> Result<Option<Value>, ScriptError> {
        let node = handle.id;
        let value = match (member.name(), member.access) {
            ("getRootNode", Access::Call) => {
                let composed = if super::operations::is_primitive(first) {
                    false
                } else {
                    self.get_property(first, "composed")?.truthy()
                };
                let document = self.document.borrow();
                let root = if composed {
                    document.shadow_including_root(node)
                } else {
                    document.tree_root(node)
                };
                drop(document);
                self.node_value(root)
            }
            ("compareDocumentPosition", Access::Call) => {
                if matches!(first, Value::Object(_)) {
                    let this = self.node_value(node);
                    return self.compare_attributes(&this, first).map(Some);
                }
                let Some(other) = self.node_object_id(first) else {
                    return Err(self.type_error(
                        "Failed to execute 'compareDocumentPosition' on 'Node': parameter 1 is not of type 'Node'.",
                    ));
                };
                Value::Number(f64::from(document_position(
                    &self.document.borrow(),
                    node,
                    other,
                )))
            }
            ("replaceChild", Access::Call) => {
                let child = self.node_argument(arguments, 0, "replaceChild")?;
                let old = self.node_argument(arguments, 1, "replaceChild")?;
                if self.document.borrow().parent(old) != Some(node) {
                    let checked = self.document.borrow().validate_insertion(node, child, None);
                    if let Err(error @ crate::dom::DomError::HierarchyRequest) = checked {
                        return Err(self.dom_error(error));
                    }
                    return Err(self.throw_value(dom_exception(
                        "NotFoundError",
                        "The node to be replaced is not a child of this node.",
                    )));
                }
                self.replace_node(node, child, old)?;
                self.node_value(old)
            }
            ("insertAdjacentElement", Access::Call) | ("insertAdjacentText", Access::Call) => {
                let position = self.coerce_string(first.clone())?.to_ascii_lowercase();
                let inserted = if member.name() == "insertAdjacentText" {
                    let text = self.coerce_string(second.clone())?;
                    self.document.borrow_mut().create_text(text)
                } else {
                    self.node_argument(arguments, 1, "insertAdjacentElement")?
                };
                let (parent, reference) = {
                    let document = self.document.borrow();
                    match position.as_str() {
                        "beforebegin" => (document.parent(node), Some(node)),
                        "afterbegin" => (Some(node), document.children(node).first().copied()),
                        "beforeend" => (Some(node), None),
                        "afterend" => (document.parent(node), document.sibling(node, true)),
                        _ => {
                            drop(document);
                            return Err(self.throw_value(dom_exception(
                                "SyntaxError",
                                &format!("The value provided ('{position}') is not one of 'beforeBegin', 'afterBegin', 'beforeEnd', or 'afterEnd'."),
                            )));
                        }
                    }
                };
                match parent {
                    Some(parent) => {
                        self.insert_node(parent, inserted, reference)?;
                        if member.name() == "insertAdjacentText" {
                            Value::Undefined
                        } else {
                            self.node_value(inserted)
                        }
                    }
                    None => Value::Null,
                }
            }
            ("createElement", Access::Call) if self.xml_documents.contains_key(&node) => {
                let name = self.coerce_string(first.clone())?;
                if !super::valid_element_local_name(&name) {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        &format!("Failed to execute 'createElement' on 'Document': The tag name provided ('{name}') is not a valid name."),
                    )));
                }
                let namespace = (self.xml_documents[&node].mime == "application/xhtml+xml")
                    .then_some(super::xml::XHTML);
                let created = self.create_xml_element(namespace, None, &name);
                self.node_value(created)
            }
            ("createElementNS", Access::Call) => {
                let namespace = match first {
                    Value::Null | Value::Undefined => None,
                    uri => Some(self.coerce_string(uri.clone())?).filter(|uri| !uri.is_empty()),
                };
                let qualified = self.coerce_string(second.clone())?;
                let (prefix, local) = super::xml::split_name(&qualified);
                self.check_qualified_name(
                    "Failed to execute 'createElementNS' on 'Document'",
                    namespace.as_deref(),
                    &qualified,
                )?;
                let created = match namespace.as_deref().and_then(Namespace::from_uri) {
                    Some(known) if self.plain_element(node, known, &qualified) => {
                        let created = self.document.borrow_mut().create_element_ns(known, local);
                        self.note_created(created);
                        created
                    }
                    _ => self.create_xml_element(namespace.as_deref(), prefix, local),
                };
                self.node_value(created)
            }
            ("createCDATASection", Access::Call) => {
                if !self.xml_documents.contains_key(&node) {
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        "Failed to execute 'createCDATASection' on 'Document': This operation is not supported for HTML documents.",
                    )));
                }
                let data = self.coerce_string(first.clone())?;
                if data.contains("]]>") {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        "Failed to execute 'createCDATASection' on 'Document': String cannot contain ']]>' since that is the end delimiter of a CData section.",
                    )));
                }
                self.create_marked(data, super::xml::XmlNode::Cdata)
            }
            ("createProcessingInstruction", Access::Call) => {
                let target = self.coerce_string(first.clone())?;
                let data = self.coerce_string(second.clone())?;
                let reason = if !super::xml::is_name(&target) {
                    format!("The target provided ('{target}') is not a valid name.")
                } else if data.contains("?>") {
                    format!("The data provided ('{data}') contains '?>'.")
                } else {
                    let extra = super::xml::XmlNode::Instruction(target);
                    return Ok(Some(self.create_marked(data, extra)));
                };
                return Err(self.throw_value(dom_exception(
                    "InvalidCharacterError",
                    &format!(
                        "Failed to execute 'createProcessingInstruction' on 'Document': {reason}"
                    ),
                )));
            }
            ("target", Access::Get)
                if matches!(
                    self.xml_nodes.get(&node),
                    Some(super::xml::XmlNode::Instruction(_))
                ) =>
            {
                self.xml_node_name(node)
                    .map_or(Value::Null, |target| Value::String(target.into()))
            }
            ("createComment", Access::Call) => {
                let data = self.coerce_string(first.clone())?;
                let created = self.document.borrow_mut().create_comment(data);
                self.node_value(created)
            }
            ("elementsFromPoint", Access::Call) => {
                let (x, y) = self.point_arguments("elementsFromPoint", first, second)?;
                let elements =
                    match self.in_frame(node, |runtime| runtime.elements_from_point(x, y)) {
                        Some(elements) => elements,
                        None => self.elements_from_point(x, y),
                    };
                // the document sees a node inside a shadow tree as its host
                Self::new_array(
                    elements
                        .into_iter()
                        .map(|found| {
                            self.node_value(self.retarget(found, ListenerTarget::Node(node)))
                        })
                        .collect(),
                )
            }
            ("checkVisibility", Access::Call) => Value::Bool(self.check_visibility(node, first)?),
            (name, access) if name == "role" || name.starts_with("aria") => {
                let attribute = match name {
                    "role" => "role".to_string(),
                    _ => format!("aria-{}", name[4..].to_ascii_lowercase()),
                };
                match access {
                    Access::Get => self
                        .document
                        .borrow()
                        .attribute(node, &attribute)
                        .map_or(Value::Null, |value| Value::String(value.into())),
                    _ => {
                        if matches!(first, Value::Null) {
                            self.remove_element_attribute(handle, &attribute);
                        } else {
                            let value = self.coerce_string(first.clone())?;
                            self.set_element_attribute(handle, &attribute, value);
                        }
                        Value::Undefined
                    }
                }
            }
            ("getAttributeNS" | "hasAttributeNS" | "removeAttributeNS", Access::Call) => {
                let found = self.find_attribute_ns(node, arguments)?;
                match member.name() {
                    "getAttributeNS" => found
                        .and_then(|name| {
                            self.document
                                .borrow()
                                .attribute(node, &name)
                                .map(String::from)
                        })
                        .map_or(Value::Null, |value| Value::String(value.into())),
                    "hasAttributeNS" => Value::Bool(found.is_some()),
                    _ => {
                        if let Some(name) = found {
                            self.remove_element_attribute(handle, &name);
                        }
                        Value::Undefined
                    }
                }
            }
            ("setAttributeNS", Access::Call) => {
                let name = self.coerce_string(second.clone())?;
                let value =
                    self.coerce_string(arguments.get(2).cloned().unwrap_or(Value::Undefined))?;
                let namespace = match first {
                    Value::Null | Value::Undefined => None,
                    other => Some(self.coerce_string(other.clone())?).filter(|uri| !uri.is_empty()),
                };
                let failed = "Failed to execute 'setAttributeNS' on 'Element'";
                self.check_attribute_qualified_name(failed, namespace.as_deref(), &name)?;
                self.set_element_attribute(handle, &name, value);
                Value::Undefined
            }
            ("getHTML", Access::Call) => match self.markup_with_shadows(node, first)? {
                Some(markup) => Value::String(markup.into()),
                None if self.document.borrow().shadow_host(node).is_some() => {
                    Value::String(self.document.borrow().inner_html(node).into())
                }
                None => self.member(Value::Element(handle.clone()), "innerHTML")?,
            },
            ("baseURI", Access::Get) => match self.node_base(node) {
                Some(base) => Value::String(base.to_string().into()),
                None => Value::String(self.location.borrow().to_string().into()),
            },
            ("URL" | "documentURI", Access::Get) if on_document && node != self.document_node() => {
                self.parsed_document_url(node)
            }
            ("URL" | "documentURI", Access::Get) => {
                Value::String(self.location.borrow().to_string().into())
            }
            ("characterSet" | "charset" | "inputEncoding", Access::Get) => {
                Value::String(self.document.borrow().encoding(node).name().into())
            }
            ("contentType", Access::Get) => Value::String(match self.xml_documents.get(&node) {
                Some(facts) => facts.mime.as_str().into(),
                None => {
                    let document = self.document.borrow();
                    document.content_type(node).unwrap_or("text/html").into()
                }
            }),
            ("compatMode", Access::Get) => {
                let quirks = self.document.borrow().is_quirky(node);
                Value::String(if quirks { "BackCompat" } else { "CSS1Compat" }.into())
            }
            ("implementation", Access::Get) => self.dom_implementation_object(),
            ("referrer", Access::Get) => Value::String(self.referrer_text(node).into()),
            ("lastModified", Access::Get) => {
                Value::String(self.last_modified_text(node == self.document_node()).into())
            }
            ("prerendering" | "wasDiscarded", Access::Get) => Value::Bool(false),
            ("xmlStandalone", Access::Get) => Value::Bool(
                self.xml_documents
                    .get(&node)
                    .is_some_and(|facts| facts.standalone == Some(true)),
            ),
            ("xmlEncoding", Access::Get) => self
                .xml_documents
                .get(&node)
                .and_then(|facts| facts.encoding.as_deref())
                .map_or(Value::Null, |encoding| Value::String(encoding.into())),
            ("xmlVersion", Access::Get) => {
                self.xml_documents.get(&node).map_or(Value::Null, |facts| {
                    Value::String(facts.version.as_deref().unwrap_or("1.0").into())
                })
            }
            ("rootElement", Access::Get) => {
                let root = self
                    .document
                    .borrow()
                    .children(node)
                    .iter()
                    .copied()
                    .find(|&child| {
                        self.document
                            .borrow()
                            .element(child)
                            .is_some_and(|element| element.name == "svg")
                    });
                self.optional_node(root)
            }
            ("location", Access::Get) if on_document && node != self.document_node() => {
                let view = self.document_view(node);
                if matches!(view, Value::Null) {
                    Value::Null
                } else {
                    self.get_property(&view, "location")?
                }
            }
            ("location", Access::Get) if on_document => self.member(Value::Window, "location")?,
            ("scrollingElement", Access::Get) => {
                let element = self.scrolling_element(node);
                self.optional_node(element)
            }
            ("dir", _) if on_document => {
                let root = self.document.borrow().document_element_of(node);
                match (root, member.access) {
                    (Some(root), Access::Set) => {
                        let value = self.coerce_string(first.clone())?;
                        let root = self.node_handle(root);
                        self.set_element_attribute(&root, "dir", value);
                        Value::Undefined
                    }
                    (Some(root), _) => Value::String(
                        self.document
                            .borrow()
                            .attribute(root, "dir")
                            .map(str::to_ascii_lowercase)
                            .filter(|dir| matches!(dir.as_str(), "ltr" | "rtl" | "auto"))
                            .unwrap_or_default()
                            .into(),
                    ),
                    _ => Value::String("".into()),
                }
            }
            ("cookie", Access::Get) => Value::String(self.document_cookie().into()),
            ("cookie", Access::Set) => {
                let text = self.coerce_string(first.clone())?;
                self.set_document_cookie(&text);
                Value::Undefined
            }
            (
                "all" | "forms" | "images" | "links" | "scripts" | "embeds" | "plugins" | "anchors"
                | "applets",
                Access::Get,
            ) if on_document => Value::NodeList(self.kept_list(LiveQuery::DocumentMember(
                node,
                match member.name() {
                    "plugins" => "embeds",
                    name => name,
                },
            ))),
            ("getElementsByName", Access::Call) => {
                let name = self.coerce_string(first.clone())?;
                Value::NodeList(self.kept_list(LiveQuery::Name(node, name)))
            }
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_dom_forms_shadow_and_misc_native(
        &mut self,
        member: DomMember,
        handle: &ElementHandle,
        arguments: &[Value],
        first: &Value,
        second: &Value,
        on_document: bool,
    ) -> Result<Option<Value>, ScriptError> {
        let node = handle.id;
        let value = match (member.name(), member.access) {
            ("hasFocus", Access::Call) => {
                Value::Bool(self.visible && self.window_focused && self.has_focus(node))
            }
            // an enumerated attribute that reads as one of its keywords or as nothing
            ("shadowRootMode", Access::Get) => {
                let mode = self
                    .document
                    .borrow()
                    .attribute(node, "shadowrootmode")
                    .map(str::to_ascii_lowercase);
                Value::String(match mode.as_deref() {
                    Some(mode @ ("open" | "closed")) => mode.into(),
                    _ => "".into(),
                })
            }
            ("shadowRootMode", Access::Set) => {
                let mode = self.coerce_string(first.clone())?;
                self.set_element_attribute(handle, "shadowrootmode", mode);
                Value::Undefined
            }
            ("nonce", Access::Get) => {
                Value::String(self.element_nonce(node).unwrap_or_default().into())
            }
            ("nonce", Access::Set) => {
                let nonce = self.coerce_string(first.clone())?;
                let attribute = self
                    .document
                    .borrow()
                    .attribute(node, "nonce")
                    .map(str::to_string);
                self.nonces.insert(node, (nonce, attribute));
                Value::Undefined
            }
            // the tab key stops at an editing host all the same
            ("tabIndex", Access::Get)
                if self.is_editing_host(node)
                    && self.document.borrow().attribute(node, "tabindex").is_none() =>
            {
                Value::Number(-1.0)
            }
            ("tabIndex", Access::Get) => Value::Number(f64::from(self.tab_index(node))),
            ("tabIndex", Access::Set) => {
                let index = super::operations::to_int32_number(self.coerce_number(first.clone())?);
                self.set_element_attribute(handle, "tabindex", index.to_string());
                Value::Undefined
            }
            ("draggable" | "spellcheck" | "translate", Access::Set) => {
                let on = first.truthy();
                let value = match (member.name(), on) {
                    ("translate", true) => "yes",
                    ("translate", false) => "no",
                    (_, true) => "true",
                    (_, false) => "false",
                };
                self.set_element_attribute(handle, member.name(), value.to_string());
                Value::Undefined
            }
            ("draggable", Access::Get) => {
                let document = self.document.borrow();
                Value::Bool(match document.attribute(node, "draggable") {
                    Some(value) if value.eq_ignore_ascii_case("true") => true,
                    Some(value) if value.eq_ignore_ascii_case("false") => false,
                    _ => document.element(node).is_some_and(|element| {
                        element.name == "img"
                            || (matches!(element.name.as_str(), "a" | "area")
                                && element.attr("href").is_some())
                    }),
                })
            }
            ("spellcheck" | "translate", Access::Get) => {
                let (on, off) = match member.name() {
                    "spellcheck" => (["", "true"], "false"),
                    _ => (["", "yes"], "no"),
                };
                let document = self.document.borrow();
                let inherited = std::iter::once(node)
                    .chain(document.ancestors(node))
                    .find_map(|ancestor| {
                        let value = document.attribute(ancestor, member.name())?;
                        if on.iter().any(|keyword| value.eq_ignore_ascii_case(keyword)) {
                            Some(true)
                        } else if value.eq_ignore_ascii_case(off) {
                            Some(false)
                        } else {
                            None
                        }
                    });
                Value::Bool(inherited.unwrap_or(true))
            }
            ("contentEditable", Access::Get) => Value::String(
                content_editable_state(self.document.borrow().attribute(node, "contenteditable"))
                    .unwrap_or("inherit")
                    .into(),
            ),
            ("contentEditable", Access::Set) => {
                let value = self.coerce_string(first.clone())?.to_ascii_lowercase();
                match value.as_str() {
                    "inherit" => {
                        self.remove_element_attribute(handle, "contenteditable");
                    }
                    "true" | "false" | "plaintext-only" => {
                        self.set_element_attribute(handle, "contenteditable", value);
                    }
                    _ => {
                        return Err(self.throw_value(dom_exception(
                            "SyntaxError",
                            "The value provided is not one of 'true', 'false', 'plaintext-only', or 'inherit'.",
                        )));
                    }
                }
                Value::Undefined
            }
            ("isContentEditable", Access::Get) => {
                let document = self.document.borrow();
                let state = std::iter::once(node)
                    .chain(document.ancestors(node))
                    .find_map(|ancestor| {
                        content_editable_state(document.attribute(ancestor, "contenteditable"))
                    });
                Value::Bool(
                    state.is_some_and(|state| state != "false") || self.in_design_mode(node),
                )
            }
            (
                "origin" | "protocol" | "username" | "password" | "host" | "hostname" | "port"
                | "pathname" | "search" | "hash",
                access,
            ) if self
                .document
                .borrow()
                .element(node)
                .is_some_and(|element| matches!(element.name.as_str(), "a" | "area")) =>
            {
                let href = self
                    .document
                    .borrow()
                    .attribute(node, "href")
                    .map(String::from);
                let url = href.and_then(|href| self.resolve_node_url(node, &href));
                if access == Access::Get {
                    let Some(url) = url else {
                        return Ok(Some(Value::String("".into())));
                    };
                    let part = match member.name() {
                        "origin" => url.origin(),
                        "protocol" => format!("{}:", url.scheme()),
                        "username" => url.username().to_string(),
                        "password" => url.password().to_string(),
                        "host" => url.host(),
                        "hostname" => url.hostname().to_string(),
                        "port" => url.port().map(|port| port.to_string()).unwrap_or_default(),
                        "pathname" => url.pathname(),
                        "search" => url.search(),
                        _ => url.hash(),
                    };
                    return Ok(Some(Value::String(part.into())));
                }
                let value = self.coerce_string(first.clone())?;
                if let Some(mut url) = url {
                    match member.name() {
                        "protocol" => url.set_protocol(&value),
                        "username" => url.set_username(&value),
                        "password" => url.set_password(&value),
                        "host" => url.set_host(&value),
                        "hostname" => url.set_hostname(&value),
                        "port" => url.set_port(&value),
                        "pathname" => url.set_pathname(&value),
                        "search" => url.set_search(&value),
                        _ => url.set_hash(&value),
                    }
                    self.set_element_attribute(handle, "href", url.to_string());
                }
                Value::Undefined
            }
            ("indeterminate", Access::Get) => Value::Bool(self.indeterminate.contains(&node)),
            ("indeterminate", Access::Set) => {
                if first.truthy() {
                    self.indeterminate.insert(node);
                } else {
                    self.indeterminate.remove(&node);
                }
                Value::Undefined
            }
            ("size", Access::Get) => Value::Number(f64::from(
                self.document
                    .borrow()
                    .attribute(node, "size")
                    .and_then(|size| size.trim().parse::<u32>().ok())
                    .filter(|size| (1..=i32::MAX as u32).contains(size))
                    .unwrap_or(20),
            )),
            ("size", Access::Set) => {
                let size = self.coerce_uint32(first.clone())?;
                if size == 0 {
                    return Err(self.throw_value(dom_exception(
                        "IndexSizeError",
                        "The value provided is 0, which is an invalid size.",
                    )));
                }
                self.set_element_attribute(handle, "size", size.to_string());
                Value::Undefined
            }
            ("type", Access::Get) => {
                let document = self.document.borrow();
                let element = document.element(node);
                Value::String(
                    match element.map(|element| element.name.as_str()) {
                        Some("select") if element.and_then(|e| e.attr("multiple")).is_some() => {
                            "select-multiple"
                        }
                        Some("select") => "select-one",
                        Some("textarea") => "textarea",
                        Some("output") => "output",
                        Some("fieldset") => "fieldset",
                        Some("input") => input_type(element.and_then(|e| e.attr("type"))),
                        _ => element.map_or("submit", crate::css::button_type),
                    }
                    .into(),
                )
            }
            // method and enctype reflect only the values a form knows, the first one otherwise
            ("method" | "enctype" | "encoding", Access::Get) => {
                let (attribute, known): (&str, &[&str]) = if member.name() == "method" {
                    ("method", &["get", "post", "dialog"])
                } else {
                    (
                        "enctype",
                        &[
                            "application/x-www-form-urlencoded",
                            "multipart/form-data",
                            "text/plain",
                        ],
                    )
                };
                let value = self
                    .document
                    .borrow()
                    .attribute(node, attribute)
                    .map(str::to_ascii_lowercase)
                    .filter(|value| known.contains(&value.as_str()))
                    .unwrap_or_else(|| known[0].to_string());
                Value::String(value.into())
            }
            ("method" | "enctype" | "encoding", Access::Set) => {
                let value = self.coerce_string(first.clone())?;
                let attribute = if member.name() == "method" {
                    "method"
                } else {
                    "enctype"
                };
                self.set_element_attribute(handle, attribute, value);
                Value::Undefined
            }
            ("type", Access::Set) => {
                let kind = self.coerce_string(first.clone())?;
                self.set_element_attribute(handle, "type", kind);
                Value::Undefined
            }
            ("cols" | "rows", Access::Get) => Value::Number(f64::from(
                self.document
                    .borrow()
                    .attribute(node, member.name())
                    .and_then(|count| count.trim().parse::<u32>().ok())
                    .filter(|count| (1..=i32::MAX as u32).contains(count))
                    .unwrap_or(if member.name() == "cols" { 20 } else { 2 }),
            )),
            ("cols" | "rows", Access::Set) => {
                let count = self.coerce_uint32(first.clone())?;
                // zero and values past the signed range fall back to the default
                let count = if (1..=i32::MAX as u32).contains(&count) {
                    count
                } else if member.name() == "cols" {
                    20
                } else {
                    2
                };
                self.set_element_attribute(handle, member.name(), count.to_string());
                Value::Undefined
            }
            ("textLength", Access::Get) => Value::Number(super::strings::utf16_length(
                &self.submitted_value(node).unwrap_or_default(),
            ) as f64),
            ("labels", Access::Get) => self.node_list(self.labels_of(node)),
            ("stepUp" | "stepDown", Access::Call) => {
                let steps = match first {
                    Value::Undefined => 1.0,
                    value => self.coerce_number(value.clone())?.trunc(),
                };
                let sign = if member.name() == "stepUp" { 1.0 } else { -1.0 };
                let next = self.stepped_number(handle.id, sign * steps)?;
                self.set_element_value_as_number(handle, next);
                Value::Undefined
            }
            ("scrollLeft", Access::Get) => {
                Value::Number(f64::from(self.unzoomed_scroll_position(node).0))
            }
            ("scrollTop", Access::Get) => {
                Value::Number(f64::from(self.unzoomed_scroll_position(node).1))
            }
            ("scrollIntoView", Access::Call) => {
                self.scroll_into_view(node, first)?;
                Value::Undefined
            }
            ("scrollIntoViewIfNeeded", Access::Call) => {
                let center = matches!(first, Value::Undefined) || first.truthy();
                self.scroll_into_view_if_needed(node, center)?;
                Value::Undefined
            }
            ("scroll" | "scrollTo" | "scrollBy", Access::Call) => {
                let relative = member.name() == "scrollBy";
                let ((left, top), smooth) =
                    Self::scroll_target(self.unzoomed_scroll_position(node), arguments, relative)?;
                let zoom = self.scroll_zoom(node);
                let mut offset = (left * zoom, top * zoom);
                if relative {
                    offset = self.step_scroll_end(node, offset);
                }
                self.scroll_element(node, offset, smooth);
                Value::Undefined
            }
            ("elementFromPoint", Access::Call) => {
                let (x, y) = self.point_arguments("elementFromPoint", first, second)?;
                let found = match self.in_frame(node, |runtime| runtime.element_from_point(x, y)) {
                    Some(found) => found,
                    None => self.element_from_point(x, y),
                };
                found.map_or(Value::Null, |found| {
                    self.node_value(self.retarget(found, ListenerTarget::Node(node)))
                })
            }
            ("caretPositionFromPoint" | "caretRangeFromPoint", Access::Call) if on_document => {
                let x = self.coerce_number(first.clone())?;
                let y = self.coerce_number(second.clone())?;
                let caret = match self.in_frame(node, |runtime| runtime.caret_from_point(x, y)) {
                    Some(caret) => caret,
                    None => self.caret_from_point(x, y),
                };
                match caret {
                    None => Value::Null,
                    Some((node, offset, rect)) if member.name() == "caretPositionFromPoint" => {
                        let position = self.object_from_entries(vec![
                            ("offsetNode".to_string(), self.node_value(node)),
                            ("offset".to_string(), Value::Number(offset as f64)),
                        ]);
                        if let Value::Object(object) = &position {
                            object.borrow_mut().define(
                                "\u{10ffff}#caretRect".to_string(),
                                Property::hidden(self.rect_object(rect)),
                            );
                        }
                        self.host_object(position, "CaretPosition")
                    }
                    Some((node, offset, _)) => {
                        // a caret inside a text control sits before the control in its parent
                        let boundary = {
                            let document = self.document.borrow();
                            match document
                                .parent(node)
                                .filter(|_| document.element(node).is_some())
                            {
                                Some(parent) => crate::dom::Boundary {
                                    node: parent,
                                    offset: document
                                        .children(parent)
                                        .iter()
                                        .position(|&child| child == node)
                                        .unwrap_or(0),
                                },
                                None => crate::dom::Boundary { node, offset },
                            }
                        };
                        Value::Range(self.new_range(crate::dom::LiveRange::collapsed(boundary)))
                    }
                }
            }
            ("createDocumentFragment", Access::Call) => {
                let created = self.document.borrow_mut().create_fragment();
                self.node_value(created)
            }
            ("attachShadow", Access::Call) => {
                let (open, options) = self.shadow_init(arguments.first())?;
                let allowed = self.document.borrow().element(node).is_some_and(|element| {
                    element.name.contains('-')
                        || matches!(
                            element.name.as_str(),
                            "article"
                                | "aside"
                                | "blockquote"
                                | "body"
                                | "div"
                                | "footer"
                                | "h1"
                                | "h2"
                                | "h3"
                                | "h4"
                                | "h5"
                                | "h6"
                                | "header"
                                | "main"
                                | "nav"
                                | "p"
                                | "section"
                                | "span"
                        )
                });
                let root = allowed
                    .then(|| self.document.borrow_mut().attach_shadow(node, open))
                    .flatten();
                let Some(root) = root else {
                    let reason = if allowed {
                        "Shadow root cannot be created on a host which already hosts a shadow tree."
                    } else {
                        "This element does not support attachShadow"
                    };
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        &format!("Failed to execute 'attachShadow' on 'Element': {reason}"),
                    )));
                };
                self.set_shadow_options(root, options);
                self.node_value(root)
            }
            ("attachInternals", Access::Call) => self.attach_internals(handle)?,
            ("shadowRoot", Access::Get) => {
                let document = self.document.borrow();
                let open = document
                    .shadow_root(node)
                    .filter(|&root| document.shadow_host(root).is_some_and(|(_, open)| open));
                drop(document);
                self.optional_node(open)
            }
            ("assignedSlot", Access::Get) => {
                let document = self.document.borrow();
                let slot = document.assigned_slot(node).filter(|&slot| {
                    document
                        .shadow_host(document.tree_root(slot))
                        .is_some_and(|(_, open)| open)
                });
                drop(document);
                self.optional_node(slot)
            }
            ("assignedNodes", Access::Call) | ("assignedElements", Access::Call) => {
                self.slot_contents(node, member.name(), first)?
            }
            ("activeElement", Access::Get) => {
                // with nothing focused the body is a document's active element
                let active =
                    (self.active_element_in(node)).or_else(|| self.document.borrow().body_of(node));
                self.optional_node(active)
            }
            ("host", Access::Get) => {
                let host = self
                    .document
                    .borrow()
                    .shadow_host(node)
                    .map(|(host, _)| host);
                self.optional_node(host)
            }
            ("clonable", Access::Get) => Value::Bool(self.shadow_options(node).clonable),
            ("delegatesFocus", Access::Get) => {
                Value::Bool(self.shadow_options(node).delegates_focus)
            }
            ("serializable", Access::Get) => Value::Bool(self.shadow_options(node).serializable),
            ("mode", Access::Get) => {
                let open = self
                    .document
                    .borrow()
                    .shadow_host(node)
                    .map(|(_, open)| open);
                Value::String(
                    if open == Some(false) {
                        "closed"
                    } else {
                        "open"
                    }
                    .into(),
                )
            }
            ("innerHTML", _) if self.document.borrow().shadow_host(node).is_some() => {
                if member.access == Access::Get {
                    Value::String(self.document.borrow().inner_html(node).into())
                } else {
                    let source = self.coerce_string(first.clone())?;
                    let fragment = self.parse_fragment_in(node, &source)?;
                    self.replace_children_quietly(node, Some(fragment))?;
                    Value::Undefined
                }
            }
            // innerHTML that also turns <template shadowrootmode> into shadow roots
            ("setHTMLUnsafe", Access::Call) => {
                let source = self.coerce_string(first.clone())?;
                let fragment = self.parse_fragment_in(node, &source)?;
                self.attach_declared_shadows(fragment);
                let target = self
                    .document
                    .borrow_mut()
                    .ensure_template_content(node)
                    .unwrap_or(node);
                self.replace_children_quietly(target, Some(fragment))?;
                Value::Undefined
            }
            ("startViewTransition", Access::Call) => self.start_view_transition(first.clone())?,
            ("execCommand", Access::Call) => {
                let command = self.coerce_string(first.clone())?;
                let value = match arguments.get(2).cloned() {
                    None | Some(Value::Undefined) => String::new(),
                    Some(value) => self.coerce_string(value)?,
                };
                Value::Bool(
                    self.editing_in(node, |runtime| runtime.exec_command(node, &command, &value))?,
                )
            }
            ("queryCommandSupported", Access::Call) | ("queryCommandEnabled", Access::Call) => {
                let command = self.coerce_string(first.clone())?.to_ascii_lowercase();
                let known = matches!(
                    command.as_str(),
                    "copy" | "cut" | "selectall" | "inserttext" | "delete" | "forwarddelete"
                );
                let for_host = editable::is_host_command(&command);
                let enabled = match command.as_str() {
                    "copy" | "cut" => self.transiently_active(),
                    "undo" | "redo" => {
                        self.editing_in(node, |runtime| runtime.can_undo(command == "redo"))
                    }
                    _ => {
                        (known
                            && self.focused_element.is_some_and(|focused| {
                                self.is_text_control(focused)
                                    && self.frame_of_node(focused) == self.frame_of_node(node)
                            }))
                            || self
                                .editing_in(node, |runtime| runtime.selected_host())
                                .is_some()
                    }
                };
                Value::Bool(
                    (known || for_host) && (member.name() == "queryCommandSupported" || enabled),
                )
            }
            ("queryCommandState", Access::Call) => {
                let command = self.coerce_string(first.clone())?.to_ascii_lowercase();
                Value::Bool(self.editing_in(node, |runtime| runtime.command_state(&command))?)
            }
            ("queryCommandIndeterm", Access::Call) => {
                let command = self.coerce_string(first.clone())?.to_ascii_lowercase();
                Value::Bool(self.editing_in(node, |runtime| runtime.command_is_mixed(&command))?)
            }
            ("queryCommandValue", Access::Call) => {
                let command = self.coerce_string(first.clone())?.to_ascii_lowercase();
                let value = self.editing_in(node, |runtime| runtime.command_value(&command))?;
                Value::String(value.into())
            }
            ("activeViewTransition", Access::Get) => self.active_view_transition(),
            ("currentScript", Access::Get) if on_document => self.current_script_value(node),
            ("attributeStyleMap", Access::Get) => self.style_property_map(node, false),
            ("computedStyleMap", Access::Call) => self.style_property_map(node, true),
            ("createEvent", Access::Call) => {
                let interface = self.coerce_string(first.clone())?;
                self.create_legacy_event(&interface)?
            }
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    // the node behind a value, for methods that compare or take nodes
    fn point_arguments(
        &mut self,
        method: &str,
        x: &Value,
        y: &Value,
    ) -> Result<(f64, f64), ScriptError> {
        let point = (
            self.coerce_number(x.clone())?,
            self.coerce_number(y.clone())?,
        );
        if point.0.is_finite() && point.1.is_finite() {
            return Ok(point);
        }
        Err(self.type_error(format!(
            "Failed to execute '{method}' on 'Document': The provided double value is non-finite."
        )))
    }

    pub(super) fn node_object_id(&self, value: &Value) -> Option<NodeId> {
        match value.resolve() {
            Value::Element(handle) => Some(handle.id),
            Value::Document => Some(self.document_node()),
            _ => None,
        }
    }

    pub(super) fn construct_dom(
        &mut self,
        interface: &'static str,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        if interface.starts_with("HTML") && matches!(new_target, Value::Object(_)) {
            let own = self.get_property(&Value::Window, interface)?;
            if !values_equal(&own, &new_target) {
                return self.construct_custom_element(interface, &new_target);
            }
        }
        if interface == "Image" {
            return self.construct_image(&arguments);
        }
        if interface == "Option" {
            return self.construct_option(&arguments);
        }
        if interface == "Audio" {
            return self.construct_audio_element(&arguments);
        }
        if interface == "ImageData" {
            return self.construct_image_data(&arguments);
        }
        if matches!(interface, "AbortSignal" | "TaskSignal") {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': Illegal constructor"
            )));
        }
        if interface == "EventTarget" {
            let prototype = match new_target {
                Value::Object(_) => self.prototype_from_constructor(&new_target)?,
                _ => self.intrinsics.dom.prototype("EventTarget"),
            };
            return Ok(Value::Object(self.new_event_target(prototype)));
        }
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let data = |runtime: &mut Self| match first.clone() {
            Value::Undefined => Ok(String::new()),
            value => runtime.coerce_string(value),
        };
        let node = match interface {
            "Text" => {
                let text = data(self)?;
                self.document.borrow_mut().create_text(text)
            }
            "Comment" => {
                let text = data(self)?;
                self.document.borrow_mut().create_comment(text)
            }
            "DocumentFragment" => self.document.borrow_mut().create_fragment(),
            "Document" => {
                let root = self.document.borrow_mut().create_document();
                let facts = super::xml::XmlDocument {
                    mime: "application/xml".to_string(),
                    ..Default::default()
                };
                self.xml_documents.insert(root, facts);
                root
            }
            _ => {
                return Err(self.type_error(format!(
                    "Failed to construct '{interface}': Illegal constructor"
                )));
            }
        };
        Ok(self.node_value(node))
    }
}

// the type an input has, where one it doesn't know or leaves out is a text field
pub(super) fn input_type(attribute: Option<&str>) -> &'static str {
    const KNOWN: &[&str] = &[
        "button",
        "checkbox",
        "color",
        "date",
        "datetime-local",
        "email",
        "file",
        "hidden",
        "image",
        "month",
        "number",
        "password",
        "radio",
        "range",
        "reset",
        "search",
        "submit",
        "tel",
        "text",
        "time",
        "url",
        "week",
    ];
    attribute
        .and_then(|kind| KNOWN.iter().find(|known| known.eq_ignore_ascii_case(kind)))
        .unwrap_or(&"text")
}

fn equal_nodes(view: super::xml::XmlView<'_>, left: NodeId, right: NodeId) -> bool {
    let document = view.document;
    document.kind(left) == document.kind(right)
        && view.nodes.get(&left) == view.nodes.get(&right)
        && document.children(left).len() == document.children(right).len()
        && document
            .children(left)
            .iter()
            .zip(document.children(right))
            .all(|(&left, &right)| equal_nodes(view, left, right))
}

// compareDocumentPosition's bit mask
pub(super) fn document_position(document: &Document, node: NodeId, other: NodeId) -> u16 {
    const DISCONNECTED: u16 = 1;
    const PRECEDING: u16 = 2;
    const FOLLOWING: u16 = 4;
    const CONTAINS: u16 = 8;
    const CONTAINED_BY: u16 = 16;
    const IMPLEMENTATION_SPECIFIC: u16 = 32;
    if node == other {
        return 0;
    }
    if document.tree_root(node) != document.tree_root(other) {
        let order = if other < node { PRECEDING } else { FOLLOWING };
        return DISCONNECTED | IMPLEMENTATION_SPECIFIC | order;
    }
    if document.is_inclusive_ancestor(other, node) {
        return CONTAINS | PRECEDING;
    }
    if document.is_inclusive_ancestor(node, other) {
        return CONTAINED_BY | FOLLOWING;
    }
    match document.tree_order(other, node) {
        TreeOrdering::Less => PRECEDING,
        _ => FOLLOWING,
    }
}

// the keyword a contenteditable attribute value stands for, none when it is missing or invalid
pub(crate) fn content_editable_state(value: Option<&str>) -> Option<&'static str> {
    match value?.to_ascii_lowercase().as_str() {
        "" | "true" => Some("true"),
        "false" => Some("false"),
        "plaintext-only" => Some("plaintext-only"),
        _ => None,
    }
}
// whether an attribute loads, opens or runs something when it is written
fn acts_as_it_changes(name: &str) -> bool {
    let named = |known: &[&str]| known.iter().any(|known| name.eq_ignore_ascii_case(known));
    let handles = |start: &str| start.eq_ignore_ascii_case("on");
    let acts = match name.len() {
        3 => named(&["src", "rel"]),
        4 => named(&["href", "data", "open"]),
        6 => named(&["srcdoc", "srcset"]),
        7 => named(&["preload"]),
        8 => named(&["autoplay"]),
        _ => false,
    };
    acts || name.get(..2).is_some_and(handles)
}
